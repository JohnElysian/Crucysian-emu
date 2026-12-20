//! Client-side motion estimates between one-second Destiny messages. The existing
//! simulator handles the ship and its immediate target. We never run an entire
//! second solar system per pilot. Range and action results remain authoritative.
use crate::{sight::Contact, wire::Node};
use crucysian_protocol::destiny as stream;
use crucysian_simulation::destiny::{Ball, Mode, ShipPrediction};
use std::{collections::HashMap, time::Instant};

pub struct Motion {
    park: ShipPrediction,
    id: i64,
    target: Option<i64>,
    anchor: (i32, Instant),
}
impl Motion {
    pub fn new(source: &stream::Ball, tick: i32) -> Option<Self> {
        let f = source.free.as_ref()?;
        let d = source.dynamics.as_ref()?;
        let mut b = Ball::free(
            source.id,
            source.radius,
            d.mass,
            f.max_velocity,
            f.agility,
            source.position,
            f.velocity,
            source.flags,
        );
        b.speed_fraction = f.speed_fraction;
        b.cloaked = d.cloaked;
        b.harmonic = d.harmonic;
        b.corporation = d.corporation;
        b.alliance = d.alliance;
        b.mode = match source.mode {
            stream::Mode::Warp {
                destination,
                effect_stamp,
                total_distance,
                minimum_range,
                warp_factor,
            } => {
                b.goal = destination;
                b.effect_stamp = effect_stamp;
                b.warp_distance = total_distance;
                Mode::Warp {
                    min_range: minimum_range,
                    factor: warp_factor,
                }
            }
            stream::Mode::Goto(dest) => {
                b.goal = dest;
                Mode::Goto
            }
            stream::Mode::Follow { target, range } => Mode::Follow { target, range },
            stream::Mode::Orbit { target, range } => Mode::Orbit { target, range },
            _ => Mode::Stop,
        };
        let park = ShipPrediction::new(tick, b).ok()?;
        Some(Self {
            park,
            id: source.id,
            target: None,
            anchor: (tick, Instant::now()),
        })
    }
    pub fn attach(&mut self, contacts: &HashMap<i64, Contact>) {
        if let Mode::Follow { target, .. } | Mode::Orbit { target, .. } = self.park.ship().mode
        {
            self.set_target(contacts.get(&target).copied());
        }
    }
    fn set_target(&mut self, item: Option<Contact>) {
        if self.target == item.map(|c| c.id) {
            return;
        }
        if let Some(old) = self.target.take() {
            self.park.remove_target(old);
        }
        if let Some(c) = item
            && c.id != self.id
            && self.park.add_target(c.id, c.radius as f32, c.pos).is_ok()
        {
            self.target = Some(c.id);
        }
    }
    pub fn lost(&mut self, id: i64) {
        if self.target == Some(id) {
            self.set_target(None)
        }
    }
    pub fn action(&mut self, cmd: &str, args: Node<'_>, contacts: &HashMap<i64, Contact>) {
        let integer = |i| args.index(i).and_then(Node::integer).unwrap_or(0);
        let n = |i| args.index(i).and_then(Node::float).unwrap_or(0.);
        let id = integer(0);
        let pos = || [n(1), n(2), n(3)];
        if self.target == Some(id) && cmd == "SetBallPosition" {
            let _ = self.park.set_position(id, pos());
        }
        if id != self.id {
            return;
        }
        let _ = match cmd {
            "WarpTo" => self.park.warp_to(pos(), n(4), integer(5)),
            "GotoPoint" => self.park.goto_point(pos()),
            "GotoDirection" => self.park.goto_direction(pos()),
            "SetBallPosition" => self.park.set_position(id, pos()),
            "SetBallVelocity" => self.park.set_velocity(pos()),
            "SetSpeedFraction" => self.park.set_speed_fraction(n(1) as f32),
            "FollowBall" | "Orbit" => {
                let target = integer(1);
                self.set_target(contacts.get(&target).copied());
                if cmd == "Orbit" {
                    self.park.orbit(target, n(2) as f32)
                } else {
                    self.park.follow(target, n(2) as f32)
                }
            }
            "Stop" => self.park.stop(),
            _ => return,
        };
    }
    // Reject stale predictions. Clamping to the final permitted second
    // leaves the pilot steering from one old position indefinitely. A jump
    // in the server clock must also discard the estimate before changing
    // its anchor, or every subsequent update will see the same gap.
    #[must_use]
    pub fn advance(&mut self, tick: Option<i32>, me: &mut Contact) -> bool {
        const MAX_GAP: i32 = 300;
        let to = if let Some(tick) = tick {
            tick
        } else {
            let elapsed = crucysian_domain::clock::game_elapsed(self.anchor.1, Instant::now())
                .unwrap_or_default().as_secs();
            if elapsed > MAX_GAP as u64 {
                return false;
            }
            self.anchor.0.saturating_add(elapsed as i32)
        };
        if to.saturating_sub(self.park.tick()) > MAX_GAP {
            return false;
        }
        if tick.is_some() && to >= self.park.tick() {
            self.anchor = (to, Instant::now());
        }
        while self.park.tick() < to {
            self.park.evolve();
        }
        let b = self.park.ship();
        me.pos = b.position;
        me.warping = matches!(b.mode, Mode::Warp { .. });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn expired_prediction_and_clock_jump_require_a_fresh_position() {
        let park = ShipPrediction::new(91, Ball::free(
            1, 40., 1_200_000., 330., 3.2, [4.; 3], [0.; 3], 0,
        ))
        .unwrap();
        let mut m = Motion {
            park,
            id: 1,
            target: None,
            anchor: (91, Instant::now() - Duration::from_secs(301)),
        };
        let mut me = Contact::default();
        assert!(!m.advance(None, &mut me));
        assert!(!m.advance(Some(392), &mut me));
        assert_eq!(m.park.tick(), 91);
        assert_eq!(m.anchor.0, 91);
        assert_eq!(me.pos, [0.; 3]);
        assert!(m.advance(Some(93), &mut me));
        assert_eq!(me.pos, [4.; 3]);
        assert!(m.advance(None, &mut me));
    }
}

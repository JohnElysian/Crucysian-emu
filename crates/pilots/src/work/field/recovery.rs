//! One extra opportunity for a blocked, personal NPC wreck. This never
//! survives leaving the belt or looks up a wreck outside the pilot's grid.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    WaitUntil(u64),
    Rally(i64, u64),
    Clear(i64),
    Pickup,
}

/// Called only for visible NPCs. The normal pickup buffer also applies
/// here, including the full route from this ship to the actual wreck.
fn opportunity<'a>(
    at: u64,
    me: &Contact,
    wreck: &Contact,
    pirates: impl Iterator<Item = (&'a Contact, &'a crate::catalog::Kind)>,
    cover: impl FnOnce(&Contact) -> Option<usize>,
) -> Option<Stage> {
    let mut blocking = pirates.filter(|(c, k)| wing::blocks_pickup(me, Some(wreck), c, k));
    let (guard, kind) = blocking.next()?;
    if !wing::blocks_pickup(me, None, guard, kind) {
        // If only the route is blocked we can wait briefly, once. Do
        // not wait at all if another pirate is close to the ship.
        return (!blocking.any(|(c, k)| wing::blocks_pickup(me, None, c, k)))
            .then_some(Stage::WaitUntil(at.saturating_add(8)));
    }
    // Never start a new fight with multiple blockers for the sake of cargo.
    // Fresh, same-target escorts may take on one manageable contact here.
    let needed = usize::from(wing::required_cover(kind));
    let d = me.distance(guard);
    if blocking.next().is_some() || d > 16_000. || needed > 3 {
        return None;
    }
    if cover(guard)? >= needed {
        return Some(Stage::Clear(guard.id));
    }
    // While the other pilots resolve the first wreck, wait at most eight
    // seconds outside both known ranges. Unknowns do not justify a wait.
    (kind.acquire > 0. && kind.optimal > 0. && d > kind.acquire.max(kind.optimal) + 2500.)
        .then_some(Stage::Rally(guard.id, at.saturating_add(8)))
}

#[derive(Clone, Copy)]
pub(in crate::work) struct Recovery {
    belt: Destination,
    ship: i64,
    owner: i64,
    source: i64,
    wreck: i64,
    expires: u64,
    stage: Stage,
}
impl Recovery {
    fn current(self, course: Option<Destination>, ship: i64, owner: i64, at: u64) -> bool {
        course == Some(self.belt) && self.ship == ship && self.owner == owner && at < self.expires
    }
    fn matches(self, contact: &Contact) -> bool {
        !contact.hidden
            && contact.id == self.wreck
            && contact.launcher == Some(self.source)
            && contact.owner == self.owner
            && self.owner > 0
            && self.source > 0
    }
}

/// Count the confirmed increase per requested type, capped by the units
/// actually moved. A stack merge or an unrelated hold change is not loot.
#[derive(Default)]
pub(super) struct Pickup {
    moved: Vec<(i64, i64)>,
}
impl Pickup {
    pub(super) fn is_empty(&self) -> bool {
        self.moved.is_empty()
    }
    pub(super) fn moved(&mut self, ty: i64, count: i64) {
        if let Some((_, n)) = self.moved.iter_mut().find(|(t, _)| *t == ty) {
            *n = n.saturating_add(count);
        } else {
            self.moved.push((ty, count));
        }
    }
    pub(super) fn confirmed(&self, before: &[Item], after: &[Item]) -> i64 {
        self.moved
            .iter()
            .map(|&(ty, limit)| (units(after, ty) - units(before, ty)).clamp(0, limit))
            .sum()
    }
}

impl Pilot<'_> {
    fn observing(&self, lead: Recovery) -> bool {
        self.group_hunt()
            && self.w.settings.looting
            && self.c.session.station == 0
            && self.c.session.system == lead.belt.system
            && self.fit.id == self.c.session.ship
            && !self.record.interrupted()
            && !self.memory.end_shift
            && lead.current(
                self.memory.helm.course,
                self.c.session.ship,
                self.c.session.character,
                now(),
            )
    }
    /// Re-check after inventory RPCs. The separately authorized scout
    /// pickup has its own rights policy in patrol.rs and never gets a retry.
    pub(super) fn may_take(&self, wreck: &Contact) -> bool {
        let Some(live) = self.visible(wreck.id) else {
            return false;
        };
        if let Some(lead) = self.memory.work.recovery {
            return self.observing(lead) && lead.matches(&live) && self.is_wreck(&live);
        }
        self.legal_wreck(&live)
            || self.duty() == Career::Scout
                && self.w.settings.pvp
                && !self.legal_wreck(wreck)
                && self.is_wreck(&live)
                && live.owner == wreck.owner
                && live.launcher == wreck.launcher
    }

    pub(super) fn recovery_plan(&self, wreck: Contact) -> Option<Recovery> {
        let belt = self.memory.helm.course?;
        let me = self.c.sight.me()?;
        let at = now();
        let mut lead = Recovery {
            belt,
            ship: self.c.session.ship,
            owner: self.c.session.character,
            source: self.memory.work.target,
            wreck: wreck.id,
            expires: at.saturating_add(180),
            stage: Stage::Pickup,
        };
        if !matches!(belt.place, Place::Belt(_))
            || !self.observing(lead)
            || !lead.matches(&wreck)
            || wreck.empty
            || self.memory.work.firing == 0
            || self.memory.work.stay_safe_until > at
            || me.warping
            || me.distance(&wreck) > 20_000.
            || !rested(&self.fit, self.c.sight.damage)
            || self.taking_fire()
            || !self.c.sight.incoming.is_empty()
            || self.reported_danger()
            || self.memory.work.equipment.checking_delivery()
            || self.changing_ship()
            || self.memory.trade.outfitter.is_some()
            || !self.memory.trade.free_to_refit(0)
        {
            return None;
        }
        lead.stage = self.recovery_opportunity(me, &wreck)?;
        Some(lead)
    }
    fn recovery_opportunity(&self, me: &Contact, wreck: &Contact) -> Option<Stage> {
        let pirates = self
            .c
            .sight
            .contacts
            .values()
            .filter(|c| !c.hidden && self.rat(c))
            .map(|c| (c, &self.w.chart.types[&c.ty]));
        opportunity(now(), me, wreck, pirates, |guard| {
            let friends = self.current_cover(me, guard);
            let needed = usize::from(wing::required_cover(&self.w.chart.types[&guard.ty]));
            (self.c.sight.incoming.iter().all(|&other| other == guard.id)
                && (friends >= needed
                    || self.w.settings.cooperation && self.c.sight.incoming.is_empty())
                && self.approach_risk(me, guard, friends.max(needed)).is_none()
                && self
                    .fit
                    .ready_turret()
                    .is_some_and(|m| m.online && equipment::ammo(m.ty).is_none()))
            .then_some(friends)
        })
    }

    // A slow target lock may outlive the reason for taking a second
    // engagement. Check the original personal wreck and the *whole* route
    // again before activating, without reporting an additional target.
    pub(super) fn clearing_permitted(&self, id: i64) -> bool {
        let Some(lead) = self.memory.work.recovery else {
            return true;
        };
        let (Some(me), Some(wreck)) = (self.c.sight.me(), self.visible(lead.wreck)) else {
            return false;
        };
        lead.stage == Stage::Clear(id)
            && self.observing(lead)
            && lead.matches(&wreck)
            && self.is_wreck(&wreck)
            && !wreck.empty
            && !self.reported_danger()
            && self.recovery_opportunity(me, &wreck) == Some(lead.stage)
    }

    pub(super) fn defer_recovery(&mut self, lead: Recovery) {
        self.record.event(match lead.stage {
            Stage::Clear(_) => "Clearing the route to my wreck",
            _ => "Holding back until the wreck is safe to approach",
        });
        self.memory.work.recovery = Some(lead);
    }

    pub(super) fn leave_wreck(&mut self, reason: &str) -> u64 {
        self.record.event(format!("Leaving wreck · {reason}"));
        self.return_to_station();
        400
    }

    pub(super) async fn retry_recovery(&mut self, mut lead: Recovery) -> Result<u64> {
        if !self.observing(lead) {
            return Ok(self.leave_wreck("recovery window closed"));
        }
        let Some(wreck) = self.visible(lead.wreck) else {
            return Ok(self.leave_wreck("no longer visible"));
        };
        if !lead.matches(&wreck) || !self.is_wreck(&wreck) {
            return Ok(self.leave_wreck("ownership or source changed"));
        }
        if wreck.empty
            && !(lead.stage == Stage::Pickup
                && self.w.settings.salvage
                && self.fit.salvager.is_some())
        {
            return Ok(self.leave_wreck("nothing left to collect"));
        }
        if self.reported_danger() {
            return Ok(self.leave_wreck("the patrol reported danger"));
        }
        match lead.stage {
            Stage::Rally(id, end) if let Some(guard) = self.visible(id) => {
                let Some(me) = self.c.sight.me() else {
                    return Ok(self.leave_wreck("grid changed"));
                };
                if self.taking_fire()
                    || !self.c.sight.incoming.is_empty()
                    || now() >= end
                    || !rested(&self.fit, self.c.sight.damage)
                {
                    return Ok(self.leave_wreck("no safe escort for the recovery"));
                }
                match self.recovery_opportunity(me, &wreck) {
                    Some(Stage::Clear(other)) if other == id && self.risk(&guard).is_none() => {
                        lead.stage = Stage::Clear(id);
                        self.memory.work.recovery = Some(lead);
                        self.record
                            .event("Patrol in position · clearing the route to my wreck");
                    }
                    Some(Stage::Rally(other, _)) if other == id => {
                        self.neighbours(me, id);
                        self.record.activity("Regrouping at the wreck");
                    }
                    None if !self.unsafe_worksite(Some(&wreck)) => {
                        lead.stage = Stage::Pickup;
                        self.memory.work.recovery = Some(lead);
                        self.stand_down();
                    }
                    _ => return Ok(self.leave_wreck("pickup route changed")),
                }
                return Ok(600);
            }
            Stage::Clear(id) if let Some(guard) = self.visible(id) => {
                let Some(turret) = self.fit.ready_turret() else {
                    return Ok(self.leave_wreck("returning for supplies"));
                };
                if self
                    .c
                    .sight
                    .me()
                    .and_then(|me| self.recovery_opportunity(me, &wreck))
                    != Some(lead.stage)
                    || self.risk(&guard).is_some()
                {
                    self.mark_bad_belt(600);
                    return Ok(self.leave_wreck("unsafe to clear the approach"));
                }
                return self.pursue(turret, guard).await;
            }
            Stage::WaitUntil(end) if now() < end && self.unsafe_worksite(Some(&wreck)) => {
                if !self.pickup_clear(None) {
                    return Ok(350);
                }
                self.record
                    .activity("Waiting for a clear route to the wreck");
                return Ok(1200);
            }
            Stage::Pickup => {}
            _ => {
                // A contact leaving sight is no proof of a kill. Try the
                // original wreck once, with the normal full safety check.
                self.stand_down();
                lead.stage = Stage::Pickup;
                self.memory.work.recovery = Some(lead);
                self.memory.work.found_wreck = true;
                self.record.event("Rechecking the route to my wreck");
            }
        }
        self.collect(wreck).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Kind;

    fn lead() -> Recovery {
        Recovery {
            belt: Destination {
                system: 310,
                place: Place::Belt(6),
            },
            ship: 73,
            owner: 31,
            source: 81,
            wreck: 601,
            expires: 310,
            stage: Stage::Clear(47),
        }
    }

    #[test]
    fn only_the_original_own_wreck_in_this_belt_and_ship_remains_eligible() {
        let r = lead();
        let wreck = Contact {
            id: r.wreck,
            owner: r.owner,
            launcher: Some(r.source),
            ..Default::default()
        };
        assert!(r.matches(&wreck));
        for c in [
            Contact {
                hidden: true,
                ..wreck
            },
            Contact {
                owner: 40,
                abandoned: true,
                ..wreck
            },
            Contact {
                owner: 40,
                corp: 111,
                ..wreck
            },
            Contact { id: 602, ..wreck },
            Contact {
                launcher: Some(82),
                ..wreck
            },
            Contact {
                launcher: None,
                ..wreck
            },
        ] {
            assert!(!r.matches(&c));
        }
        assert!(r.current(Some(r.belt), 73, 31, 309));
        assert!(!r.current(Some(r.belt), 73, 31, 310));
        assert!(!r.current(Some(r.belt), 74, 31, 309));
        assert!(!r.current(Some(r.belt), 73, 32, 309));
        assert!(!r.current(
            Some(Destination {
                system: 311,
                ..r.belt
            }),
            73,
            31,
            309
        ));
        assert!(!r.current(
            Some(Destination {
                place: Place::Belt(7),
                ..r.belt
            }),
            73,
            31,
            309
        ));
        assert!(!r.current(None, 73, 31, 309));
        let mut work = Work {
            recovery: Some(r),
            ..Default::default()
        };
        work.leg();
        assert!(work.recovery.is_none());
        work.recovery = Some(r);
        work.reconnect();
        assert!(work.recovery.is_none());
    }

    #[test]
    fn a_single_blocker_requires_enough_fresh_escorts_at_the_wreck() {
        let me = Contact::default();
        let at = |id, x| Contact {
            id,
            pos: [x, 0., 0.],
            ..Default::default()
        };
        let wreck = at(601, 10_000.);
        let nearby = at(10, 8_000.);
        let second = at(20, 22_000.);
        let off_path = at(30, -45_000.);
        let easy = Kind {
            hit_points: 125.,
            damage: 3.,
            bounty: 5000.,
            ..Default::default()
        };
        let hard = Kind {
            hit_points: 200.,
            damage: 8.,
            bounty: 80_000.,
            ..Default::default()
        };
        assert_eq!(
            opportunity(
                20,
                &me,
                &wreck,
                [(&nearby, &easy), (&off_path, &hard)].into_iter(),
                |_| Some(0)
            ),
            Some(Stage::Clear(10))
        );
        assert_eq!(
            opportunity(20, &me, &wreck, [(&nearby, &easy)].into_iter(), |_| None),
            None
        );
        assert_eq!(
            opportunity(20, &me, &wreck, [(&nearby, &hard)].into_iter(), |_| Some(0)),
            None
        );
        assert_eq!(
            opportunity(
                20,
                &me,
                &wreck,
                [(&nearby, &easy), (&second, &easy)].into_iter(),
                |_| Some(0)
            ),
            None
        );
        assert_eq!(
            opportunity(20, &me, &wreck, [(&second, &easy)].into_iter(), |_| Some(0)),
            None
        );
        let known = Kind {
            acquire: 3500.,
            optimal: 3200.,
            hit_points: hard.hit_points,
            damage: hard.damage,
            bounty: hard.bounty,
            ..Default::default()
        };
        assert_eq!(
            opportunity(20, &me, &wreck, [(&nearby, &known)].into_iter(), |_| Some(
                1
            )),
            Some(Stage::Rally(10, 28))
        );
        assert_eq!(
            opportunity(20, &me, &wreck, [(&nearby, &known)].into_iter(), |_| Some(
                2
            )),
            Some(Stage::Clear(10))
        );
        let close = at(10, 4500.);
        assert_eq!(
            opportunity(20, &me, &wreck, [(&close, &known)].into_iter(), |_| Some(1)),
            None
        );
        let blocking_route = at(40, 40_000.);
        assert_eq!(
            opportunity(
                20,
                &me,
                &wreck,
                [(&blocking_route, &hard)].into_iter(),
                |_| None
            ),
            Some(Stage::WaitUntil(28))
        );
        assert_eq!(
            opportunity(
                20,
                &me,
                &wreck,
                [(&blocking_route, &hard), (&nearby, &easy)].into_iter(),
                |_| Some(0)
            ),
            None
        );
        assert_eq!(
            opportunity(20, &me, &wreck, [(&off_path, &hard)].into_iter(), |_| None),
            None
        );
    }

    #[test]
    fn loot_receipts_require_confirmed_inventory_deltas_for_attempted_types_only() {
        let item = |id, ty, quantity| Item {
            id,
            ty,
            quantity,
            flag: 5,
            packaged: true,
        };
        let before = [item(1, 185, 30), item(2, 222, 6)];
        let mut p = Pickup::default();
        assert!(p.is_empty());
        p.moved(185, 4);
        p.moved(185, 7);
        p.moved(1315, 1);
        assert_eq!(p.confirmed(&before, &before), 0);
        assert_eq!(
            p.confirmed(&before, &[item(10, 185, 28), item(11, 222, 400)]),
            0
        );
        let merged = [item(10, 185, 37), item(3, 1315, 1), item(2, 222, 600)];
        assert_eq!(p.confirmed(&before, &merged), 8);
        assert_eq!(
            p.confirmed(&before, &[item(20, 185, 80), item(21, 1315, 8)]),
            12
        );
    }
}

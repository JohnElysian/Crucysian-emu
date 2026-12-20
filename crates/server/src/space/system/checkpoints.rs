//! Bounded combat snapshots and the pause that orders a fitting change between
//! the last shot against its old slot and the first shot against its new one.
use super::{DepartureRefusal, SystemTask, id, law::SECOND};
use crucysian_storage::combat_checkpoint::{Checkpoint, MAX_CHECKPOINT_BATCH};
use std::collections::BTreeSet;
use tokio::sync::oneshot;

const CHECKPOINT_SECONDS: u64 = 60;
const CHECKPOINT_INTERVAL: i64 = CHECKPOINT_SECONDS as i64 * SECOND;

pub(super) struct Checkpoints {
    next_at: i64,
    dirty: BTreeSet<u64>,
    queued: BTreeSet<u64>,
    in_flight: Option<Pending>,
}

struct Pending {
    samples: Vec<Checkpoint>,
    receipt: oneshot::Receiver<bool>,
}

impl Checkpoints {
    pub(super) fn new(anchor: i64, system: u64) -> Self {
        // All solar systems share a clock and a storage writer. Distribute
        // their routine saves over the minute, keeping the first deadline
        // no later than before. Urgent changes go directly into the queue.
        let offset = (1 + system % CHECKPOINT_SECONDS) as i64 * SECOND;
        Self {
            next_at: anchor.saturating_add(offset),
            dirty: BTreeSet::new(),
            queued: BTreeSet::new(),
            in_flight: None,
        }
    }

    fn periodic_due(&mut self, now: i64) -> bool {
        if now < self.next_at {
            return false;
        }
        // A late wake or a newly loaded system needs one current snapshot.
        // Keep the original slot without replaying elapsed intervals.
        let late = now.saturating_sub(self.next_at) % CHECKPOINT_INTERVAL;
        self.next_at = now.saturating_add(CHECKPOINT_INTERVAL - late);
        true
    }

    pub(super) fn mark(&mut self, ship: u64, urgent: bool) {
        self.dirty.insert(ship);
        if urgent {
            self.queued.insert(ship);
        }
    }

    pub(super) fn forget(&mut self, ship: u64) {
        self.dirty.remove(&ship);
        self.queued.remove(&ship);
    }
}

pub(super) struct FittingPause {
    token: u64,
    pub(super) departing: bool,
    pub(super) refitting: bool,
    pub(super) capacitor: Option<f64>,
    pub(super) due: Vec<(u64, u64)>,
}

impl SystemTask {
    pub(super) fn capture_combat(&mut self, ship: u64, combat: bool) -> Option<Checkpoint> {
        let info = self.ships.get(&ship)?;
        let ball = self.park.ball(id(ship))?;
        let seat = self.combat.seats.get(&id(ship))?;
        let state = combat.then(|| seat.checkpoint(self.now));
        Some(Checkpoint {
            character: info.slim.character_id,
            ship,
            context: info.context_revision,
            system: self.statics.system_id(),
            at: self.now.0,
            sequence: self.combat.next_seq(),
            position: ball.position,
            state,
            aggression: self.aggression_for(info.slim.character_id),
        })
    }

    pub(super) fn pause_fitting(&mut self, ship: u64) -> Option<Checkpoint> {
        if self
            .ships
            .get(&ship)
            .is_none_or(|info| info.jumping || info.fitting.is_some())
            || self
                .combat
                .seats
                .get(&id(ship))
                .is_none_or(|seat| seat.dying)
        {
            return None;
        }
        let checkpoint = self.capture_combat(ship, true)?;
        self.ships.get_mut(&ship)?.fitting = Some(FittingPause {
            token: checkpoint.sequence,
            departing: false,
            refitting: false,
            capacitor: None,
            due: Vec::new(),
        });
        Some(checkpoint)
    }

    // Both the cheap preview and the final capture use the owning park's
    // current state. Reaching a station's surface need not end a warp.
    fn check_departure(&self, ship: u64) -> Result<(), DepartureRefusal> {
        let info = self.ships.get(&ship).ok_or(DepartureRefusal::Missing)?;
        let seat = self.combat.seats.get(&id(ship)).ok_or(DepartureRefusal::Missing)?;
        if info.fitting.is_some() || seat.dying {
            return Err(DepartureRefusal::Busy);
        }
        if self.park.in_warp(id(ship)) {
            return Err(DepartureRefusal::InWarp);
        }
        Ok(())
    }

    pub(super) fn check_dock(&self, ship: u64, station: u64) -> Result<(), DepartureRefusal> {
        let facts = self.statics.stations.get(&station).ok_or(DepartureRefusal::Missing)?;
        self.check_departure(ship)?;
        if self.ships[&ship].jumping {
            return Err(DepartureRefusal::Jumping);
        }
        let ball = self.park.ball(id(ship)).ok_or(DepartureRefusal::Missing)?;
        let (centre, radius) = (facts.row.position, facts.row.radius);
        if !super::within_interaction_range(ball, centre, radius) {
            return Err(DepartureRefusal::TooFar(super::surface_distance(ball, centre, radius)));
        }
        if let Some(time) = self.criminal_seconds(ship) {
            return Err(DepartureRefusal::Criminal(time));
        }
        if self.hidden(id(ship)) {
            return Err(DepartureRefusal::Cloaked);
        }
        Ok(())
    }

    pub(super) fn pause_departure(
        &mut self,
        ship: u64,
        station: Option<u64>,
    ) -> Result<(Checkpoint, super::SeatEntry), DepartureRefusal> {
        if let Some(station) = station {
            self.check_dock(ship, station)?;
        } else {
            self.check_departure(ship)?;
            if !self.ships[&ship].jumping {
                return Err(DepartureRefusal::Busy);
            }
        }
        let entry = self.combat.seats[&id(ship)].entry(self.now);
        let checkpoint = self.capture_combat(ship, true).ok_or(DepartureRefusal::Missing)?;
        self.ships.get_mut(&ship).ok_or(DepartureRefusal::Missing)?.fitting = Some(FittingPause {
            token: checkpoint.sequence,
            departing: true,
            refitting: false,
            capacitor: None,
            due: Vec::new(),
        });
        Ok((checkpoint, entry))
    }

    pub(super) fn departure_in_progress(&self, ship: i64) -> bool {
        u64::try_from(ship)
            .ok()
            .and_then(|ship| self.ships.get(&ship))
            .and_then(|info| info.fitting.as_ref())
            .is_some_and(|pause| pause.departing)
    }

    pub(super) fn finish_fitting(
        &mut self,
        ship: u64,
        token: u64,
        changed: bool,
        capacitor: Option<f64>,
    ) {
        let Some(pause) = self
            .ships
            .get_mut(&ship)
            .and_then(|info| info.fitting.as_mut())
        else {
            return;
        };
        if pause.token != token {
            return;
        }
        if changed {
            pause.refitting = true;
            pause.capacitor = capacitor;
            self.request_profile(id(ship));
        } else {
            self.resume_fitting_cycles(ship);
        }
    }

    pub(super) fn resume_fitting_cycles(&mut self, ship: u64) {
        if let Some(pause) = self
            .ships
            .get_mut(&ship)
            .and_then(|info| info.fitting.take())
        {
            for (master, seq) in pause.due {
                self.combat.schedule(
                    self.now,
                    seq,
                    super::Timer::Cycle {
                        ship: id(ship),
                        master,
                        seq,
                    },
                );
            }
        }
    }

    pub(super) fn checkpoint_due(&mut self) {
        if self.checkpoints.periodic_due(self.now.0) {
            self.checkpoints.queued.extend(self.ships.keys().copied());
        }
        if let Some(pending) = &mut self.checkpoints.in_flight {
            let committed = match pending.receipt.try_recv() {
                Ok(committed) => committed,
                Err(oneshot::error::TryRecvError::Closed) => false,
                Err(oneshot::error::TryRecvError::Empty) => return,
            };
            for sample in std::mem::take(&mut pending.samples) {
                if let Some(ship) = self.ships.get_mut(&sample.ship)
                    && ship.context_revision == sample.context
                {
                    if committed {
                        ship.checkpoint_position = sample.position;
                    } else {
                        self.checkpoints.queued.insert(sample.ship);
                        if sample.state.is_some() {
                            self.checkpoints.dirty.insert(sample.ship);
                        }
                    }
                }
            }
            self.checkpoints.in_flight = None;
        }
        if self.checkpoints.queued.is_empty() {
            return;
        }
        let mut batch = Vec::new();
        let mut held = Vec::new();
        for _ in 0..MAX_CHECKPOINT_BATCH {
            let Some(ship) = self.checkpoints.queued.pop_first() else {
                break;
            };
            let Some(info) = self.ships.get(&ship) else {
                continue;
            };
            if info.fitting.is_some() || info.jumping {
                held.push(ship);
                continue;
            }
            if self.pending_losses.contains_key(&ship) {
                continue;
            }
            let dirty = self.checkpoints.dirty.remove(&ship);
            let moved = self
                .park
                .ball(id(ship))
                .is_some_and(|ball| ball.position != info.checkpoint_position);
            if (dirty || moved)
                && let Some(sample) = self.capture_combat(ship, dirty)
            {
                batch.push(sample);
            }
        }
        self.checkpoints.queued.extend(held);
        if !batch.is_empty() {
            let (done, receipt) = oneshot::channel();
            self.profiles.checkpoint(batch.clone(), done);
            self.checkpoints.in_flight = Some(Pending {
                samples: batch,
                receipt,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routine_saves_spread_over_the_minute_without_delaying_urgent_work() {
        let anchor = 1_234_567_891;
        let mut due = [0usize; CHECKPOINT_SECONDS as usize];
        for id in 30_000_000..30_000_120 {
            let mut c = Checkpoints::new(anchor, id);
            let first = c.next_at;
            assert!(first > anchor && first <= anchor + CHECKPOINT_INTERVAL);
            due[((first - anchor) / SECOND - 1) as usize] += 1;
            c.mark(11, true);
            c.mark(12, false);
            assert!(!c.periodic_due(first - 1));
            assert_eq!(c.queued.iter().copied().collect::<Vec<_>>(), [11]);
            assert!(c.periodic_due(first));
            assert_eq!(c.next_at, first + CHECKPOINT_INTERVAL);
            let wake = first + 8 * CHECKPOINT_INTERVAL + SECOND / 2;
            assert!(c.periodic_due(wake));
            assert!(!c.periodic_due(wake));
            assert_eq!(c.next_at, first + 9 * CHECKPOINT_INTERVAL);
        }
        assert_eq!(due, [2; CHECKPOINT_SECONDS as usize]);
    }
}

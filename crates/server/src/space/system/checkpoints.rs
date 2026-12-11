//! Bounded combat snapshots and the pause that orders a fitting change between
//! the last shot against its old slot and the first shot against its new one.
use super::{SystemTask, id};
use crucysian_storage::combat_checkpoint::{Checkpoint, MAX_CHECKPOINT_BATCH};
use std::collections::BTreeSet;
use tokio::sync::oneshot;

const CHECKPOINT_INTERVAL: i64 = 60 * 10_000_000;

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
    pub(super) fn new(anchor: i64) -> Self {
        Self {
            next_at: anchor.saturating_add(CHECKPOINT_INTERVAL),
            dirty: BTreeSet::new(),
            queued: BTreeSet::new(),
            in_flight: None,
        }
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

    pub(super) fn pause_departure(
        &mut self,
        ship: u64,
        station: Option<u64>,
    ) -> Option<(Checkpoint, super::SeatEntry)> {
        let info = self.ships.get(&ship)?;
        let seat = self.combat.seats.get(&id(ship))?;
        if info.fitting.is_some() || seat.dying || self.park.in_warp(id(ship)) {
            return None;
        }
        if let Some(station) = station {
            let facts = self.statics.stations.get(&station)?;
            if info.jumping || self.criminal_seconds(ship).is_some()
                || !super::within_interaction_range(
                    self.park.ball(id(ship))?,
                    facts.row.position,
                    facts.row.radius,
                )
            {
                return None;
            }
        } else if !info.jumping {
            return None;
        }
        let entry = seat.entry(self.now);
        let checkpoint = self.capture_combat(ship, true)?;
        self.ships.get_mut(&ship)?.fitting = Some(FittingPause {
            token: checkpoint.sequence,
            departing: true,
            refitting: false,
            capacitor: None,
            due: Vec::new(),
        });
        Some((checkpoint, entry))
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
        if self.now.0 >= self.checkpoints.next_at {
            self.checkpoints.next_at = self.now.0.saturating_add(CHECKPOINT_INTERVAL);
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

//! Storage delivery for NPC loot, bounties and standings. Only a receipt can
//! remove the head of a pilot's queue. Other pilots can progress independently.
use super::{Ball, Debris, ProfileSink, SelectedEvent, SystemTask, wire};
use crucysian_storage::space_events::SpaceEvent;
use std::{collections::{BTreeMap, VecDeque}, ops::Bound, sync::Arc};
use tokio::sync::oneshot;

const SECOND: i64 = 10_000_000;
const MAX_RETRY: i64 = 8 * SECOND;
const POLLS_PER_TICK: usize = 64;

pub(crate) enum EventAck {
    Recorded,
    Mission{ticket:i64,slot:u8},
    Standing { faction: Option<u64>, rating: f64 },
    Wreck(Box<(Ball, Debris)>),
}

pub(super) struct PendingEvents {
    next: u128,
    by_pilot: BTreeMap<u64, Deliveries>,
    last_poll: u64,
}

impl EventAck {
    pub(crate) fn mission(kill: &crucysian_storage::missions::Kill) -> Self {
        use crucysian_storage::missions::KillTarget;
        match kill.target {
            KillTarget::Ship(slot) => Self::Mission { ticket: kill.assignment, slot },
            KillTarget::Installations(_) => Self::Recorded,
        }
    }
}

impl PendingEvents {
    pub(super) fn new() -> anyhow::Result<Self> {
        // One independent starting point per system lifetime, outside the tick.
        // Do not consume the combat RNG or derive identity from the kill contents.
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)?;
        Ok(Self { next: u128::from_le_bytes(bytes), by_pilot: BTreeMap::new(), last_poll: 0 })
    }
}

#[derive(Default)]
struct Deliveries {
    waiting: VecDeque<([u8; 16], Arc<SpaceEvent>)>,
    receipt: Option<oneshot::Receiver<EventAck>>,
    retry_at: i64,
    delay: i64,
}

impl Deliveries {
    fn submit(&mut self, worker: &dyn ProfileSink) {
        let Some((operation, event)) = self.waiting.front() else { return };
        let (done, receipt) = oneshot::channel();
        worker.persist(*operation, Arc::clone(event), done);
        self.receipt = Some(receipt);
    }

    fn progress(&mut self, now: i64, worker: &dyn ProfileSink) -> Option<EventAck> {
        if let Some(receipt) = &mut self.receipt {
            match receipt.try_recv() {
                Ok(ack) => {
                    self.waiting.pop_front();
                    self.receipt = None;
                    self.delay = 0;
                    self.retry_at = 0;
                    self.submit(worker);
                    return Some(ack);
                }
                Err(oneshot::error::TryRecvError::Empty) => return None,
                Err(oneshot::error::TryRecvError::Closed) => {
                    // Admission refusal, failed transaction or lost acknowledgement.
                    // Retain both the operation ID and its original input.
                    self.receipt = None;
                    self.delay = (self.delay * 2).clamp(SECOND, MAX_RETRY);
                    self.retry_at = now.saturating_add(self.delay);
                }
            }
        }
        if now >= self.retry_at {
            self.submit(worker);
        }
        None
    }
}

impl SystemTask {
    pub(super) fn can_unload(&self) -> bool {
        self.ships.is_empty() && self.pending_events.by_pilot.is_empty() && self.pending_losses.is_empty()
    }

    pub(super) fn record_event(&mut self, event: SpaceEvent) {
        let character = event.character();
        let pending = &mut self.pending_events;
        let operation = pending.next.to_le_bytes();
        pending.next = pending.next.wrapping_add(1);
        let queue = pending.by_pilot.entry(character).or_default();
        queue.waiting.push_back((operation, Arc::new(event)));
        self.event_progress(character);
    }

    pub(super) fn retry_events(&mut self) {
        let pending = &mut self.pending_events;
        if pending.by_pilot.is_empty() { return; }
        // Round-robin polling bounds the work of an Evolve during a store outage.
        let keys: Vec<_> = pending.by_pilot.range((Bound::Excluded(pending.last_poll), Bound::Unbounded))
            .chain(pending.by_pilot.range(..=pending.last_poll))
            .take(POLLS_PER_TICK)
            .map(|(&pilot, _)| pilot)
            .collect();
        for pilot in keys {
            self.pending_events.last_poll = pilot;
            self.event_progress(pilot);
        }
    }

    pub(super) fn event_progress(&mut self, character: u64) {
        let queues = &mut self.pending_events.by_pilot;
        let Some(queue) = queues.get_mut(&character) else { return };
        let Some(ack) = queue.progress(self.now.0, self.profiles.as_ref()) else { return };
        if queue.waiting.is_empty() {
            queues.remove(&character);
        }
        match ack {
            EventAck::Recorded => {}
            EventAck::Mission{ticket,slot} => self.confirmed_hostile(ticket,slot),
            EventAck::Standing { faction, rating } => {
                let arguments = Arc::new(wire::standing_set(faction.unwrap_or(crate::space::npc::CONCORD), character, rating));
                self.hub.notify(&[character], &Arc::new(SelectedEvent { name: "OnStandingSet", arguments }));
                match faction {
                    Some(faction) => self.standing_changed(character, faction, rating),
                    None => self.security_changed(character, rating),
                }
            }
            EventAck::Wreck(standing) => {
                if let Err(error) = self.insert_debris(*standing) {
                    eprintln!("space: committed NPC wreck could not be shown: {error:#}");
                } else {
                    self.route_bubbles(Vec::new());
                }
            }
        }
    }
}

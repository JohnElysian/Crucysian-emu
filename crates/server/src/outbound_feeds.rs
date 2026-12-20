//! Shared ordered feeds: one station's guest arrivals and departures, or one chat
//! channel's joins, leaves and messages, kept ONCE in an ordered log that every
//! member's writer reads at its own pace.
//!
//! A broadcast to ten thousand members is one append, not ten thousand queue
//! entries under the hub mutex. Nothing is dropped: a member that reads slowly
//! is simply further back in the log, and the log keeps every event any member
//! has not yet been sent. Order is exact: every feed event and every queued
//! message takes its place from the hub's one order counter at the moment it is
//! placed, and a writer always sends whichever of them comes first.
//!
//! - A member joins at the end of the log: it is sent what happens after it
//!   joined (`subscribe`).
//! - Leaving takes effect at an order: everything before it is still sent,
//!   nothing after it (`unsubscribe`).
//! - A snapshot reply (the station's guest list, a channel's member list) is
//!   read together with a hold at the same order: nothing that happened after
//!   the snapshot reaches the member before the reply itself (`hold`).
//! - A sealed transition (a session change) holds everything after its seal,
//!   and does not complete until everything before it has been sent.
use super::{ChatRecipient, OutboundHub, PreparedBroadcast, SlotStatus, selection_live};
use anyhow::{Result, anyhow, ensure};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

/// One shared ordered log and its members.
pub struct Feed {
    hub: Weak<OutboundHub>,
    log: Mutex<FeedLog>,
    /// The absolute index after the last event, readable without the lock: a
    /// writer that found nothing here looks again only once it has moved.
    end: AtomicU64,
}
#[derive(Default)]
struct FeedLog {
    /// The absolute index of `events[0]`.
    base: u64,
    events: VecDeque<FeedEvent>,
    members: HashMap<u64, FeedMember>,
    /// Sessions whose writers found nothing to send here; the next append wakes them.
    parked: Vec<u64>,
    since_trim: usize,
}
struct FeedEvent {
    order: u64,
    value: Arc<PreparedBroadcast>,
    charge: usize,
}
struct FeedMember {
    recipient: ChatRecipient,
    status: Arc<SlotStatus>,
    /// The absolute index of the next event to send.
    next: u64,
    /// Snapshot replies not yet written: the earliest one's order, and how many.
    hold: Option<(u64, usize)>,
    /// Membership ends at this order: later events are not sent.
    until: Option<u64>,
    parked: bool,
}
/// A feed event prepared once, on a bounded worker, for every member.
#[derive(Clone)]
pub struct PreparedFeedEvent {
    pub(super) value: Arc<PreparedBroadcast>,
    pub(super) charge: usize,
}
/// What a writer takes from one feed in one look.
pub(super) enum Run {
    /// The next events to send, in order, each with its order.
    Taken(Vec<(u64, Taken, FedCharge)>),
    /// An event is waiting but a hold or seal keeps it back.
    Held,
    /// Nothing to send yet (the writer is parked here): the feed's end then.
    Empty(u64),
    /// This session is no longer a member.
    Gone,
}
/// One taken event, ready to encode for the member.
pub(super) struct Taken {
    pub(super) value: Arc<PreparedBroadcast>,
    pub(super) recipient: ChatRecipient,
}

impl Feed {
    pub(super) fn new(hub: Weak<OutboundHub>) -> Arc<Self> {
        Arc::new(Self {
            hub,
            log: Mutex::new(FeedLog::default()),
            end: AtomicU64::new(0),
        })
    }
    fn log(&self) -> MutexGuard<'_, FeedLog> {
        self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn hub(&self) -> Result<Arc<OutboundHub>> {
        self.hub.upgrade().ok_or_else(|| anyhow!("outbound hub closed"))
    }
    /// Add the recipient's session at the end of the log: it is sent only what is
    /// appended after this. Call under the producer's own membership lock, so the
    /// join is ordered with every append. A member already here keeps its place.
    pub(crate) fn subscribe(self: &Arc<Self>, recipient: &ChatRecipient) -> Result<()> {
        let hub = self.hub()?;
        let status = hub.live_recipient_status(recipient)?;
        let mut log = self.log();
        let end = log.base + log.events.len() as u64;
        match log.members.get_mut(&recipient.session_id) {
            Some(member) if member.recipient.client_id == recipient.client_id
                && member.recipient.lease.ptr_eq(&recipient.lease) =>
            {
                member.until = None;
            }
            _ => {
                log.members.insert(
                    recipient.session_id,
                    FeedMember {
                        recipient: recipient.clone(),
                        status: Arc::clone(&status),
                        next: end,
                        hold: None,
                        until: None,
                        parked: false,
                    },
                );
            }
        }
        drop(log);
        let mut feeds = status.feeds.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !feeds.iter().any(|feed| Arc::ptr_eq(feed, self)) {
            feeds.push(Arc::clone(self));
        }
        drop(feeds);
        status.notify.notify_one();
        Ok(())
    }
    /// End the session's membership now: what was appended before is still sent,
    /// nothing after. Call under the producer's membership lock.
    pub(crate) fn unsubscribe(&self, session_id: u64) {
        let Ok(hub) = self.hub() else { return };
        let mut log = self.log();
        let at = hub.next_order();
        if let Some(member) = log.members.get_mut(&session_id) {
            // A member mid-transition (a relocation) is sent nothing after its seal.
            member.until = Some(at.min(*member.status.feed_cutoff()));
            member.status.recheck_feeds.store(true, Ordering::Release);
            member.status.notify.notify_one();
        }
    }
    /// Append one event for every member, in order. Returns its order.
    pub(crate) fn append(&self, event: &PreparedFeedEvent) -> Result<u64> {
        let hub = self.hub()?;
        let mut log = self.log();
        let order = hub.next_order();
        if log.events.len() >= hub.limits.feed_backlog {
            log.trim();
        }
        ensure!(
            log.events.len() < hub.limits.feed_backlog,
            "feed backlog limit reached ({} events)",
            hub.limits.feed_backlog
        );
        log.events.push_back(FeedEvent {
            order,
            value: Arc::clone(&event.value),
            charge: event.charge,
        });
        // Published before the parked writers are woken, so they see it.
        self.end.store(log.base + log.events.len() as u64, Ordering::Release);
        let FeedLog { parked, members, .. } = &mut *log;
        for session in parked.drain(..) {
            if let Some(member) = members.get_mut(&session) {
                member.parked = false;
                member.status.notify.notify_one();
            }
        }
        log.since_trim += 1;
        if log.since_trim >= hub.limits.feed_trim_interval || log.events.len() >= hub.limits.feed_backlog / 2 {
            log.trim();
        }
        Ok(order)
    }
    /// Hold back everything ordered after now from this member until the returned
    /// guard is dropped (once the snapshot reply read with it is written).
    pub(crate) fn hold(self: &Arc<Self>, session_id: u64) -> Result<FeedHold> {
        let hub = self.hub()?;
        let mut log = self.log();
        let at = hub.next_order();
        let member = log
            .members
            .get_mut(&session_id)
            .ok_or_else(|| anyhow!("not a member of this feed"))?;
        member.hold = Some(match member.hold {
            Some((order, count)) => (order, count + 1),
            None => (at, 1),
        });
        Ok(FeedHold {
            feed: Arc::clone(self),
            session_id,
        })
    }
    fn release(&self, session_id: u64) {
        let mut log = self.log();
        if let Some(member) = log.members.get_mut(&session_id) {
            member.hold = match member.hold {
                Some((order, count)) if count > 1 => Some((order, count - 1)),
                _ => None,
            };
            member.status.notify.notify_one();
        }
    }
    /// Take up to `max` of this member's next events in one look, in order: none
    /// after its seal, its hold or the end of its membership. The writer keeps
    /// them and sends them in turn, so a crowded feed's lock is taken once per run
    /// rather than once or twice per event.
    pub(super) fn take_run(
        &self,
        session_id: u64,
        status: &Arc<SlotStatus>,
        hub: &OutboundHub,
    ) -> Run {
        let mut log = self.log();
        let base = log.base;
        let end = base + log.events.len() as u64;
        let FeedLog {
            events,
            members,
            parked,
            ..
        } = &mut *log;
        let Some(member) = members.get_mut(&session_id) else {
            return Run::Gone;
        };
        if !selection_live(&member.recipient.lease) || !Arc::ptr_eq(&member.status, status) {
            if member.parked {
                parked.retain(|id| *id != session_id);
            }
            members.remove(&session_id);
            return Run::Gone;
        }
        if member.next >= end {
            if member.until.is_some() {
                if member.parked {
                    parked.retain(|id| *id != session_id);
                }
                members.remove(&session_id);
                return Run::Gone;
            }
            if !member.parked {
                member.parked = true;
                parked.push(session_id);
            }
            return Run::Empty(end);
        }
        // Read inside the append lock so a cached cutoff can never let an
        // event published after a new transition escape into the old session.
        let sealed_at = *status.feed_cutoff();
        let mut taken = Vec::new();
        while member.next < end && taken.len() < hub.limits.feed_run {
            let event = &events[(member.next - base) as usize];
            if member.until.is_some_and(|until| event.order > until) {
                if taken.is_empty() {
                    members.remove(&session_id);
                    return Run::Gone;
                }
                break;
            }
            if member.hold.is_some_and(|(order, _)| event.order > order) || event.order > sealed_at {
                break;
            }
            taken.push((
                event.order,
                Taken {
                    value: Arc::clone(&event.value),
                    recipient: member.recipient.clone(),
                },
                // Charge before advancing the cursor, under the same lock
                // used by sent_before. The writer owns this until its receipt.
                hub.charge_fed(status, event.charge),
            ));
            member.next += 1;
        }
        if taken.is_empty() { Run::Held } else { Run::Taken(taken) }
    }
    /// The absolute index after the last event appended.
    pub(super) fn end(&self) -> u64 {
        self.end.load(Ordering::Acquire)
    }
    pub(super) fn contains(&self, session: u64, status: &Arc<SlotStatus>) -> bool {
        self.log().members.get(&session).is_some_and(|m| Arc::ptr_eq(&m.status, status))
    }
    /// Whether everything ordered before `order` has been taken for this member.
    pub(super) fn sent_before(&self, session_id: u64, order: u64) -> bool {
        let log = self.log();
        let Some(member) = log.members.get(&session_id) else {
            return true;
        };
        let end = log.base + log.events.len() as u64;
        member.next >= end || log.events[(member.next - log.base) as usize].order > order
    }
    /// Drop a closed session's membership at once.
    pub(crate) fn remove(&self, session_id: u64) {
        self.log().members.remove(&session_id);
    }
    pub(crate) fn members(&self) -> usize {
        self.log().members.len()
    }
}
impl FeedLog {
    /// Forget closed sessions, and every event all members have been sent.
    fn trim(&mut self) {
        self.since_trim = 0;
        self.members.retain(|_, member| {
            member.status.live.load(Ordering::Acquire) && selection_live(&member.recipient.lease)
        });
        let end = self.base + self.events.len() as u64;
        let oldest = self.members.values().map(|m| m.next).min().unwrap_or(end);
        while self.base < oldest && !self.events.is_empty() {
            self.events.pop_front();
            self.base += 1;
        }
    }
}
/// A feed event in flight to one session.
pub(crate) struct FedCharge {
    status: Arc<SlotStatus>,
    global: Arc<super::AtomicUsage>,
}
impl Drop for FedCharge {
    fn drop(&mut self) {
        if self.status.usage.messages.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.status.usage.changed.notify_waiters();
        }
        // Only a transition on this session waits on in-flight messages.
        if self.status.transition_pending.load(Ordering::Acquire) {
            self.global.revision.fetch_add(1, Ordering::Release);
            self.global.changed.notify_waiters();
            self.global.changed.notify_one();
        }
    }
}
/// Keeps a snapshot reply ahead of every later event for its member.
pub struct FeedHold {
    feed: Arc<Feed>,
    session_id: u64,
}
impl Drop for FeedHold {
    fn drop(&mut self) {
        self.feed.release(self.session_id);
    }
}
impl OutboundHub {
    /// A new, empty shared feed.
    pub(crate) fn feed(&self) -> Arc<Feed> {
        Feed::new(self.own.clone())
    }
    /// Encode an event once for every member of a feed (a bounded worker's job).
    pub(crate) fn prepare_feed_event(
        &self,
        event: &super::SelectedEvent,
    ) -> Result<PreparedFeedEvent> {
        let prepared = self.prepare_event(event)?;
        Ok(PreparedFeedEvent {
            value: prepared.value,
            charge: prepared.charge,
        })
    }
    /// The hub's one order counter: every queued message and feed event takes its
    /// place from it when placed.
    pub(super) fn next_order(&self) -> u64 {
        self.next_order.fetch_add(1, Ordering::AcqRel)
    }
    /// This session's selected recipient (its live chat lease), if it has one.
    pub(crate) fn selected_recipient(
        &self,
        session_id: u64,
        client_id: u64,
        character_id: u64,
    ) -> Option<ChatRecipient> {
        let state = self.lock();
        let slot = state.slots.get(&session_id)?;
        let binding = slot.binding.as_ref()?;
        (slot.identity.client_id == client_id
            && binding.character_id == character_id
            && selection_live(&binding.lease))
            .then(|| ChatRecipient {
                session_id,
                client_id,
                character_id,
                lease: binding.lease.clone(),
            })
    }
    /// The live session status of exactly this selected recipient.
    fn live_recipient_status(&self, recipient: &ChatRecipient) -> Result<Arc<SlotStatus>> {
        let state = self.lock();
        let slot = state
            .slots
            .get(&recipient.session_id)
            .filter(|slot| super::recipient_live(slot, recipient))
            .ok_or_else(|| anyhow!("feed recipient is not live"))?;
        Ok(Arc::clone(&slot.status))
    }
    /// One feed event in flight to a session, while it is encoded and written: it
    /// counts for that session only (a transition waits for it). The event itself
    /// is held once, in its feed, whatever the number of members.
    pub(super) fn charge_fed(&self, status: &Arc<SlotStatus>, _bytes: usize) -> FedCharge {
        status.usage.messages.fetch_add(1, Ordering::AcqRel);
        FedCharge {
            status: Arc::clone(status),
            global: Arc::clone(&self.usage),
        }
    }
}

//! Bounded scheduling and explicit single-system ownership.
//! Movement rules are added only from build-specific evidence.
pub mod bubbles;
pub mod combat;
pub mod destiny;
pub mod partition;
pub mod recharge;

// Only for internal grid coordinates, generated ids and collision cache
// keys. No game order ever comes from one of these tables. Membership
// and contact order stay in the sorted sets and Destiny's Ordered boxes.
type GridMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::RandomState>;

use crucysian_domain::{SystemId, UnixMillis};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap},
    num::NonZeroUsize,
};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ScheduleError {
    #[error("the deadline queue has reached its configured capacity")]
    Capacity,
    #[error("deadline sequence is exhausted")]
    SequenceExhausted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Deadline {
    due: UnixMillis,
    sequence: u64,
}

/// Stable order for equal deadlines; values are stored separately so T need not Ord.
pub struct DeadlineQueue<T> {
    capacity: NonZeroUsize,
    next_sequence: u64,
    deadlines: BinaryHeap<Reverse<Deadline>>,
    entries: BTreeMap<u64, T>,
}
impl<T> DeadlineQueue<T> {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            next_sequence: 0,
            deadlines: BinaryHeap::new(),
            entries: BTreeMap::new(),
        }
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn schedule(&mut self, due: UnixMillis, value: T) -> Result<u64, ScheduleError> {
        if self.len() >= self.capacity.get() {
            return Err(ScheduleError::Capacity);
        }
        let sequence = self.next_sequence;
        self.next_sequence = sequence
            .checked_add(1)
            .ok_or(ScheduleError::SequenceExhausted)?;
        self.entries.insert(sequence, value);
        self.deadlines.push(Reverse(Deadline { due, sequence }));
        Ok(sequence)
    }
    pub fn next_due(&self) -> Option<UnixMillis> {
        self.deadlines.peek().map(|d| d.0.due)
    }
    pub fn pop_due(&mut self, now: UnixMillis) -> Option<(UnixMillis, T)> {
        let deadline = self.deadlines.peek()?.0;
        if deadline.due > now {
            return None;
        }
        self.deadlines.pop();
        self.entries
            .remove(&deadline.sequence)
            .map(|value| (deadline.due, value))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemState {
    Loading,
    Active,
    Draining,
}

#[derive(Clone, Copy, Debug)]
pub struct SystemOwnership {
    pub worker: usize,
    pub state: SystemState,
    pub leases: usize,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OwnershipError {
    #[error("solar system already has an owner")]
    AlreadyOwned,
    #[error("solar system is not loaded")]
    NotLoaded,
    #[error("invalid solar-system lifecycle transition")]
    InvalidTransition,
    #[error("solar system still has active leases")]
    Leased,
    #[error("solar system lease counter exhausted")]
    LeaseOverflow,
}

/// The coordinator owns this registry. Worker messages never mutate another worker's system.
pub struct SystemRegistry {
    workers: NonZeroUsize,
    systems: BTreeMap<SystemId, SystemOwnership>,
}
impl SystemRegistry {
    pub fn new(workers: NonZeroUsize) -> Self {
        Self {
            workers,
            systems: BTreeMap::new(),
        }
    }
    pub fn get(&self, system: SystemId) -> Option<SystemOwnership> {
        self.systems.get(&system).copied()
    }
    pub fn begin_load(&mut self, system: SystemId) -> Result<usize, OwnershipError> {
        if self.systems.contains_key(&system) {
            return Err(OwnershipError::AlreadyOwned);
        }
        let worker = (system.get() % self.workers.get() as u64) as usize;
        self.systems.insert(
            system,
            SystemOwnership {
                worker,
                state: SystemState::Loading,
                leases: 0,
            },
        );
        Ok(worker)
    }
    pub fn activate(&mut self, system: SystemId) -> Result<(), OwnershipError> {
        let entry = self
            .systems
            .get_mut(&system)
            .ok_or(OwnershipError::NotLoaded)?;
        if entry.state != SystemState::Loading {
            return Err(OwnershipError::InvalidTransition);
        }
        entry.state = SystemState::Active;
        Ok(())
    }
    pub fn acquire(&mut self, system: SystemId) -> Result<(), OwnershipError> {
        let entry = self
            .systems
            .get_mut(&system)
            .ok_or(OwnershipError::NotLoaded)?;
        if entry.state != SystemState::Active {
            return Err(OwnershipError::InvalidTransition);
        }
        entry.leases = entry
            .leases
            .checked_add(1)
            .ok_or(OwnershipError::LeaseOverflow)?;
        Ok(())
    }
    pub fn release(&mut self, system: SystemId) -> Result<(), OwnershipError> {
        let entry = self
            .systems
            .get_mut(&system)
            .ok_or(OwnershipError::NotLoaded)?;
        entry.leases = entry
            .leases
            .checked_sub(1)
            .ok_or(OwnershipError::InvalidTransition)?;
        Ok(())
    }
    pub fn begin_drain(&mut self, system: SystemId) -> Result<(), OwnershipError> {
        let entry = self
            .systems
            .get_mut(&system)
            .ok_or(OwnershipError::NotLoaded)?;
        if entry.state != SystemState::Active {
            return Err(OwnershipError::InvalidTransition);
        }
        if entry.leases != 0 {
            return Err(OwnershipError::Leased);
        }
        entry.state = SystemState::Draining;
        Ok(())
    }
    /// Call only after worker stop, transfer settlement and persistence acknowledgment.
    pub fn finish_unload(&mut self, system: SystemId) -> Result<(), OwnershipError> {
        let entry = self.systems.get(&system).ok_or(OwnershipError::NotLoaded)?;
        if entry.state != SystemState::Draining {
            return Err(OwnershipError::InvalidTransition);
        }
        if entry.leases != 0 {
            return Err(OwnershipError::Leased);
        }
        self.systems.remove(&system);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deadlines_are_bounded_stable_and_do_not_run_early() {
        let mut queue = DeadlineQueue::new(NonZeroUsize::new(3).unwrap());
        queue.schedule(UnixMillis(20), "last").unwrap();
        queue.schedule(UnixMillis(10), "first").unwrap();
        queue.schedule(UnixMillis(10), "second").unwrap();
        assert_eq!(
            queue.schedule(UnixMillis(0), "overflow"),
            Err(ScheduleError::Capacity)
        );
        assert_eq!(queue.pop_due(UnixMillis(9)), None);
        assert_eq!(queue.pop_due(UnixMillis(10)).unwrap().1, "first");
        assert_eq!(queue.pop_due(UnixMillis(10)).unwrap().1, "second");
        assert_eq!(queue.next_due(), Some(UnixMillis(20)));
    }
    #[test]
    fn loaded_systems_cannot_duplicate_or_evict_in_use() {
        let id = SystemId::new(30000142).unwrap();
        let mut registry = SystemRegistry::new(NonZeroUsize::new(4).unwrap());
        let worker = registry.begin_load(id).unwrap();
        assert_eq!(registry.begin_load(id), Err(OwnershipError::AlreadyOwned));
        assert_eq!(registry.acquire(id), Err(OwnershipError::InvalidTransition));
        registry.activate(id).unwrap();
        registry.acquire(id).unwrap();
        assert_eq!(registry.begin_drain(id), Err(OwnershipError::Leased));
        registry.release(id).unwrap();
        registry.begin_drain(id).unwrap();
        assert_eq!(registry.acquire(id), Err(OwnershipError::InvalidTransition));
        registry.finish_unload(id).unwrap();
        assert_eq!(registry.begin_load(id).unwrap(), worker);
    }
}

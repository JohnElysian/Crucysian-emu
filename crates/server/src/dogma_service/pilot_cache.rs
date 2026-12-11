//! Per-pilot values kept while pilots play, least recently used out first.
//!
//! Sized for the scale target (upwards of 10,000 players logging
//! in on one machine): every online pilot keeps an entry, so repeated calls never
//! rebuild what has not changed. The old policy (512 pilots, then clear everything)
//! would have rebuilt on nearly every call at that scale.
use std::{
    collections::HashMap,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};


pub(crate) struct PilotCache<V> {
    entries: Mutex<HashMap<u64, (u64, V)>>,
    capacity: usize,
    clock: AtomicU64,
}
impl<V> Default for PilotCache<V> {
    fn default() -> Self {
        // Room for every online pilot (`[limits] dogma_pilots`).
        let (limits, sessions) = crate::limits::current();
        Self::with_capacity(limits.dogma_pilots_for(*sessions))
    }
}
impl<V> PilotCache<V> {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            capacity: capacity.max(1),
            clock: AtomicU64::new(0),
        }
    }
}
impl<V: Clone> PilotCache<V> {
    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }
    /// The pilot's value when `usable` accepts it; a use counts as recent.
    pub(crate) fn get_if(&self, pilot: u64, usable: impl FnOnce(&V) -> bool) -> Option<V> {
        let tick = self.tick();
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let (used, value) = entries.get_mut(&pilot)?;
        if !usable(value) {
            return None;
        }
        *used = tick;
        Some(value.clone())
    }
    pub(crate) fn get(&self, pilot: u64) -> Option<V> {
        self.get_if(pilot, |_| true)
    }
    /// Keep `value` for the pilot; when full, the least recently used pilot leaves.
    pub(crate) fn insert(&self, pilot: u64, value: V) {
        let tick = self.tick();
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() >= self.capacity
            && !entries.contains_key(&pilot)
            && let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(pilot, _)| *pilot)
        {
            entries.remove(&oldest);
        }
        entries.insert(pilot, (tick, value));
    }
    /// Replace the pilot's value with what `change` makes of it, if anything.
    pub(crate) fn update(&self, pilot: u64, change: impl FnOnce(&V) -> Option<V>) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, value)) = entries.get_mut(&pilot)
            && let Some(changed) = change(value)
        {
            *value = changed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_full_cache_lets_the_least_recently_used_pilot_go() {
        let cache = PilotCache::with_capacity(2);
        cache.insert(1, "one");
        cache.insert(2, "two");
        assert_eq!(cache.get(1), Some("one"));
        cache.insert(3, "three");
        assert_eq!(cache.get(2), None);
        assert_eq!(cache.get(1), Some("one"));
        assert_eq!(cache.get(3), Some("three"));
        assert_eq!(cache.get_if(3, |v| *v == "other"), None);
        cache.update(3, |_| Some("changed"));
        assert_eq!(cache.get(3), Some("changed"));
    }
}

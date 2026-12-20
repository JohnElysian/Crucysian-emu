//! Cooperating pilots announce a hunting destination. These plans affect
//! route selection only. A warp order is never evidence of fire support.
use super::{Destination, HashMap, Pilot, Place, now};
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct Traffic {
    systems: HashMap<i64, usize>,
    belts: HashMap<i64, usize>,
}

impl Traffic {
    pub(crate) fn room(&self, system: i64, sites: usize) -> bool {
        // Leave room for two patrols in larger systems. A second team
        // can cover the first while a damaged ship goes home.
        let capacity = sites.clamp(1, 3) * 8;
        self.systems.get(&system).copied().unwrap_or(0) < capacity
    }

    pub(crate) fn team(&self, belt: i64) -> usize {
        self.belts.get(&belt).copied().unwrap_or(0)
    }
    pub(crate) fn nearby(&self, system: i64) -> usize {
        self.systems.get(&system).copied().unwrap_or(0)
    }
}

#[derive(Default)]
pub(super) struct Plans {
    // One entry per pilot. Refresh on a new course or a long flight.
    courses: HashMap<usize, (Destination, u64)>,
    next: u64,
    published: Arc<Traffic>,
}

impl Plans {
    fn update(&mut self, slot: usize, course: Option<Destination>, at: u64) {
        if let Some(dest) = course.filter(|d| matches!(d.place, Place::Belt(_))) {
            self.courses.insert(slot, (dest, at.saturating_add(120)));
        } else {
            self.courses.remove(&slot);
        }
    }

    fn snapshot(&mut self, at: u64) -> Arc<Traffic> {
        // A single snapshot is shared across route searches. No fleet
        // lock is held during map traversal, navigation or a network call.
        if at >= self.next {
            let mut traffic = Traffic::default();
            self.courses.retain(|_, (dest, until)| {
                if at >= *until {
                    return false;
                }
                if let Place::Belt(belt) = dest.place {
                    *traffic.belts.entry(belt).or_default() += 1;
                    *traffic.systems.entry(dest.system).or_default() += 1;
                }
                true
            });
            self.published = Arc::new(traffic);
            self.next = at.saturating_add(3);
        }
        Arc::clone(&self.published)
    }
}

impl super::Wings {
    pub(crate) fn traffic(&self, at: u64) -> Arc<Traffic> {
        self.plans.lock().unwrap().snapshot(at)
    }
}

impl Pilot<'_> {
    pub(in crate::work) fn announce_patrol(&mut self, dest: Option<Destination>) {
        let settings = &self.w.settings;
        if !(settings.cooperation && settings.clustered) {
            return;
        }
        let course = dest.filter(|d| matches!(d.place, Place::Belt(_)) && self.group_hunt());
        let at = now();
        let (previous, refresh) = self.memory.work.announced;
        if course == previous && (course.is_none() || at < refresh) {
            return;
        }
        self.memory.work.announced = (course, at.saturating_add(55));
        self.w
            .fleet
            .wings
            .plans
            .lock()
            .unwrap()
            .update(self.slot, course, at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_count_each_pilot_once_and_expire_without_becoming_cover() {
        let wings = super::super::Wings::default();
        let course = Destination {
            system: 15,
            place: Place::Belt(25),
        };
        for i in 0..8 {
            wings.plans.lock().unwrap().update(i, Some(course), 100);
            wings.plans.lock().unwrap().update(i, Some(course), 101);
        }
        let traffic = wings.traffic(102);
        assert_eq!(traffic.team(25), 8);
        assert!(!traffic.room(15, 1));
        assert!(traffic.room(15, 2));
        assert_eq!(wings.focus(25, 102), None);
        wings.plans.lock().unwrap().update(1, None, 103);
        assert!(wings.traffic(106).room(15, 1));
        assert_eq!(traffic.team(25), 8);
        assert_eq!(wings.traffic(221).team(25), 0);
    }
}

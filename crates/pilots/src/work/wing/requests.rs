//! Local help for a pilot who has seen a paying NPC but needs a patrol.
//! A response only changes a destination. The existing
//! on-grid report and route checks are the sole evidence of actual support.
use super::*;

const LIVE: u64 = 7;
pub(in crate::work) const WINDOW: u64 = 90;
// One alignment and a short local warp can outlast 22 seconds. Accept
// offers early enough to finish travelling inside the original window.
pub(in crate::work) const OFFERS: u64 = 36;
// Align the invitation ceiling with the existing eight-ship patrol.
pub(in crate::work) const ESCORTS: usize = 7;

struct Call {
    leader: usize,
    target: i64,
    since: u64,
    seen: u64,
    need: usize,
    answers: HashSet<usize>,
}
impl Call {
    fn live(&self, at: u64) -> bool {
        at.saturating_sub(self.seen) < LIVE && at.saturating_sub(self.since) < WINDOW
    }
}
#[derive(Default)]
pub(crate) struct Requests(Mutex<HashMap<i64, HashMap<i64, Call>>>);

impl Requests {
    fn ask(&self, system: i64, belt: i64, target: i64, slot: usize, need: usize, at: u64) -> bool {
        if !(1..=ESCORTS).contains(&need) {
            return false;
        }
        let mut systems = self.0.lock().unwrap();
        if systems.len() > 512 {
            systems.retain(|_, calls| calls.values().any(|c| c.live(at)));
        }
        let calls = systems.entry(system).or_default();
        calls.retain(|_, c| c.live(at));
        if calls.len() >= 8 && !calls.contains_key(&belt) {
            return false;
        }
        let call = calls.entry(belt).or_insert_with(|| Call {
            leader: slot,
            target,
            since: at,
            seen: at,
            need,
            answers: HashSet::new(),
        });
        if call.target != target {
            return false;
        }
        if call.leader == slot {
            call.seen = at;
        }
        // An ally already here when the call went out did not need to
        // RSVP. Let them wait for the same reinforcements as the leader.
        !call.answers.is_empty() && at.saturating_sub(call.since) < WINDOW
    }
    pub(crate) fn join(
        &self,
        system: i64,
        slot: usize,
        at: u64,
        clear: impl Fn(i64) -> bool,
    ) -> Option<Destination> {
        let mut systems = self.0.lock().unwrap();
        let calls = systems.get_mut(&system)?;
        let (&belt, call) = calls
            .iter_mut()
            .filter(|(belt, c)| {
                c.live(at)
                    && c.leader != slot
                    && clear(**belt)
                    && (c.answers.contains(&slot)
                        || c.answers.len() < c.need && at.saturating_sub(c.since) < OFFERS)
            })
            .min_by_key(|(belt, c)| {
                (
                    !c.answers.contains(&slot),
                    c.need - c.answers.len(),
                    c.since,
                    **belt,
                )
            })?;
        call.answers.insert(slot);
        Some(Destination {
            system,
            place: Place::Belt(belt),
        })
    }
    pub(super) fn responding(&self, system: i64, belt: i64, slot: usize, at: u64) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(&system)
            .and_then(|c| c.get(&belt))
            .is_some_and(|c| c.live(at) && c.answers.contains(&slot))
    }
}

impl Pilot<'_> {
    /// A miner can point an armed patrol to a pirate it can see. Miners
    /// are never counted as combatants. A response buys time at a safe
    /// standoff, never permission to fly through an occupied firing arc.
    pub(in crate::work) fn wait_for_escort(&self, rock: &Contact, at: u64) -> bool {
        let s = &self.w.settings;
        let elapsed = at.saturating_sub(self.memory.work.since);
        if !s.cooperation || !s.ratting || !s.clustered || elapsed >= WINDOW
            || !self.memory.factory.needs_isogen(self.c.session.system)
            || self.record.interrupted() || self.memory.end_shift
            || self.taking_fire() || !self.c.sight.incoming.is_empty()
            || self.unsafe_worksite(None)
        {
            return false;
        }
        let Some(Destination { system, place: Place::Belt(belt) }) = self.memory.helm.course else {
            return false;
        };
        let Some(me) = self.c.sight.me() else { return false };
        if system != self.c.session.system || me.warping {
            return false;
        }
        let Some((need, target)) = self.c.sight.contacts.values()
            .filter(|c| !c.hidden && self.rat(c) && me.distance(c) < 82_000.)
            .filter_map(|c| {
                let k = &self.w.chart.types[&c.ty];
                if !blocks_pickup(me, Some(rock), c, k) {
                    return None;
                }
                let need = usize::from(required_cover(k)) + 1;
                (need <= ESCORTS).then_some((need, c.id))
            }).min()
        else { return false };
        self.w.fleet.wings.requests.ask(system, belt, target, self.slot, need, at)
            || elapsed < OFFERS
    }

    pub(in crate::work) fn call_for_help(&self, target: &Contact, at: u64) -> Option<bool> {
        if !self.w.settings.clustered || !self.w.settings.cooperation {
            return None;
        }
        let me = self.c.sight.me()?;
        let (belt, _) = self.report(me, target.id)?;
        let need = self.escorts_for(me, target)?;
        Some(self.w.fleet.wings.requests.ask(
            self.c.session.system,
            belt,
            target.id,
            self.slot,
            need,
            at,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_local_call_has_real_limits_and_never_counts_as_cover() {
        let w = Wings::default();
        let r = &w.requests;
        assert!(!r.ask(31, 10, 21, 1, 1, 100));
        assert_eq!(r.join(32, 2, 101, |_| true), None);
        assert_eq!(r.join(31, 1, 101, |_| true), None);
        assert_eq!(r.join(31, 2, 101, |_| false), None);
        assert_eq!(r.join(31, 2, 101, |_| true).unwrap().place, Place::Belt(10));
        assert!(r.ask(31, 10, 21, 1, 1, 105));
        assert!(r.responding(31, 10, 2, 106));
        assert_eq!(r.join(31, 3, 106, |_| true), None);
        assert_eq!(w.focus(10, 106), None);
        assert!(!r.responding(31, 10, 2, 112));
        assert_eq!(r.join(31, 2, 112, |_| true), None);
    }
    #[test]
    fn no_endless_renewal_or_summoning_a_fleet_for_an_unsafe_contact() {
        let r = Requests::default();
        assert!(!r.ask(31, 10, 21, 1, ESCORTS + 1, 100));
        assert_eq!(r.join(31, 2, 101, |_| true), None);
        r.ask(31, 10, 21, 1, 2, 100);
        assert!(r.join(31, 2, 102, |_| true).is_some());
        for at in (104..100 + WINDOW).step_by(4) {
            assert!(r.ask(31, 10, 21, 1, 2, at));
        }
        assert!(r.join(31, 3, 180, |_| true).is_none());
        assert!(!r.responding(31, 10, 2, 100 + WINDOW));
    }
    #[test]
    fn a_large_patrol_has_time_to_arrive_but_the_answers_are_not_cover() {
        let w = Wings::default();
        let r = &w.requests;
        assert!(!r.ask(31, 10, 21, 1, 6, 100));
        for slot in 2..=7 {
            assert_eq!(
                r.join(31, slot, 101, |_| true).unwrap().place,
                Place::Belt(10)
            );
        }
        assert_eq!(r.join(31, 8, 101, |_| true), None);
        assert!(r.ask(31, 10, 21, 9, 6, 102));
        assert!(!r.ask(31, 10, 22, 9, 6, 103));
        assert_eq!(w.focus(10, 103), None);
        assert!(!r.responding(31, 10, 2, 108));
    }
}

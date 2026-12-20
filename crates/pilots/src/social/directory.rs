//! A short-lived directory of corporations seen by their own pilot CEO.
//! Applications are ordinary game actions. A local reservation merely stops
//! other pilots from all applying for the same last vacancy.
use super::*;
use std::collections::HashSet;

const FRESH: u64 = 1_200;
const APPLICATION_WINDOW: u64 = 600;
const QUEUE_LIMIT: usize = 4;

#[derive(Clone, Copy, Default)]
pub(super) struct Company {
    pub id: i64,
    pub ceo: i64,
    pub system: i64,
    pub region: i64,
    pub members: i64,
    pub limit: i64,
    pub allowed_races: i64,
    pub recruiting: bool,
    pub alliance: i64,
}
impl Company {
    fn accepts(&self, me: &Session) -> bool {
        matches!(me.race, 1 | 2 | 4 | 8) && self.allowed_races & me.race != 0
    }
}
#[derive(Default)]
struct Listing {
    info: Company,
    updated: u64,
    pending: HashSet<i64>,
    reserved: HashMap<i64, u64>,
    executor_until: u64,
    apply_after: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum AlliancePlan {
    Apply(i64),
    Wait,
    ConsiderFounding,
}

impl Listing {
    fn load(&self) -> usize {
        self.pending.len() + self.reserved.len()
    }

    fn vacancy(&self, me: &Session, at: u64) -> bool {
        let c = self.info;
        c.id != me.corp
            && c.ceo != me.character
            && c.recruiting
            && c.accepts(me)
            && c.region == me.region
            && c.region > 0
            && self.updated + FRESH > at
            && self.load() < QUEUE_LIMIT
            && c.members + (self.load() as i64) < c.limit
    }
}

#[derive(Default)]
pub(super) struct Directory {
    companies: HashMap<i64, Listing>,
    founders: HashMap<i64, u64>,
    alliance_after: u64,
}

impl Directory {
    pub fn publish(&mut self, c: Company, pending: HashSet<i64>, at: u64) {
        let entry = self.companies.entry(c.id).or_default();
        if entry.info.ceo != c.ceo || entry.info.alliance != c.alliance {
            entry.executor_until = 0;
            entry.apply_after = 0;
        }
        entry.info = c;
        entry.updated = at;
        entry
            .reserved
            .retain(|id, until| *until > at && !pending.contains(id));
        entry.pending = pending;
    }

    pub fn withdraw(&mut self, company: i64, who: i64) {
        if self
            .companies
            .get(&company)
            .is_some_and(|entry| entry.info.ceo == who)
        {
            self.companies.remove(&company);
        }
    }

    pub fn reserve_seat(&mut self, me: &Session, at: u64, excluded: &HashSet<i64>) -> Option<i64> {
        self.companies.retain(|_, entry| entry.updated + FRESH > at);
        for c in self.companies.values_mut() {
            c.reserved.retain(|_, until| *until > at);
            if c.pending.contains(&me.character) || c.reserved.contains_key(&me.character) {
                return None;
            }
        }
        let (&id, entry) = self
            .companies
            .iter_mut()
            .filter(|(_, c)| c.vacancy(me, at) && !excluded.contains(&c.info.id))
            .min_by_key(|(id, c)| (c.info.system != me.system, c.load(), c.info.members, **id))?;
        entry.reserved.insert(me.character, at + APPLICATION_WINDOW);
        Some(id)
    }

    pub fn release(&mut self, company: i64, character: i64) {
        if let Some(c) = self.companies.get_mut(&company) {
            c.reserved.remove(&character);
        }
    }

    pub fn joined(&mut self, company: i64, character: i64) {
        if let Some(c) = self.companies.get_mut(&company) {
            c.pending.remove(&character);
            c.reserved.remove(&character);
            c.info.members += 1;
        }
    }

    pub fn founder(&mut self, me: &Session, at: u64, excluded: &HashSet<i64>) -> bool {
        if me.region == 0
            || !matches!(me.race, 1 | 2 | 4 | 8)
            || self
                .founders
                .get(&me.region)
                .is_some_and(|&until| until > at)
            || self.companies.values().any(|c| {
                c.updated + FRESH > at
                    && (c.pending.contains(&me.character)
                        || c.reserved.contains_key(&me.character)
                        || (c.info.region == me.region
                            && c.info.recruiting
                            && c.info.accepts(me)
                            && !excluded.contains(&c.info.id)
                            && c.info.members + (c.load() as i64) < c.info.limit))
            })
        {
            return false;
        }
        self.founders.insert(me.region, at + APPLICATION_WINDOW);
        true
    }

    pub fn confirm_executor(&mut self, me: &Session, executor: bool, at: u64) {
        if let Some(c) = self.companies.get_mut(&me.corp)
            && c.info.ceo == me.character
            && c.info.alliance == me.alliance
        {
            c.executor_until = if executor { at + FRESH } else { 0 };
        }
    }

    pub fn independent(&self, id: i64, at: u64) -> bool {
        self.companies
            .get(&id)
            .is_some_and(|c| c.updated + FRESH > at && c.info.alliance == 0)
    }

    pub fn ally(&mut self, me: &Session, excluded: &HashSet<i64>, at: u64) -> AlliancePlan {
        let Some(entry) = self
            .companies
            .values_mut()
            .filter(|c| {
                c.info.id != me.corp
                    && c.info.ceo != me.character
                    && c.executor_until > at
                    && c.updated + FRESH > at
                    && c.info.alliance > 0
                    && !excluded.contains(&c.info.alliance)
            })
            .min_by_key(|c| {
                (
                    c.apply_after > at,
                    c.info.system != me.system,
                    c.info.region != me.region,
                    c.info.id,
                )
            })
        else {
            return AlliancePlan::ConsiderFounding;
        };
        if entry.apply_after > at {
            return AlliancePlan::Wait;
        }
        // Match the executor's review cadence. A busy executor does not
        // justify a second billion-ISK registration.
        entry.apply_after = at + 900;
        AlliancePlan::Apply(entry.info.alliance)
    }

    pub fn register_alliance(&mut self, at: u64) -> bool {
        if self.alliance_after > at {
            return false;
        }
        self.alliance_after = at + 900;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn applicant(id: i64) -> Session {
        let mut s = Session::default();
        s.character = id;
        s.race = 2;
        s.system = 40;
        s.region = 10;
        s
    }

    fn company(id: i64, used: i64) -> Company {
        Company {
            id,
            ceo: 1200 + id,
            system: 40,
            region: 10,
            members: used,
            limit: 10,
            allowed_races: 2,
            recruiting: true,
            alliance: 0,
        }
    }

    #[test]
    fn no_reservations_until_the_ceo_really_expands_recruitment() {
        let mut d = Directory::default();
        let mut corp = company(13, 9);
        let mut me = applicant(3);
        let none = HashSet::new();
        d.publish(corp, HashSet::new(), 10);
        for race in [0, 3, 4] {
            me.race = race;
            assert_eq!(d.reserve_seat(&me, 11, &none), None);
            assert_eq!(d.founder(&me, 12, &none), race == 4);
        }
        corp.allowed_races = 15;
        d.publish(corp, HashSet::new(), 13);
        assert_eq!(d.reserve_seat(&me, 14, &none), Some(13));
    }

    #[test]
    fn a_thousand_pilots_cannot_overbook_the_last_two_seats() {
        let mut d = Directory::default();
        let corp = company(13, 8);
        let rejected = HashSet::new();
        d.publish(corp, HashSet::new(), 100);
        let seats: Vec<_> = (1..=1000)
            .filter(|&id| d.reserve_seat(&applicant(id), 101, &rejected) == Some(13))
            .collect();
        assert_eq!(seats, [1, 2]);
        // The first application is now visible. The second is in flight.
        d.publish(corp, HashSet::from([1]), 102);
        assert!(d.reserve_seat(&applicant(3), 103, &rejected).is_none());
        d.joined(13, 1);
        assert!(d.reserve_seat(&applicant(3), 104, &rejected).is_none());
        d.release(13, 2);
        assert_eq!(d.reserve_seat(&applicant(3), 105, &rejected), Some(13));
        d.publish(company(13, 10), HashSet::new(), 106);
        assert!(d.reserve_seat(&applicant(4), 900, &rejected).is_none());
    }

    #[test]
    fn overlapping_queues_are_bounded_and_founders_are_staggered() {
        let mut d = Directory::default();
        let none = HashSet::new();
        d.publish(company(15, 1), HashSet::new(), 0);
        assert_eq!(
            (1..=1000)
                .filter(|&id| d.reserve_seat(&applicant(id), 1, &none).is_some())
                .count(),
            QUEUE_LIMIT
        );
        assert!(!d.founder(&applicant(999), 1, &none));
        assert_eq!(d.reserve_seat(&applicant(999), 601, &none), Some(15));
        d.publish(company(16, 1), HashSet::new(), 602);
        assert!(d.reserve_seat(&applicant(999), 603, &none).is_none());
        d.withdraw(15, 1215);
        d.withdraw(16, 1216);
        assert_eq!(
            (1..=1000)
                .filter(|&id| d.founder(&applicant(id), 605, &none))
                .count(),
            1
        );
        assert!(d.founder(&applicant(2), 1205, &none));
    }

    #[test]
    fn candidates_require_a_recent_recruiting_ceo_in_region() {
        let mut d = Directory::default();
        let me = applicant(1);
        let none = HashSet::new();
        for c in [
            Company {
                recruiting: false,
                ..company(1, 8)
            },
            Company {
                region: 22,
                ..company(2, 1)
            },
            Company {
                system: 20,
                ..company(3, 3)
            },
            company(4, 7),
        ] {
            d.publish(c, HashSet::new(), 1);
        }
        assert_eq!(d.reserve_seat(&me, 2, &none), Some(4));
        d.release(4, 1);
        assert_eq!(d.reserve_seat(&me, 3, &HashSet::from([4])), Some(3));
        assert_eq!(d.reserve_seat(&applicant(2), 1201, &none), None);
    }

    #[test]
    fn only_a_confirmed_executor_can_receive_one_application_per_review_period() {
        let mut d = Directory::default();
        let c = Company {
            alliance: 88,
            ..company(7, 5)
        };
        let mut ceo = applicant(c.ceo);
        ceo.corp = c.id;
        ceo.alliance = c.alliance;
        d.publish(c, HashSet::new(), 5);
        let me = applicant(1);
        let none = HashSet::new();
        assert_eq!(d.ally(&me, &none, 6), AlliancePlan::ConsiderFounding);
        d.confirm_executor(&ceo, true, 7);
        assert_eq!(
            d.ally(&me, &HashSet::from([88]), 7),
            AlliancePlan::ConsiderFounding
        );
        assert_eq!(d.ally(&me, &none, 8), AlliancePlan::Apply(88));
        for id in 2..=1000 {
            assert_eq!(d.ally(&applicant(id), &none, 9), AlliancePlan::Wait);
        }
        assert_eq!(d.ally(&applicant(8), &none, 908), AlliancePlan::Apply(88));
        d.publish(Company { alliance: 99, ..c }, HashSet::new(), 909);
        assert_eq!(d.ally(&me, &none, 910), AlliancePlan::ConsiderFounding);
        assert!(d.register_alliance(910));
        assert!(!d.register_alliance(911));
    }
}

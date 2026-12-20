//! Rank agents using the same public standing rule and the pilot's actual
//! ship. A promising agent is only a destination. The offer is checked again
//! after docking, including the complete freight manifest and return route.
use super::*;
use crate::settings::Settings;
use std::collections::VecDeque;

pub(super) fn pirate(faction: i64) -> bool {
    matches!(faction, 500010 | 500011 | 500012 | 500019 | 500020)
}

fn access(agent: Agent, ratings: &HashMap<i64, f64>, fit: &Fit) -> bool {
    if agent.level == 1 {
        return true;
    }
    let mut best = -10_f64;
    for id in [agent.faction, agent.corp, agent.id] {
        let raw = ratings.get(&id).copied().unwrap_or(0.);
        let skill = if raw < 0. {
            3357
        } else if pirate(agent.faction) {
            3361
        } else {
            3359
        };
        let bonus = if raw == 0. {
            0
        } else {
            fit.skills.get(&skill).copied().unwrap_or(0)
        };
        let standing = raw + (10. - raw) * 0.04 * bonus as f64;
        if standing <= -2. {
            return false;
        }
        best = best.max(standing);
    }
    best >= f64::from(agent.level) * 2. - 3.
}

fn cargo_level(capacity: f64) -> u8 {
    if capacity > 3000. {
        4
    } else if capacity > 500. {
        3
    } else if capacity > 250. {
        2
    } else if capacity > 0. {
        1
    } else {
        0
    }
}

pub(super) fn ready_gun(m: &Module) -> bool {
    m.online && m.effect.is_some() && (m.loaded > 0 || matches!(m.ty, 3634 | 3636 | 3638 | 3640))
}

fn security_level(fit: &Fit, chart: &Catalog, cash: f64) -> u8 {
    let Some(kind) = chart.types.get(&fit.ty) else {
        return 0;
    };
    if fit.damaged || fit.shield < 0.80 || !fit.meets(fit.ty, chart) || fit.lock_range <= 0. {
        return 0;
    }
    let guns = fit
        .guns
        .iter()
        .filter(|m| ready_gun(m) && fit.meets(m.ty, chart));
    if guns.clone().next().is_none() {
        return 0;
    }
    let real = guns
        .filter(|m| !matches!(m.ty, 3634 | 3636 | 3638 | 3640))
        .count();
    let gunnery = fit.skills.get(&3300).copied().unwrap_or(0);
    // Never volunteer a capsule, shuttle, unarmed industrial or mining barge.
    // A smaller contract remains an option after an expensive promotion.
    match kind.group {
        27 if real >= 4 && fit.protection >= 2 && gunnery >= 4 && cash >= 2_000_000. => 4,
        26 | 419 | 27 if real >= 3 && fit.protection >= 1 && gunnery >= 3 && cash >= 300_000. => 3,
        420 | 26 | 419 | 27 if real >= 2 && gunnery >= 2 && cash >= 45_000. => 2,
        25 | 420 | 26 | 419 | 27 if real > 0 && cash >= 1_000. => 1,
        // A trained pilot with a real weapon, intact defenses and a
        // replacement reserve can start earning before a frigate is listed.
        237 if real >= 1
            && (real >= 2 || fit.equipment.iter().any(|m| m.ty == 377 && m.online))
            && fit.protection >= 1
            && gunnery >= 2
            && cash >= 55_000. =>
        {
            1
        }
        _ => 0,
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Limits {
    security: u8,
    freight: u8,
    prefer_freight: bool,
}
impl Limits {
    fn permits(self, agent: Agent) -> bool {
        agent.level
            <= if agent.freight {
                self.freight
            } else {
                self.security
            }
    }
}

pub(super) struct Search<'a> {
    pub map: &'a Catalog,
    pub rules: &'a Settings,
    pub fit: &'a Fit,
    pub state: &'a State,
    pub start: i64,
    pub station: i64,
    pub slot: usize,
    pub at: u64,
    pub limits: Limits,
}
impl Directory {
    pub(super) fn best(&self, p: Search<'_>) -> Option<Agent> {
        let mut winner = None;
        let mut rank = i64::MIN;
        let mut todo = VecDeque::from([(p.start, 0_i64)]);
        let mut seen = HashSet::from([p.start]);
        let safe = p.rules.high_sec && p.map.systems.get(&p.start).is_some_and(|s| s.security >= 5);
        while let Some((system, jumps)) = todo.pop_front() {
            let Some(sys) = p.map.systems.get(&system) else {
                continue;
            };
            if !sys.allowed(p.rules) || safe && sys.security < 5 {
                continue;
            }
            for &a in self.by_system.get(&system).into_iter().flatten() {
                if !p.limits.permits(a)
                    || p.state.avoid.get(&a.id).is_some_and(|&until| until > p.at)
                    || !access(a, &p.state.ratings, p.fit)
                {
                    continue;
                }
                // Leave space for a Security offer and for a lost reply.
                // Revisit deferred cargo as soon as the hold grows or the
                // agent's actual penalty timer clears.
                let deferred = p.state.deferred.get(&a.id);
                if deferred.is_some_and(|&(until, volume)| until > p.at && volume > p.fit.capacity)
                    || a.freight && deferred.is_none() && p.state.deferred.len() >= 10
                {
                    continue;
                }
                let standing = p.state.ratings.get(&a.corp).copied().unwrap_or(0.);
                let tie = (a.id as u64 ^ (p.slot as u64).wrapping_mul(2_654_435_761))
                    .wrapping_mul(0x9e3779b97f4a7c15)
                    >> 60;
                let score = i64::from(a.level) * 170
                    + i64::from(a.freight == p.limits.prefer_freight) * 250
                    + i64::from(a.station == p.station) * 42
                    + i64::from(deferred.is_some()) * 100
                    + i64::from(standing > 0.) * 54
                    + (standing * 5.) as i64
                    - 27 * jumps
                    + tie as i64;
                if score > rank {
                    rank = score;
                    winner = Some(a);
                }
            }
            if jumps < 7 {
                for g in &sys.exits {
                    if seen.insert(g.system) {
                        todo.push_back((g.system, jumps + 1));
                    }
                }
            }
        }
        if winner.is_none() && p.state.deferred.len() >= 10 && p.limits.freight > 0 {
            // A courier can end up outside the usual search radius.
            let mut rules = p.rules.clone();
            if safe {
                rules.low_sec = false;
                rules.null_sec = false;
            }
            return p
                .state
                .deferred
                .iter()
                .filter(|&(id, &(t, vol))| {
                    (t <= p.at || vol <= p.fit.capacity)
                        && p.state.avoid.get(id).is_none_or(|&until| until <= p.at)
                })
                .filter_map(|(id, _)| self.by_id.get(id).copied())
                .filter(|&a| a.freight && p.limits.permits(a))
                .filter_map(|a| Some((p.map.jumps(p.start, a.system, &rules, 32)?, a)))
                .min_by_key(|(n, a)| (*n, a.id))
                .map(|(_, a)| a);
        }
        winner
    }
}

impl Pilot<'_> {
    pub(super) fn mission_limits(&self) -> Limits {
        let s = &self.w.settings;
        let w = &self.memory.work;
        let state = &w.missions;
        let at = now();
        let hunter = self.career == Career::Hunter;
        let hauler = self.career == Career::Hauler;
        let earning = self.cash() < 80_000.
            && !matches!(self.career, Career::Miner)
            && (hunter || (self.slot % 3 != 0 && !self.memory.factory.defer_school_trip(at)));
        let security =
            if s.security_missions && hunter && at >= w.stay_safe_until && at >= state.combat_after
            {
                let limit = security_level(&self.fit, &self.w.chart, self.cash());
                if limit == 0
                    && !s.distribution_missions
                    && !s.ratting
                    && self.rookie()
                    && self.fit.guns.iter().any(ready_gun)
                    && !self.fit.damaged
                    && self.fit.shield >= 0.9
                {
                    1
                } else {
                    limit
                }
            } else {
                0
            };
        let freight = if s.distribution_missions
            && (hauler
                || earning
                || hunter && security == 0
                || self.career == Career::Trader && self.slot % 4 == 0)
        {
            // Dedicated haulers can quote a second trip. The actual offer
            // still has to fit in two whole-parcel loads, including other cargo.
            let hold = self.fit.capacity;
            if hauler && hold <= 500. {
                cargo_level(hold * 2.).min(2)
            } else {
                cargo_level(hold)
            }
        } else {
            0
        };
        Limits {
            security,
            freight,
            prefer_freight: !hunter || security == 0,
        }
    }
    pub(super) fn can_seek(&self) -> bool {
        let s = &self.w.settings;
        let state = &self.memory.work.missions;
        if now() < state.next
            || self.memory.work.stay_safe_until > now()
            || self.memory.factory.defer_school_trip(now())
            || self.memory.trade.outfitter.is_some()
            || self.memory.end_shift
            || self.record.interrupted()
            || self.memory.work.equipment.checking_delivery()
            || self
                .w
                .desk
                .pressure
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return false;
        }
        // Reserve some trips for belt patrols and independent market hauling.
        // A single-profession configuration always keeps that profession.
        if self.career == Career::Hunter && s.ratting && self.slot % 6 == 0 && self.cash() > 80_000.
        {
            return false;
        }
        let limits = self.mission_limits();
        limits.security > 0 || limits.freight > 0
    }
    pub(super) fn ready_for(&self, a: Agent) -> bool {
        self.mission_limits().permits(a)
    }
    pub(super) fn delivery_route(&self, port: Destination) -> bool {
        let Place::Station(id) = port.place else {
            return false;
        };
        let map = &self.w.chart;
        if map.station_system.get(&id) != Some(&port.system) {
            return false;
        }
        let settings = &self.w.settings;
        let high = self.system().is_some_and(|s| s.security >= 5) && settings.high_sec;
        let mut limits = settings.clone();
        if high {
            limits.low_sec = false;
            limits.null_sec = false;
        }
        map.systems
            .get(&port.system)
            .is_some_and(|s| s.allowed(&limits))
            && map
                .jumps(self.c.session.system, port.system, &limits, 16)
                .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Kind;
    fn agent(level: u8) -> Agent {
        Agent {
            id: 1,
            corp: 2,
            faction: 3,
            station: 4,
            system: 5,
            level,
            freight: false,
        }
    }
    #[test]
    fn effective_standings_respect_thresholds_and_negative_floor() {
        let mut fit = Fit::default();
        let mut r = HashMap::from([(2, 5.), (1, -2.)]);
        assert!(access(agent(1), &r, &fit));
        assert!(!access(agent(2), &r, &fit));
        fit.skills.insert(3357, 1);
        assert!(access(agent(4), &r, &fit));
        r.insert(2, 2.8);
        assert!(!access(agent(3), &r, &fit));
        fit.skills.insert(3359, 1);
        assert!(access(agent(3), &r, &fit));
        assert!(!access(
            Agent {
                faction: 500011,
                ..agent(3)
            },
            &r,
            &fit
        ));
        fit.skills.insert(3361, 1);
        assert!(access(
            Agent {
                faction: 500011,
                ..agent(3)
            },
            &r,
            &fit
        ));
        r.clear();
        fit.skills.insert(3359, 5);
        assert!(!access(agent(2), &r, &fit));
    }
    #[test]
    fn a_bigger_hold_only_opens_the_next_band_above_its_floor() {
        assert_eq!(
            [0., 125., 250., 251., 500., 999., 3000., 3001.].map(cargo_level),
            [0, 1, 1, 2, 2, 3, 3, 4]
        );
    }
    #[test]
    fn promotions_require_ship_training_working_guns_reserves_and_tank() {
        let mut map = Catalog::default();
        let mut fit = Fit {
            ty: 9,
            shield: 1.,
            lock_range: 50_000.,
            ..Default::default()
        };
        let mut cash = 5_000.;
        map.types.insert(8, Kind::default());
        let gun = Module {
            ty: 8,
            online: true,
            effect: Some("targetAttack"),
            loaded: 30,
            ..Default::default()
        };
        for (group, skill, reserve, tank, expected) in [
            (25, 1, 1_000., 0, 1),
            (420, 2, 45_000., 0, 2),
            (26, 3, 300_000., 1, 3),
            (27, 4, 2_000_000., 2, 4),
        ] {
            map.types.insert(
                9,
                Kind {
                    group,
                    ..Default::default()
                },
            );
            fit.skills.insert(3300, skill);
            fit.guns.push(gun);
            fit.protection = tank;
            if expected > 1 {
                assert!(security_level(&fit, &map, cash) < expected);
            }
            cash = reserve;
            assert_eq!(security_level(&fit, &map, cash), expected);
        }
        fit.guns[0].loaded = 0;
        assert_eq!(security_level(&fit, &map, cash), 3);
        fit.damaged = true;
        assert_eq!(security_level(&fit, &map, cash), 0);
    }
}

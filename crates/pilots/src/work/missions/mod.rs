//! Ordinary station conversations, journal recovery and mission flight.
//! Only the public agent directory is shared among pilots.
mod agency;
mod flight;
mod planning;
mod port;

use super::*;
use crate::catalog::Catalog;
pub(crate) use agency::Directory;
use agency::{Agent, Job};
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct State {
    known: bool,
    job: Option<Job>,
    visit: Option<Agent>,
    avoid: HashMap<i64, u64>,
    deferred: HashMap<i64, (u64, f64)>,
    ratings: HashMap<i64, f64>,
    refresh: u64,
    next: u64,
    combat_after: u64,
    delivered: usize,
    last_read: u64,
    attempts: u8,
    started: u64,
    retry: u64,
    flight: flight::Flight,
}
impl State {
    pub(in crate::work) fn newcomer(&self) -> bool {
        self.delivered == 0
    }
    pub(crate) fn duty(&self) -> Option<&'static str> {
        let a = self.job.map(|j| j.agent).or(self.visit)?;
        Some(match (a.freight, a.level) {
            (false, 1) => "L1 Security",
            (false, 2) => "L2 Security",
            (false, 3) => "L3 Security",
            (false, 4) => "L4 Security",
            (true, 1) => "L1 Distribution",
            (true, 2) => "L2 Distribution",
            (true, 3) => "L3 Distribution",
            (true, 4) => "L4 Distribution",
            _ => return None,
        })
    }
    pub(super) fn travelling(&self) -> bool {
        self.job.is_some() || self.visit.is_some()
    }
    pub(super) fn committed(&self) -> bool {
        self.job.is_some_and(|j| j.accepted)
    }
    pub(super) fn reconnect(&mut self) {
        self.known = false;
        self.visit = None;
        self.refresh = 0;
        self.last_read = 0;
        self.retry = 0;
        self.flight = Default::default();
    }
    fn set(&mut self, job: Option<Job>) {
        if self.job.map(|j| j.ticket) != job.map(|j| j.ticket) {
            self.attempts = 0;
            self.started = now();
            self.flight = Default::default();
            self.retry = 0;
        } else if let Some((done, total)) = job.and_then(|j| j.progress)
            && self
                .job
                .and_then(|j| j.progress)
                .is_some_and(|(last, n)| total == n && done > last)
        {
            // Limit consecutive failed trips, not successful waves. Always
            // retain the safety timer and repair before the next launch.
            self.attempts = 0;
        }
        self.visit = None;
        if let Some(j) = job {
            self.deferred.remove(&j.agent.id);
        }
        self.job = job;
        self.known = true;
        self.last_read = now();
    }
    fn skip(&mut self, a: Agent, delay: u64) {
        self.set(None);
        self.avoid.insert(a.id, now() + delay);
        self.next = now() + 3;
    }
}

impl Pilot<'_> {
    pub(super) async fn restore_assignments(&mut self) -> Result<()> {
        let s = &self.w.settings;
        if self.memory.work.missions.known || !(s.security_missions || s.distribution_missions) {
            return Ok(());
        }
        let contracts = agency::journal(self.c).await?;
        let mut current = None;
        let pending: HashSet<i64> = contracts
            .iter()
            .filter_map(|&(id, accepted)| (!accepted).then_some(id))
            .collect();
        let state = &mut self.memory.work.missions;
        state.deferred.retain(|id, _| pending.contains(id));
        for id in pending {
            state.deferred.entry(id).or_insert((0, 0.));
        }
        if !contracts.is_empty() {
            let directory = self
                .w
                .fleet
                .agents
                .get_or_try_init(|| Directory::fetch(self.c, &self.w.chart))
                .await?;
            for (id, accepted) in contracts {
                let Some(&a) = directory.by_id.get(&id) else {
                    continue;
                };
                if a.freight && !s.distribution_missions || !a.freight && !s.security_missions {
                    continue;
                }
                if accepted {
                    current = agency::objective(self.c, a).await?.filter(|j| j.accepted);
                    if current.is_some() {
                        break;
                    }
                }
            }
        }
        self.memory.work.missions.set(current);
        if let Some(j) = current {
            self.record.event(format!(
                "Resumed L{} {} from journal",
                j.agent.level,
                j.agent.label()
            ));
        }
        Ok(())
    }
    pub(super) fn mission_course(&self) -> Option<Destination> {
        let state = &self.memory.work.missions;
        let Some(job) = state.job else {
            return state.visit.map(Agent::port);
        };
        if let Some(load) = job.cargo {
            return Some(
                if load.loaded || job.complete || load.split.is_some_and(|(aboard, _)| aboard > 0) {
                    load.port
                } else {
                    job.agent.port()
                },
            );
        }
        if job.complete || !self.ready_for(job.agent) || self.memory.work.stay_safe_until > now() {
            return Some(job.agent.port());
        }
        Some(Destination {
            system: job.agent.system,
            place: Place::Mission(job.agent.id),
        })
    }
    pub(super) async fn agent_work(&mut self) -> Result<Option<u64>> {
        let state = &self.memory.work.missions;
        if !state.known || self.memory.end_shift || self.record.interrupted() {
            return Ok(None);
        }
        if let Some(job) = state.job {
            if job.cargo.is_some() || job.complete {
                return Ok(Some(700));
            }
            if state.retry > now() || self.memory.work.stay_safe_until > now() {
                self.record
                    .idle("Regrouping before returning to the mission");
                return Ok(Some(2100));
            }
            if self.ready_for(job.agent)
                && state.attempts < 3
                && now().saturating_sub(state.started) < 6 * 3600
            {
                self.memory.work.missions.flight = Default::default();
                if let Some(dest) = self.mission_course() {
                    self.launch(dest).await?;
                }
                return Ok(Some(850));
            }
            if self.c.session.station != job.agent.station {
                self.launch(job.agent.port()).await?;
                return Ok(Some(1000));
            }
            if self.fit.shield < 0.80 && !self.fit.damaged {
                self.record.idle("Recovering shields before re-entry");
                return Ok(Some(1800));
            }
            if state.attempts >= 3 || now().saturating_sub(state.started) > 45 * 60 || self.rookie()
            {
                self.abandon(job, "unable to clear the pocket safely")
                    .await?;
                return Ok(Some(1200));
            }
            // Do not start an unrelated belt patrol while an accepted
            // assignment is waiting for supplies. A real outfit purchase
            // can still take the pilot to its selling station.
            if self.memory.trade.outfitter.is_none() {
                self.record.idle("Waiting for mission supplies");
                return Ok(Some(3000));
            }
            return Ok(None);
        }
        if !self.can_seek() {
            self.memory.work.missions.visit = None;
            return Ok(None);
        }
        let at = now();
        if self.memory.work.missions.refresh <= at {
            let ratings = agency::standings(self.c).await?;
            let state = &mut self.memory.work.missions;
            state.ratings = ratings;
            state.refresh = at + 1800;
        }
        self.memory
            .work
            .missions
            .avoid
            .retain(|_, until| *until > at);
        let map = &self.w.chart;
        let directory = self
            .w
            .fleet
            .agents
            .get_or_try_init(|| Directory::fetch(self.c, map))
            .await?;
        let state = &self.memory.work.missions;
        let candidate = state.visit.filter(|a| self.ready_for(*a)).or_else(|| {
            directory.best(planning::Search {
                map,
                rules: &self.w.settings,
                fit: &self.fit,
                state,
                start: self.c.session.system,
                station: self.c.session.station,
                slot: self.slot,
                at,
                limits: self.mission_limits(),
            })
        });
        let Some(a) = candidate else {
            self.memory.work.missions.next = at + 300 + (self.slot % 90) as u64;
            self.memory.work.missions.visit = None;
            return Ok(None);
        };
        self.memory.work.missions.visit = Some(a);
        if self.c.session.station != a.station {
            self.record.activity(format!(
                "Visiting L{} {} in {}",
                a.level,
                a.label(),
                map.system_name(a.system)
            ));
            self.launch(a.port()).await?;
        } else {
            self.request_work(a).await?;
        }
        Ok(Some(850))
    }
}

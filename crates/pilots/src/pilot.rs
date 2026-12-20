//! An independently scheduled character. Goals may be shared, possessions
//! and observations always belong to the character that acted.
mod rescue;
mod rewards;
pub(crate) mod station;
mod traffic;
use crate::{
    identity::mix,
    inventory::{self, Fit},
    overview::Record,
    runtime::World,
    settings::{Settings, now},
    wire::{Client, Refused, Session},
};
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Career {
    Miner,
    Hauler,
    Trader,
    Hunter,
    Salvager,
    Scout,
    Student,
}
impl Career {
    pub fn choose(s: &Settings, slot: usize) -> Self {
        use Career::*;
        let choices = [
            (Miner, s.mining),
            (Trader, s.trading),
            (Hunter, s.ratting || s.security_missions),
            (Hauler, s.hauling || s.distribution_missions),
            (Hunter, s.ratting || s.security_missions),
            (Miner, s.mining),
            (Salvager, s.salvage || s.looting),
            (Scout, s.pvp),
            (Miner, s.mining),
            (Trader, s.trading),
            (Hunter, s.ratting || s.security_missions),
            (Hauler, s.hauling || s.distribution_missions),
        ];
        let n = choices.iter().filter(|x| x.1).count();
        if n == 0 {
            return if s.reprocessing { Miner } else { Student };
        }
        // Dispersed births rotate through twelve schools. Offset each pass
        // to avoid accidentally giving an entire school the same job.
        let shift = if s.clustered { 0 } else { (slot - 1) / 12 };
        choices
            .iter()
            .filter(|x| x.1)
            .nth((slot - 1 + shift) % n)
            .unwrap()
            .0
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Miner => "Miner",
            Self::Trader => "Trader",
            Self::Hunter => "Bounty hunter",
            Self::Hauler => "Hauler",
            Self::Salvager => "Salvager",
            Self::Scout => "Scout",
            Self::Student => "Student",
        }
    }
    pub fn skills(self) -> &'static [i64] {
        match self {
            Self::Miner => &[3386, 3385, 3413, 3426, 3318, 3449],
            Self::Trader => &[3443, 3444, 3449],
            Self::Salvager => &[25863, 3392, 3551, 3426, 3449],
            Self::Hunter | Self::Scout => &[3300, 3301, 3302, 3303, 3318, 3426, 3449, 3416],
            _ => &[3449, 3327, 3386, 3436],
        }
    }
}

#[derive(Default)]
pub struct Fleet {
    pub(crate) agents: tokio::sync::OnceCell<crate::work::missions::Directory>,
    pub network: crate::social::Network,
    pub wings: crate::work::wing::Wings,
    pub patrols: crate::work::patrol::Teams,
    pub exchange: crate::market::book::Exchange,
    pub(crate) ship_demand: crate::industry::ShipDemand,
    members: Mutex<HashMap<usize, i64>>,
    pub known: Mutex<HashMap<i64, usize>>,
    pub danger: Mutex<Arc<HashMap<i64, u64>>>,
    pub(crate) stations: station::Stations,
    pub(crate) traffic: traffic::Traffic,
    pub departures: Mutex<HashMap<i64, std::time::Instant>>,
    pub rescues: Mutex<rescue::Rescue>,
    systems: Mutex<HashSet<i64>>,
}
impl Fleet {
    pub fn signed_in(&self, slot: usize, s: &Session) {
        self.members.lock().unwrap().insert(slot, s.character);
        self.known.lock().unwrap().insert(s.character, slot);
        self.systems.lock().unwrap().insert(s.system);
    }
    pub(crate) fn online_character(&self, character: i64) -> bool {
        let slot = self.known.lock().unwrap().get(&character).copied();
        slot.is_some_and(|slot| self.members.lock().unwrap().get(&slot) == Some(&character))
    }
    pub fn signed_out(&self, slot: usize) {
        self.ship_demand.remove(slot);
        let old = self.members.lock().unwrap().remove(&slot);
        if let Some(s) = old {
            self.rescues.lock().unwrap().clear(s);
        }
    }
    pub fn visited(&self) -> usize {
        self.systems.lock().unwrap().len()
    }
    pub fn departure(&self, id: i64) -> bool {
        let mut traffic = self.departures.lock().unwrap();
        if traffic.get(&id).is_some_and(|t| {
            crucysian_domain::clock::game_elapsed(*t, std::time::Instant::now()).unwrap_or_default()
                < Duration::from_millis(650)
        }) {
            return false;
        }
        traffic.insert(id, std::time::Instant::now());
        if traffic.len() > 128 {
            let now = std::time::Instant::now();
            traffic.retain(|_, t| {
                crucysian_domain::clock::game_elapsed(*t, now).unwrap_or_default()
                    < Duration::from_secs(2)
            });
        }
        true
    }
}

/// Do not let a persistent travel failure turn every pilot into a tight
/// retry loop. A real move, ship change or quiet interval clears the history.
#[derive(Default)]
struct TravelRetry {
    origin: (i64, i64, i64),
    failures: u8,
    after: u64,
}
impl TravelRetry {
    fn waiting(&mut self, origin: (i64, i64, i64), at: u64) -> bool {
        if self.failures == 0 {
            return false;
        }
        if self.origin != origin || at > self.after.saturating_add(45) {
            *self = Self::default();
        }
        at < self.after
    }

    fn failed(&mut self, origin: (i64, i64, i64), slot: usize, at: u64) {
        self.waiting(origin, at);
        self.origin = origin;
        self.failures = self.failures.saturating_add(1);
        let seconds = 2u64 << self.failures.saturating_sub(1).min(6);
        self.after = at + seconds + mix(slot as u64 ^ at) % (seconds / 2);
    }
}

#[derive(Default)]
pub struct Memory {
    pub(crate) factory: crate::industry::Workshop,
    pub(crate) recovery: crate::clearance::Recovery,
    pub plan: crate::advisor::Plan,
    rewards: rewards::Rewards,
    pub social: crate::social::Memory,
    pub end_shift: bool,
    pub helm: crate::navigation::Helm,
    pub work: crate::work::Work,
    pub trade: crate::market::Portfolio,
    last_decline: u64,
    travel_retry: TravelRetry,
    train_after: u64,
    balance_after: u64,
    resume_after: u64,
    reduced: bool,
}
impl Memory {
    fn training_changed(&mut self, slot: usize, at: u64, end: i64) {
        // Recheck shortly after the server ETA. Completion / pause notices
        // wake us earlier. Retain a safety read for a missed notification.
        let eta = u64::try_from(end)
            .unwrap_or(0)
            .div_ceil(10_000_000)
            .saturating_sub(11_644_473_600);
        let due = eta.clamp(at, at.saturating_add(6 * 3600));
        self.train_after = due.saturating_add(2 + mix(slot as u64 ^ due) % 9);
        self.work.skill_refresh = true;
    }
    fn quiet(&mut self, pressure: bool, slow: bool, slot: usize, at: u64) -> bool {
        // After a slow disk flush, hundreds of pilots can have optional
        // tasks overdue together. Spread the backlog, keeping flight,
        // combat, recalls and live order changes responsive throughout.
        if pressure {
            self.resume_after = u64::MAX;
            return true;
        }
        let seed = mix(slot as u64 ^ at);
        if self.resume_after == u64::MAX || (slow && !self.reduced) {
            self.resume_after = at + seed % 18;
        } else if !slow && self.reduced {
            self.resume_after = self.resume_after.min(at + seed % 18);
        }
        self.reduced = slow;
        if at < self.resume_after {
            return true;
        }
        // A disk stall can recur before the admission queue recovers. Give
        // training, local chat and order searches a turn even on those hosts.
        self.resume_after = if slow { at + 20 + seed % 21 } else { 0 };
        false
    }
    pub fn signed_in(&mut self, slot: usize, at: u64, training: bool, queue_end: Option<i64>) {
        self.balance_read(slot, at);
        // Selection already returned the queue end. Trust it only when the
        // later fitted character also shows active training. Live notices
        // drained by decide() supersede this estimate, even during login.
        if training && let Some(end) = queue_end.filter(|&end| end > 0) {
            self.training_changed(slot, at, end);
            return;
        }
        // Spread the first check away from creation. An interrupted queue
        // needs a fresh check even if a prior login had a long ETA.
        let check = at + 3 + mix(slot as u64) % 18;
        if self.train_after == 0 || self.train_after > check {
            self.train_after = check;
        }
    }
    fn balance_read(&mut self, slot: usize, at: u64) {
        self.balance_after = at + 130 + (slot % 40) as u64;
    }
}
pub struct Pilot<'a> {
    pub w: &'a World,
    pub record: &'a Record,
    pub c: &'a mut Client,
    pub slot: usize,
    pub career: Career,
    pub memory: &'a mut Memory,
    pub fit: Fit,
}
impl Pilot<'_> {
    pub(crate) fn urgent_trip(&self, at: u64) -> bool {
        traffic::urgent(
            &self.fit,
            self.memory.end_shift || self.record.recall(),
            (self.c.session.station == 0).then_some(&self.c.sight),
            self.memory.work.stay_safe_until,
            at,
        )
    }
    pub async fn step(&mut self) -> Result<()> {
        self.observe();
        let result = self.decide().await;
        let delay = match result {
            Ok(ms) => ms,
            Err(e) if e.downcast_ref::<Refused>().is_some() => {
                let refused = e.downcast_ref::<Refused>().unwrap();
                if refused.travel_fault() {
                    let here = &self.c.session;
                    self.memory.travel_retry.failed(
                        (here.system, here.station, here.ship),
                        self.slot,
                        now(),
                    );
                }
                if refused.check_refinery() {
                    self.memory
                        .work
                        .probe_refinery(self.c.session.station, now());
                }
                let reason = refused.to_string();
                if self.slot <= 6 && now() >= self.memory.last_decline + 30 {
                    eprintln!("Pilot {} · {reason}", self.slot);
                    self.memory.last_decline = now();
                }
                self.record.event(format!("Request declined · {reason}"));
                self.record.idle(reason);
                if matches!(
                    refused.method,
                    "CmdDock" | "CmdStargateJump" | "AddTarget" | "Activate"
                ) {
                    self.memory.helm.reset();
                    if self.c.session.station == 0 {
                        self.resync().await?;
                    }
                    1800
                } else {
                    10000
                }
            }
            Err(e) => return Err(e),
        };
        self.c
            .wait(Duration::from_millis(delay.clamp(100, 3000)))
            .await
    }
    pub fn observe(&mut self) {
        self.report_ship_interest(now());
        let mut row = self.record.row();
        if self.c.session.system != row.system_id {
            self.w.fleet.signed_in(self.slot, &self.c.session);
        }
        row.observe(&self.c.session, &self.w.chart);
        row.duty = self
            .memory
            .work
            .missions
            .duty()
            .unwrap_or_else(|| self.duty().label());
        row.capsule = self.fit.ty == 670;
        self.memory.factory.update(&mut row, now());
        self.memory
            .recovery
            .report(&self.c.sight.clearance, &mut row, now());
        row.patrol_resume_at = self.memory.work.patrol_resume(now());
        if !self.fit.skills.is_empty() {
            let corp = self.c.session.corp;
            row.progress = Some(crate::overview::Progress {
                industry: self.fit.skills.get(&3380).copied(),
                management: self.fit.skills.get(&3363).copied(),
                corporation: if crucysian_domain::ids::is_player_corporation(corp) {
                    corp
                } else {
                    0
                },
                alliance: self.c.session.alliance.max(0),
                upgraded: self
                    .w
                    .chart
                    .types
                    .get(&self.fit.ty)
                    .is_some_and(|k| k.category == 6 && !matches!(k.group, 29 | 31 | 237)),
            });
        }
        if let Some(amount) = self.c.sight.wallet.take() {
            row.balance(amount);
        }
    }
    async fn decide(&mut self) -> Result<u64> {
        let at = now();
        if self.record.holding() {
            self.record.idle("Paused by owner");
            return Ok(1800);
        }
        if self.c.session.station > 0 && self.record.finish_recall() {
            self.record.event("Recalled to station");
            return Ok(500);
        }
        let here = &self.c.session;
        if self
            .memory
            .travel_retry
            .waiting((here.system, here.station, here.ship), at)
            && !self.urgent_trip(at)
        {
            self.record.idle("Travel failed on server · retrying");
            return Ok(1800);
        }
        // Drain the new session's notices before binding services on the
        // destination. A gate reply may precede the destination's grid.
        if self.memory.helm.settle_until > at {
            return Ok(650);
        }
        let held = self.w.fleet.traffic.held(self.slot);
        if held
            && self.c.session.station > 0
            && self.fit.id == self.c.session.ship
            && !self.urgent_trip(at)
        {
            self.record.idle("Waiting for station services to recover");
            return Ok(750);
        }
        if self.verify_refinery(at).await? {
            return Ok(1400);
        }
        if self.fit.id != self.c.session.ship && self.c.session.ship != 0 {
            let was_ship = self.fit.ty != 670;
            self.fit = Fit::inspect(self.c, &self.w.chart).await?;
            self.record.row().ship = self.w.chart.name(self.fit.ty).into();
            if was_ship && self.fit.ty == 670 && self.c.session.station == 0 {
                self.record.row().ship_losses += 1;
                self.memory.recovery.lost(now());
                self.memory.work.after_loss(at);
                self.memory.factory.reconnect(&self.w.settings, &self.fit);
                self.memory.work.stay_safe_until = now() + 15 * 60;
                self.record
                    .event("Lost a ship · taking the capsule to safety");
                self.return_to_station();
            }
        }
        // In a fight the next decision may be to warp out. Defer slow
        // background work until it can no longer delay the ship's response.
        if self.c.session.station == 0
            && (!self.c.sight.incoming.is_empty()
                || self
                    .c
                    .sight
                    .aggressor
                    .is_some_and(|(_, t)| at.saturating_sub(t) < 8))
        {
            return self.work().await;
        }
        if let Some(ends) = self.c.sight.training_update.take() {
            self.memory.training_changed(self.slot, at, ends);
        }
        if held {
            return self.work().await;
        }
        // Keep travelling, reacting to damage and working in space even
        // if a station or disk is busy. The next turn retries due work.
        let latency = &self.w.latency;
        let background = if self.c.session.station == 0 {
            if self.record.recall() || self.memory.end_shift {
                return self.work().await;
            }
            let Some(turn) = latency.background() else {
                return self.work().await;
            };
            Some(turn)
        } else {
            None
        };
        let quiet = self.memory.quiet(
            self.w.desk.pressure.load(Relaxed),
            self.w.desk.slow.load(Relaxed),
            self.slot,
            at,
        );
        if self.w.settings.ai && !quiet && !self.record.interrupted() && !self.memory.end_shift {
            self.consider();
        }
        if !quiet
            && !self.record.recall()
            && !self.memory.end_shift
            && self.memory.helm.settle_until <= at
        {
            self.social().await?;
        }
        if self.w.settings.training
            && at >= self.memory.train_after
            && !quiet
            && !self.record.interrupted()
            && !self.memory.end_shift
        {
            self.memory.train_after = at + 180 + (self.slot % 30) as u64;
            if self.memory.work.skill_refresh {
                self.fit = Fit::inspect(self.c, &self.w.chart).await?;
            }
            self.memory.work.skill_refresh = true;
            let goals = self.skill_goals();
            let changed =
                inventory::train(self.c, &self.fit, self.record, &self.w.chart, &goals).await?;
            // step() drains the resulting notices before more station work.
            if changed && self.c.session.station > 0 {
                return Ok(2000);
            }
        }
        if at >= self.memory.balance_after {
            inventory::wallet(self.c, self.record).await?;
            self.memory.balance_read(self.slot, at);
        }
        if (self.w.settings.ratting || self.w.settings.security_missions)
            && !quiet
            && !self.record.interrupted()
            && !self.memory.end_shift
        {
            self.check_rewards().await?;
        }
        if self.w.settings.trading && !self.record.recall() && !self.memory.end_shift {
            self.market_tick(quiet).await?;
        }
        drop(background);
        self.work().await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_travel_errors_back_off_and_real_progress_resets_the_delay() {
        let mut retry = TravelRetry::default();
        let docked = (30, 60, 12);
        let mut at = 100;
        for _ in 0..10 {
            retry.failed(docked, 694, at);
            assert!(retry.waiting(docked, at));
            assert!(retry.after - at < 192);
            at = retry.after;
        }
        assert!(retry.waiting(docked, at - 100));
        assert!(!retry.waiting((30, 0, 12), at - 100));
        retry.failed(docked, 694, at);
        assert_eq!(retry.after, at + 2);
        assert!(!retry.waiting(docked, at + 50));
        assert_eq!(retry.failures, 0);
    }

    #[test]
    fn training_uses_the_server_clock_and_responds_to_early_completion() {
        let mut m = Memory::default();
        let at = 1_800_000_000;
        let eta = (11_644_473_600 + at + 7200) as i64 * 10_000_000 + 1;
        m.training_changed(6, at, eta);
        assert!((at + 7203..=at + 7211).contains(&m.train_after));
        assert!(m.work.skill_refresh);
        m.training_changed(6, at + 37, 0);
        assert!((at + 39..=at + 47).contains(&m.train_after));
        m.training_changed(6, at, i64::MAX);
        assert!(m.train_after <= at + 6 * 3600 + 10);
    }
    #[test]
    fn optional_work_resumes_in_stages_after_a_stall() {
        let mut resumed = [0; 18];
        for slot in 1..=1000 {
            let mut m = Memory::default();
            assert!(!m.quiet(false, false, slot, 1));
            assert!(m.quiet(true, true, slot, 2));
            let tick = (0..18)
                .find(|&t| !m.quiet(false, false, slot, 3 + t))
                .unwrap();
            resumed[tick as usize] += 1;
            assert!(!m.quiet(false, false, slot, 30));
        }
        assert!(resumed.iter().all(|&n| (20..100).contains(&n)));
    }
    #[test]
    fn a_slow_disk_limits_optional_work_but_cannot_starve_it() {
        for slot in 1..=1000 {
            let mut m = Memory::default();
            let turns = (1..=180)
                .filter(|&at| !m.quiet(false, true, slot, at))
                .collect::<Vec<_>>();
            assert!((5..=9).contains(&turns.len()));
            assert!(turns.windows(2).all(|p| (20..=40).contains(&(p[1] - p[0]))));
            assert!((181..=250).all(|at| m.quiet(true, true, slot, at)));
            assert!((251..=270).any(|at| !m.quiet(false, false, slot, at)));
        }
    }
    #[test]
    fn selection_eta_requires_active_training_and_loses_to_a_newer_notice() {
        let at = 1_800_000_000;
        let eta = (11_644_473_600 + at + 7200) as i64 * 10_000_000;
        let mut m = Memory::default();
        m.signed_in(7, at, true, Some(eta));
        assert!((at + 7202..=at + 7210).contains(&m.train_after));
        m.training_changed(7, at + 3, 0);
        assert!((at + 5..=at + 13).contains(&m.train_after));
        for (active, end) in [(false, Some(eta)), (true, None), (true, Some(0))] {
            m.signed_in(7, at, true, Some(eta));
            m.signed_in(7, at + 1, active, end);
            assert!((at + 4..=at + 21).contains(&m.train_after));
        }
    }
    #[test]
    fn initial_wallet_read_counts_and_training_stays_staggered_across_reconnects() {
        let mut times = HashSet::new();
        for slot in 1..=128 {
            let mut m = Memory::default();
            m.signed_in(slot, 100, false, None);
            assert_eq!(m.balance_after, 230 + (slot % 40) as u64);
            let training = m.train_after;
            assert!((103..=120).contains(&training));
            times.insert(training);
            m.signed_in(slot, 102, false, None);
            assert_eq!(m.train_after, training);
            assert_eq!(m.balance_after, 232 + (slot % 40) as u64);
        }
        assert!(times.len() > 12);
    }
    #[test]
    fn a_dispersed_school_has_buyers_and_producers() {
        let s = Settings {
            clustered: false,
            ..Default::default()
        };
        for school in 1..=12 {
            let jobs = (0..12)
                .map(|cycle| Career::choose(&s, school + cycle * 12))
                .collect::<Vec<_>>();
            assert!(
                jobs.contains(&Career::Trader)
                    && jobs.contains(&Career::Miner)
                    && jobs.contains(&Career::Hunter)
            );
        }
    }
}

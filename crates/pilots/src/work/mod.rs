//! A trip starts with an actual ship and ends when a station confirms the
//! arrival. Every resource the pilot uses is observed through its own client.
mod dock;
mod equipment;
mod field;
mod history;
pub(crate) mod missions;
pub mod patrol;
pub mod wing;
use crate::{
    inventory::{Container, Fit, Item, Module, units, used},
    navigation::{Destination, Place},
    pilot::{Career, Pilot},
    settings::now,
    sight::Contact,
    wire::{Arg::*, Node, tag},
};
use anyhow::{Context, Result};
use std::collections::HashSet;

#[derive(Default, Clone, Copy, Debug)]
struct Cycle {
    target: i64,
    ty: i64,
    before: i64,
    after: u64,
    revision: u64,
}

#[derive(Default)]
pub struct Work {
    pub(crate) missions: missions::State,
    pub turn: usize,
    since: u64,
    pub avoid: std::collections::HashMap<i64, u64>,
    // A miner's local observation, independent of danger and patrol reports.
    empty_ore: std::collections::HashMap<i64, u64>,
    skipped: u8,
    docking: i64,
    next_station: u64,
    fresh_fit: bool,
    market_wait: Option<dock::MarketWait>,
    check_empty_hold: u64,
    earning_trip: bool,
    next_side_patrol: u64,
    pub(crate) group_ready: bool,
    announced: (Option<Destination>, u64),
    help_after: u64,
    join_until: u64,
    pub stay_safe_until: u64,
    strain: wing::DamageWatch,
    circuit: field::Circuit,
    mine: Option<Cycle>,
    rock: i64,
    target: i64,
    firing: u64,
    closing: field::Closing,
    last_progress: u64,
    best_health: f64,
    missing_since: u64,
    found_wreck: bool,
    recovery: Option<field::Recovery>,
    loot: HashSet<i64>,
    next_scan: u64,
    next_refine: u64,
    refinery: dock::Refinery,
    next_package: u64,
    next_assets: u64,
    asset_from: usize,
    next_fit: u64,
    pub skill_refresh: bool,
    repairs_after: u64,
    buy_after: u64,
    pub aid_after: u64,
    equipment: equipment::Equipment,
    progress: equipment::Progress,
    pub watch: patrol::Watch,
    next_watch: u64,
    watch_loss_until: u64,
    last_loss: Option<u64>,
    checked_losses: bool,
    next_history: u64,
    pub duty: Option<Career>,
}
impl Work {
    /// A cleared timer restores permission to leave, not a reason to repeat
    /// the same engagement. Earn a replacement reserve first. This survives
    /// a reconnect or a change of ship and never extends an aggression flag.
    pub(crate) fn after_loss(&mut self, at: u64) {
        let repeated = self
            .last_loss
            .is_some_and(|last| at.saturating_sub(last) < 2 * 3600);
        self.last_loss = Some(at);
        self.watch_loss_until = at.saturating_add(if repeated { 2 * 3600 } else { 45 * 60 });
        self.next_watch = self.next_watch.max(self.watch_loss_until);
        self.turn = self.turn.wrapping_add(1);
        self.watch = Default::default();
    }
    // A merchant waiting for orders may hunt for spare cash. Do not take
    // that merchant past two dozen rejected belts before checking the book.
    fn due_back_at_market(&mut self, at: u64) -> bool {
        if !self.earning_trip || self.skipped < 4 {
            return false;
        }
        self.next_side_patrol = at.saturating_add(180);
        self.skipped = 0;
        true
    }
    pub(crate) fn can_visit_belt(&self, id: i64, hunt: bool, at: u64) -> bool {
        self.avoid.get(&id).is_none_or(|&until| until <= at)
            && (hunt || self.empty_ore.get(&id).is_none_or(|&until| until <= at))
    }
    fn no_ore(&mut self, id: i64, at: u64) {
        self.empty_ore.retain(|_, until| *until > at);
        self.empty_ore.insert(id, at.saturating_add(30 * 60));
    }
    pub fn reconnect(&mut self) {
        self.missions.reconnect();
        self.strain = Default::default();
        self.circuit = Default::default();
        self.found_wreck = false;
        self.recovery = None;
        self.mine = None;
        self.rock = 0;
        self.group_ready = false;
        self.target = 0;
        self.missing_since = 0;
        self.loot.clear();
        self.docking = 0;
        self.firing = 0;
        self.next_station = 0;
        // The login path just read the active fit. Crossing into space
        // invalidates that observation for the next docking.
        self.fresh_fit = true;
        self.market_wait = None;
        self.next_scan = 0;
        self.next_fit = 0;
        self.since = now();
        self.watch = Default::default();
    }
    fn leg(&mut self) {
        self.mine = None;
        self.rock = 0;
        self.target = 0;
        self.since = 0;
        self.firing = 0;
        self.next_scan = 0;
        self.missing_since = 0;
        self.found_wreck = false;
        self.recovery = None;
        self.loot.clear();
        self.watch = Default::default();
    }
}
// A trade run can already point at a station several jumps away. A recall
// should put the pilot in a local hangar as soon as one is available. Keep
// a valid approach, including a route out of a system with no stations.
fn needs_haven(course: Option<Destination>, system: i64, local_station: bool) -> bool {
    match course {
        Some(Destination {
            system: target,
            place: Place::Station(_),
        }) => local_station && target != system,
        _ => true,
    }
}

impl Pilot<'_> {
    pub fn duty(&self) -> Career {
        self.memory.work.duty.unwrap_or(self.career)
    }
    pub fn return_to_station(&mut self) {
        if self.c.session.station > 0 {
            return;
        }
        self.stand_down();
        self.memory.work.leg();
        self.memory.helm.course = self.haven();
    }
    pub fn goal(&self) -> Option<Destination> {
        let s = &self.w.settings;
        let turn = self.memory.work.turn;
        match self.duty() {
            Career::Miner if s.mining && self.fit.miner.is_some() => self.choose_belt(false, turn),
            Career::Hunter if s.ratting && self.fit.ready_turret().is_some() => {
                self.choose_belt(true, turn)
            }
            Career::Scout if s.pvp && now() >= self.memory.work.watch_loss_until => {
                self.patrol().map(|d| self.watch_post(d))
            }
            Career::Salvager if s.salvage || s.looting => self.choose_belt(true, turn),
            _ => None,
        }
    }
    pub async fn work(&mut self) -> Result<u64> {
        if self.memory.helm.settle_until > now() {
            return Ok(700);
        }
        if self.c.session.station > 0 {
            self.announce_patrol(None);
            self.memory.work.circuit = Default::default();
            if !self.w.taking_jobs(self.slot) {
                self.record.idle("Standing by to sign out");
                return Ok(1000);
            }
            return self.docked().await;
        }
        self.memory.work.fresh_fit = false;
        self.memory.work.market_wait = None;
        if self.c.sight.me().is_none() {
            self.c.space().await?;
        }
        // A normal departure follows the verified empty hold in docked().
        // A reconnect in space has no such evidence. Do not extend its trip.
        if self.memory.work.docking > 0 && self.memory.work.check_empty_hold != 0 {
            self.memory.work.circuit =
                field::Circuit::departure(self.c.session.ship, self.c.sight.inventory_change);
        }
        self.memory.work.docking = 0;
        let retiring = self.record.recall() || self.memory.end_shift;
        let leaving = retiring || self.fit.ty == 670;
        if !leaving {
            Box::pin(self.restore_assignments()).await?;
            if self.memory.helm.course.is_none() {
                self.memory.helm.course = self.mission_course();
            }
        }
        if !leaving && self.finish_circuit() {
            self.return_to_station();
        }
        // Finish the current fight or transport before diverting to collect
        // a batch. Do not drag a damaged ship past its nearest safe haven.
        if !leaving
            && !self.memory.work.missions.travelling()
            && self.w.settings.manufacturing
            && self.memory.work.target == 0
            && !self.fit.damaged
            && self.fit.shield >= 0.80
            && self.memory.work.mine.is_none()
            && !matches!(
                self.memory.helm.course,
                Some(Destination {
                    place: Place::Station(_),
                    ..
                })
            )
            && let Some(here) = self.memory.factory.ready_at(now())
            && let Some(port) = self.station(here)
            && self.reachable(port.system, 28).is_some()
        {
            self.stand_down();
            self.memory.work.leg();
            self.memory.helm.course = Some(port);
        }
        if leaving
            && needs_haven(
                self.memory.helm.course,
                self.c.session.system,
                retiring && self.system().is_some_and(|s| !s.stations.is_empty()),
            )
        {
            self.return_to_station();
        }
        if self.memory.helm.course.is_none() {
            self.memory.helm.course = if leaving {
                self.haven()
            } else {
                self.goal().or_else(|| self.haven())
            };
        }
        let Some(dest) = self.memory.helm.course else {
            self.record.idle("No route to a permitted station");
            return Ok(3000);
        };
        if self.seek_safety().await? {
            return Ok(300);
        }
        let Some(dest) = self.rally(dest) else {
            self.announce_patrol(Some(dest));
            return Ok(1200);
        };
        self.announce_patrol(Some(dest));
        if !self.navigate(dest).await? {
            return Ok(1000);
        }
        if self.memory.work.since == 0 {
            self.memory.work.since = now();
        }
        if !self
            .system()
            .is_some_and(|sys| sys.allowed(&self.w.settings))
        {
            self.return_to_station();
            return Ok(500);
        }
        if matches!(dest.place, Place::Mission(_)) {
            return Box::pin(self.fly_mission()).await;
        }
        self.field().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn losing_another_ship_delays_patrol_but_not_work() {
        let mut w = Work::default();
        w.after_loss(100);
        w.reconnect();
        w.leg();
        assert_eq!(w.watch_loss_until, 2800);
        assert_eq!(w.stay_safe_until, 0);
        w.after_loss(3000);
        assert_eq!(w.watch_loss_until, 10200);
        w.after_loss(11000);
        assert_eq!(w.watch_loss_until, 13700);
    }

    #[test]
    fn temporary_hunters_check_the_market_after_an_unsuccessful_search() {
        let mut work = Work {
            skipped: 4,
            ..Default::default()
        };
        assert!(!work.due_back_at_market(100));
        work.earning_trip = true;
        work.skipped = 3;
        assert!(!work.due_back_at_market(100));
        work.skipped += 1;
        assert!(work.due_back_at_market(150));
        work.leg();
        assert_eq!(work.skipped, 0);
        assert!(work.next_side_patrol > 300);
        assert_eq!(work.stay_safe_until, 0);
        assert!(work.earning_trip); // Docking restores the trading assignment.
    }

    #[test]
    fn exhausted_single_belt_moves_the_miner_to_a_new_system_but_not_a_patrol() {
        use crate::catalog::{Catalog, Gate, System};
        use crate::settings::Settings;
        let mut chart = Catalog::default();
        for (id, belt, to) in [(1, 101, 2), (2, 202, 1)] {
            chart.systems.insert(
                id,
                System {
                    security: 9,
                    stations: vec![id * 10],
                    belts: vec![belt],
                    exits: vec![Gate {
                        id: 100 + id,
                        other: 100 + to,
                        system: to,
                    }],
                    ..Default::default()
                },
            );
        }
        let rules = Settings {
            high_sec: true,
            ..Default::default()
        };
        let next = |w: &Work, at| {
            chart
                .route(1, &rules, 18, |_, sys| {
                    sys.belts
                        .iter()
                        .any(|&belt| w.can_visit_belt(belt, false, at))
                })
                .map(|r| r.0)
        };
        let mut miner = Work::default();
        assert_eq!(next(&miner, 30), Some(1));
        miner.no_ore(101, 30);
        miner.leg();
        assert_eq!(next(&miner, 31), Some(2));
        assert!(miner.can_visit_belt(101, true, 31));
        assert!(Work::default().can_visit_belt(101, false, 31));
        miner.avoid.insert(202, 2000);
        assert_eq!(next(&miner, 32), None);
        assert_eq!(next(&miner, 1830), Some(1));
        assert!(!miner.can_visit_belt(202, true, 1830));
    }

    #[test]
    fn recall_prefers_local_docking_over_an_unfinished_haul() {
        let approach = Some(Destination {
            system: 7,
            place: Place::Station(40),
        });
        assert!(needs_haven(approach, 6, true));
        assert!(!needs_haven(approach, 6, false));
        assert!(!needs_haven(approach, 7, true));
        assert!(needs_haven(None, 6, false));
        let mining = Some(Destination {
            system: 6,
            place: Place::Belt(20),
        });
        assert!(needs_haven(mining, 6, true));
        assert!(needs_haven(mining, 6, false));
    }
}

use super::*;
use crate::identity::mix;
use crucysian_storage::manufacturing::Counts;
use std::sync::atomic::Ordering::Relaxed;

/// A partial refinement can retain custody of an input even when the ore
/// has disappeared from the hangar. Never submit those inputs a second time.
#[derive(Default)]
pub(super) struct Refinery {
    station: i64,
    check_at: u64,
    next_probe: u64,
    submitted: bool,
    failures: u8,
}
impl Refinery {
    fn submitted(&mut self, station: i64) {
        *self = Self {
            station,
            submitted: true,
            ..Default::default()
        };
    }
    fn probe(&mut self, station: i64, at: u64) {
        // A previous run can have ended during an order. Probe only after
        // a relevant refusal, at most once a minute for this station.
        if station > 0 && !self.submitted && (station != self.station || at >= self.next_probe) {
            self.station = station;
            self.next_probe = at + 60;
            self.check_at = at;
        }
    }
    fn checking(&mut self, station: i64, at: u64) -> bool {
        if self.station != station || station <= 0 {
            *self = Self::default();
            return false;
        }
        if !self.submitted && self.check_at == 0 {
            return false;
        }
        if self.check_at <= at {
            self.failures = self.failures.saturating_add(1);
            self.check_at = if self.submitted {
                at + (3 << self.failures.min(5))
            } else {
                0
            };
            return true;
        }
        false
    }
    fn verified(&mut self) {
        self.submitted = false;
        self.check_at = 0;
        self.failures = 0;
    }
}
impl super::Work {
    pub(crate) fn probe_refinery(&mut self, station: i64, at: u64) {
        self.refinery.probe(station, at);
    }
}
impl Pilot<'_> {
    pub(crate) async fn verify_refinery(&mut self, at: u64) -> Result<bool> {
        let station = self.c.session.station;
        let w = &mut self.memory.work;
        if !w.refinery.checking(station, at) {
            if w.refinery.submitted {
                self.record
                    .idle("Waiting for the refinery to release the cargo");
            }
            return Ok(w.refinery.submitted);
        }
        self.record.activity("Checking refinery delivery");
        // Opening station information resumes the authenticated character's
        // unfinished operation. It cannot start a new refinement.
        self.c
            .bound("reprocessingSvc", "GetReprocessingInfo", vec![])
            .await?;
        w.refinery.verified();
        w.next_station = 0;
        w.market_wait = None;
        w.check_empty_hold = 0;
        self.record
            .event("Refinery checked · refreshing hangar stock");
        Ok(true)
    }
}

/// Only a completed, uneventful market visit can turn into an earning trip.
/// A new purchase, order change, or physical inventory change wakes the desk.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct MarketWait {
    ship: i64,
    inventory: u64,
    orders: u64,
    receipt: i64,
}

impl MarketWait {
    fn due(self, previous: Option<Self>, at: u64, next: u64) -> bool {
        at >= next || previous.is_some_and(|old| old != self)
    }
}

fn available_jobs(
    settings: &crate::settings::Settings,
    fit: &Fit,
    rookie: bool,
    cooling: bool,
) -> (bool, bool) {
    if !ready_to_work(rookie, fit) {
        return (false, false);
    }
    let mine = settings.mining && fit.miner.is_some() && fit.capacity >= 1.;
    let hunt =
        settings.ratting && !cooling && fit.ready_turret().is_some() && ready_to_fight(rookie, fit);
    (mine, hunt)
}

fn market_delay(slot: usize, turn: usize, can_work: bool) -> u64 {
    let stagger = mix(slot as u64 ^ (turn as u64).rotate_left(32));
    if can_work {
        16 + stagger % 49
    } else {
        85 + stagger % 61
    }
}

fn earning_job(
    career: Career,
    turn: usize,
    can_mine: bool,
    can_hunt: bool,
    unsold: bool,
    local_buyer: bool,
) -> Option<Career> {
    if !matches!(career, Career::Trader | Career::Hauler) {
        return None;
    }
    // A local buyer takes priority. Otherwise avoid adding to unsold
    // inventories when a bounty can bring new money into the market.
    let mine_first = (career == Career::Hauler) == turn.is_multiple_of(2);
    if can_mine && (local_buyer || !unsold && (mine_first || !can_hunt)) {
        Some(Career::Miner)
    } else if can_hunt {
        Some(Career::Hunter)
    } else {
        None
    }
}

fn combat_shields(rookie: bool) -> f64 {
    if rookie { 0.88 } else { 0.70 }
}

fn ready_to_fight(rookie: bool, fit: &Fit) -> bool {
    if fit.shield < combat_shields(rookie) {
        return false;
    }
    if rookie {
        fit.hull >= 0.99 && fit.armor >= 0.90
    } else {
        fit.hull >= 0.85 && fit.armor >= 0.50
    }
}

/// A critically damaged hull cannot work. After the shields recover, allow
/// only a direct, same-system trip to a station advertising repairs. The
/// ordinary exit checks and the live station quote are still required.
fn repair_hop(at: i64, local: &[i64], yards: &HashSet<i64>, fit: &Fit) -> Option<i64> {
    if fit.damaged
        && fit.ty != 670
        && fit.hull > 0.
        && fit.hull < 0.55
        && fit.shield >= 0.90
        && !yards.contains(&at)
    {
        return local.iter().copied().find(|s| yards.contains(s));
    }
    None
}

pub(super) fn ready_to_work(rookie: bool, fit: &Fit) -> bool {
    let reserve = if rookie && (fit.hull < 0.90 || fit.armor < 0.55) {
        0.88
    } else if rookie {
        0.65
    } else {
        0.45
    };
    fit.shield >= reserve && fit.hull >= 0.55
}

// A replacement can be serviceable long before the pilot can afford to
// restore the old fit. Select work for this trip only, retaining long-term
// skill and fitting goals for the original career.
fn alternate_trip(
    career: Career,
    s: &crate::settings::Settings,
    miner: bool,
    hunter: bool,
    cooling: bool,
    needs_income: bool,
    salvager: bool,
) -> Option<Career> {
    let unfit = match career {
        Career::Miner => !miner,
        Career::Hunter => !hunter,
        Career::Salvager => !s.looting && !salvager && !hunter,
        _ => false,
    };
    if !(cooling || unfit || needs_income) {
        return None;
    }
    if hunter && !cooling && (needs_income || unfit) {
        return Some(Career::Hunter);
    }
    if miner {
        return Some(Career::Miner);
    }
    if cooling || unfit {
        return Some(if s.hauling {
            Career::Hauler
        } else if s.trading {
            Career::Trader
        } else {
            Career::Student
        });
    }
    None
}

fn transferred(hold: &[Item], remaining: &[Item]) -> impl Iterator<Item = (i64, i64)> {
    let mut counts = std::collections::BTreeMap::new();
    for item in hold {
        let n = counts.entry(item.ty).or_insert(0_i64);
        *n = n.saturating_add(item.quantity);
    }
    for item in remaining {
        if let Some(n) = counts.get_mut(&item.ty) {
            *n = n.saturating_sub(item.quantity);
        }
    }
    counts.into_iter().filter(|&(_, n)| n > 0)
}

impl Pilot<'_> {
    fn market_state(&self) -> MarketWait {
        MarketWait {
            ship: self.c.session.ship,
            inventory: self.c.sight.inventory_change,
            orders: self.c.sight.market_change,
            receipt: self.memory.trade.latest_receipt(),
        }
    }
    /// Return only the quantity that actually left the hold. A failed or
    /// interrupted transfer remains on board and will be re-read next time.
    pub(super) async fn unload(&mut self, hold: &[Item]) -> Result<bool> {
        let ship = self.c.session.ship;
        let mut outcome = Ok(());
        for item in hold.iter().take(20) {
            if self.record.interrupted() {
                break;
            }
            outcome = Container::Hangar
                .add(
                    self.c,
                    item.id,
                    ship,
                    item.packaged.then_some(item.quantity),
                )
                .await;
            if outcome.is_err() {
                break;
            }
        }
        let remaining = Container::Ship.list(self.c).await?;
        // A stop or a refused later stack must not lose the cost basis for
        // the cargo already moved, or mark the rest as delivered.
        let mut moved = 0_i64;
        for (ty, quantity) in transferred(hold, &remaining) {
            self.memory
                .trade
                .received_units(self.c.session.station, ty, quantity);
            moved = moved.saturating_add(quantity);
        }
        if moved > 0 {
            let unit = if moved == 1 { "unit" } else { "units" };
            self.record.event(format!(
                "Unloaded {moved} {unit} in {}",
                self.w.chart.system_name(self.c.session.system)
            ));
        }
        outcome?;
        Ok(remaining.is_empty())
    }
    async fn refine(&mut self, stock: &mut Vec<Item>) -> Result<bool> {
        if !self.w.settings.reprocessing || self.memory.work.next_refine > now() {
            return Ok(false);
        }
        let at = self.c.session.station;
        let candidates =
            |p: &Pilot<'_>, stock: &[Item]| {
                stock
                    .iter()
                    .filter(|i| {
                        i.flag == 4
                            && i.packaged
                            && p.w.chart.types.get(&i.ty).is_some_and(|k| {
                                k.ore() && k.portion > 0 && i.quantity >= k.portion
                            })
                            && p.memory.trade.can_refine(at, i.ty)
                            && !p.memory.factory.production_input(at, i.ty)
                    })
                    .map(|i| i.id)
                    .take(16)
                    .collect::<Vec<_>>()
            };
        let mut ids = candidates(self, stock);
        let batch = self.ore_batch(stock);
        if ids.is_empty() && batch.is_none() {
            return Ok(false);
        }
        self.memory.work.next_refine = now() + 100;
        let station = self
            .c
            .service("stationSvc", "GetStation", vec![I(at)])
            .await?;
        let flags = station
            .root()
            .int("serviceMask")
            .context("Unknown station services")?;
        if flags & 48 == 0 {
            return Ok(false);
        }
        if let Some((stack, qty)) = batch {
            if !self.merge_for_refinery(stock, stack, qty).await? {
                return Ok(false);
            }
            ids = candidates(self, stock);
        }
        if ids.is_empty() || self.record.interrupted() || self.c.session.station != at {
            return Ok(false);
        }
        let recovered = self.reprocess_lot(stock, &ids, None).await?;
        let amount = recovered.values().sum::<i64>();
        if amount > 0 {
            self.record
                .event(format!("Refined ore into {amount} units of minerals"));
        }
        Ok(amount > 0)
    }

    /// Both ore and a factory's newly purchased components go through
    /// the station quote. Only actual, quoted hangar gains are returned.
    pub(crate) async fn reprocess_lot(
        &mut self,
        stock: &[Item],
        ids: &[i64],
        required: Option<(i64, i64)>,
    ) -> Result<Counts> {
        let at = self.c.session.station;
        if at <= 0
            || ids.is_empty()
            || !self.w.settings.reprocessing
            || self.record.interrupted()
            || self.memory.work.refinery.submitted
        {
            return Ok(Counts::new());
        }
        let list = List(ids.iter().copied().map(I).collect());
        let svc = "reprocessingSvc";
        let quote = self
            .c
            .bound(svc, "GetQuotes", vec![list, I(self.c.session.ship)])
            .await?;
        let mut estimates = std::collections::HashMap::new();
        let mut usable = vec![];
        for (id, offer) in quote.root().pairs() {
            let Some(id) = id.integer().filter(|i| ids.contains(i)) else {
                continue;
            };
            let Some(products) = offer.get("recoverables") else {
                continue;
            };
            let mut valid = false;
            for line in products.items().filter_map(Node::row) {
                if let (Some(ty), Some(amount)) = (line.int("typeID"), line.int("client"))
                    && amount > 0
                {
                    *estimates.entry(ty).or_insert(0i64) += amount;
                    valid = true;
                }
            }
            if valid {
                usable.push(I(id));
            }
        }
        if usable.is_empty()
            || self.record.interrupted()
            || self.c.session.station != at
            || required
                .is_some_and(|(ty, minimum)| estimates.get(&ty).copied().unwrap_or(0) < minimum)
        {
            return Ok(Counts::new());
        }
        self.record.activity(if required.is_some() {
            "Recycling components for production"
        } else {
            "Refining ore"
        });
        self.memory.work.refinery.submitted(at);
        self.c
            .bound(
                svc,
                "Reprocess",
                vec![
                    List(usable),
                    I(at),
                    I(self.c.session.character),
                    I(4),
                    B(true),
                    List(vec![]),
                ],
            )
            .await?;
        self.memory.work.refinery.verified();
        let after = Container::Hangar.list(self.c).await?;
        Ok(estimates
            .into_iter()
            .filter_map(|(ty, limit)| {
                let increase = (units(&after, ty) - units(stock, ty)).min(limit);
                (increase > 0).then_some((ty, increase))
            })
            .collect())
    }
    /// Sell recovered equipment only if it can be repackaged unmodified.
    /// No hulls, fitted modules or civilian starter equipment are eligible.
    async fn package_loot(&mut self, stock: &[Item]) -> Result<bool> {
        if self.memory.work.next_package > now() || self.record.interrupted() {
            return Ok(false);
        }
        let station = self.c.session.station;
        let Some(item) = stock.iter().find(|item| {
            !item.packaged
                && item.flag == 4
                && !self.reserved_module(item.ty)
                && self
                    .w
                    .chart
                    .types
                    .get(&item.ty)
                    .is_some_and(|k| k.category == 7 && k.market && !k.civilian())
        }) else {
            return Ok(false);
        };
        self.memory.work.next_package = now() + 90;
        let items = Ids(vec![(
            station,
            List(vec![Tuple(vec![I(item.id), I(station)])]),
        )]);
        self.c
            .service("repairSvc", "UnasembleItems", vec![items, Nil])
            .await?;
        let fresh = Container::Hangar.list(self.c).await?;
        let count = |items: &[Item]| {
            items
                .iter()
                .filter(|i| i.packaged && i.ty == item.ty)
                .map(|i| i.quantity)
                .sum::<i64>()
        };
        let changed = count(&fresh) > count(stock);
        if changed {
            self.record
                .event(format!("Repackaged {}", self.w.chart.name(item.ty)));
        }
        Ok(changed)
    }
    pub(crate) fn can_prospect(&self) -> bool {
        self.w.settings.high_sec
            && self.memory.work.stay_safe_until <= now()
            && self.memory.work.watch_loss_until <= now()
            && ready_to_fight(self.rookie(), &self.fit)
            && !self.fit.damaged
            && self.fit.miner.is_some_and(|m| m.online)
    }
    fn assign_trip(&mut self, stock: &[Item]) {
        let s = &self.w.settings;
        if self
            .w
            .chart
            .types
            .get(&self.fit.ty)
            .is_some_and(|k| k.group == 31)
            && s.hauling
        {
            self.memory.work.duty = Some(Career::Hauler);
            return;
        }
        let miner = s.mining && self.fit.miner.is_some();
        if miner && self.career == Career::Miner && !self.w.desk.pressure.load(Relaxed) {
            self.supply_mineral_bid(stock);
        }
        if miner && self.memory.factory.mining_system().is_some() {
            self.memory.work.duty = Some(Career::Miner);
            return;
        }
        let can_hunt = s.ratting
            && self.fit.ready_turret().is_some()
            && ready_to_fight(self.rookie(), &self.fit)
            && self.memory.work.stay_safe_until <= now();
        let low = self.cash() < 1000.;
        let reserve = stock
            .iter()
            .filter(|i| {
                self.w
                    .chart
                    .types
                    .get(&i.ty)
                    .is_some_and(|k| k.mineral() || k.ore())
            })
            .map(|i| i.quantity)
            .sum::<i64>();
        // With a thin NPC book it is possible to fill the hangar for days
        // without earning enough for the first brokerage fee. Work a bounty
        // while waiting for a real buyer, then come back to the stockpile.
        let support = can_hunt && (self.memory.work.join_until > now() || self.volunteer());
        self.memory.work.join_until = 0;
        let needs_income = match self.career {
            Career::Miner => {
                // Don't keep piling up material at a different station
                // while every order slot is occupied. Check real demand
                // before switching to a bounty. Funded miners still take
                // occasional mining trips in a quiet market.
                let short = self.cash() < 7800.;
                let saving = self.saving_for_ship() && self.elective_cash(self.cash()) <= 0.;
                support
                    || can_hunt
                        && s.sells()
                        && (saving && (reserve >= 3000 || self.memory.trade.open_count() >= 3)
                            || short && reserve >= 3000
                            || (short
                                || !(self.slot.wrapping_add(self.memory.work.turn))
                                    .is_multiple_of(3))
                                && self.memory.trade.slow_materials(now()))
                        && !self.supply_local_buyer()
            }
            Career::Trader | Career::Hauler => low,
            Career::Scout => {
                now() < self.memory.work.watch_loss_until
                    || !self.short_watch_due()
                        && (self.cautious_rookie()
                            || self.cash() < self.patrol_savings()
                            || self.short_watch()
                            || s.buys()
                                && (low
                                    || s.piracy
                                        && s.ambushes
                                        && !self.lookout()
                                        && self.fit.scanner.is_none()
                                        && self.cash() < 12_000.))
            }
            _ => false,
        };
        let cooling = self.memory.work.stay_safe_until > now();
        self.memory.work.duty = alternate_trip(
            self.career,
            s,
            miner,
            can_hunt,
            cooling,
            needs_income,
            s.salvage && self.fit.salvager.is_some(),
        );
    }
    pub(super) async fn docked(&mut self) -> Result<u64> {
        let at = now();
        let station = self.c.session.station;
        let arrival = self.memory.work.docking != station;
        if arrival {
            self.memory.work.docking = station;
            self.record.activity("Checking the ship at station");
            if self.w.chart.repair_yards.contains(&station) {
                self.memory.work.repairs_after = 0;
            }
            self.memory.work.group_ready = false;
            self.memory.work.strain = Default::default();
            self.memory.work.leg();
            self.memory.work.next_station = 0;
            self.memory.work.next_refine = 0;
            self.memory.work.next_fit = 0;
            self.memory.work.market_wait = None;
            self.memory.helm.course = None;
            self.memory.trade.arrived();
            if !std::mem::take(&mut self.memory.work.fresh_fit)
                || self.fit.id != self.c.session.ship
            {
                self.fit = Fit::inspect(self.c, &self.w.chart).await?;
            }
        }
        // Temporary work ends in port. Restore the actual trade role before
        // evaluating equipment, personal assets, sales and supply orders.
        if std::mem::take(&mut self.memory.work.earning_trip) {
            self.memory.work.skipped = 0;
            self.memory.work.duty = None;
            self.memory.work.turn = self.memory.work.turn.wrapping_add(1);
        }
        if !self.check_recent_losses().await? {
            return Ok(1800);
        }
        // The capsule can always board its replacement. A different hull,
        // refit or profession never cancels personal aggression timers.
        if self.fit.ty != 670 && !self.cleared_to_depart().await? {
            return Ok(1800);
        }
        if self.fit.ty != 670 {
            Box::pin(self.restore_assignments()).await?;
            // Preserve freight even after a reconnect, diversion or owner recall.
            // Only transfer it through the agent's delivery or recovery workflow.
            if let Some(wait) = Box::pin(self.mission_arrival(arrival)).await? {
                self.memory.work.next_station = 0;
                return Ok(wait);
            }
        }
        let collecting = self.fit.ty != 670
            && self.w.settings.manufacturing
            && self.memory.factory.ready_at(at) == Some(station);
        if collecting && self.w.desk.pressure.load(Relaxed) {
            // Stay put without repeatedly reading inventory during a stall.
            self.record
                .idle("Waiting at the factory to collect the finished batch");
            return Ok(1800);
        }
        let previous = self.memory.work.market_wait;
        let current = self.market_state();
        if !collecting && !current.due(previous, at, self.memory.work.next_station) {
            return Ok(2300);
        }
        let unchanged = !collecting && previous == Some(current);
        if unchanged && (self.w.desk.pressure.load(Relaxed) || !self.exchange().visit(station, at))
        {
            self.memory.work.next_station = at + 5 + mix(self.slot as u64 ^ at) % 18;
            return Ok(2300);
        }
        self.memory.work.market_wait = None;
        self.memory.work.next_station = at + 20 + (self.slot % 9) as u64;
        if self.fit.ty == 670 {
            self.recover().await?;
            if self.fit.ty != 670 {
                self.memory.work.next_station = 0;
            }
            return Ok(2500);
        }
        let s = &self.w.settings;
        if !unchanged || at >= self.memory.work.check_empty_hold {
            let hold = Container::Ship.list(self.c).await?;
            if !hold.is_empty() && !self.unload(&hold).await? {
                self.record.idle("Moving cargo to hangar");
                return Ok(2000);
            }
            self.memory.work.check_empty_hold = at + 180 + (self.slot % 31) as u64;
        }
        if arrival {
            self.record.activity("Checking hangar stock and fittings");
        }
        let mut stock = Container::Hangar.list(self.c).await?;
        self.consider_industry(at);
        self.memory.factory.reconcile_outputs(station, &stock);
        if s.manufacturing
            && (collecting || !self.w.desk.pressure.load(Relaxed))
            && Box::pin(self.collect_here(&stock)).await?
        {
            self.memory.work.next_station = 0;
            self.memory.work.next_fit = 0;
            return Ok(700);
        }
        if s.sells()
            && stock
                .iter()
                .any(|i| self.memory.factory.for_sale(station, i))
            && self.sell_stock(&stock).await?
        {
            self.memory.work.next_station = 0;
            return Ok(700);
        }
        let delivered_ore = s.sells() && self.delivered_ore();
        if delivered_ore && self.sell_ore(&stock).await? {
            stock = Container::Hangar.list(self.c).await?;
        }
        if self.outfit(&stock).await? {
            if !self.memory.work.equipment.checking_delivery()
                && !self.memory.work.progress.delayed_refit(now())
            {
                self.memory.work.next_station = 0;
            }
            return Ok(700);
        }
        // A pilot can switch from fighting to mining or freight after a
        // withdrawal. Do not let the new assignment send the same damaged
        // ship straight back out. Read real recharge progress while docked.
        let rookie = self.rookie();
        if !arrival
            && (!ready_to_work(rookie, &self.fit)
                || (s.ratting || s.pvp || s.security_missions)
                    && self.fit.shield < combat_shields(rookie))
        {
            self.refresh_fit().await?;
        }
        let can_depart = ready_to_work(rookie, &self.fit);
        if !can_depart
            && !self.memory.end_shift
            && !self.record.interrupted()
            && !self.w.desk.pressure.load(Relaxed)
            && let Some(system) = self.system()
            && let Some(port) = repair_hop(
                station,
                &system.stations,
                &self.w.chart.repair_yards,
                &self.fit,
            )
            && let Some(dest) = self.station(port)
            && dest.system == self.c.session.system
        {
            self.record
                .event("Taking the damaged ship to a local repair yard");
            self.launch(dest).await?;
            return Ok(1000);
        }
        // An accepted job takes precedence over elective factory and
        // market runs. Always allow repairs, rearming and refits above.
        if can_depart
            && self.memory.work.missions.committed()
            && let Some(wait) = Box::pin(self.agent_work()).await?
        {
            self.memory.work.next_station = 0;
            return Ok(wait);
        }
        if s.manufacturing
            && self.memory.trade.outfitter.is_none()
            && !self.w.desk.pressure.load(Relaxed)
            && Box::pin(self.factory_step(&stock, can_depart)).await?
        {
            self.memory.work.next_station = 0;
            self.memory.work.next_fit = 0;
            self.memory.work.check_empty_hold = 0;
            return Ok(700);
        }
        if can_depart
            && let Some(id) = self.memory.trade.outfitter
            && id != station
        {
            if let Some(dest) = self.station(id)
                && self.reachable(dest.system, 28).is_some()
            {
                self.launch(dest).await?;
                return Ok(1000);
            }
            self.memory.trade.outfitter = None;
        }
        if matches!(self.duty(), Career::Hauler | Career::Trader) {
            let _ = self.check_assets().await?;
        }
        if s.sells() && self.package_loot(&stock).await? {
            stock = Container::Hangar.list(self.c).await?;
        }
        if s.trading {
            self.memory.trade.reconcile_hangar(station, &stock);
            self.memory.trade.pickups.retain(|p| p.station != station);
        }
        if s.sells() {
            if can_depart && let Some(destination) = self.deliver_to_bid(&stock).await? {
                self.launch(destination).await?;
                return Ok(1000);
            }
            if !delivered_ore && s.reprocessing && self.sell_ore(&stock).await? {
                stock = Container::Hangar.list(self.c).await?;
            }
        }
        if self.refine(&mut stock).await? {
            if self.memory.factory.recheck_minerals(station) {
                self.memory.work.next_station = 0;
                return Ok(600);
            }
            stock = Container::Hangar.list(self.c).await?;
            if can_depart
                && s.sells()
                && let Some(destination) = self.deliver_to_bid(&stock).await?
            {
                self.launch(destination).await?;
                return Ok(1000);
            }
        }
        if s.trading {
            self.memory.trade.reconcile_hangar(station, &stock);
        }
        if s.sells() && self.sell_stock(&stock).await? {
            stock = Container::Hangar.list(self.c).await?;
            if std::mem::take(&mut self.memory.trade.freed_slot)
                && !self.record.interrupted()
                && self.sell_stock(&stock).await?
            {
                stock = Container::Hangar.list(self.c).await?;
            }
        }
        if s.trading {
            self.w
                .desk
                .supplies(self.slot, &self.w.chart, station, &stock, None);
        }
        if s.buys() && !self.w.desk.pressure.load(Relaxed) {
            self.post_demand(&stock).await?;
        }
        self.assist().await?;
        if self.record.interrupted() {
            return Ok(500);
        }
        if !can_depart {
            self.record.idle(if self.fit.hull < 0.55 {
                "Waiting for hull repairs".to_owned()
            } else {
                format!("Recharging shields · {:.0}%", self.fit.shield * 100.)
            });
            return Ok(2300);
        }
        if let Some(wait) = Box::pin(self.agent_work()).await? {
            self.memory.work.next_station = 0;
            return Ok(wait);
        }
        self.assign_trip(&stock);
        if s.ai {
            self.apply_plan();
        }
        // The withdrawal interval also applies to any change of assignment.
        if self.memory.work.stay_safe_until > now()
            && matches!(
                self.duty(),
                Career::Hunter | Career::Scout | Career::Salvager
            )
        {
            self.memory.work.duty = alternate_trip(
                self.career,
                s,
                s.mining && self.fit.miner.is_some(),
                false,
                true,
                false,
                false,
            );
        }
        if self.duty() == Career::Scout && now() < self.memory.work.watch_loss_until {
            let (mine, hunt) = available_jobs(
                s,
                &self.fit,
                rookie,
                self.memory.work.stay_safe_until > now(),
            );
            self.memory.work.duty =
                alternate_trip(Career::Scout, s, mine, hunt, false, true, false);
        }
        let courier = matches!(self.duty(), Career::Hauler | Career::Trader);
        let mut dest = self.pickup();
        if dest.is_none()
            && self.cash() > 1000.
            && self.duty() == Career::Miner
            && self.career == Career::Miner
            && self.memory.factory.mining_system().is_none()
            && s.sells()
        {
            dest = self.home();
        }
        let commercial = matches!(self.career, Career::Trader | Career::Hauler);
        // A filled remote order is already in pickup(). Do not send an
        // empty merchant back across several systems after every trip.
        if dest.is_none() && courier && s.hauling && !commercial {
            dest = self.home();
        }
        if dest.is_none() {
            dest = self.goal();
        }
        // A closed route or a region with no permissible posts must not
        // leave a scout repeatedly searching for the same unreachable watch.
        if dest.is_none() && self.duty() == Career::Scout && s.pvp {
            self.memory.work.next_watch = now() + 12 * 60;
            let (mine, hunt) = available_jobs(
                s,
                &self.fit,
                rookie,
                self.memory.work.stay_safe_until > now(),
            );
            if let Some(work) = alternate_trip(Career::Scout, s, mine, hunt, false, true, false) {
                self.memory.work.duty = Some(work);
                dest = self.goal();
            }
        }
        if let Some(dest) = dest {
            if !matches!(dest.place, Place::Station(_))
                && matches!(
                    self.duty(),
                    Career::Hunter | Career::Scout | Career::Salvager
                )
                && !ready_to_fight(rookie, &self.fit)
            {
                if s.mining && self.fit.miner.is_some() {
                    self.memory.work.duty = Some(Career::Miner);
                    if let Some(safe) = self.choose_belt(false, self.memory.work.turn) {
                        self.record.event("Earning repair money on a mining trip");
                        self.launch(safe).await?;
                        return Ok(1000);
                    }
                }
                self.record.idle("Waiting for shields or repairs");
                self.memory.work.next_station = now() + 50;
                self.refresh_fit().await?;
                return Ok(2300);
            }
            self.launch(dest).await?;
            return Ok(1000);
        }
        if commercial && courier && !self.memory.work.equipment.checking_delivery() {
            let (mine, hunt) = available_jobs(
                s,
                &self.fit,
                rookie,
                self.memory.work.stay_safe_until > now(),
            );
            let hunt = hunt && now() >= self.memory.work.next_side_patrol;
            let unsold = self.unsold_materials(&stock);
            let watch = self.market_state();
            let turn = self.memory.work.turn;
            // Only after the live listing check, local sales, deliveries,
            // fittings and the ordinary wait for an incoming order.
            let quiet_visit = unchanged && previous == Some(watch);
            let mut delay = market_delay(self.slot, turn, hunt || mine && !unsold);
            if quiet_visit
                && (mine || hunt)
                && self.memory.work.duty.is_none()
                && !self.record.interrupted()
                && !self.memory.end_shift
                && !self.w.desk.pressure.load(Relaxed)
            {
                let buyer = mine && self.supply_local_buyer();
                if let Some(first) = earning_job(self.career, turn, mine, hunt, unsold, buyer) {
                    let alternative = earning_job(
                        self.career,
                        turn,
                        mine && first != Career::Miner,
                        hunt && first != Career::Hunter,
                        unsold,
                        buyer,
                    );
                    for job in [Some(first), alternative].into_iter().flatten() {
                        self.memory.work.duty = Some(job);
                        if let Some(dest) = self.goal() {
                            self.memory.work.earning_trip = true;
                            self.launch(dest).await?;
                            return Ok(1000);
                        }
                        self.memory.work.duty = None;
                    }
                }
                delay = market_delay(self.slot, turn, false);
            }
            self.memory.work.market_wait = Some(watch);
            self.memory.work.next_station = now() + delay;
        }
        if courier && s.trading {
            self.record.idle(if self.cash() > 0. {
                "Watching the regional market"
            } else {
                "Looking for a local buyer"
            });
        } else {
            self.record.idle(if s.training {
                "At station · studying"
            } else {
                "At station"
            });
        }
        Ok(2300)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    #[test]
    fn interrupted_refining_is_reconciled_across_reconnects_without_a_second_order() {
        let mut work = Work::default();
        assert!(!work.refinery.checking(77, 20));
        work.refinery.submitted(77);
        work.reconnect();
        assert!(work.refinery.checking(77, 25));
        assert!(!work.refinery.checking(77, 26));
        assert!(work.refinery.submitted);
        assert!(work.refinery.checking(77, 31));
        work.refinery.verified();
        assert!(!work.refinery.checking(77, 300));
        assert!(!work.refinery.submitted);
        work.probe_refinery(77, 320);
        assert!(work.refinery.checking(77, 321));
        assert!(!work.refinery.submitted);
        work.probe_refinery(77, 330);
        assert!(!work.refinery.checking(77, 330));
        work.probe_refinery(77, 381);
        assert!(!work.refinery.checking(78, 381));
        assert!(!work.refinery.checking(77, 385));
    }
    #[test]
    fn a_waiting_trader_wakes_for_actual_receipts_inventory_and_order_changes() {
        let check = MarketWait {
            ship: 7,
            inventory: 10,
            orders: 11,
            receipt: 22,
        };
        assert!(!check.due(Some(check), 99, 100));
        assert!(check.due(Some(check), 100, 100));
        for changed in [
            MarketWait { ship: 8, ..check },
            MarketWait {
                inventory: 11,
                ..check
            },
            MarketWait {
                orders: 12,
                ..check
            },
            MarketWait {
                receipt: 23,
                ..check
            },
        ] {
            assert!(changed.due(Some(check), 10, 100));
        }
        assert!(!check.due(None, 12, 99));
        let mut work = Work {
            market_wait: Some(check),
            ..Default::default()
        };
        work.reconnect();
        assert!(work.market_wait.is_none());
        assert!(work.fresh_fit && check.due(None, 10, work.next_station));
    }

    #[test]
    fn a_funded_trader_or_hauler_can_earn_without_displacing_a_real_haul() {
        use Career::*;
        let mut s = Settings::default();
        let mut fit = Fit {
            capacity: 120.,
            shield: 1.,
            armor: 1.,
            hull: 1.,
            miner: Some(Module::default()),
            turret: Some(Module {
                ty: 3636,
                effect: Some("targetAttack"),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (mine, hunt) = available_jobs(&s, &fit, true, false);
        assert!(mine && hunt);
        // With no customer the two roles split their initial work and rotate.
        assert_eq!(
            earning_job(Trader, 0, mine, hunt, false, false),
            Some(Hunter)
        );
        assert_eq!(
            earning_job(Hauler, 0, mine, hunt, false, false),
            Some(Miner)
        );
        assert_eq!(
            earning_job(Trader, 1, mine, hunt, false, false),
            Some(Miner)
        );
        assert_eq!(earning_job(Trader, 0, mine, hunt, false, true), Some(Miner));
        assert_eq!(
            earning_job(Hauler, 0, mine, hunt, true, false),
            Some(Hunter)
        );
        assert_eq!(earning_job(Hauler, 0, mine, false, true, false), None);
        assert_eq!(earning_job(Scout, 0, mine, hunt, true, true), None);
        assert_eq!(available_jobs(&s, &fit, true, true), (true, false));
        fit.shield = 0.72;
        assert_eq!(available_jobs(&s, &fit, true, false), (true, false));
        fit.shield = 0.1;
        assert_eq!(available_jobs(&s, &fit, true, false), (false, false));
        fit.shield = 1.;
        s.mining = false;
        assert_eq!(available_jobs(&s, &fit, true, false), (false, true));
        s.ratting = false;
        assert_eq!(available_jobs(&s, &fit, true, false), (false, false));
        assert_eq!(
            available_jobs(&Settings::default(), &Fit::default(), true, false),
            (false, false)
        );
    }
    #[test]
    fn a_thousand_new_pilots_do_not_schedule_commerce_at_the_same_instant() {
        let mut starts = std::collections::HashSet::new();
        for slot in 1..=1000 {
            if matches!(
                Career::choose(&Settings::default(), slot),
                Career::Trader | Career::Hauler
            ) {
                let ready = market_delay(slot, 0, true);
                let quiet = market_delay(slot, 0, false);
                assert!((16..=64).contains(&ready));
                assert!((85..=145).contains(&quiet));
                starts.insert(ready);
            }
        }
        assert!(starts.len() > 40);
    }
    #[test]
    fn interrupted_unload_counts_only_units_removed_of_each_type() {
        let stack = |id, ty, quantity| Item {
            id,
            ty,
            quantity,
            flag: 5,
            packaged: true,
        };
        let cargo = [
            stack(1, 34, 200),
            stack(2, 34, 500),
            stack(3, 35, 42),
            stack(4, 36, 10),
        ];
        let left = [
            stack(2, 34, 100),
            stack(5, 34, 200),
            stack(4, 36, 10),
            stack(6, 37, 40),
        ];
        assert_eq!(
            transferred(&cargo, &left).collect::<Vec<_>>(),
            vec![(34, 400), (35, 42)]
        );
        assert!(transferred(&cargo, &cargo).next().is_none());
    }
    #[test]
    fn rookie_can_mine_for_repairs_before_it_is_safe_to_fight_again() {
        let mut fit = Fit {
            hull: 1.,
            armor: 1.,
            shield: 1.,
            ..Default::default()
        };
        assert!(ready_to_fight(true, &fit) && ready_to_work(true, &fit));
        fit.shield = 0.70;
        assert!(!ready_to_fight(true, &fit) && ready_to_work(true, &fit));
        fit.armor = 0.48;
        assert!(!ready_to_work(true, &fit));
        fit.shield = 0.92;
        assert!(ready_to_work(true, &fit));
        assert!(!ready_to_fight(true, &fit));
        fit.hull = 0.40;
        assert!(!ready_to_work(true, &fit));
        assert!(!ready_to_fight(false, &fit));
    }
    #[test]
    fn a_damaged_ship_can_move_to_a_local_repair_yard_only_after_recharge() {
        let yards = HashSet::from([11, 50]);
        let mut fit = Fit {
            ty: 601,
            hull: 0.32,
            shield: 0.45,
            damaged: true,
            ..Default::default()
        };
        assert_eq!(repair_hop(10, &[10, 11], &yards, &fit), None);
        fit.shield = 1.;
        assert!(!ready_to_work(true, &fit));
        assert_eq!(repair_hop(10, &[10, 11], &yards, &fit), Some(11));
        assert_eq!(repair_hop(10, &[10, 12], &yards, &fit), None);
        assert_eq!(repair_hop(11, &[11, 50], &yards, &fit), None);
        fit.ty = 670;
        assert_eq!(repair_hop(10, &[10, 11], &yards, &fit), None);
    }
    #[test]
    fn losing_a_fit_keeps_the_original_career_but_allows_other_legal_work() {
        use Career::*;
        let mut s = Settings::default();
        assert_eq!(
            alternate_trip(Hunter, &s, true, false, false, false, false),
            Some(Miner)
        );
        assert_eq!(
            alternate_trip(Miner, &s, false, true, false, false, false),
            Some(Hunter)
        );
        assert_eq!(
            alternate_trip(Salvager, &s, true, false, false, false, false),
            None
        );
        s.looting = false;
        assert_eq!(
            alternate_trip(Salvager, &s, true, false, false, false, false),
            Some(Miner)
        );
        assert_eq!(
            alternate_trip(Hunter, &s, false, false, true, true, false),
            Some(Hauler)
        );
        s.hauling = false;
        assert_eq!(
            alternate_trip(Hunter, &s, false, false, true, true, false),
            Some(Trader)
        );
        s.trading = false;
        assert_eq!(
            alternate_trip(Hunter, &s, false, false, true, true, false),
            Some(Student)
        );
        assert_eq!(
            alternate_trip(Hunter, &s, true, true, false, false, false),
            None
        );
    }
}

//! Station production for ordinary characters. Estimates come only from
//! public type data. Every purchase, transfer, quote, job and resulting
//! product is reconciled through the current character's client.
mod capital;
mod consignments;
mod demand;
mod mining;
mod shipyard;
pub(crate) use demand::ShipDemand;
mod orders;
mod suppliers;
pub(crate) use suppliers::Suppliers;
mod planning;
mod recovery;
mod sourcing;
use crate::{
    catalog::Catalog,
    inventory::{self, Container, Fit, Item, units, used},
    market::{Offer, book::Order as Listing},
    overview::Factory,
    pilot::Pilot,
    settings::{Settings, now},
    wire::Arg::*,
};
use anyhow::Result;
use crucysian_storage::manufacturing::{Blueprint, Counts, Levels, Quote};
use orders::Order;
use planning::Plan;
pub(crate) use planning::cost_anchors;
use sourcing::Collection;

// Keep a repair and transport reserve after the complete batch cost.
const RESERVE: f64 = 4_000.;

// A factory check holds other travel until review_jobs has reconciled the
// pilot's orders. A pilot who cannot run that check must never take the hold.
fn can_review(settings: &Settings, fit: &Fit) -> bool {
    settings.manufacturing && fit.skills.get(&3380).is_some_and(|&level| level >= 1)
}

#[cfg(test)]
pub(crate) fn verify_starter_prices(chart: &Catalog) {
    let apprentice = Levels(Counts::from([(3380, 1)]));
    // Validate the affordable ammunition alternatives and support modules
    // against the installed recipes, including real Industry requirements.
    for (bp, product) in [
        (883, 182),
        (1135, 220),
        (1157, 242),
        (1032, 399),
        (1072, 439),
    ] {
        let q = chart
            .industry
            .plan(Blueprint::original(bp), 1, &apprentice, &Counts::new(), 0)
            .unwrap();
        assert_eq!(q.product, product);
        assert!(q.units > 0 && chart.types[&bp].market && chart.types[&product].market);
        assert!(planning::input_value(chart, &q.consume).unwrap() > 0.);
    }
    for bp in crate::social::yards::DESTROYERS {
        let q = chart
            .industry
            .plan(Blueprint::original(bp), 1, &apprentice, &Counts::new(), 0)
            .unwrap();
        assert_eq!(chart.types[&q.product].group, 420);
        assert_eq!(q.units, 1);
        assert!(q.consume.contains_key(&40));
        let cost = planning::input_value(chart, &q.consume).unwrap() + q.cost_minor as f64 / 100.;
        assert!(chart.types[&bp].market && chart.types[&q.product].fair >= cost);
        eprintln!(
            "{} cost {cost}, inputs {:?}",
            chart.name(q.product),
            q.consume
        );
    }
    for &bp in planning::FRIGATES {
        let q = chart
            .industry
            .plan(Blueprint::original(bp), 1, &apprentice, &Counts::new(), 0)
            .unwrap();
        let materials = planning::input_value(chart, &q.consume).unwrap();
        let book = &chart.types[&bp];
        let hull = &chart.types[&q.product];
        let total = book.fair * 1.15 + materials + q.cost_minor as f64 / 100. + RESERVE;
        assert!(book.market && hull.market && hull.category == 6 && total < 500_000.);
        assert_eq!(q.units, 1);
        assert!(q.missing.contains_key(&37));
        eprintln!(
            "{}: {:.2} ISK base inputs, {:.2} ISK including print allowance, fee and reserve, needs {:?}",
            hull.name, materials, total, q.missing
        );
    }
}

#[derive(Default)]
pub(crate) struct Workshop {
    capital: Option<capital::Startup>,
    yard: Option<shipyard::Project>,
    next_bid: u64,
    run: Option<mining::Run>,
    recovery: Option<recovery::Recovery>,
    recovery_after: u64,
    scout: Option<i64>,
    next_scout: u64,
    plan: Option<Plan>,
    job: Option<Order>,
    // A delivery receipt is the authority for prioritising a new batch.
    // An order that has left the hangar ceases to qualify.
    consignments: Vec<Order>,
    next_consign: u64,
    next_history: u64,
    // Completed orders are only leads after a cold start. Consult each
    // station's actual inventory before reserving a ship or offering it.
    history: Option<Vec<Order>>,
    refit: Option<Order>,
    next_bill: Counts,
    staged: bool,
    pickup: Option<Collection>,
    materials: Vec<(i64, Counts)>,
    scan_after: u64,
    catalogued: bool,
    check_jobs: bool,
    next: u64,
    next_search: u64,
    turn: usize,
    last_delivery: i64,
    next_interest: u64,
    basis: Option<BatchCost>,
}
#[derive(Clone, Copy)]
struct BatchCost {
    station: i64,
    blueprint: i64,
    product: i64,
    units: i64,
    fee: i64,
    cost: i128,
    job: Option<i64>,
}
impl BatchCost {
    fn matches(self, order: Order) -> bool {
        self.job.is_none_or(|id| id == order.id)
            && self.station == order.station
            && self.blueprint == order.blueprint
            && self.product == order.product
            && self.units == order.units
            && self.fee == order.fee
    }
    fn recover(chart: &Catalog, order: Order) -> Self {
        // A station can still be building when the owner restarts. Recover
        // a raw-material floor from the print, never from the current bid.
        let bill = chart
            .industry
            .recipes
            .get(&order.blueprint)
            .filter(|r| r.product == order.product && r.portion > 0 && order.units % r.portion == 0)
            .and_then(|r| {
                chart
                    .industry
                    .plan(
                        Blueprint::original(order.blueprint),
                        order.units / r.portion,
                        &Levels::default(),
                        &Counts::new(),
                        0,
                    )
                    .ok()
            })
            .and_then(|q| planning::input_value(chart, &q.consume));
        let charge = i128::from(order.fee);
        let cost = bill
            .map(|v| charge + (100. * v).ceil() as i128)
            .unwrap_or_else(|| {
                chart
                    .types
                    .get(&order.product)
                    .map_or(charge, |k| {
                        (k.fair * order.units as f64 * 100.).ceil() as i128
                    })
                    .max(charge)
            });
        Self {
            station: order.station,
            blueprint: order.blueprint,
            product: order.product,
            units: order.units,
            fee: order.fee,
            cost,
            job: Some(order.id),
        }
    }
}
impl Workshop {
    pub(crate) fn for_sale(&self, station: i64, item: &Item) -> bool {
        self.consignments
            .iter()
            .any(|j| j.matches_output(station, item))
    }
    pub(crate) fn reconcile_outputs(&mut self, station: i64, stock: &[Item]) {
        self.consignments
            .retain(|j| j.station != station || stock.iter().any(|i| j.matches_output(station, i)));
        self.refit = self
            .refit
            .filter(|j| j.station != station || stock.iter().any(|i| j.matches_hull(station, i)));
    }
    fn take_recovered(&mut self, station: i64, stock: &[Item]) -> Vec<Order> {
        let Some(history) = &mut self.history else {
            return Vec::new();
        };
        // Discard misses as well. A later purchase or a returned order
        // must never replay a delivery into the pilot's inventory costs.
        history
            .extract_if(.., |j| j.station == station)
            .filter(|j| stock.iter().any(|i| j.matches_output(station, i)))
            .collect()
    }
    pub(crate) fn earning(&self) -> bool {
        self.job.is_some() || self.last_delivery > 0
    }
    pub(crate) fn reconnect(&mut self, settings: &Settings, fit: &Fit) {
        self.run = None;
        self.scout = None;
        self.check_jobs = can_review(settings, fit);
        self.catalogued = false;
        self.next = 0;
        self.next_search = 0;
        self.pickup = None;
        self.scan_after = 0;
        self.materials.clear();
    }
    pub(crate) fn reserve(&self, station: i64, ty: i64) -> bool {
        self.warehouse(ty) || self.production_input(station, ty)
    }
    /// A print needing one unit of Isogen should not tie up hundreds of
    /// units in this hangar. Protect two complete batches, never sell the
    /// load being collected and wait for any outstanding job reconciliation.
    pub(crate) fn buffer_for_sale(&self, ty: i64) -> Option<i64> {
        if !matches!(ty, 36 | 37)
            || self.check_jobs
            || self.pickup.is_some()
            || self.recovery.is_some()
            || self.warehouse(ty)
        {
            return None;
        }
        let bill = self.next_bill.get(&ty).copied().unwrap_or(0);
        let planned = self
            .plan
            .as_ref()
            .and_then(|p| p.inputs.get(&ty))
            .copied()
            .unwrap_or(0);
        let need = bill.max(planned);
        (need > 0).then(|| need.saturating_mul(2))
    }
    pub(crate) fn production_input(&self, station: i64, ty: i64) -> bool {
        self.next_bill.contains_key(&ty)
            || self
                .plan
                .as_ref()
                .is_some_and(|p| p.blueprint == ty || p.inputs.contains_key(&ty))
            || self.pickup.is_some_and(|p| p.from == station && p.ty == ty)
    }
    fn available(&self, station: i64, ty: i64) -> i64 {
        self.materials
            .iter()
            .filter(|(at, _)| *at != station)
            .filter_map(|(_, stock)| stock.get(&ty).copied())
            .fold(0, i64::saturating_add)
    }
    pub(crate) fn update(&self, row: &mut crate::overview::Row, at: u64) {
        if row.factory.as_ref().is_some_and(|f| f.supply_run) && self.run_at(at).is_none() {
            row.factory = None;
        }
        if let Some(job) = self.job
            && let Some(f) = row
                .factory
                .as_mut()
                .filter(|f| f.job == job.id && f.phase != "Blocked")
        {
            let phase = job.phase(at);
            if f.phase != phase {
                f.phase = phase;
                f.detail = job_detail(phase).into();
            }
        }
    }
    pub(crate) fn ready_at(&self, at: u64) -> Option<i64> {
        self.job
            .filter(|j| at >= j.ends && self.next <= at)
            .map(|j| j.station)
    }
    // A course to another school must not break an active supply trip or
    // make a pilot leave the factory with a completed order still inside.
    // An unattended long job leaves plenty of time to go to school.
    pub(crate) fn defer_school_trip(&self, at: u64) -> bool {
        self.check_jobs
            || self.job.is_some_and(|j| j.ends <= at.saturating_add(300))
            || self.plan.as_ref().is_some_and(|p| p.expires > at)
            || self.recovery.is_some()
            || self.mining_system().is_some()
            || self.pickup.is_some()
    }
}
fn job_detail(phase: &str) -> &'static str {
    match phase {
        "Queued" => "The line is reserved. Production starts when the previous job finishes.",
        "Ready" => "The batch is complete. Returning to the factory for delivery.",
        "Delivered" => "Output verified in the personal hangar.",
        _ => "The station is building this order. The pilot can work elsewhere.",
    }
}
fn count_stock(stock: &[Item]) -> Counts {
    let mut counts = Counts::new();
    for i in stock
        .iter()
        .filter(|i| i.flag == 4 && i.packaged && i.quantity > 0)
    {
        *counts.entry(i.ty).or_default() += i.quantity;
    }
    counts
}

impl Pilot<'_> {
    fn production_cash(&self) -> f64 {
        let cash = self.cash();
        self.available_cash(cash.min(self.c.sight.wallet.unwrap_or(cash)))
    }
    fn report_factory(
        &self,
        station: i64,
        product: i64,
        units: i64,
        phase: &'static str,
        detail: String,
    ) {
        let report = self.factory_report(station, product, units, phase, detail);
        self.record.row().factory = Some(report);
    }
    fn factory_report(
        &self,
        station: i64,
        product: i64,
        units: i64,
        phase: &'static str,
        detail: String,
    ) -> Factory {
        let chart = &self.w.chart;
        Factory {
            phase,
            product: chart.name(product).to_owned(),
            station: chart
                .station_names
                .get(&station)
                .cloned()
                .unwrap_or_else(|| format!("Station {station}")),
            units: units.max(0) as u64,
            detail,
            ..Default::default()
        }
    }
    fn show_job(&self, j: Order) {
        let phase = j.phase(now());
        let chart = &self.w.chart;
        self.record.row().factory = Some(Factory {
            supply_run: false,
            phase,
            product: chart.name(j.product).to_owned(),
            station: chart
                .station_names
                .get(&j.station)
                .cloned()
                .unwrap_or_else(|| format!("Station {}", j.station)),
            job: j.id,
            units: j.units as u64,
            fee_minor: j.fee,
            begins: j.begins,
            ends: j.ends,
            detail: job_detail(phase).into(),
        });
    }
    fn factory_notice(&self, phase: &'static str, detail: impl Into<String>) {
        if let Some(f) = self.record.row().factory.as_mut() {
            f.supply_run = false;
            f.phase = phase;
            f.detail = detail.into();
        }
    }
    fn route_output(&mut self, done: Order, stock: &[Item], basis: i128, restored: bool) {
        let Some(kind) = self.w.chart.types.get(&done.product) else {
            return;
        };
        let ship = kind.category == 6;
        let sellable = self.w.settings.sells() && kind.market && !kind.civilian();
        let intact = stock.iter().any(|i| done.matches_output(done.station, i));
        if ship {
            if !intact || done.units != 1 {
                return;
            }
            let have_upgrade = self.memory.factory.refit.is_some()
                || stock.iter().any(|i| {
                    !i.packaged && i.flag == 4 && i.quantity > 0 && self.production_hull(i.ty)
                });
            let commissioned = self
                .memory
                .factory
                .commissioned_output(&self.w.chart, done.product);
            if !commissioned
                && (!sellable || !have_upgrade)
                && self.keep_delivery(done.product, stock)
            {
                self.memory.factory.refit = Some(done);
                self.record.event(format!(
                    "Keeping {} for a refit",
                    self.w.chart.name(done.product)
                ));
                // A personal upgrade is not inventory awaiting a buyer.
                return;
            }
            if !sellable {
                return;
            }
        }
        self.memory
            .trade
            .produced(done.station, done.product, done.units, basis);
        if sellable && intact {
            self.memory.factory.consignments.push(done);
            if restored {
                self.record.event(format!(
                    "Found unsold {} from order #{}",
                    self.w.chart.name(done.product),
                    done.id
                ));
            } else if ship {
                self.record.event(format!(
                    "Offering a newly built {} for sale",
                    self.w.chart.name(done.product)
                ));
            }
        }
    }
    pub(crate) fn recover_outputs(&mut self, station: i64, stock: &[Item]) {
        for done in self.memory.factory.take_recovered(station, stock) {
            let cost = BatchCost::recover(&self.w.chart, done).cost;
            self.route_output(done, stock, cost, true);
        }
    }
    async fn remember_order(&mut self, stock: &[Item]) -> Result<bool> {
        let open = orders::read(self.c, false).await?;
        let mut delivery = None;
        let memory = &mut self.memory.factory;
        let was = memory.job;
        let pending = open.into_iter().min_by_key(|j| (j.ends, j.id));
        if let Some(old) = was
            && pending.is_none_or(|j| j.id != old.id)
        {
            let recent = orders::read(self.c, true).await?;
            if let Some(done) = recent.into_iter().find(|j| j.id == old.id)
                && done.status == crucysian_storage::manufacturing::DELIVERED
            {
                if self.c.session.station != old.station || !done.receipt(old, stock) {
                    memory.next = now() + 60;
                    memory.check_jobs = true;
                    self.factory_notice(
                        "Blocked",
                        "Order closed. Waiting to verify the output stack in its hangar.",
                    );
                    return Ok(false);
                }
                if memory.last_delivery != done.id {
                    memory.last_delivery = done.id;
                    let basis = memory
                        .basis
                        .take()
                        .filter(|b| b.matches(done))
                        .unwrap_or_else(|| BatchCost::recover(&self.w.chart, done))
                        .cost;
                    delivery = Some((done, basis));
                    {
                        let mut row = self.record.row();
                        row.jobs_delivered += 1;
                        row.built_units += done.units as u64;
                    }
                    self.record.event(format!(
                        "Factory delivered {} × {} · order #{}",
                        done.units,
                        self.w.chart.name(done.product),
                        done.id
                    ));
                }
                memory.next_search = 0;
                memory.run = None;
                memory.recovery = None;
                memory.pickup = None;
                memory.next_bill.clear();
                memory.staged = false;
                self.show_job(done);
            } else {
                self.factory_notice(
                    "Blocked",
                    "This order is no longer active. Checking the blueprint again.",
                );
                self.memory.factory.basis = None;
            }
            self.memory.factory.catalogued = false;
        }
        if let Some((done, basis)) = delivery {
            self.route_output(done, stock, basis, false);
        }
        let memory = &mut self.memory.factory;
        if was.map(|j| j.id) != pending.map(|j| j.id) {
            memory.staged = false;
            memory.next_bill.clear();
        }
        memory.job = pending;
        memory.basis = pending.map(|j| {
            let mut b = memory
                .basis
                .filter(|v| v.matches(j))
                .unwrap_or_else(|| BatchCost::recover(&self.w.chart, j));
            b.job = Some(j.id);
            b
        });
        memory.check_jobs = false;
        memory.next = 0;
        if let Some(job) = pending {
            memory.plan = None;
            memory.pickup = None;
            self.show_job(job);
        }
        Ok(true)
    }
    async fn start_job(&mut self, print: Item, runs: i64, quote: &Quote) -> Result<bool> {
        let Some(request) = orders::Request::choose(self.c, print, runs).await? else {
            self.factory_notice("Blocked", "No public manufacturing line here.");
            return Ok(false);
        };
        self.record.activity("Checking the factory quote");
        let Some(fee) = request.quote(self.c, quote).await? else {
            self.factory_notice(
                "Blocked",
                "The line, cost or material requirements changed. Rechecking before spending.",
            );
            return Ok(false);
        };
        self.factory_notice("Quoted", "Confirmed materials and station charges.");
        if let Some(f) = self.record.row().factory.as_mut() {
            f.fee_minor = fee;
        }
        if self.record.interrupted()
            || self.memory.end_shift
            || self.production_cash() < RESERVE + fee as f64 / 100.
        {
            return Ok(false);
        }
        let station = self.c.session.station;
        // Mark the reply as uncertain *before* sending a mutating call.
        self.memory.factory.check_jobs = true;
        self.memory.factory.next = now() + 12;
        let value = planning::input_value(&self.w.chart, &quote.consume).unwrap_or(0.);
        let inputs = self
            .memory
            .trade
            .build_cost(station, &quote.consume)
            .max((value * 100.).ceil() as i128);
        self.memory.factory.basis = Some(BatchCost {
            station,
            blueprint: print.ty,
            product: quote.product,
            units: quote.units,
            fee,
            cost: inputs + i128::from(fee),
            job: None,
        });
        request.install(self.c, fee).await?;
        if self.remember_order(&[]).await?
            && let Some(job) = self.memory.factory.job
        {
            self.record.event(format!(
                "Installed {} × {} · {:.2} ISK · order #{}",
                job.units,
                self.w.chart.name(job.product),
                job.fee as f64 / 100.,
                job.id
            ));
        }
        inventory::wallet(self.c, self.record).await?;
        Ok(true)
    }
    /// Keep the line supplied during a long job. Stage one run only, using
    /// the same purchases and physical freight as the first one. The next
    /// installation still needs a fresh check of demand, cash and skills.
    async fn stage_inputs(&mut self, job: Order, stock: &[Item], can_depart: bool) -> Result<bool> {
        if !planning::FRIGATES.contains(&job.blueprint)
            || !self.w.settings.sells()
            || self.memory.factory.staged
            || job.ends <= now() + 300
            || self.memory.trade.supplying(job.product)
                && !self.memory.trade.can_restock(job.product)
        {
            return Ok(false);
        }
        if let Some(order) = self.memory.factory.recovery {
            return self.reclaim(order, stock, can_depart).await;
        }
        if self.memory.factory.pickup.is_some() {
            return self.collect_for_factory(stock, can_depart).await;
        }
        if self.memory.factory.mining_system().is_some() {
            self.memory
                .factory
                .delivered_ore(self.c.session.station, stock);
            return Ok(false);
        }
        if self.c.session.station != job.station {
            return self.visit_workshop(job.station, can_depart).await;
        }
        self.memory.factory.next = now() + 90;
        let Ok(q) = self.w.chart.industry.plan(
            Blueprint::original(job.blueprint),
            1,
            &self.industry_levels(),
            &count_stock(stock),
            0,
        ) else {
            return Ok(false);
        };
        if self.production_cash() < RESERVE + q.cost_minor as f64 / 100. {
            // Stop returning to an unaffordable job until delivery.
            self.memory.factory.next = job.ends;
            return Ok(false);
        }
        self.memory.factory.next_bill = q.consume.clone();
        if q.missing.is_empty() {
            self.memory.factory.staged = true;
            self.record.event(format!(
                "Materials ready for the next {}",
                self.w.chart.name(job.product)
            ));
            return Ok(false);
        }
        self.mineral_stores(stock).await?;
        self.source_inputs(&q, stock, can_depart).await
    }
    async fn active_order(&mut self, job: Order, stock: &[Item], can_depart: bool) -> Result<bool> {
        if job.ends > now() {
            let working = self.stage_inputs(job, stock, can_depart).await?;
            self.show_job(job);
            if self.memory.factory.staged {
                self.factory_notice(
                    job.phase(now()),
                    "The next batch of minerals is already in the factory hangar.",
                );
            }
            self.memory.factory.next = self.memory.factory.next.min(job.ends);
            return Ok(working);
        }
        if job.station != self.c.session.station {
            return self.visit_workshop(job.station, can_depart).await;
        }
        self.memory.factory.next = now() + 15;
        self.record.activity("Collecting the finished batch");
        self.memory.factory.check_jobs = true;
        orders::deliver(self.c, job).await?;
        let stock = Container::Hangar.list(self.c).await?;
        self.remember_order(&stock).await?;
        Ok(true)
    }
    async fn review_jobs(&mut self, stock: &[Item], at: u64) -> Result<bool> {
        if !can_review(&self.w.settings, &self.fit)
            || self.memory.end_shift
            || self.record.interrupted()
        {
            return Ok(false);
        }
        if self.memory.factory.next <= at
            && self.w.settings.sells()
            && self.memory.factory.history.is_none()
        {
            self.memory.factory.next = at + 45;
            // GetJobs2 returns newest first. Only read the history once
            // per process, never once per trip or network reconnect.
            let recent = orders::read(self.c, true).await?;
            self.memory.factory.history = Some(
                recent
                    .into_iter()
                    .filter(|j| {
                        j.status == crucysian_storage::manufacturing::DELIVERED
                            && self.w.chart.types.get(&j.product).is_some_and(|k| {
                                k.market && !k.civilian() && (k.category != 6 || j.units == 1)
                            })
                    })
                    .take(32)
                    .collect(),
            );
            self.memory.factory.next = 0;
        }
        self.recover_outputs(self.c.session.station, stock);
        if self.memory.factory.next > at {
            return Ok(false);
        }
        if self.memory.factory.check_jobs {
            self.memory.factory.next = at + 45;
            return self.remember_order(stock).await;
        }
        Ok(true)
    }
    /// Inspect pending work once on reconnect. Collect here before an
    /// outfitter, school or trade offer can send us to another station.
    /// This pass never installs a new job or undocks the ship.
    pub(crate) async fn collect_here(&mut self, stock: &[Item]) -> Result<bool> {
        let at = now();
        if !self.review_jobs(stock, at).await? {
            return Ok(false);
        }
        if let Some(job) = self.memory.factory.job
            && job.station == self.c.session.station
            && job.ends <= at
            && !self.record.interrupted()
        {
            return self.active_order(job, stock, false).await;
        }
        Ok(false)
    }
    /// True means the stock changed or the pilot departed. Never sell from
    /// the pre-transaction snapshot or issue two undocks on the same turn.
    pub(crate) async fn factory_step(&mut self, stock: &[Item], can_depart: bool) -> Result<bool> {
        let at = now();
        if !self.review_jobs(stock, at).await? {
            return Ok(false);
        }
        if let Some(job) = self.memory.factory.job {
            return self.active_order(job, stock, can_depart).await;
        }
        Box::pin(self.sync_yard(at)).await?;
        if let Some(order) = self.memory.factory.recovery {
            return self.reclaim(order, stock, can_depart).await;
        }
        if can_depart && self.return_for_hull(at).await? {
            return Ok(true);
        }
        if let Some(shop) = self.memory.factory.scout {
            if self.c.session.station != shop {
                if !can_depart {
                    return Ok(false);
                }
                if self
                    .reachable(
                        self.w.chart.station_system.get(&shop).copied().unwrap_or(0),
                        16,
                    )
                    .is_some()
                    && self.memory.factory.next_scout > now()
                {
                    return self.visit_workshop(shop, can_depart).await;
                }
            }
            self.memory.factory.scout = None;
            self.memory.factory.next_search = 0;
        }
        let station = self.c.session.station;
        if self
            .memory
            .factory
            .plan
            .as_ref()
            .is_some_and(|p| p.expires <= at)
        {
            self.memory.factory.plan = None;
            self.memory.factory.pickup = None;
            self.memory.factory.scan_after = 0;
            self.memory.factory.catalogued = false;
            self.memory.factory.next_search = 0;
        }
        if self.memory.factory.plan.is_none() {
            // Refine this load before planning another shipment. If it is
            // only part of a portion, remember it for the next return.
            if self.memory.factory.next_search != 0
                && self.memory.factory.delivered_ore(station, stock)
            {
                return Ok(false);
            }
            if self.memory.factory.next_search > at {
                return Ok(false);
            }
            self.memory.factory.next_search = at + 150 + (self.slot % 71) as u64;
            if !self.find_plan(stock).await? {
                if let Some(order) = self.memory.factory.recovery {
                    return self.reclaim(order, stock, can_depart).await;
                }
                if let Some(shop) = self.memory.factory.scout {
                    return self.visit_workshop(shop, can_depart).await;
                }
                return Ok(false);
            }
        }
        self.memory.factory.next = at + 45;
        if self.memory.factory.pickup.is_some() {
            return self.collect_for_factory(stock, can_depart).await;
        }
        let Some(plan) = self.memory.factory.plan.clone() else {
            return Ok(false);
        };
        if !plan.locate_only
            && self.memory.factory.yard_print(at) == Some(plan.blueprint)
            && let Some(dest) = self.station(plan.origin)
            && self
                .w
                .chart
                .systems
                .get(&dest.system)
                .is_some_and(|s| s.region != self.c.session.region)
        {
            return self.visit_workshop(plan.origin, can_depart).await;
        }
        if !plan.locate_only && station != plan.station {
            return self.acquire_print(&plan, can_depart).await;
        }
        if plan.station != station {
            if plan.locate_only && plan.origin == station {
                return self.route_print(&plan, stock, can_depart).await;
            }
            return self
                .visit_workshop(
                    if plan.locate_only {
                        plan.origin
                    } else {
                        plan.station
                    },
                    can_depart,
                )
                .await;
        }
        self.memory
            .trade
            .pickups
            .retain(|p| p.station != station || !self.memory.factory.reserve(station, p.ty));
        let print = stock.iter().find(|i| i.ty == plan.blueprint && i.flag == 4);
        if print.is_none() {
            if plan.locate_only && plan.origin != station {
                return self.visit_workshop(plan.origin, can_depart).await;
            }
            if plan.locate_only {
                self.memory.factory.plan = None;
                self.memory.factory.catalogued = false;
                self.factory_notice("Blocked", "Blueprint moved. Checking personal assets.");
                return Ok(false);
            }
            return self.acquire_print(&plan, can_depart).await;
        }
        let Some(print) = print else { return Ok(false) };
        let Ok(quote) = self.w.chart.industry.plan(
            Blueprint::original(plan.blueprint),
            plan.runs,
            &self.industry_levels(),
            &count_stock(stock),
            0,
        ) else {
            self.memory.factory.plan = None;
            return Ok(false);
        };
        if self.production_cash() < RESERVE + quote.cost_minor as f64 / 100. {
            self.factory_notice(
                "Planning",
                "Earning the station fee and a reserve for the next trip.",
            );
            self.memory.factory.next = at + 180;
            return Ok(false);
        }
        if !quote.missing.is_empty() {
            return self.source_inputs(&quote, stock, can_depart).await;
        }
        self.start_job(*print, plan.runs, &quote).await
    }
}

#[cfg(test)]
mod priorities {
    use super::*;

    #[test]
    fn a_single_unit_input_cannot_ring_fence_the_entire_hangar() {
        let mut shop = Workshop::default();
        shop.next_bill.extend([(34, 3500), (36, 90), (37, 1)]);
        assert!(shop.reserve(100, 37));
        assert_eq!(shop.buffer_for_sale(37), Some(2));
        assert_eq!(shop.buffer_for_sale(36), Some(180));
        assert_eq!(shop.buffer_for_sale(34), None);
        shop.check_jobs = true;
        assert_eq!(shop.buffer_for_sale(37), None);
    }

    #[test]
    fn factory_checks_never_block_untrained_or_non_manufacturing_pilots() {
        let mut desk = Workshop::default();
        let mut settings = Settings {
            manufacturing: true,
            ..Default::default()
        };
        let mut fit = Fit::default();
        for level in [None, Some(0), Some(1), Some(4)] {
            if let Some(level) = level {
                fit.skills.insert(3380, level);
            }
            for enabled in [true, false] {
                settings.manufacturing = enabled;
                // Check a fresh login and the reset after a disconnect or loss.
                for _ in 0..2 {
                    desk.reconnect(&settings, &fit);
                    assert_eq!(
                        desk.defer_school_trip(500),
                        enabled && level.unwrap_or_default() > 0,
                        "Industry {level:?}, manufacturing {enabled}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_pilot_checks_the_factory_after_reconnect_and_before_another_school_trip() {
        let mut desk = Workshop::default();
        let at = 500;
        assert!(!desk.defer_school_trip(at));
        let settings = Settings {
            manufacturing: true,
            ..Default::default()
        };
        let mut fit = Fit::default();
        fit.skills.insert(3380, 1);
        desk.reconnect(&settings, &fit);
        assert!(desk.defer_school_trip(at));
        desk.check_jobs = false;
        desk.job = Some(Order {
            id: 6,
            station: 60001402,
            blueprint: 1,
            print: 2,
            product: 442,
            units: 1,
            fee: 100000,
            begins: 100,
            ends: 801,
            status: 0,
            output: None,
        });
        assert!(!desk.defer_school_trip(at));
        assert!(desk.defer_school_trip(501));
        assert_eq!(desk.ready_at(800), None);
        assert_eq!(desk.ready_at(801), Some(60001402));
        assert!(desk.defer_school_trip(802));
        desk.next = 810;
        assert_eq!(desk.ready_at(802), None);
        assert!(desk.defer_school_trip(802));
        desk.job = None;
        desk.last_delivery = 6;
        assert!(!desk.defer_school_trip(811));
    }

    #[test]
    fn only_a_live_supply_plan_precedes_an_elective_book_purchase() {
        let desk = Workshop {
            plan: Some(Plan {
                station: 11,
                origin: 12,
                blueprint: 946,
                product: 599,
                runs: 1,
                inputs: Counts::new(),
                budget: 200000.,
                locate_only: true,
                expires: 400,
            }),
            ..Workshop::default()
        };
        assert!(desk.defer_school_trip(399));
        assert!(!desk.defer_school_trip(400));
    }
}

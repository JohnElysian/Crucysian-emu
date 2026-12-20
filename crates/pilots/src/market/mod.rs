//! Orders travel through the same regional market as every other player.
//! Only the wallet's transaction journal can confirm a fill. Quotes, order
//! acceptance and balance changes in isolation do not count.
pub mod book;
mod demand;
mod fees;
mod loot;
mod lots;
mod mining;
mod pricing;
mod sales;
mod station;
mod supply;
use crate::{
    catalog::Kind,
    inventory::{self, Item},
    navigation::Destination,
    pilot::{Career, Pilot},
    settings::now,
    wire::{Arg::*, Client},
};
use anyhow::{Context, Result, ensure};
use book::Order;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

const MARKET: &str = "marketProxy";
const STARTER_LIMIT: f64 = 7_800.;

#[derive(Clone, Copy, Debug)]
pub struct Consignment {
    pub station: i64,
    pub ty: i64,
    pub qty: i64,
    total_cents: i128,
}
impl Consignment {
    fn take(&mut self, qty: i64) -> (i64, i128) {
        let units = qty.clamp(0, self.qty);
        let cost = proportional(self.total_cents, self.qty, units);
        self.total_cents -= cost;
        self.qty -= units;
        (units, cost)
    }
}
/// A broker fee can be a fraction of a cent per unit. Split the lot's
/// actual cost once, leaving the rounding remainder with the unsold units.
fn proportional(total: i128, available: i64, units: i64) -> i128 {
    if units <= 0 || available <= 0 {
        return 0;
    }
    let old = i128::from(available);
    let new = i128::from(units.min(available));
    total / old * new + (total % old * new + old / 2) / old
}
#[derive(Clone, Copy, Default)]
struct Basis {
    qty: i64,
    // The principal and any observed charges. A provisional entry cost for
    // a restart affects resale decisions only, never a transaction receipt.
    total_cents: i128,
    provision: i128,
}
impl Basis {
    fn resale_cost(&self) -> i128 {
        self.total_cents + self.provision
    }
    fn retain(&mut self, qty: i64) {
        let left = qty.clamp(0, self.qty);
        if left < self.qty {
            self.total_cents -= proportional(self.total_cents, self.qty, self.qty - left);
            self.provision -= proportional(self.provision, self.qty, self.qty - left);
            self.qty = left;
        }
    }
}
/// A public bid that justified buying cargo. It can vanish or change before
/// pickup, so this is only a lead, never an entitlement to a sale.
#[derive(Clone, Copy, Debug)]
struct Import {
    source: i64,
    bid: Order,
    qty: i64,
}
#[derive(Default)]
pub struct Portfolio {
    cursor: Option<i64>,
    changed: u64,
    open: Vec<Order>,
    extra_orders: usize,
    check_after: u64,
    browse_after: u64,
    inspected: VecDeque<(i64, i64, u64)>,
    bid_after: u64,
    supply_after: u64,
    early_sale_after: u64,
    list_after: u64,
    pub(crate) freed_slot: bool,
    sale_from: [usize; 2],
    freight_from: usize,
    asset_from: HashMap<i64, usize>,
    asset_sale: Option<(i64, i64)>,
    adjust_after: u64,
    pub pickups: VecDeque<Consignment>,
    pub delivery: Option<Consignment>,
    freight_bid: Option<i64>,
    supplies: Vec<Consignment>,
    import: Option<Import>,
    unloaded: Option<i64>,
    pub outfitter: Option<i64>,
    pub home: i64,
    paid: HashMap<(i64, i64), Basis>,
    sales: demand::Sales,
    loot: loot::Trace,
    fees: fees::EntryFees,
    listings: sales::Listings,
}
impl Portfolio {
    pub(crate) fn build_cost(
        &self,
        station: i64,
        inputs: &crucysian_storage::manufacturing::Counts,
    ) -> i128 {
        inputs
            .iter()
            .filter_map(|(&ty, &qty)| {
                self.paid
                    .get(&(station, ty))
                    .map(|b| proportional(b.resale_cost(), b.qty, qty))
            })
            .sum()
    }
    pub(crate) fn produced(&mut self, station: i64, ty: i64, qty: i64, cost: i128) {
        self.add_stock(station, ty, qty, cost);
        self.list_after = 0;
    }
    /// Carry the paid lot's cost into actual refinery output in proportion
    /// to its value. Rounding belongs to the last output. No second receipt,
    /// income, or sale is recorded by this internal cost transfer.
    pub(crate) fn recycled(&mut self, station: i64, item: Item, outputs: &[(i64, i64, i64)]) {
        let mut weight: i64 = outputs.iter().map(|x| x.2).sum();
        if weight <= 0 || outputs.iter().any(|&(_, n, w)| n <= 0 || w <= 0) {
            return;
        }
        let mut cost = self.sold(station, item.ty, item.quantity);
        for &(ty, qty, w) in outputs {
            let share = proportional(cost, weight, w);
            self.add_stock(station, ty, qty, share);
            weight -= w;
            cost -= share;
        }
    }
    /// One replacement batch may be in progress while the first is on
    /// sale. Unlisted goods, buy orders and a second listing stop the line.
    pub(crate) fn can_restock(&self, ty: i64) -> bool {
        let mut listed = self.open.iter().filter(|o| o.ty == ty && o.active(now()));
        let Some(ask) = listed.next() else {
            return false;
        };
        !ask.bid
            && listed.next().is_none()
            && !self.collecting_supply(&[ty])
            && self
                .paid
                .iter()
                .all(|(&(at, t), b)| t != ty || at == ask.station && b.qty <= ask.quantity)
    }
    pub(crate) fn supplying(&self, ty: i64) -> bool {
        self.open
            .iter()
            .any(|o| !o.bid && o.ty == ty && o.active(now()))
    }
    /// Hold a speculative line until the first output has actually sold or
    /// been consumed, even if the next planning visit is at another factory.
    pub(crate) fn outstanding_product(&self, ty: i64) -> bool {
        self.supplying(ty)
            || self.collecting_supply(&[ty])
            || self.paid.iter().any(|(&(_, t), b)| t == ty && b.qty > 0)
    }
    /// The last personal journal page survives a process restart. It is a
    /// lead only. The buyer still has to check the physical station assets.
    pub(crate) fn book_stations(&self, ty: i64) -> impl Iterator<Item = i64> + '_ {
        self.paid
            .iter()
            .filter_map(move |(&(station, product), hand)| {
                (ty == product && hand.qty > Self::listed(&self.open, station, ty))
                    .then_some(station)
            })
    }
    /// Only a live order at the factory can fill the next local batch
    /// without an additional collection trip.
    pub(crate) fn incoming_at(&self, station: i64, ty: i64, at: u64) -> i64 {
        self.open
            .iter()
            .filter(|o| o.bid && o.active(at) && o.station == station && o.ty == ty)
            .map(|o| o.quantity.max(0))
            .fold(0, i64::saturating_add)
    }
    pub(crate) fn free_to_refit(&self, station: i64) -> bool {
        self.delivery.is_none()
            && self.import.is_none()
            && self.supplies.is_empty()
            && self.unloaded.is_none()
            && self.pickups.iter().all(|p| p.station == station)
    }
    pub fn open_count(&self) -> usize {
        self.open.len()
    }
    pub(crate) fn latest_receipt(&self) -> i64 {
        self.cursor.unwrap_or_default()
    }
    fn add_stock(&mut self, station: i64, ty: i64, qty: i64, total_cents: i128) {
        if qty <= 0 || total_cents <= 0 {
            return;
        }
        let hand = self.paid.entry((station, ty)).or_default();
        hand.total_cents += total_cents;
        hand.qty = hand.qty.saturating_add(qty);
    }
    fn sold(&mut self, station: i64, ty: i64, qty: i64) -> i128 {
        if let Some(hand) = self.paid.get_mut(&(station, ty)) {
            // A shipment carries the planning cost of its share of the
            // lot, including any remaining allowance for its acquisition.
            let old = hand.resale_cost();
            hand.retain(hand.qty.saturating_sub(qty.max(0)));
            let released = old - hand.resale_cost();
            if hand.qty <= 0 {
                self.paid.remove(&(station, ty));
            }
            return released;
        }
        0
    }
    fn book_fill(&mut self, f: Fill, entry_fee: i64) {
        if f.buy {
            self.add_stock(f.station, f.ty, f.qty, f.cost(entry_fee));
        } else {
            self.sales.remember(f);
            self.sold(f.station, f.ty, f.qty);
        }
    }
    fn basis(&self, station: i64, ty: i64) -> f64 {
        self.paid.get(&(station, ty)).map_or(0., |hand| {
            hand.resale_cost() as f64 / hand.qty as f64 / 100.
        })
    }
    fn listed(open: &[Order], station: i64, ty: i64) -> i64 {
        open.iter()
            .filter(|o| !o.bid && o.ty == ty && o.station == station)
            .map(|o| o.quantity)
            .sum()
    }
    /// Separate market escrow from physical stock. Reprocessing a purchase
    /// would discard its cost and make its minerals look like free output.
    pub(crate) fn can_refine(&self, station: i64, ty: i64) -> bool {
        self.paid
            .get(&(station, ty))
            .is_none_or(|hand| hand.qty <= Self::listed(&self.open, station, ty))
    }
    pub fn reconcile_hangar(&mut self, station: i64, stock: &[Item]) {
        // Fitting, consuming, packaging and reprocessing also deplete stock.
        self.paid.retain(|&(at, ty), hand| {
            if at != station {
                return true;
            }
            let here = inventory::units(stock, ty);
            let listed = Self::listed(&self.open, station, ty);
            hand.retain(here.saturating_add(listed));
            hand.qty > 0
        });
    }
    pub fn awaiting(&self, ty: i64) -> bool {
        self.open.iter().any(|o| o.bid && o.ty == ty)
    }
    /// Count outstanding demand only where it can actually fill. A bid
    /// posted in another station may have no reach here. An existing local
    /// sell order means there is already stock waiting for a customer.
    fn committed_units(&self, ask: Order, at: u64, covers: impl Fn(Order) -> bool) -> i64 {
        let mut units = 0_i64;
        for &order in &self.open {
            if order.ty != ask.ty || !order.active(at) {
                continue;
            }
            if !order.bid && order.station == ask.station {
                return i64::MAX;
            }
            if order.bid && covers(order) {
                units = units.saturating_add(order.quantity);
            }
        }
        units
    }
    fn recently_inspected(&self, offer: Order, at: u64) -> bool {
        self.inspected
            .iter()
            .any(|&(id, price, until)| id == offer.id && price == offer.cents && until > at)
    }
    fn inspected(&mut self, offer: Order, at: u64) {
        // Give the next offers a turn even if the two newest remain too
        // expensive. This short backoff applies to this pilot only.
        if self.inspected.len() >= 12 {
            self.inspected.pop_front();
        }
        self.inspected.push_back((offer.id, offer.cents, at + 45));
    }
    pub fn has_order(&self, id: i64) -> bool {
        self.open.iter().any(|o| o.id == id)
    }
    pub fn arrived(&mut self) {
        self.list_after = 0;
        self.bid_after = 0;
        self.unloaded = None;
    }
    /// Move cost only for the quantity actually observed entering the hold.
    /// Several fitting supplies can travel together with different costs.
    pub fn move_supply(&mut self, station: i64, dest: i64, ty: i64, loaded_qty: i64) {
        if loaded_qty <= 0 || station <= 0 || dest <= 0 || station == dest {
            return;
        }
        let mut cost = self.sold(station, ty, loaded_qty);
        if let Some(pickup) = self
            .pickups
            .iter_mut()
            .find(|p| p.station == station && p.ty == ty)
        {
            let (_, from_pickup) = pickup.take(loaded_qty);
            if cost == 0 {
                cost = from_pickup;
            }
        }
        self.pickups.retain(|p| p.qty > 0);
        self.supplies.push(Consignment {
            station: dest,
            ty,
            qty: loaded_qty,
            total_cents: cost,
        });
    }
    /// Partial unloads and unrelated cargo are common. Book only the units
    /// known to have left this hold, at the actual station of arrival.
    pub fn received_units(&mut self, station: i64, ty: i64, mut qty: i64) {
        if station <= 0 || qty <= 0 {
            return;
        }
        for i in 0..self.supplies.len() {
            if self.supplies[i].ty == ty && qty > 0 {
                let (moved, cost) = self.supplies[i].take(qty);
                qty -= moved;
                self.add_stock(station, ty, moved, cost);
            }
        }
        self.supplies.retain(|p| p.qty > 0);
        if let Some(mut job) = self.delivery.filter(|p| p.ty == ty && qty > 0) {
            let (moved, cost) = job.take(qty);
            self.delivery = (job.qty > 0).then_some(job);
            self.unloaded = Some(ty);
            self.add_stock(station, ty, moved, cost);
        }
    }
    pub fn reconnect(&mut self) {
        self.check_after = 0;
        self.changed = 0;
        self.list_after = 0;
    }
    fn update_allowance(&mut self, skills: &HashMap<i64, i64>) {
        // Trade, Retail, Wholesale and Tycoon. Read completed levels from
        // this pilot's fit. A book in cargo or a queued skill grants none.
        self.extra_orders = [(3443, 4), (3444, 8), (16596, 16), (18580, 32)]
            .into_iter()
            .map(|(ty, per_level)| {
                let level = skills.get(&ty).copied().unwrap_or(0);
                if (1..=5).contains(&level) {
                    level as usize * per_level
                } else {
                    0
                }
            })
            .sum();
    }
    fn orders_left(&self) -> bool {
        self.open.len() < 5 + self.extra_orders
    }
    fn can_bid(&self, cash: f64) -> bool {
        self.orders_left() && self.within_bid_limit(cash)
    }
    fn within_bid_limit(&self, cash: f64) -> bool {
        cash >= STARTER_LIMIT || !self.open.iter().any(|o| o.bid)
    }
    pub fn queue(&mut self, item: Consignment) {
        if let Some(old) = self
            .pickups
            .iter_mut()
            .find(|c| c.station == item.station && c.ty == item.ty)
        {
            old.qty = old.qty.saturating_add(item.qty);
            old.total_cents += item.total_cents;
        } else if self.pickups.len() < 24 {
            self.pickups.push_back(item);
        }
    }
}

#[derive(Default, Debug, Copy, Clone)]
struct Fill {
    id: i64,
    time: u64,
    ty: i64,
    buy: bool,
    qty: i64,
    price: f64,
    client: i64,
    station: i64,
}
impl Fill {
    fn cost(self, fee: i64) -> i128 {
        i128::from(self.qty) * i128::from(cents(self.price)) + i128::from(fee)
    }
}
const TRANSACTIONS_PER_PAGE: usize = 25;
fn previous_page(rows: &[Fill], cursor: i64) -> Option<i64> {
    let oldest = rows.last()?.id;
    (rows.len() == TRANSACTIONS_PER_PAGE && oldest > cursor).then_some(oldest)
}
async fn journal(c: &mut Client, before: Option<i64>) -> Result<Vec<Fill>> {
    let mut filters = vec![Nil; 7];
    let method = if let Some(id) = before {
        filters.insert(0, I(id));
        "CharGetTransactions"
    } else {
        "CharGetNewTransactions"
    };
    let response = c.service(MARKET, method, filters).await?;
    let rows = response
        .rows()
        .filter(|r| r.int("characterID") == Some(c.session.character))
        .map(|r| {
            Ok(Fill {
                time: r
                    .int("transactionDate")
                    .and_then(|n| u64::try_from(n).ok())
                    .map_or(0, |n| (n / 10_000_000).saturating_sub(11_644_473_600)),
                id: r.int("transactionID").context("No transaction number")?,
                ty: r.int("typeID").context("No item")?,
                qty: r.int("quantity").context("No fill quantity")?,
                price: r.num("price").context("No trade price")?,
                buy: match r.int("transactionType") {
                    Some(1) => true,
                    Some(0) => false,
                    _ => anyhow::bail!("Unknown market transaction type"),
                },
                client: r.int("clientID").context("No trade counterparty")?,
                station: r.int("stationID").context("No delivery station")?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        rows.len() == response.root().seq().len(),
        "Unreadable market transactions"
    );
    ensure!(
        rows.len() <= TRANSACTIONS_PER_PAGE
            && rows
                .iter()
                .all(|f| f.id > 0 && f.qty > 0 && f.price.is_finite() && f.price > 0.)
            && rows.windows(2).all(|w| w[0].id > w[1].id)
            && rows
                .first()
                .is_none_or(|f| before.is_none_or(|id| f.id < id)),
        "Invalid transaction page"
    );
    Ok(rows)
}

#[derive(Clone, Copy, Debug)]
pub struct Offer {
    pub station: i64,
    pub ty: i64,
    pub qty: i64,
    pub price: f64,
    pub sell: Option<Item>,
    pub days: i64,
}
impl Offer {
    /// An immediate seller pays tax out of the proceeds. Only purchases
    /// and standing orders require money up front.
    fn required_cash(self) -> f64 {
        let total = nice(self.price) * self.qty as f64;
        let escrow = if self.sell.is_none() { total } else { 0. };
        escrow
            + if self.days > 0 {
                broker_reserve(total)
            } else {
                0.
            }
    }
    fn confirmed(self, receipts: &[Fill]) -> i64 {
        let buy = self.sell.is_none();
        receipts
            .iter()
            .filter(|r| {
                r.buy == buy
                    && r.ty == self.ty
                    && r.station == self.station
                    && if buy {
                        cents(r.price) <= cents(self.price)
                    } else {
                        cents(r.price) >= cents(self.price)
                    }
            })
            .fold(0i64, |total, f| total.saturating_add(f.qty))
            .min(self.qty)
    }
    pub fn buy(o: Order, qty: i64) -> Self {
        Self {
            station: o.station,
            ty: o.ty,
            qty,
            price: o.price(),
            sell: None,
            days: 0,
        }
    }
    pub fn sell(item: Item, station: i64, price: f64, qty: i64, days: i64) -> Self {
        Self {
            station,
            ty: item.ty,
            qty,
            price,
            sell: Some(item),
            days,
        }
    }
}
fn cents(n: f64) -> i64 {
    (n * 100.).round() as i64
}
fn nice(n: f64) -> f64 {
    cents(n) as f64 / 100.
}
fn broker_reserve(value: f64) -> f64 {
    (value * 0.02).max(100.)
}

fn useful_supply(k: &Kind) -> bool {
    k.ore() || k.mineral() || matches!(k.category, 4 | 7 | 8 | 17)
}

fn purchase_budget(wallet: f64, professional: bool) -> f64 {
    if !wallet.is_finite() || wallet <= 300. {
        return 0.;
    }
    (wallet * if professional { 0.32 } else { 0.12 })
        .min(2_000_000.)
        .min(wallet - 300.)
}

/// Quote the same lot used by both the purchase and the haul decision.
/// With no onward buyer, only an outside seller's useful supplies qualify.
fn purchase_lot(
    ask: Order,
    kind: &Kind,
    budget: f64,
    ceiling: f64,
    external: bool,
    cargo: Option<i64>,
    committed: i64,
) -> (i64, i64) {
    if ask.bid
        || !ask.usable()
        || !kind.market
        || kind.civilian()
        || matches!(kind.category, 6 | 9 | 16)
        || !ceiling.is_finite()
        || ask.price() > ceiling
        || !budget.is_finite()
        || budget <= 0.
    {
        return (0, 0);
    }
    let bulk = kind.mineral() || kind.ore() || matches!(kind.category, 8 | 4 | 17);
    let target = ((budget / ask.price()).floor() as i64)
        .min(if bulk { 20_000 } else { 3 })
        .min(cargo.unwrap_or(i64::MAX));
    let room = ask.count(target);
    let direct = if external && !ask.stock() && useful_supply(kind) {
        ask.count(target.saturating_sub(committed))
    } else {
        0
    };
    (room, direct)
}

fn import_quantity(ask: Order, bid: Order, room: i64, jumps: u8) -> Option<i64> {
    if ask.ty != bid.ty
        || !bid.bid
        || ask.bid
        || (ask.stock() && bid.stock())
        || ask.station == bid.station
        || bid.cents.saturating_mul(100) <= ask.cents.saturating_mul(104)
    {
        return None;
    }
    let qty = ask.count(bid.count(room.min(ask.quantity)));
    if qty == 0 || bid.count(qty) != qty {
        return None;
    }
    let after_tax = (bid.price() * 0.99 - ask.price()) * qty as f64;
    (after_tax >= 8. * (1. + f64::from(jumps))).then_some(qty)
}
/// A human listing may have a real exit in an NPC buy order, but NPC and
/// roster supply are imported only for an outside player. Compare actual
/// saleable lots, including the trip to the seller, rather than unit prices.
fn choose_import(
    ask: Order,
    bids: &[Order],
    room: i64,
    pickup: u8,
    external_ask: bool,
    mut distance: impl FnMut(Order) -> Option<u8>,
) -> Option<Import> {
    let mut best = None;
    let mut rate = 0.;
    for &bid in bids {
        if bid.cents.saturating_mul(100) <= ask.cents.saturating_mul(104) {
            break; // best price first
        }
        if (!external_ask && bid.stock()) || import_quantity(ask, bid, room, pickup).is_none() {
            continue;
        }
        let Some(to_buyer) = distance(bid) else {
            continue;
        };
        let jumps = pickup.saturating_add(to_buyer);
        let Some(qty) = import_quantity(ask, bid, room, jumps) else {
            continue;
        };
        let gain = (0.99 * bid.price() - ask.price()) * qty as f64 / (1. + f64::from(jumps));
        if gain > rate {
            rate = gain;
            best = Some(Import {
                source: ask.station,
                bid,
                qty,
            });
        }
    }
    best
}
impl Pilot<'_> {
    async fn send_order(
        &mut self,
        method: &'static str,
        args: Vec<crate::wire::Arg>,
    ) -> Result<bool> {
        let (world, slot, record) = (self.w, self.slot, self.record);
        let ending = self.memory.end_shift;
        self.c
            .order_if(MARKET, method, args, || {
                !ending && world.taking_jobs(slot) && !record.interrupted()
            })
            .await
    }
    pub fn cash(&self) -> f64 {
        self.record.row().wallet
    }
    pub fn exchange(&self) -> &book::Exchange {
        &self.w.fleet.exchange
    }
    fn owned(&mut self, open: Vec<Order>) {
        self.memory.trade.listings.refresh(&open);
        self.memory.trade.open = open;
        self.exchange()
            .track(self.c.session.character, &self.memory.trade.open);
        self.record.row().orders = self.memory.trade.open.len();
        self.w
            .desk
            .orders(self.slot, &self.w.chart, &self.memory.trade.open);
    }
    /// Persist the cursor in this character's memory across disconnects. On
    /// first contact seed it from history without claiming historical trades.
    async fn reconcile(&mut self) -> Result<Vec<Fill>> {
        self.reconcile_order(None).await
    }
    async fn reconcile_order(&mut self, placed: Option<Offer>) -> Result<Vec<Fill>> {
        let changed = self.c.sight.market_change;
        let mut batch = journal(self.c, None).await?;
        let next = batch.first().map_or(0, |r| r.id);
        let mut fills = vec![];
        let mut history = vec![];
        if let Some(last) = self.memory.trade.cursor {
            // The server pages newest first, strictly before the supplied
            // transaction. Never advance the cursor past unprocessed fills.
            loop {
                let before = previous_page(&batch, last);
                fills.extend(batch.into_iter().take_while(|r| r.id > last));
                let Some(bottom) = before else { break };
                batch = journal(self.c, Some(bottom)).await?;
            }
            fills.reverse();
        } else {
            // Rebuild recent cost basis on a full process restart without
            // making historical transactions appear in the live counters.
            history = batch;
        }
        let open = book::own(self.c).await?;
        let costs = self
            .memory
            .trade
            .fees
            .reconcile(self.c, &open, &fills)
            .await?;
        let trade = &mut self.memory.trade;
        let drops = trade.loot.reconcile(&trade.open, &open, &fills, placed);
        self.record.row().loot_listed = trade.loot.listed();
        for drop in drops {
            {
                let mut row = self.record.row();
                row.loot_sold = row.loot_sold.saturating_add(drop.units as u64);
                row.loot_gross_minor = row.loot_gross_minor.saturating_add(drop.gross_minor);
            }
            self.record.event(format!(
                "NPC loot sale · {} × {} · {:.2} ISK gross",
                drop.units,
                self.w.chart.name(drop.ty),
                drop.gross_minor as f64 / 100.
            ));
        }
        self.owned(open);
        if self.memory.trade.cursor.is_none() && self.w.settings.sells() {
            let portfolio = &mut self.memory.trade;
            portfolio
                .listings
                .remember(&portfolio.open, &history, |ty| {
                    self.w
                        .chart
                        .types
                        .get(&ty)
                        .is_some_and(|k| k.ore() || k.mineral())
                });
        }
        self.memory.trade.restore_history(&history);
        self.memory.trade.cursor = Some(self.memory.trade.cursor.unwrap_or(0).max(next));
        self.memory.trade.changed = changed;
        for (&fill, fee) in fills.iter().zip(costs) {
            self.memory.trade.book_fill(fill, fee);
            self.exchange()
                .tape
                .fill(fill.station, fill.ty, fill.qty, fill.price, fill.buy);
            let another = crucysian_domain::ids::is_player_character(fill.client)
                && !self
                    .w
                    .fleet
                    .known
                    .lock()
                    .unwrap()
                    .contains_key(&fill.client);
            let direction = if fill.buy { "Bought" } else { "Sold" };
            {
                let mut row = self.record.row();
                row.trades += 1;
                if fill.buy {
                    row.purchases += 1;
                    row.external_buys += u64::from(another);
                } else {
                    row.sold += 1;
                }
            }
            if fill.buy && fill.station != self.c.session.station {
                self.memory.trade.queue(Consignment {
                    station: fill.station,
                    ty: fill.ty,
                    qty: fill.qty,
                    total_cents: fill.cost(fee),
                });
            }
            let place = self
                .w
                .chart
                .station_system
                .get(&fill.station)
                .copied()
                .unwrap_or(0);
            if let Some(s) = self.w.chart.systems.get(&place) {
                self.exchange().changed(s.region, fill.ty);
            }
            self.w.desk.receipt(
                fill.id,
                self.w
                    .chart
                    .station_names
                    .get(&fill.station)
                    .map(String::as_str),
                crate::overview::Receipt {
                    time: fill.time,
                    slot: self.slot,
                    buy: fill.buy,
                    quantity: fill.qty,
                    price: fill.price,
                    station: fill.station,
                    ty: fill.ty,
                    item: self.w.chart.name(fill.ty).into(),
                    system: self.w.chart.system_name(place).into(),
                    counterparty: if another {
                        "Outside roster"
                    } else if crucysian_domain::ids::is_player_character(fill.client) {
                        "Roster"
                    } else {
                        "NPC"
                    },
                    delta: None,
                },
            );
            self.record.event(format!(
                "{direction} {} × {} for {:.2} ISK in {}",
                fill.qty,
                self.w.chart.name(fill.ty),
                fill.price * fill.qty as f64,
                self.w.chart.system_name(place)
            ));
        }
        if !fills.is_empty() {
            inventory::wallet(self.c, self.record).await?;
        }
        let interval = if self.memory.trade.open.is_empty() {
            300
        } else {
            70
        };
        self.memory.trade.check_after = now() + interval + (self.slot % 29) as u64;
        Ok(fills)
    }
    /// Submit an order with a ceiling/floor in ISK, then match the receipt to
    /// this type, direction and station. A standing order can fill partially.
    pub async fn place(&mut self, o: Offer) -> Result<i64> {
        ensure!(
            if o.sell.is_some() {
                self.w.settings.sells()
            } else {
                self.w.settings.buys()
            },
            "Trading disabled"
        );
        ensure!(
            o.qty > 0 && o.price.is_finite() && o.price >= 0.01 && o.station > 0,
            "Invalid quote"
        );
        if self
            .w
            .chart
            .types
            .get(&o.ty)
            .is_none_or(|kind| !kind.market || kind.civilian())
        {
            return Ok(0);
        }
        if self.record.interrupted() {
            return Ok(0);
        }
        if self.memory.trade.cursor.is_none()
            || self.memory.trade.changed != self.c.sight.market_change
        {
            self.reconcile().await?;
        }
        let buy = o.sell.is_none();
        if self.cash() < o.required_cash() {
            return Ok(0);
        }
        if o.days > 0
            && (!self.memory.trade.orders_left() || buy && !self.memory.trade.can_bid(self.cash()))
        {
            return Ok(0);
        }
        // Remember stock cost before a simultaneous fill can reduce it.
        // An older order with a matching price is never a new listing.
        let listing_basis = (!buy
            && o.days > 0
            && !self
                .memory
                .trade
                .open
                .iter()
                .any(|r| !r.bid && r.ty == o.ty && r.station == o.station))
        .then(|| self.memory.trade.basis(o.station, o.ty));
        let result = self
            .send_order(
                "PlaceCharOrder",
                vec![
                    I(o.station),
                    I(o.ty),
                    F(nice(o.price)),
                    I(o.qty),
                    B(buy),
                    I(-1),
                    o.sell.map_or(Nil, |item| I(item.id)),
                    I(1),
                    I(o.days),
                    B(false),
                    Nil,
                ],
            )
            .await;
        if matches!(result, Ok(false)) {
            return Ok(0);
        }
        // Another buyer can beat a valid quote. Retire it even on refusal.
        self.exchange().changed(self.c.session.region, o.ty);
        result?;
        let receipts = self.reconcile_order(Some(o)).await?;
        let filled = o.confirmed(&receipts);
        if o.days > 0
            && filled < o.qty
            && let Some(&standing) = self.memory.trade.open.iter().find(|r| {
                r.bid == buy && r.ty == o.ty && r.station == o.station && r.cents == cents(o.price)
            })
        {
            if let Some(basis) = listing_basis {
                self.memory.trade.listings.listed(standing, o.qty, basis);
            }
            let action = if buy { "buy" } else { "sell" };
            self.record.event(format!(
                "Placed {action} order · {} × {} at {:.2} ISK",
                o.qty - filled,
                self.w.chart.name(o.ty),
                o.price
            ));
            if receipts.is_empty() {
                inventory::wallet(self.c, self.record).await?;
            }
        }
        Ok(filled)
    }
    pub fn reachable(&self, system: i64, max: u8) -> Option<u8> {
        self.w
            .chart
            .jumps(self.c.session.system, system, &self.w.settings, max)
    }
    pub(crate) fn familiar(&self, o: Order) -> bool {
        self.memory.trade.open.iter().any(|x| x.id == o.id)
    }
    fn bid_here(&self, o: Order) -> bool {
        self.bid_at(o, self.c.session.station, self.c.session.system)
    }
    pub(crate) fn bid_at(&self, o: Order, station: i64, system: i64) -> bool {
        o.reaches(station, system, |limit| {
            self.w
                .chart
                .jumps(system, o.system, &self.w.settings, limit)
                .is_some()
        })
    }
    pub(crate) async fn sync_orders(&mut self) -> Result<()> {
        self.memory.trade.update_allowance(&self.fit.skills);
        if self.memory.trade.check_after <= now()
            || self.memory.trade.changed != self.c.sight.market_change
        {
            self.reconcile().await?;
        }
        Ok(())
    }
    pub async fn market_tick(&mut self, quiet: bool) -> Result<()> {
        if (self.memory.trade.delivery.is_none() || self.fit.ty == 670)
            && let Some(id) = self.memory.trade.freight_bid.take()
        {
            self.exchange().release(id, self.c.session.character);
        }
        if self.memory.trade.home == 0 && self.c.session.station > 0 {
            self.memory.trade.home = self.c.session.station;
        }
        if self.fit.ty == 670 {
            // A lost hold cannot turn into the next ship's incoming stock.
            // Returning and boarding need no market service. If that fails,
            // recovery syncs the same journal before considering a trade.
            self.memory.trade.delivery = None;
            self.memory.trade.supplies.clear();
            return Ok(());
        }
        self.sync_orders().await?;
        if self.changing_ship() {
            return Ok(());
        }
        let at = now();
        if !quiet && self.c.session.station > 0 && !self.memory.trade.open.is_empty() {
            self.reprice().await?;
        }
        if quiet || at < self.memory.trade.browse_after || self.c.session.region == 0 {
            return Ok(());
        }
        let professional = matches!(self.duty(), Career::Trader | Career::Hauler);
        self.memory.trade.browse_after = at
            + if professional {
                5 + (self.slot % 4) as u64
            } else {
                31 + (self.slot % 17) as u64
            };
        self.w
            .fleet
            .exchange
            .sweep(
                self.c,
                self.w.settings.mining && self.w.settings.sells(),
                self.w.settings.buys()
                    && self.w.settings.cooperation
                    && self.w.settings.manufacturing,
            )
            .await?;
        if self.w.settings.buys()
            && self.cash() > 300.
            && self.memory.trade.pickups.len() < 3
            && self.memory.trade.import.is_none()
            && self.memory.trade.delivery.is_none()
            && self.memory.trade.supplies.is_empty()
        {
            self.seek_listing(professional).await?;
        }
        Ok(())
    }
    async fn seek_listing(&mut self, professional: bool) -> Result<()> {
        let region = self.c.session.region;
        let exchange = &self.w.fleet.exchange;
        let at = now();
        let budget = purchase_budget(self.trading_cash(self.cash()), professional);
        let routes = professional
            && self.w.settings.hauling
            && self.w.settings.sells()
            && self.c.session.station > 0;
        let mut candidates = exchange.opportunities(region);
        candidates.retain(|&o| {
            if self.familiar(o)
                || (o.stock() || exchange.known(o.id)) && !routes
                || exchange.unavailable(o.id)
                || self.memory.trade.recently_inspected(o, at)
                || o.price() * o.min as f64 > budget
            {
                return false;
            }
            let Some(kind) = self.w.chart.types.get(&o.ty) else {
                return false;
            };
            // Hulls, blueprints and skillbooks have dedicated buyers.
            // A remote listing needs someone who can pick it up.
            if kind.civilian()
                || !kind.market
                || matches!(kind.category, 6 | 9 | 16)
                // An outstanding fitting request is handled during refit.
                // A speculative purchase elsewhere could buy it twice.
                || matches!(kind.category, 7 | 8) && self.requested_supply(o.ty)
                || !routes && !useful_supply(kind)
            {
                return false;
            }
            let here = self.c.session.station == o.station;
            let local = o.system == self.c.session.system;
            let useful = matches!(kind.category, 7 | 8) || kind.ore() || kind.mineral();
            (professional || local && useful)
                && (here
                    || self.w.settings.hauling
                        && kind.volume > 0.
                        && kind.volume <= self.fit.capacity)
                && !self.memory.trade.paid.contains_key(&(o.station, o.ty))
        });
        candidates.sort_by_cached_key(|o| {
            (
                o.stock() || exchange.known(o.id),
                o.station != self.c.session.station,
                o.system != self.c.session.system,
                std::cmp::Reverse(o.date),
                o.cents,
            )
        });
        // At most two live book reads for this pilot in any pass. Other
        // pilots share the observations and work on different offers.
        let mut inspected = 0;
        for o in candidates.into_iter().take(12) {
            if inspected >= 2 {
                break;
            }
            let Some(pickup) =
                self.reachable(o.system, if self.w.settings.clustered { 10 } else { 24 })
            else {
                continue;
            };
            self.memory.trade.inspected(o, at);
            inspected += 1;
            let actual = exchange.live_book(self.c, o.ty).await?;
            let Some(order) = actual
                .lowest(o.station)
                .filter(|q| q.id == o.id && q.cents <= o.cents && !self.familiar(*q))
            else {
                // This read already refreshed the shared station offers.
                continue;
            };
            let kind = &self.w.chart.types[&o.ty];
            let external = !order.stock() && !exchange.known(order.id);
            let recent = if external && useful_supply(kind) {
                exchange.history(self.c, o.ty).await?
            } else {
                None
            };
            let fair = exchange.purchase_limit(
                &actual,
                order,
                self.c.session.character,
                kind.fair,
                recent,
            );
            let cargo = if kind.volume > 0. {
                (self.fit.capacity / kind.volume).floor() as i64
            } else {
                0
            };
            // The public read can deliver account and order notifications.
            // Let sync_orders reconcile any intervening fills before buying.
            if self.memory.trade.changed != self.c.sight.market_change || self.record.interrupted()
            {
                break;
            }
            let external = external && !exchange.known(order.id);
            let current = self.c.sight.wallet.unwrap_or_else(|| self.cash());
            let committed = self.memory.trade.committed_units(order, now(), |bid| {
                self.bid_at(bid, order.station, order.system)
            });
            let (room, direct) = purchase_lot(
                order,
                kind,
                budget.min(purchase_budget(self.trading_cash(current), professional)),
                fair,
                external,
                (order.station != self.c.session.station).then_some(cargo),
                committed,
            );
            if room == 0 {
                continue;
            }
            let plan = if routes && cargo > 0 && !self.reserved_module(order.ty) {
                choose_import(
                    order,
                    &actual.bids,
                    room.min(cargo),
                    pickup,
                    external,
                    |bid| {
                        if bid.price() < kind.fair * 0.65
                            || self.familiar(bid)
                            || exchange.known(bid.id)
                            || exchange.unavailable(bid.id)
                        {
                            return None;
                        }
                        self.w
                            .chart
                            .jumps(order.system, bid.system, &self.w.settings, 12)
                    },
                )
            } else {
                None
            };
            let qty = plan.map_or(direct, |job| job.qty);
            if qty <= 0 {
                continue;
            }
            let Some(claim) = exchange.claim_purchase(
                region,
                &actual,
                self.c.session.character,
                order,
                plan.map(|job| job.bid),
            ) else {
                continue;
            };
            self.record.activity(format!("Buying {}", kind.name));
            let filled = self.place(Offer::buy(order, qty)).await?;
            if filled > 0 {
                self.memory.trade.import = claim.delivery(plan, filled, pickup);
                self.memory.trade.browse_after = now() + 40 + (self.slot % 30) as u64;
            }
            break;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refitting_waits_for_freight_and_does_not_abandon_an_import() {
        let mut trade = Portfolio::default();
        let pickup = Consignment {
            station: 9,
            ty: 34,
            qty: 4,
            total_cents: 1000,
        };
        trade.pickups.push_back(pickup);
        assert!(!trade.free_to_refit(8));
        assert!(trade.free_to_refit(9));
        trade.delivery = trade.pickups.pop_front();
        assert!(!trade.free_to_refit(9));
        trade.delivery = None;
        trade.unloaded = Some(34);
        assert!(!trade.free_to_refit(9));
        trade.unloaded = None;
        trade.import = Some(Import {
            source: 9,
            bid: Order::default(),
            qty: 4,
        });
        assert!(!trade.free_to_refit(9));
    }
    #[test]
    fn only_matching_wallet_fills_can_confirm_a_purchase_or_sale() {
        let request = Offer {
            station: 20,
            ty: 34,
            qty: 60,
            price: 2.,
            sell: None,
            days: 0,
        };
        let fill = Fill {
            buy: true,
            ty: 34,
            station: 20,
            qty: 12,
            price: 2.,
            ..Fill::default()
        };
        let receipts = [
            fill,
            Fill {
                buy: false,
                price: 2.04,
                ..fill
            },
            Fill {
                buy: false,
                price: 1.99,
                ..fill
            },
            Fill { ty: 35, ..fill },
            Fill {
                station: 21,
                ..fill
            },
            Fill {
                price: 2.01,
                ..fill
            },
            Fill {
                price: 1.99,
                qty: 3,
                ..fill
            },
        ];
        assert_eq!(request.confirmed(&[]), 0);
        assert_eq!(request.confirmed(&receipts), 15);
        assert_eq!(Offer { qty: 9, ..request }.confirmed(&receipts), 9);
        assert_eq!(
            Offer {
                sell: Some(Item {
                    id: 18,
                    ty: 34,
                    quantity: 60,
                    flag: 4,
                    packaged: true
                }),
                ..request
            }
            .confirmed(&receipts),
            12
        );
    }
    #[test]
    fn busy_wallets_continue_past_forty_pages_and_stop_at_the_old_cursor() {
        let rows: Vec<_> = (1..=1060)
            .rev()
            .map(|id| Fill {
                id,
                ..Fill::default()
            })
            .collect();
        let mut total = 0;
        for batch in rows.chunks(TRANSACTIONS_PER_PAGE) {
            total += batch.iter().take_while(|f| f.id > 37).count();
            let Some(before) = previous_page(batch, 37) else {
                break;
            };
            assert_eq!(before, batch.last().unwrap().id);
        }
        assert_eq!(total, 1023);
        assert_eq!(previous_page(&rows[..16], 0), None);
        assert_eq!(previous_page(&[], 0), None);
    }
    #[test]
    fn haulers_respect_cargo_bid_minimum_and_after_tax_margin() {
        let a = Order {
            ty: 35,
            station: 81,
            cents: 820,
            quantity: 2000,
            min: 1,
            ..Default::default()
        };
        let b = Order {
            station: 41,
            bid: true,
            cents: 900,
            quantity: 230,
            min: 60,
            ..a
        };
        assert_eq!(import_quantity(a, b, 700, 2), Some(230));
        assert_eq!(import_quantity(a, b, 61, 2), Some(61));
        assert_eq!(import_quantity(a, b, 40, 2), None);
        assert_eq!(import_quantity(a, b, 61, 12), None);
        assert_eq!(
            import_quantity(Order { days: 3650, ..a }, Order { days: 3650, ..b }, 700, 2),
            None
        );
        assert_eq!(import_quantity(a, Order { cents: 824, ..b }, 700, 2), None);
        assert_eq!(import_quantity(a, Order { ty: 36, ..b }, 700, 2), None);
    }
    #[test]
    fn recover_school_visits_only_for_an_unlisted_book() {
        let mut p = Portfolio::default();
        p.add_stock(61, 3380, 1, 2_144_311);
        p.add_stock(68, 34, 101, 1234);
        assert_eq!(p.book_stations(3380).collect::<Vec<_>>(), [61]);
        p.open.push(Order {
            ty: 3380,
            quantity: 1,
            station: 61,
            ..Order::default()
        });
        assert_eq!(p.book_stations(3380).count(), 0);
        p.open.clear();
        p.reconcile_hangar(61, &[]);
        assert_eq!(p.book_stations(3380).count(), 0);
    }
    #[test]
    fn restock_one_batch_only_while_the_first_is_really_on_offer() {
        let mut p = Portfolio::default();
        let ask = Order {
            station: 61,
            ty: 599,
            quantity: 1,
            cents: 3000000,
            days: 365,
            ..Default::default()
        };
        p.produced(61, 599, 1, 2600000);
        assert!(!p.can_restock(599));
        p.open.push(ask);
        assert!(p.can_restock(599));
        p.produced(62, 599, 1, 2600000);
        assert!(!p.can_restock(599));
        p.reconcile_hangar(62, &[]);
        p.open.push(Order { station: 62, ..ask });
        assert!(!p.can_restock(599));
        p.open.clear();
        p.open.push(Order { bid: true, ..ask });
        assert!(!p.can_restock(599));
    }
    #[test]
    fn a_components_cost_moves_into_verified_output_to_the_last_cent() {
        let mut p = Portfolio::default();
        let item = Item {
            id: 1,
            ty: 1949,
            quantity: 4,
            packaged: true,
            flag: 4,
        };
        p.add_stock(61, 1949, 5, 50005);
        p.recycled(61, item, &[]);
        assert_eq!(p.paid[&(61, 1949)].qty, 5);
        p.recycled(61, item, &[(35, 10, 2), (37, 3, 3), (39, 1, 5)]);
        assert_eq!(p.paid[&(61, 1949)].qty, 1);
        assert_eq!(p.paid[&(61, 39)].total_cents, 20002);
        assert_eq!(p.paid.values().map(|b| b.total_cents).sum::<i128>(), 50005);
        assert!(!p.can_refine(61, 39));
    }
    #[test]
    fn factory_budgets_only_live_local_deliveries_and_waits_for_a_sale() {
        let mut p = Portfolio::default();
        let bid = Order {
            id: 1,
            bid: true,
            station: 61,
            quantity: 18,
            ty: 36,
            days: 2,
            ..Order::default()
        };
        p.open.extend([
            bid,
            Order {
                id: 2,
                station: 62,
                ..bid
            },
            Order {
                id: 3,
                days: 1,
                ..bid
            },
        ]);
        assert_eq!(p.incoming_at(61, 36, 90_000), 18);
        assert_eq!(p.incoming_at(62, 36, 90_000), 18);
        assert_eq!(p.incoming_at(61, 36, 200_000), 0);
        p.produced(61, 561, 1, 345_678);
        assert!(p.outstanding_product(561));
        p.reconcile_hangar(62, &[]);
        assert!(p.outstanding_product(561));
        p.sold(61, 561, 1);
        assert!(!p.outstanding_product(561));
    }
    #[test]
    fn a_player_listing_can_supply_a_seeded_buyer_but_roster_and_npc_loops_cannot() {
        let ask = Order {
            station: 80,
            ty: 34,
            cents: 100,
            quantity: 1000,
            min: 1,
            days: 7,
            ..Order::default()
        };
        let bid = Order {
            id: 1,
            station: 90,
            bid: true,
            cents: 150,
            quantity: 300,
            min: 40,
            days: 3650,
            ..ask
        };
        let plan = choose_import(ask, &[bid], 180, 2, true, |_| Some(1)).unwrap();
        assert_eq!((plan.source, plan.bid.station, plan.qty), (80, 90, 180));
        assert!(choose_import(ask, &[bid], 180, 2, false, |_| Some(1)).is_none());
        assert!(choose_import(ask, &[bid], 39, 0, true, |_| Some(0)).is_none());
        assert!(choose_import(ask, &[bid], 40, 2, true, |_| Some(0)).is_none());
        assert!(choose_import(ask, &[bid], 40, 0, true, |_| Some(0)).is_some());
        assert!(choose_import(ask, &[bid], 180, 2, true, |_| None).is_none());
        assert!(choose_import(ask, &[], 180, 2, true, |_| Some(1)).is_none());
    }
    #[test]
    fn haul_uses_the_best_reachable_lot_after_costs_instead_of_the_first_price() {
        let ask = Order {
            station: 80,
            ty: 34,
            cents: 100,
            quantity: 1000,
            min: 1,
            ..Order::default()
        };
        let bid = Order {
            id: 1,
            station: 90,
            bid: true,
            cents: 500,
            ..ask
        };
        let bids = [
            bid,
            Order {
                id: 2,
                cents: 300,
                quantity: 15,
                ..bid
            },
            Order {
                id: 3,
                cents: 200,
                ..bid
            },
            Order {
                id: 4,
                cents: 160,
                quantity: 200,
                ..bid
            },
        ];
        let plan = choose_import(ask, &bids, 300, 0, true, |o| match o.id {
            1 => None,
            3 => Some(10),
            _ => Some(1),
        })
        .unwrap();
        assert_eq!((plan.bid.id, plan.qty), (4, 200));
    }
}

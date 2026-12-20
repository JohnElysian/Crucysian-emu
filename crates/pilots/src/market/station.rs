//! Real local buy orders, sales and hauling. Leave starter gear in use.
use super::lots::{Lot, lots};
use super::*;
use crate::inventory::{Container, units, used};

// Walk at most one turn. Updating the cursor when inspecting a quote also
// makes progress when the first match ends the pass. Hangar lists can shrink
// between visits and an empty hangar is normal.
const QUOTES_PER_PASS: usize = 15;

struct Listing {
    offer: Offer,
    replace: Option<Order>,
    shortage: Option<Arc<book::Book>>,
}

impl Listing {
    // A one-off factory visit may be the only chance to offer this hull.
    // Don't let a later incidental mineral fill consume its station turn.
    fn commits_hull(&self, hull: Option<i64>) -> bool {
        hull == Some(self.offer.ty) && self.offer.sell.is_some()
    }
}

impl Portfolio {
    fn local_order(&self, station: i64, ty: i64) -> bool {
        self.open.iter().any(|o| o.station == station && o.ty == ty)
    }

    /// A travel decision only. At the factory we read the hangar, fees,
    /// personal orders and live regional book again before submitting.
    pub(crate) fn can_offer_hull(
        &self,
        station: i64,
        ty: i64,
        fair: f64,
        cash: f64,
        at: u64,
    ) -> bool {
        let basis = self.basis(station, ty);
        !self.local_order(station, ty)
            && asking(fair, basis, None).is_some_and(|price| {
                covers_listing(price, 1, basis, cash)
                    && (self.can_list(ty) || self.replaceable_ask(ty, price, at).is_some())
            })
    }

    fn listing(&self, offer: Offer, shortage: Option<Arc<book::Book>>, at: u64) -> Option<Listing> {
        let replace = if shortage.is_some() {
            if self.orders_left() {
                None
            } else {
                Some(self.factory_slot(offer, at)?)
            }
        } else if self.can_list(offer.ty) {
            None
        } else {
            Some(self.replaceable_ask(offer.ty, offer.price * offer.qty as f64, at)?)
        };
        Some(Listing {
            offer,
            replace,
            shortage,
        })
    }
}

// Don't have every new scout at the same school tie up its first earnings
// in identical three-day scanner orders. Actual asks are checked first.
fn scanner_advertised(bids: &[Order], here: i64, price: f64, at: u64) -> bool {
    bids.iter().any(|o| {
        o.ty == 442
            && o.station == here
            && o.bid
            && o.usable()
            && o.active(at)
            && !o.stock()
            && o.count(1) == 1
            && o.price() >= price * 0.8
    })
}

// The server matches a single stack at a time. Prefer a stack that can
// meet a buyer's minimum even after other stacks have split or merged.
fn start_at(stock: &[Item], priority: Option<i64>, cursor: usize) -> usize {
    let Some(ty) = priority else { return cursor };
    stock
        .iter()
        .enumerate()
        .filter(|(_, i)| i.ty == ty && i.packaged && i.flag == 4 && i.quantity > 0)
        .max_by_key(|(_, i)| i.quantity)
        .map_or(cursor, |(idx, _)| idx)
}

/// A missing part is worth advertising when the budget covers the order,
/// the broker minimum and a reserve for the next trip. A pilot will only
/// request the number it could actually use.
fn supply_lot(price: f64, need: i64, cash: f64) -> Option<i64> {
    if !price.is_finite() || !cash.is_finite() || price < 0.01 || cash < 1400. || need <= 0 {
        return None;
    }
    let max = if need == 1 { 0.55 } else { 0.28 };
    let n = need.min((cash * max / price).floor() as i64);
    let value = price * n as f64;
    let fees = broker_reserve(value);
    (n > 0 && value >= 5. * fees && value + fees < cash * 0.65).then_some(n)
}

pub(super) fn fair_bid(price: f64, anchor: f64, basis: f64) -> bool {
    price > 0. && price >= anchor * 0.65 && price * 0.99 >= basis
}
/// A percentage markup alone can lose money on small lots. Allow for the
/// real 100 ISK broker minimum plus a conservative fee and seller tax.
pub(super) fn covers_listing(price: f64, qty: i64, basis: f64, cash: f64) -> bool {
    let total = nice(price) * qty as f64;
    let fee = broker_reserve(total);
    total >= 350. && cash >= fee + 100. && total * 0.99 > basis * qty as f64 + fee
}
// An early bounty can finance one modest order. Leave enough for repairs,
// fitting and assistance. Allow for the minimum broker cost twice (entry
// and resale), plus tax. The resale price remains a risk for the buyer.
fn starter_lot(balance: f64, guide: f64, quote: f64) -> Option<(f64, i64)> {
    if !(2400.0..STARTER_LIMIT).contains(&balance)
        || !guide.is_finite()
        || guide <= 0.
        || !quote.is_finite()
        || quote < 0.01
    {
        return None;
    }
    let budget = balance * 0.30 - 100.;
    let ceiling = guide * 0.98 * budget / (budget + 200.);
    let price = (quote.min(ceiling) * 100.).floor() / 100.;
    if !fair_bid(price, guide, 0.) {
        return None;
    }
    let qty = ((budget / price).floor() as i64).min(20_000);
    let margin = (guide * 0.99 - price) * qty as f64;
    (qty > 0 && margin > 200.).then_some((price, qty))
}
fn starter_materials(duty: Career, slot: usize) -> [i64; 4] {
    // Include both refined and raw output. Leave the first Tritanium bid
    // to a trader so a miner arriving with that stock can actually fill it.
    let mut choices = [34, 1230, 1228, 35];
    let first = match duty {
        // Every later set of merchants can start a second market.
        // Preserve the first trader's and hauler's offers even in a tiny town.
        Career::Trader => (slot.saturating_sub(1) / 12 % 2) * 2,
        Career::Hauler => 1 + (slot.saturating_sub(1) / 12 % 2) * 2,
        Career::Hunter => 2,
        Career::Miner => 3,
        _ => slot % choices.len(),
    };
    choices.rotate_left(first);
    choices
}
/// A miner can sell their own stock. A hunter saving up for a ship need
/// not finance a second miner's stock. Keep the initial unproven bids to
/// merchants. Other careers can restock only a local market they have sold to.
fn material_buyer(career: Career, sold_here: bool, can_sell: bool) -> bool {
    can_sell && (sold_here || matches!(career, Career::Trader | Career::Hauler))
}
fn asking(fair: f64, basis: f64, competing: Option<f64>) -> Option<f64> {
    let reference = fair.max(basis);
    if !reference.is_finite() || reference <= 0. {
        return None;
    }
    let floor = (reference * 0.82).max(basis * 1.04).max(0.01);
    let normal = (reference * 1.05).max(floor);
    Some(nice(
        competing.map_or(normal, |price| (price - 0.01).clamp(floor, normal)),
    ))
}
/// Net proceeds per leg, including the station approaches. Do not haul
/// for a worse return than an immediate sale, or for a loss on bought stock.
/// Quantities are bounded by available cargo and the buyer's minimum.
fn haul_gain(price: f64, local: f64, basis: f64, count: i64, jumps: u8) -> Option<f64> {
    if count <= 0 || !price.is_finite() || price <= 0. {
        return None;
    }
    let opportunity = basis.max(local * 0.99);
    let gain = (price * 0.99 - opportunity) * count as f64;
    let travel = 1. + f64::from(jumps);
    (gain > 0. && gain >= travel * 8.).then_some(gain / travel)
}

fn refreshed_bid(book: &book::Book, expected: Order, at: u64) -> Option<Order> {
    book.bids.iter().copied().find(|o| {
        o.id == expected.id
            && o.bid
            && o.ty == expected.ty
            && o.station == expected.station
            && o.cents >= expected.cents
            && o.active(at)
            && o.usable()
    })
}

impl Pilot<'_> {
    fn hold_hull_slot(&self) -> bool {
        self.w.settings.sells()
            && self.memory.trade.open.len() + 1 >= 5 + self.memory.trade.extra_orders
            && self.memory.factory.has_ship_for_market(&self.w.chart)
    }

    pub(crate) fn delivered_ore(&self) -> bool {
        self.memory
            .trade
            .unloaded
            .is_some_and(|ty| self.w.chart.types.get(&ty).is_some_and(Kind::ore))
    }
    pub(crate) fn unsold_materials(&self, stock: &[Item]) -> bool {
        let material = |ty| {
            self.w
                .chart
                .types
                .get(&ty)
                .is_some_and(|k| k.ore() || k.mineral())
        };
        stock.iter().any(|i| i.quantity > 0 && material(i.ty))
            || self
                .memory
                .trade
                .open
                .iter()
                .any(|o| !o.bid && material(o.ty))
    }
    /// Find a use for old inventory. A capsule can travel to the goods
    /// and sell them there, but cannot transport a stack to another buyer.
    pub async fn asset_sale(
        &mut self,
        station: i64,
        items: &[Item],
        hops: u8,
        capsule: bool,
    ) -> Result<Option<Consignment>> {
        let Some(dest) = self.station(station) else {
            return Ok(None);
        };
        let chart = &self.w.chart;
        if !self.w.settings.sells()
            || !chart
                .systems
                .get(&dest.system)
                .is_some_and(|sys| sys.region == self.c.session.region)
        {
            return Ok(None);
        }
        let exchange = &self.w.fleet.exchange;
        let mut left = 4;
        let first = self
            .memory
            .trade
            .asset_from
            .get(&station)
            .copied()
            .unwrap_or(0);
        for (next, lot) in lots(items, first) {
            let item = lot.stack;
            let Some(kind) = chart.types.get(&item.ty) else {
                continue;
            };
            if !kind.market
                || kind.civilian()
                || kind.volume <= 0.
                || matches!(kind.category, 6 | 9 | 16)
                || self.memory.factory.reserve(station, item.ty)
                || self.reserved_module(item.ty)
            {
                continue;
            }
            if left == 0 || self.record.interrupted() {
                break;
            }
            left -= 1;
            self.memory.trade.asset_from.insert(station, next);
            let basis = self.memory.trade.basis(station, item.ty);
            let quotes = exchange.book(self.c, item.ty).await?;
            for &bid in &quotes.bids {
                if !fair_bid(bid.price(), kind.fair, basis) {
                    break;
                }
                if self.familiar(bid) || exchange.unavailable(bid.id) {
                    continue;
                }
                let (qty, distance) = if self.bid_at(bid, station, dest.system) {
                    (lot.count(bid, i64::MAX), hops)
                } else if !capsule && self.w.settings.hauling {
                    let Some(extra) = chart.jumps(dest.system, bid.system, &self.w.settings, 12)
                    else {
                        continue;
                    };
                    let room = (self.fit.capacity / kind.volume).floor() as i64;
                    (lot.count(bid, room), hops.saturating_add(extra))
                } else {
                    continue;
                };
                if haul_gain(bid.price(), 0., basis, qty, distance).is_some() {
                    if capsule {
                        self.memory.trade.asset_sale = Some((station, item.ty));
                    }
                    return Ok(Some(Consignment {
                        station,
                        ty: item.ty,
                        qty,
                        total_cents: self
                            .memory
                            .trade
                            .paid
                            .get(&(station, item.ty))
                            .map_or(0, |hand| proportional(hand.total_cents, hand.qty, qty)),
                    }));
                }
            }
        }
        Ok(None)
    }
    // Only personal orders can enter this path. The old station may be
    // outside the current region. Refresh personal orders after the server
    // releases the goods, then let the caller re-read the actual hangar.
    async fn release_ask(&mut self, old: Order, for_type: i64) -> Result<bool> {
        let Some(region) = self.w.chart.systems.get(&old.system).map(|s| s.region) else {
            return Ok(false);
        };
        if !self.w.settings.sells()
            || self.record.interrupted()
            || self.memory.trade.changed != self.c.sight.market_change
            || old.bid
            || !self.memory.trade.has_order(old.id)
        {
            return Ok(false);
        }
        self.memory.trade.check_after = 0;
        if !self
            .send_order("CancelCharOrder", vec![I(old.id), I(region)])
            .await?
        {
            return Ok(false);
        }
        self.exchange().changed(region, old.ty);
        self.reconcile().await?;
        if self.memory.trade.has_order(old.id) {
            return Ok(false);
        }
        self.memory.trade.list_after = 0;
        self.record.event(format!(
            "Freed a stale {} order for {}",
            self.w.chart.name(old.ty),
            self.w.chart.name(for_type)
        ));
        Ok(true)
    }
    pub(crate) async fn bid_for_input(&mut self, offer: Offer, budget: f64) -> Result<bool> {
        if !self.w.settings.manufacturing
            || !self.w.settings.buys()
            || self.record.interrupted()
            || offer.station != self.c.session.station
            || !self
                .w
                .chart
                .types
                .get(&offer.ty)
                .is_some_and(|k| k.market && k.mineral())
        {
            return Ok(false);
        }
        self.sync_orders().await?;
        let at = now();
        let trade = &self.memory.trade;
        if !trade.can_fund_input(offer, budget, self.cash(), at) {
            return Ok(false);
        }
        if trade.orders_left() {
            return Ok(self.place(offer).await? > 0);
        }
        let Some(old) = trade.factory_slot(offer, at) else {
            return Ok(false);
        };
        // Cancelling changes the hangar. Re-quote the job before bidding
        // in case the inputs or a cheaper public ask have just arrived.
        self.release_ask(old, offer.ty).await
    }
    pub async fn sell_stock(&mut self, stock: &[Item]) -> Result<bool> {
        self.sell_available(stock, false).await
    }
    pub async fn sell_ore(&mut self, stock: &[Item]) -> Result<bool> {
        self.sell_available(stock, true).await
    }
    async fn sell_available(&mut self, stock: &[Item], ore_only: bool) -> Result<bool> {
        if !ore_only {
            if self.memory.trade.list_after > now() {
                return Ok(false);
            }
            self.memory.trade.list_after = now() + 25 + (self.slot % 12) as u64;
        }
        let here = self.c.session.station;
        let exchange = &self.w.fleet.exchange;
        let lane = usize::from(ore_only);
        let mut inspected = 0;
        let delivered = self.memory.trade.unloaded;
        let stored = self
            .memory
            .trade
            .asset_sale
            .filter(|&(station, _)| station == here && !ore_only);
        if stored.is_some() {
            self.memory.trade.asset_sale = None;
        }
        let outputs: Vec<_> = stock
            .iter()
            .filter(|i| self.memory.factory.for_sale(here, i))
            .copied()
            .collect();
        let hull = outputs
            .iter()
            .find(|i| {
                !ore_only
                    && i.id != self.c.session.ship
                    && i.quantity == 1
                    && !self.memory.trade.local_order(here, i.ty)
                    && self
                        .w
                        .chart
                        .types
                        .get(&i.ty)
                        .is_some_and(|k| k.category == 6)
            })
            .map(|i| i.ty);
        let priority = hull
            .or_else(|| outputs.first().map(|i| i.ty))
            .or(delivered)
            .or(stored.map(|(_, ty)| ty));
        let first = start_at(stock, priority, self.memory.trade.sale_from[lane]);
        let mut listing: Option<Listing> = None;
        for (next, lot) in lots(stock, first) {
            if inspected == QUOTES_PER_PASS {
                break;
            }
            let Some(k) = self.w.chart.types.get(&lot.stack.ty) else {
                continue;
            };
            let lot = if k.category == 6 {
                let Some(hull) = lot.consigned_hull(&outputs, self.c.session.ship) else {
                    continue;
                };
                hull
            } else {
                lot
            };
            let reserved = self.memory.factory.reserve(here, lot.stack.ty);
            let lot = if reserved {
                if ore_only
                    || !self.w.settings.manufacturing
                    || self.memory.trade.awaiting(lot.stack.ty)
                    || self.memory.trade.supplying(lot.stack.ty)
                {
                    continue;
                }
                let Some(surplus) = self
                    .memory
                    .factory
                    .buffer_for_sale(lot.stack.ty)
                    .and_then(|keep| lot.surplus(keep))
                else {
                    continue;
                };
                surplus
            } else {
                lot
            };
            if ore_only && !k.ore() || !k.market || matches!(k.category, 9 | 16) || k.civilian() {
                continue;
            }
            // Apply the reload reserve once, across packaged stacks. Both
            // the visible ask and a direct fill use this same capped lot.
            let keep = self.equipment_reserve(lot.stack.ty);
            let lot = if keep > 0 {
                let Some(spare) = lot.surplus(keep) else {
                    continue;
                };
                spare
            } else {
                lot
            };
            let item = lot.stack;
            inspected += 1;
            self.memory.trade.sale_from[lane] = next;
            let basis = self.memory.trade.basis(here, item.ty);
            let input = !ore_only
                && self.w.settings.manufacturing
                && matches!(item.ty, 36 | 37)
                && !self.memory.trade.open.iter().any(|o| o.ty == item.ty);
            let market = if priority == Some(item.ty) || input {
                exchange.live_book(self.c, item.ty).await?
            } else {
                exchange.book(self.c, item.ty).await?
            };
            if let Some(&bid) = market.bids.iter().find(|o| {
                self.bid_here(**o)
                    && !self.familiar(**o)
                    && lot.count(**o, i64::MAX) > 0
                    && fair_bid(o.price(), k.fair, basis)
            }) {
                let qty = lot.count(bid, i64::MAX);
                let Some(item) = self.prepare_lot(stock, item, bid, qty).await? else {
                    return Ok(false);
                };
                self.record.activity(format!("Selling {}", k.name));
                let sold = self
                    .place(Offer::sell(item, here, bid.price(), qty, 0))
                    .await?;
                if sold > 0 && delivered == Some(item.ty) {
                    self.memory.trade.unloaded = None;
                }
                return Ok(sold > 0);
            }
            if ore_only
                || listing.as_ref().is_some_and(|l| {
                    !input
                        || l.shortage.is_some()
                        || priority == Some(l.offer.ty)
                        || !mining::MATERIALS.contains(&l.offer.ty)
                })
                || self.memory.trade.local_order(here, item.ty)
            {
                continue;
            }
            let prices = self.prices(&market, item.ty, here, units(stock, item.ty), 0);
            let Some(price) = asking(
                prices.ask / 1.05,
                basis,
                market.lowest(here).map(Order::price),
            ) else {
                continue;
            };
            // Prefer immediate fills for ordinary supplies. A verified
            // factory hull with a viable order takes priority over them.
            let at = now();
            if input && let Some((gap, ceiling)) = demand::factory_lot(&market, item.ty, k.fair, at)
            {
                let qty = item.quantity.min(gap);
                let price = price.min(ceiling);
                if covers_listing(price, qty, basis, self.cash())
                    && let Some(sale) = self.memory.trade.listing(
                        Offer::sell(item, here, price, qty, 7),
                        Some(market),
                        at,
                    )
                {
                    listing = Some(sale);
                }
            } else if !reserved
                && listing.is_none()
                && covers_listing(price, item.quantity, basis, self.cash())
            {
                listing = self.memory.trade.listing(
                    Offer::sell(item, here, price, item.quantity, 7),
                    None,
                    at,
                );
                if listing.as_ref().is_some_and(|l| l.commits_hull(hull)) {
                    break;
                }
            }
        }
        if !ore_only {
            self.memory.trade.unloaded = None;
        }
        if let Some(Listing {
            offer,
            replace,
            shortage,
        }) = listing
        {
            if let Some(book) = shortage
                && !exchange.begin_supply(
                    (self.c.session.region, offer.ty),
                    &book,
                    self.c.session.character,
                )
            {
                return Ok(false);
            }
            if let Some(old) = replace {
                if self.release_ask(old, offer.ty).await? {
                    self.memory.trade.freed_slot = true;
                    return Ok(true);
                }
                return Ok(false);
            }
            self.record
                .activity(format!("Listing {}", self.w.chart.name(offer.ty)));
            let sold = self.place(offer).await?;
            return Ok(sold > 0
                || self
                    .memory
                    .trade
                    .open
                    .iter()
                    .any(|o| !o.bid && o.ty == offer.ty && o.station == here));
        }
        Ok(false)
    }
    /// If a fitting or ammunition purchase cannot be filled at a sensible
    /// price, leave genuine demand on the market for a nearby seller.
    pub async fn request_supply(
        &mut self,
        needs: &std::collections::BTreeMap<i64, i64>,
    ) -> Result<bool> {
        if !self.w.settings.buys()
            || self.cash() < 1400.
            || self.memory.trade.bid_after > now()
            || !self.memory.trade.can_bid(self.cash())
            || self.record.interrupted()
        {
            return Ok(false);
        }
        let here = self.c.session.station;
        for (&ty, &need) in needs {
            if ty == 483 && self.fit.miner.is_some_and(|m| m.online) && self.hold_hull_slot() {
                continue;
            }
            if self
                .memory
                .trade
                .open
                .iter()
                .any(|o| o.ty == ty && (o.bid || o.station == here))
                || self.memory.trade.paid.contains_key(&(here, ty))
            {
                continue;
            }
            let Some(kind) = self.w.chart.types.get(&ty) else {
                continue;
            };
            if !kind.market || kind.civilian() || kind.fair <= 0. || kind.fair > self.cash() {
                continue;
            }
            let book = self.w.fleet.exchange.book(self.c, ty).await?;
            let price = self.prices(&book, ty, here, 0, 0).bid;
            let Some(qty) = supply_lot(price, need, self.fitting_escrow(ty, self.cash())) else {
                continue;
            };
            if ty == 442
                && self.rookie()
                && !self.earned_income()
                && scanner_advertised(&book.bids, here, price, now())
            {
                continue;
            }
            if book.lowest(here).is_some_and(|o| o.price() <= price) {
                continue;
            }
            self.memory.trade.bid_after = now() + 600 + (self.slot % 150) as u64;
            self.record.activity(format!("Looking for {}", kind.name));
            let filled = self
                .place(Offer {
                    station: here,
                    ty,
                    qty,
                    price,
                    sell: None,
                    days: 3,
                })
                .await?;
            return Ok(filled > 0);
        }
        Ok(false)
    }
    /// Place genuine, escrow-backed buy orders for miners. Prefer a station
    /// with a live supplier. Do not cross this pilot's standing sell orders.
    pub async fn post_demand(&mut self, stock: &[Item]) -> Result<()> {
        let trade_role = matches!(self.career, Career::Trader | Career::Hauler);
        let funds = self.trading_cash(self.cash());
        let starting = funds < STARTER_LIMIT;
        if funds < 2400.
            || !self.w.settings.buys()
            || self.record.interrupted()
            || !self.memory.trade.can_bid(funds)
            || self.hold_hull_slot()
            || self.memory.trade.bid_after > now()
        {
            return Ok(());
        }
        self.memory.trade.bid_after =
            now() + if trade_role { 90 } else { 760 } + (self.slot % 20) as u64;
        if !trade_role && self.memory.trade.open.iter().any(|o| o.bid) {
            return Ok(());
        }
        let here = self.c.session.station;
        let exchange = &self.w.fleet.exchange;
        let mut options = super::mining::MATERIALS;
        let n = options.len();
        options.rotate_left((self.slot + now() as usize / 3600) % n);
        // Keep the first trader in each neighbourhood available for common
        // minerals. The others bid on different local supplies.
        if starting {
            // Stick to common minerals and Veldspar for the first small
            // order. A miner can sell directly into these without capital.
            options[..4].copy_from_slice(&starter_materials(self.career, self.slot));
        } else if self.memory.trade.open.is_empty() && (self.slot <= 2 || self.slot % 12 == 2) {
            let first = options.iter().position(|&ty| ty == 34).unwrap_or(0);
            options.swap(0, first);
        }
        for ty in options.into_iter().take(if starting { 4 } else { n }) {
            if !material_buyer(
                self.career,
                self.memory.trade.sales.exit(here, ty, now()).is_some(),
                self.w.settings.sells(),
            ) || units(stock, ty) > 0
                || self
                    .memory
                    .trade
                    .open
                    .iter()
                    .any(|o| o.ty == ty && o.station == here)
                || self.memory.trade.paid.contains_key(&(here, ty))
            {
                continue;
            }
            let Some(k) = self.w.chart.types.get(&ty) else {
                continue;
            };
            let market = exchange.book(self.c, ty).await?;
            if self.record.interrupted() || self.memory.trade.changed != self.c.sight.market_change
            {
                return Ok(());
            }
            let cash = self.cash();
            let available = self.trading_cash(self.c.sight.wallet.unwrap_or(cash).min(cash));
            if available < 2400. || starting != (available < STARTER_LIMIT) {
                return Ok(());
            }
            let prices = self.prices(&market, ty, here, 0, 0);
            let price = prices.bid;
            if price < 0.01 || k.civilian() {
                continue;
            }
            let share = if trade_role {
                (0.13 + prices.demand * 0.04).clamp(0.08, 0.18)
            } else {
                0.075
            };
            let (price, qty) = if starting {
                let Some(lot) = starter_lot(available, k.fair, price) else {
                    continue;
                };
                lot
            } else {
                (
                    price,
                    ((available * share / price).floor() as i64).min(20_000),
                )
            };
            let order = Offer {
                station: here,
                ty,
                qty,
                price,
                sell: None,
                days: 3,
            };
            let Some(order) = self.memory.trade.restock(order, k.fair, available, now()) else {
                continue;
            };
            if market.lowest(here).is_some_and(|ask| {
                ask.price() <= order.price && (ask.stock() || exchange.known(ask.id))
            }) || market.bids.iter().any(|bid| {
                self.bid_here(*bid) && bid.price() >= order.price && bid.quantity >= order.qty
            }) || starting && !exchange.begin_bid(here, ty, now())
            {
                continue;
            }
            self.record.activity(format!("Bidding on {}", k.name));
            self.place(order).await?;
            break;
        }
        Ok(())
    }
    /// Compare a genuine delivery to the best immediate bid before turning
    /// raw ore into minerals or tying it up in a week-long sell order.
    /// Miners can earn their first ISK this way without paying a listing fee.
    pub async fn deliver_to_bid(&mut self, stock: &[Item]) -> Result<Option<Destination>> {
        if !self.w.settings.hauling || !self.w.settings.sells() || self.record.interrupted() {
            return Ok(None);
        }
        let station = self.c.session.station;
        let exchange = &self.w.fleet.exchange;
        if self.memory.trade.unloaded.is_some() || self.memory.trade.delivery.is_some() {
            // sell_available gets first refusal at the destination. Do not
            // load the same cargo again ahead of the promised local sale.
            return Ok(None);
        }
        if let Some(id) = self.memory.trade.freight_bid.take() {
            exchange.release(id, self.c.session.character);
        }
        if self
            .memory
            .trade
            .import
            .is_some_and(|job| job.source != station)
        {
            return Ok(None); // pickup takes priority over an unrelated haul
        }
        let import = self.memory.trade.import.take();
        let mut claim = exchange.loading(self.c.session.character, import);
        let first = start_at(
            stock,
            import.map(|job| job.bid.ty),
            self.memory.trade.freight_from,
        );
        let mut best: Option<(f64, Lot, Order, i64, u8)> = None;
        let mut inspected = 0;
        'stock: for (next, lot) in lots(stock, first) {
            let item = lot.stack;
            if inspected == QUOTES_PER_PASS {
                break;
            }
            let Some(kind) = self.w.chart.types.get(&item.ty) else {
                continue;
            };
            if !kind.market
                || kind.civilian()
                || kind.volume <= 0.
                || kind.volume > self.fit.capacity
                || matches!(kind.category, 16 | 6 | 9)
                || self.memory.factory.reserve(station, item.ty)
                || self.reserved_module(item.ty)
            {
                continue;
            }
            inspected += 1;
            self.memory.trade.freight_from = next;
            let basis = self.memory.trade.basis(station, item.ty);
            let planned = import.filter(|job| job.bid.ty == item.ty);
            let cap = planned
                .map_or(i64::MAX, |job| job.qty)
                .min((self.fit.capacity / kind.volume).floor() as i64);
            let quotes = if planned.is_some() {
                exchange.live_book(self.c, item.ty).await?
            } else {
                exchange.book(self.c, item.ty).await?
            };
            let local = quotes
                .bids
                .iter()
                .find(|o| self.bid_here(**o) && !self.familiar(**o) && lot.count(**o, i64::MAX) > 0)
                .map_or(0., |o| o.price());
            for &o in &quotes.bids {
                if o.price() <= local || !fair_bid(o.price(), kind.fair, basis) {
                    break;
                }
                let count = lot.count(o, cap);
                if count == 0
                    || self.familiar(o)
                    || self.bid_here(o)
                    || exchange.busy(o.id, self.c.session.character)
                {
                    continue;
                }
                let Some(jumps) = self.reachable(o.system, 12) else {
                    continue;
                };
                let Some(gain) = haul_gain(o.price(), local, basis, count, jumps) else {
                    continue;
                };
                if planned.is_some_and(|job| job.bid.id == o.id && job.bid.cents <= o.cents) {
                    best = Some((gain, lot, o, count, jumps));
                    break 'stock;
                }
                if best.as_ref().is_none_or(|pick| pick.0 < gain) {
                    best = Some((gain, lot, o, count, jumps));
                }
            }
        }
        let Some((_, lot, expected, count, jumps)) = best else {
            return Ok(None);
        };
        let Some(dest) = self.station(expected.station) else {
            return Ok(None);
        };
        if self.record.interrupted() || !claim.route(expected.id, jumps) {
            return Ok(None);
        }
        let item = lot.stack;
        let hold = Container::Ship.list(self.c).await?;
        let kind = &self.w.chart.types[&item.ty];
        let free = (self.fit.capacity - used(&hold, &self.w.chart)).max(0.);
        // The wider scan uses a shared 15-second cache. Recheck the winning
        // bid, its remaining lot and the local alternative against the actual
        // free hold before committing a ship to the route.
        let current = exchange.live_book(self.c, item.ty).await?;
        let at = now();
        let Some(order) = refreshed_bid(&current, expected, at) else {
            return Ok(None);
        };
        let local = current
            .bids
            .iter()
            .find(|o| {
                o.active(at)
                    && self.bid_here(**o)
                    && !self.familiar(**o)
                    && lot.count(**o, i64::MAX) > 0
            })
            .map_or(0., |o| o.price());
        let qty = lot.count(order, count.min((free / kind.volume).floor() as i64));
        let basis = self.memory.trade.basis(station, item.ty);
        if self.record.interrupted()
            || self.memory.trade.changed != self.c.sight.market_change
            || self.familiar(order)
            || self.bid_here(order)
            || !fair_bid(order.price(), kind.fair, basis)
            || haul_gain(order.price(), local, basis, qty, jumps).is_none()
        {
            return Ok(None);
        }
        let Some(item) = self.prepare_lot(stock, item, order, qty).await? else {
            return Ok(None);
        };
        Container::Ship
            .add(self.c, item.id, station, Some(qty))
            .await?;
        let loaded = units(&Container::Ship.list(self.c).await?, item.ty) - units(&hold, item.ty);
        if loaded <= 0 {
            return Ok(None);
        }
        self.w.desk.supplies(
            self.slot,
            &self.w.chart,
            station,
            stock,
            Some((item.ty, loaded)),
        );
        let cost = self.memory.trade.sold(station, item.ty, loaded);
        self.memory.trade.delivery = Some(Consignment {
            station: order.station,
            ty: item.ty,
            qty: loaded,
            total_cents: cost,
        });
        self.memory.trade.freight_bid = claim.depart();
        self.record.event(format!(
            "Loaded {loaded} × {} for {}",
            kind.name,
            self.w.chart.system_name(dest.system)
        ));
        Ok(Some(dest))
    }
    pub fn pickup(&mut self) -> Option<Destination> {
        if !self.w.settings.hauling {
            return None;
        }
        let station = self.c.session.station;
        self.memory.trade.pickups.retain(|p| p.station != station);
        if let Some(job) = self.memory.trade.import {
            if job.source != station
                && let Some(dest) = self.station(job.source)
                && self.reachable(dest.system, 24).is_some()
            {
                return Some(dest);
            }
            self.memory.trade.import = None;
            self.exchange()
                .release(job.bid.id, self.c.session.character);
        }
        while let Some(job) = self.memory.trade.pickups.front() {
            if let Some(dest) = self.station(job.station)
                && self.reachable(dest.system, 24).is_some()
            {
                return Some(dest);
            }
            self.memory.trade.pickups.pop_front();
        }
        None
    }
    pub fn home(&self) -> Option<Destination> {
        let dest = self.station(self.memory.trade.home)?;
        (self.c.session.station != self.memory.trade.home
            && self.reachable(dest.system, 28).is_some())
        .then_some(dest)
    }
}

#[cfg(test)]
mod tests {
    use super::super::lots::shelf;
    use super::*;

    #[test]
    fn only_a_shortage_can_use_the_last_slot_for_spare_minerals() {
        let mut pilot = Portfolio::default();
        let at = 10_000;
        let book = Arc::new(book::Book::default());
        pilot.open = (1..=5)
            .map(|id| Order {
                id,
                station: 11,
                ty: 34,
                cents: 200,
                quantity: 500 * id,
                min: 1,
                days: 7,
                date: (11_644_473_600 + 100) * 10_000_000,
                ..Default::default()
            })
            .collect();
        let item = Item {
            id: 2,
            ty: 36,
            quantity: 7000,
            flag: 4,
            packaged: true,
        };
        let sale = Offer::sell(item, 22, 32., 625, 7);
        assert!(pilot.listing(sale, None, at).is_none());
        let tiny = Offer::sell(item, 22, 32., 20, 7);
        assert!(pilot.listing(tiny, Some(book.clone()), at).is_none());
        let choice = pilot.listing(sale, Some(book.clone()), at).unwrap();
        assert_eq!(choice.replace.unwrap().id, 1);
        assert_eq!(choice.offer.qty, 625);
        pilot.open.remove(0);
        assert!(pilot.listing(sale, None, at).is_none());
        assert!(
            pilot
                .listing(sale, Some(book), at)
                .unwrap()
                .replace
                .is_none()
        );
        pilot.open.pop();
        assert!(pilot.listing(sale, None, at).unwrap().replace.is_none());
    }

    #[test]
    fn the_last_slot_goes_to_the_delivered_tormentor_before_incidental_mexallon() {
        let at = 10_000;
        let hull = Item {
            id: 11,
            ty: 591,
            flag: 4,
            packaged: true,
            quantity: 1,
        };
        let ore = Item {
            id: 12,
            ty: 36,
            quantity: 77,
            ..hull
        };
        let mut p = Portfolio::default();
        p.open = [483, 1230, 35, 38]
            .into_iter()
            .enumerate()
            .map(|(id, ty)| Order {
                id: id as i64 + 1,
                ty,
                bid: ty == 483,
                station: 61,
                quantity: 1,
                min: 1,
                cents: 500,
                days: 7,
                date: (11_644_473_600 + at as i64 - 1) * 10_000_000,
                ..Order::default()
            })
            .collect();
        p.produced(61, hull.ty, 1, 2_600_000);
        let offer = Offer::sell(hull, 61, 36_000., 1, 7);
        assert!(p.can_offer_hull(61, hull.ty, 36_000., 90_000., at));
        assert!(!p.can_offer_hull(61, hull.ty, 36_000., 100., at));
        let first = start_at(&[ore, hull], Some(hull.ty), 0);
        let mut shelf = lots(&[ore, hull], first).into_iter();
        let chosen = shelf.next().unwrap().1.consigned_hull(&[hull], 99).unwrap();
        assert_eq!(chosen.stack.id, hull.id);
        let sale = p.listing(offer, None, at).unwrap();
        assert!(sale.commits_hull(Some(hull.ty)));
        assert!(!sale.commits_hull(None));
        assert_eq!(shelf.next().unwrap().1.stack.id, ore.id);
        // A fresh full book is protected. After an hour a cheaper,
        // unsold mineral ask can be released through the server.
        p.open.push(Order {
            id: 5,
            ty: 1228,
            ..p.open[1]
        });
        assert!(!p.can_offer_hull(61, hull.ty, 36_000., 90_000., at));
        assert!(p.listing(offer, None, at).is_none());
        assert!(p.can_offer_hull(61, hull.ty, 36_000., 90_000., at + 3600));
        let later = p.listing(offer, None, at + 3600).unwrap();
        assert!(!later.replace.unwrap().bid);
        assert!(later.commits_hull(Some(hull.ty)));
        p.open[4].ty = hull.ty;
        assert!(!p.can_offer_hull(61, hull.ty, 36_000., 90_000., at + 3600));
    }

    #[test]
    fn both_sale_paths_use_only_the_exact_consigned_hull() {
        let hull = Item {
            id: 11,
            ty: 583,
            flag: 4,
            packaged: true,
            quantity: 1,
        };
        let bid = Order {
            bid: true,
            station: 61,
            ty: hull.ty,
            quantity: 5,
            min: 1,
            cents: 3_000_000,
            ..Order::default()
        };
        for quantity in [1, 5] {
            let spare = Item {
                id: 12,
                quantity,
                ..hull
            };
            let stock = [hull, spare];
            let first = start_at(&stock, Some(hull.ty), 0);
            let grouped = lots(&stock, first)[0].1;
            assert_eq!(grouped.stack.id, spare.id);
            let lot = grouped.consigned_hull(&[hull], 99).unwrap();
            let qty = lot.count(bid, i64::MAX);
            let immediate = Offer::sell(lot.stack, 61, bid.price(), qty, 0);
            let listing = Offer::sell(lot.stack, 61, 32_000., lot.stack.quantity, 7);
            for offer in [immediate, listing] {
                assert_eq!(offer.sell.unwrap().id, hull.id);
                assert_eq!(offer.qty, 1);
            }
            assert_eq!(lot.count(Order { min: 2, ..bid }, i64::MAX), 0);
            assert!(grouped.consigned_hull(&[], 99).is_none());
            assert!(grouped.consigned_hull(&[hull], hull.id).is_none());
        }
    }

    #[test]
    fn a_duplicate_scanner_request_must_be_a_viable_local_buy_order() {
        let first = Order {
            ty: 442,
            station: 8,
            bid: true,
            quantity: 2,
            min: 1,
            cents: 166_000,
            days: 3,
            ..Default::default()
        };
        let live = |order| scanner_advertised(&[order], 8, 1700., 100);
        assert!(live(first));
        assert!(!scanner_advertised(&[first], 8, 1700., 259200));
        for other in [
            Order {
                station: 9,
                ..first
            },
            Order { ty: 34, ..first },
            Order {
                bid: false,
                ..first
            },
            Order { days: 365, ..first },
            Order { cents: 1, ..first },
            Order { min: 2, ..first },
            Order {
                quantity: 0,
                ..first
            },
        ] {
            assert!(!live(other));
        }
    }
    #[test]
    fn only_ship_to_a_live_buyer_whose_remaining_lot_justifies_the_trip() {
        let bid = Order {
            ty: 34,
            id: 15,
            station: 8,
            quantity: 200,
            min: 20,
            cents: 200,
            bid: true,
            date: (11_644_473_600 + 50) * 10_000_000,
            days: 1,
            ..Order::default()
        };
        let mut book = book::Book::default();
        assert!(refreshed_bid(&book, bid, 100).is_none());
        for invalid in [
            Order { id: 17, ..bid },
            Order { cents: 190, ..bid },
            Order { station: 19, ..bid },
            Order { bid: false, ..bid },
            Order { quantity: 0, ..bid },
        ] {
            book.bids = vec![invalid];
            assert!(refreshed_bid(&book, bid, 100).is_none());
        }
        book.bids = vec![Order {
            quantity: 35,
            ..bid
        }];
        assert!(refreshed_bid(&book, bid, 86_450).is_none());
        let current = refreshed_bid(&book, bid, 100).unwrap();
        assert_eq!(current.count(200), 35);
        assert_eq!(current.count(12), 0);
        assert!(haul_gain(bid.price(), 1.70, 1.50, 200, 3).is_some());
        assert!(haul_gain(current.price(), 1.70, 1.50, current.count(200), 3).is_none());
        assert!(haul_gain(current.price(), 0., 0., current.count(200), 3).is_some());
    }
    #[test]
    fn only_merchants_fund_unproven_material_markets() {
        for job in [
            Career::Miner,
            Career::Hunter,
            Career::Salvager,
            Career::Scout,
        ] {
            assert!(!material_buyer(job, false, true));
            assert!(material_buyer(job, true, true));
            assert!(!material_buyer(job, true, false));
        }
        for job in [Career::Trader, Career::Hauler] {
            assert!(material_buyer(job, false, true));
            assert!(!material_buyer(job, true, false));
        }
        let starters = [
            (Career::Trader, 2),
            (Career::Hauler, 4),
            (Career::Trader, 14),
            (Career::Hauler, 16),
        ]
        .map(|(job, slot)| starter_materials(job, slot)[0]);
        assert_eq!(starters, [34, 1230, 1228, 35]);
    }
    #[test]
    fn starter_demand_spreads_over_mined_and_refined_goods_with_a_real_reserve() {
        let mut seen = std::collections::HashSet::new();
        let mut trade = Portfolio::default();
        for (slot, duty, expected, guide) in [
            (1, Career::Miner, 35, 8.),
            (2, Career::Trader, 34, 2.),
            (3, Career::Hunter, 1228, 14.997),
            (4, Career::Hauler, 1230, 6.006),
        ] {
            let first = starter_materials(duty, slot)[0];
            assert_eq!(first, expected);
            assert!(seen.insert(first));
            let quote = pricing::Tape::default().rates(
                &book::Book::default(),
                pricing::Valuation {
                    station: 100,
                    ty: first,
                    base: guide,
                    held: 0,
                    owner: slot as i64,
                    exclude: 0,
                },
            );
            let (price, qty) = starter_lot(5000., guide, quote.bid).unwrap();
            let bid = Offer {
                station: 100,
                ty: first,
                qty,
                price,
                sell: None,
                days: 3,
            };
            assert!(bid.required_cash() <= 1500.);
            assert!(fair_bid(price, guide, 0.));
        }
        assert!(trade.can_bid(5000.));
        trade.open.push(Order {
            bid: true,
            ..Order::default()
        });
        assert!(!trade.can_bid(3500.));
        assert!(trade.can_bid(8500.));
        trade.open[0].bid = false;
        assert!(trade.can_bid(3500.));
    }
    #[test]
    fn a_cashless_pilot_can_sell_an_ordinary_drop_directly_without_paying_a_broker() {
        let item = Item {
            ty: 521,
            id: 120,
            quantity: 1,
            packaged: true,
            flag: 4,
        };
        let bid = Order {
            ty: 521,
            station: 10,
            cents: 184_000,
            quantity: 500,
            min: 1,
            days: 3650,
            bid: true,
            ..Order::default()
        };
        assert!(fair_bid(bid.price(), 2000., 0.));
        let qty = lots(&[item], 0)[0].1.count(bid, i64::MAX);
        let direct = Offer::sell(item, 10, bid.price(), qty, 0);
        assert_eq!(direct.required_cash(), 0.);
        assert_eq!(Offer { days: 7, ..direct }.required_cash(), 100.);
        assert_eq!(
            Offer {
                sell: None,
                ..direct
            }
            .required_cash(),
            1840.
        );
        assert_eq!(direct.confirmed(&[]), 0);
        assert_eq!(
            direct.confirmed(&[Fill {
                station: 10,
                ty: 521,
                price: 1840.,
                qty: 1,
                ..Fill::default()
            }]),
            1
        );
    }
    #[test]
    fn a_standing_sale_must_recover_tax_broker_minimum_and_stock_cost() {
        assert!(!covers_listing(100., 5, 96., 500.));
        assert!(!covers_listing(10., 200, 8., 199.));
        assert!(covers_listing(10., 200, 8., 200.));
        assert!(!covers_listing(100., 500, 97.01, 5000.));
        assert!(covers_listing(100., 500, 96., 5000.));
    }
    #[test]
    fn a_mined_delivery_needs_real_unloading_and_is_never_a_market_receipt() {
        let mut p = Portfolio {
            delivery: Some(Consignment {
                station: 8,
                ty: 1230,
                qty: 272,
                total_cents: 0,
            }),
            ..Default::default()
        };
        p.arrived();
        p.received_units(8, 1228, 30);
        assert_eq!(p.unloaded, None);
        p.received_units(8, 1230, 272);
        assert_eq!(p.unloaded, Some(1230));
        assert!(p.delivery.is_none());
        assert!(p.paid.is_empty());
        assert!(p.cursor.is_none());
    }
    #[test]
    fn incoming_freight_keeps_its_cost_and_gets_the_first_sale_attempt() {
        let mut p = Portfolio {
            delivery: Some(Consignment {
                station: 8,
                ty: 34,
                qty: 140,
                total_cents: 140 * 123,
            }),
            ..Default::default()
        };
        p.arrived();
        p.received_units(8, 35, 100);
        assert_eq!(p.delivery.unwrap().qty, 140);
        assert_eq!(p.basis(8, 34), 0.);
        p.received_units(8, 34, 120);
        assert_eq!(p.delivery.unwrap().qty, 20);
        p.received_units(8, 34, 20);
        let stack = Item {
            id: 1,
            ty: 34,
            flag: 4,
            quantity: 12,
            packaged: true,
        };
        let stock = [
            Item {
                id: 2,
                ty: 35,
                ..stack
            },
            stack,
            Item {
                id: 3,
                quantity: 140,
                ..stack
            },
            Item {
                id: 4,
                quantity: 999,
                packaged: false,
                ..stack
            },
        ];
        assert_eq!(start_at(&stock, p.unloaded, 0), 2);
        assert_eq!(p.basis(8, 34), 1.23);
        assert!(p.delivery.is_none());
        p.arrived();
        assert_eq!(start_at(&stock, p.unloaded, 0), 0);
    }
    #[test]
    fn fitting_supplies_follow_only_confirmed_pickup_and_unload_quantities() {
        let mut p = Portfolio::default();
        for (ty, qty, cents) in [(185, 300, 240), (483, 2, 130_000)] {
            let total_cents = i128::from(qty) * i128::from(cents);
            p.add_stock(8, ty, qty, total_cents);
            p.queue(Consignment {
                station: 8,
                ty,
                qty,
                total_cents,
            });
        }
        p.move_supply(8, 9, 185, 120);
        p.move_supply(8, 9, 483, 2);
        assert_eq!(p.pickups.len(), 1);
        assert_eq!(p.pickups[0].qty, 180);
        assert_eq!(p.paid[&(8, 185)].qty, 180);
        assert_eq!(p.basis(8, 483), 0.);
        p.received_units(9, 483, 1);
        p.received_units(9, 185, 121);
        assert_eq!(p.paid[&(9, 185)].qty, 120);
        assert_eq!(p.paid[&(9, 483)].qty, 1);
        assert_eq!(p.basis(9, 483), 1300.);
        p.received_units(11, 483, 1);
        assert_eq!(p.paid[&(11, 483)].qty, 1);
        assert!(p.supplies.is_empty() && p.unloaded.is_none());
    }
    #[test]
    fn a_first_bounty_can_finance_one_order_with_fees_and_a_reserve() {
        for balance in [2400., 4000., 7799.] {
            let (bid, qty) = starter_lot(balance, 2., 1.93).unwrap();
            assert!(fair_bid(bid, 2., 0.));
            assert!(bid < 1.93);
            let cost = bid * qty as f64 + 100.;
            assert!(cost <= balance * 0.30);
            assert!(cost < 1.98 * qty as f64 - 100.);
        }
        assert!(starter_lot(4000., 6.006, 5.70).is_some());
        assert!(starter_lot(0., 6., 5.).is_none());
        assert!(starter_lot(3500., 1., 0.).is_none());
        assert!(starter_lot(4000., 2700., 2500.).is_none());
        assert!(starter_lot(4000., 6., 1.).is_none());
    }
    #[test]
    fn equipment_requests_leave_a_reserve_and_never_exceed_the_missing_lot() {
        assert_eq!(supply_lot(1500., 1, 4000.), Some(1));
        assert_eq!(supply_lot(9272., 1, 4000.), None);
        assert_eq!(supply_lot(10., 150, 4000.), Some(112));
        assert_eq!(supply_lot(10., 150, 8500.), Some(150));
        assert_eq!(supply_lot(3., 50, 1600.), None);
        assert_eq!(supply_lot(0., 100, 1800.), None);
        assert_eq!(supply_lot(0.01, 0, 10000.), None);
    }
    #[test]
    fn quote_windows_reach_the_back_of_the_hangar_and_survive_stack_merges() {
        let stock = (1..=95)
            .map(|id| Item {
                id,
                ty: 34,
                flag: 4,
                quantity: 20,
                packaged: id > 20,
            })
            .collect::<Vec<_>>();
        let mut start = 0;
        let mut seen = Vec::new();
        for n in [1, 15, 15, 15, 15, 15] {
            for (next, item) in shelf(&stock, start).take(n) {
                seen.push(item.id);
                start = next;
            }
        }
        assert_eq!(seen[..75], (21..=95).collect::<Vec<_>>());
        assert_eq!(seen[75], 21);
        assert_eq!(shelf(&stock[90..], start).count(), 5);
        assert_eq!(shelf(&[], start).count(), 0);
    }
    #[test]
    fn purchased_ore_keeps_its_cost_until_sold_or_set_aside_for_sale() {
        let mut trade = Portfolio::default();
        assert!(trade.can_refine(8, 1230));
        trade.add_stock(8, 1230, 400, 400 * 523);
        assert!(!trade.can_refine(8, 1230));
        assert!(trade.can_refine(9, 1230));
        assert!(trade.can_refine(8, 1228));
        let order = Order {
            station: 8,
            ty: 1230,
            quantity: 200,
            ..Order::default()
        };
        trade.open.extend([
            order,
            Order {
                station: 9,
                ..order
            },
            Order { bid: true, ..order },
        ]);
        assert!(!trade.can_refine(8, 1230));
        trade.sold(8, 1230, 200);
        assert!(trade.can_refine(8, 1230));
        assert_eq!(trade.basis(8, 1230), 5.23);
        trade.open.clear();
        assert!(!trade.can_refine(8, 1230));
        trade.sold(8, 1230, 200);
        assert!(trade.can_refine(8, 1230));
    }
    #[test]
    fn a_sale_or_refit_reopens_demand_without_erasing_the_rest_of_the_stack() {
        let mut p = Portfolio::default();
        p.add_stock(8, 34, 7, 7 * 100);
        p.add_stock(8, 34, 3, 3 * 200);
        assert_eq!(p.basis(8, 34), 1.30);
        p.sold(8, 34, 9);
        assert_eq!(p.basis(8, 34), 1.30);
        p.sold(8, 34, 1);
        assert_eq!(p.basis(8, 34), 0.);
        p.add_stock(9, 483, 1, 5000);
        p.reconcile_hangar(9, &[]);
        assert_eq!(p.basis(9, 483), 0.);
    }
    #[test]
    fn freight_requires_a_real_premium_and_compares_with_a_local_sale() {
        assert_eq!(haul_gain(5., 6., 1., 200, 1), None);
        assert_eq!(haul_gain(5., 0., 5., 200, 1), None);
        assert_eq!(haul_gain(5., 4.9, 0., 1, 1), None);
        assert_eq!(haul_gain(5., 0., 0., 0, 0), None);
        assert!(haul_gain(5., 0., 0., 3000, 8).is_some());
        assert!(haul_gain(6., 4., 0., 3000, 1) > haul_gain(7., 4., 0., 3000, 6));
    }
    #[test]
    fn bought_goods_are_not_churned_at_a_loss() {
        assert!(!fair_bid(10., 10., 10.));
        assert!(fair_bid(12., 10., 10.));
        assert_eq!(asking(100., 0., Some(4.)), Some(82.));
        assert_eq!(asking(0., 0., None), None);
        assert_eq!(asking(100., 100., Some(80.)), Some(104.));
    }
}

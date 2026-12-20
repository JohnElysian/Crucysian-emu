//! A region's ask summary has no entry for a commodity with only buy orders.
//! Include those raw materials in the normal sweep. A miner uses these public
//! quotes to plan a trip. At the station the actual book decides the sale.
use super::{Order, Pilot, book::Book, station::fair_bid};
use crate::sight::Contact;
use std::collections::HashMap;

pub(super) const MATERIALS: [i64; 12] =
    [34, 1230, 1228, 35, 18, 1224, 36, 20, 1227, 17470, 17471, 37];

#[derive(Default)]
pub(super) struct Materials {
    probe: usize,
    next: u64,
    bids: HashMap<i64, (u64, Vec<Order>)>,
    workers: HashMap<i64, u64>,
    next_prospector: u64,
}
impl Materials {
    pub fn probe(&mut self, at: u64) -> Option<i64> {
        if at < self.next {
            return None;
        }
        let item = MATERIALS[self.probe];
        self.probe = (self.probe + 1) % MATERIALS.len();
        self.next = at + 6;
        Some(item)
    }
    pub fn observe(&mut self, ty: i64, book: &Book, t: u64) {
        if !MATERIALS.contains(&ty) {
            return;
        }
        // Keep the best quote at each station, including remote stations
        // that might be much closer to a different miner in the same region.
        let mut stations = std::collections::HashSet::new();
        let quotes = book
            .bids
            .iter()
            .copied()
            .filter(|o| o.usable() && o.ty == ty && stations.insert(o.station))
            .collect::<Vec<_>>();
        if quotes.is_empty() {
            self.forget(ty);
        } else {
            self.bids.insert(ty, (t + 150, quotes));
        }
    }
    pub fn forget(&mut self, ty: i64) {
        self.bids.remove(&ty);
    }
    pub fn current(&self, at: u64) -> Vec<Order> {
        self.bids
            .values()
            .filter(|(until, _)| *until > at)
            .flat_map(|(_, b)| b.iter().copied())
            .collect()
    }
    /// A single buyer should not divert a whole station of idle traders.
    /// This hint never prevents a pilot who already has cargo from selling.
    pub fn assign(&mut self, id: i64, at: u64) -> bool {
        self.workers.retain(|_, until| *until > at);
        if self.workers.len() >= 1024 || self.workers.contains_key(&id) {
            return false;
        }
        self.workers.insert(id, at + 180);
        true
    }
    /// A single refining portion can cover several small orders. Recruit
    /// one miner per region per half hour, only against a recent public bid.
    pub fn prospect(&mut self, id: i64, at: u64) -> bool {
        if self.next_prospector > at
            || !self.bids.get(&37).is_some_and(|(until, bids)| {
                *until > at
                    && bids
                        .iter()
                        .any(|b| b.id == id && b.bid && b.active(at) && b.usable())
            })
        {
            return false;
        }
        self.next_prospector = at + 1800;
        true
    }
}
fn incentive(quote: Order, base: f64, volume: f64, hold: f64, jumps: u8) -> f64 {
    if !quote.bid || base <= 0. || volume <= 0. || hold <= 0. || quote.price() < base * 0.65 {
        return 0.;
    }
    let count = quote.count((hold / volume).floor() as i64);
    // A small order at an extravagant price should not draw all the miners.
    let fraction = (count as f64 * volume / hold).clamp(0., 1.);
    let value = (quote.price() / base).min(1.5);
    fraction.sqrt() * value / (1. + f64::from(jumps) * 0.35)
}

/// An early trip should finish an order, cover the time spent leaving the
/// belt and take a meaningful amount of ore out of the hold. Larger orders
/// can wait until the normal cargo threshold.
fn early_lot(q: Order, units: i64, volume: f64, capacity: f64, base: f64, basis: f64) -> bool {
    q.bid
        && q.usable()
        && q.count(units) == q.quantity
        && q.quantity as f64 * volume >= capacity * 0.10
        && q.price() * q.quantity as f64 * 0.99 >= 700.
        && fair_bid(q.price(), base, basis)
}
impl Pilot<'_> {
    /// Use the regional observations already collected by the fleet. A
    /// legitimate local bid is a reason to mine, never a guaranteed sale.
    pub(crate) fn supply_local_buyer(&self) -> bool {
        if !self.w.settings.sells() || !self.w.settings.mining {
            return false;
        }
        let at = super::now();
        let region = self.c.session.region;
        let exchange = self.exchange();
        exchange.materials(region).into_iter().any(|order| {
            if order.system != self.c.session.system
                || !order.active(at)
                || self.memory.trade.has_order(order.id)
                || exchange.unavailable(order.id)
            {
                return false;
            }
            let Some(k) = self.w.chart.types.get(&order.ty) else {
                return false;
            };
            k.ore()
                && incentive(order, k.fair, k.volume, self.fit.capacity, 0) >= 0.10
                && exchange.assign_miner(region, order.id, at)
        })
    }
    pub fn choose_rock(&self, range: f64) -> Option<Contact> {
        self.choose_accessible_rock(range, |_| true)
    }

    pub(crate) fn choose_accessible_rock(
        &self,
        range: f64,
        accessible: impl Fn(&Contact) -> bool,
    ) -> Option<Contact> {
        let me = self.c.sight.me()?;
        let s = &self.w.settings;
        let mut wanted = HashMap::<i64, f64>::new();
        if s.sells() {
            for quote in self.exchange().materials(self.c.session.region) {
                if self.memory.trade.has_order(quote.id) {
                    continue;
                }
                let Some(k) = self.w.chart.types.get(&quote.ty).filter(|k| k.ore()) else {
                    continue;
                };
                let Some(jumps) = self.reachable(quote.system, if s.hauling { 8 } else { 0 })
                else {
                    continue;
                };
                let value = incentive(quote, k.fair, k.volume, self.fit.capacity, jumps);
                if value > 0. {
                    wanted
                        .entry(quote.ty)
                        .and_modify(|n| *n = n.max(value))
                        .or_insert(value);
                }
            }
        }
        self.c
            .sight
            .contacts
            .values()
            .filter_map(|c| {
                if c.hidden || !self.w.chart.types.get(&c.ty).is_some_and(|k| k.ore()) {
                    return None;
                }
                let d = me.distance(c);
                if d > 95_000. {
                    return None;
                }
                let demand = wanted.get(&c.ty).copied().unwrap_or(0.);
                // Prefer useful ore already in range. Trade off a small amount
                // of approach time for an order that could absorb a whole hold.
                let effort = if let Some(score) = self
                    .memory
                    .factory
                    .mining_priority(self.c.session.system, c.ty)
                {
                    if score <= 0. {
                        return None;
                    }
                    (d - range).max(0.) + 0.025 * d - 50_000. * score
                } else {
                    (d - range).max(0.) + 0.025 * d - 16_000. * demand
                };
                accessible(c).then_some((effort, c))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.id.cmp(&b.1.id)))
            .map(|(_, rock)| *rock)
    }
    pub(crate) async fn early_ore_sale(
        &mut self,
        ty: i64,
        units: i64,
        occupied: f64,
    ) -> anyhow::Result<Option<crate::navigation::Destination>> {
        let at = super::now();
        let capacity = self.fit.capacity;
        if !self.w.settings.sells()
            || self.memory.trade.early_sale_after > at
            || self.memory.trade.delivery.is_some()
            || self.record.interrupted()
            || self.memory.end_shift
            || capacity <= 0.
            || occupied < capacity * 0.20
            || self
                .w
                .desk
                .pressure
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(None);
        }
        let Some(kind) = self.w.chart.types.get(&ty).filter(|k| k.ore()) else {
            return Ok(None);
        };
        let exchange = &self.w.fleet.exchange;
        let pilot = self.c.session.character;
        let Some(order) = exchange
            .materials(self.c.session.region)
            .into_iter()
            .filter(|q| {
                q.ty == ty
                    && q.system == self.c.session.system
                    && q.active(at)
                    && !self.memory.trade.has_order(q.id)
                    && !exchange.unavailable(q.id)
                    && early_lot(
                        *q,
                        units,
                        kind.volume,
                        capacity,
                        kind.fair,
                        self.memory.trade.basis(q.station, ty),
                    )
            })
            .max_by_key(|q| {
                (
                    !q.stock() && !exchange.known(q.id),
                    q.cents.saturating_mul(q.quantity),
                )
            })
        else {
            return Ok(None);
        };
        let Some(dest) = self
            .station(order.station)
            .filter(|d| d.system == order.system)
        else {
            return Ok(None);
        };
        // Claim before refreshing so a busy belt sends at most one request
        // for this lead. A claim cannot force the buyer to keep an order open.
        let mut claim = exchange.loading(pilot, None);
        if !claim.route(order.id, 0) {
            return Ok(None);
        }
        let actual = exchange.live_book(self.c, ty).await?;
        let current = actual.bids.iter().find(|q| {
            self.bid_at(**q, order.station, order.system)
                && !self.memory.trade.has_order(q.id)
                && q.count(units) > 0
        });
        if self.record.interrupted()
            || self.memory.end_shift
            || !current.is_some_and(|q| {
                q.id == order.id
                    && q.cents >= order.cents
                    && q.active(super::now())
                    && early_lot(
                        *q,
                        units,
                        kind.volume,
                        capacity,
                        kind.fair,
                        self.memory.trade.basis(order.station, ty),
                    )
            })
        {
            return Ok(None);
        }
        self.memory.trade.early_sale_after = at + 240 + (self.slot % 61) as u64;
        // This is the actual ore observed in the hold. The normal unload
        // confirmation gives it first refusal at the local book, without
        // counting the delivery as a sale or assigning a purchase cost.
        self.memory.trade.delivery = Some(super::Consignment {
            station: order.station,
            ty,
            qty: units,
            total_cents: 0,
        });
        self.memory.trade.freight_bid = claim.depart();
        Ok(Some(dest))
    }
    pub fn ore_buyer(&self, ty: i64) -> Option<crate::navigation::Destination> {
        if !self.w.settings.sells() {
            return None;
        }
        let kind = self.w.chart.types.get(&ty)?;
        let mut best = None;
        for q in self.exchange().materials(self.c.session.region) {
            if q.system != self.c.session.system
                || q.ty != ty
                || self.memory.trade.has_order(q.id)
                || !q.active(super::now())
                || self.exchange().busy(q.id, self.c.session.character)
            {
                continue;
            }
            let score = incentive(q, kind.fair, kind.volume, self.fit.capacity, 0);
            if score > 0. && best.is_none_or(|(previous, _)| previous < score) {
                best = Some((score, q.station));
            }
        }
        self.station(best?.1)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_partial_hold_can_finish_a_real_local_order_but_not_a_token_bid() {
        let veldspar = Order {
            bid: true,
            quantity: 272,
            cents: 515,
            min: 1,
            station: 10,
            ..Default::default()
        };
        let enough = |o, n| early_lot(o, n, 0.1, 120., 6.006, 0.);
        assert!(enough(veldspar, 274));
        assert!(!enough(veldspar, 271));
        assert!(!enough(
            Order {
                quantity: 5,
                cents: 1_000_000,
                ..veldspar
            },
            275
        ));
        assert!(!enough(
            Order {
                cents: 130,
                ..veldspar
            },
            275
        ));
        assert!(!enough(
            Order {
                bid: false,
                ..veldspar
            },
            275
        ));
        assert!(!early_lot(veldspar, 300, 0.1, 120., 6., 5.10));
        assert!(early_lot(
            Order {
                quantity: 108,
                cents: 1285,
                ..veldspar
            },
            180,
            0.15,
            120.,
            14.997,
            0.
        ));
    }
    #[test]
    fn only_a_current_isogen_bid_can_recruit_a_regional_prospector() {
        let mut m = Materials::default();
        let quote = Order {
            ty: 37,
            id: 500,
            bid: true,
            cents: 12_000,
            quantity: 20,
            station: 10,
            days: 7,
            date: 116444736000000000,
            ..Default::default()
        };
        let mut book = Book::default();
        book.bids.push(quote);
        m.observe(37, &book, 10);
        assert!(!m.prospect(501, 11));
        assert!(m.prospect(500, 12));
        assert!(!m.prospect(500, 13));
        assert!(!m.prospect(500, 1812));
        m.observe(37, &book, 1813);
        assert!(m.prospect(500, 1814));
    }

    #[test]
    fn a_local_bid_can_attract_one_extra_worker_between_market_visits() {
        let mut demand = Materials::default();
        assert!(demand.assign(1, 10));
        assert!(!demand.assign(1, 189));
        assert!(demand.assign(2, 189));
        assert!(demand.assign(1, 190));
        assert_eq!(demand.workers.len(), 2);
    }
    #[test]
    fn buy_only_materials_rotate_and_expire() {
        let mut m = Materials::default();
        assert_eq!(m.probe(1), Some(34));
        assert_eq!(m.probe(2), None);
        assert_eq!(m.probe(7), Some(1230));
        let bid = Order {
            bid: true,
            station: 4,
            ty: 1230,
            cents: 600,
            min: 1,
            quantity: 1000,
            ..Default::default()
        };
        let book = Book {
            asks: vec![],
            bids: vec![
                bid,
                Order { cents: 500, ..bid },
                Order { station: 8, ..bid },
            ],
        };
        m.observe(1230, &book, 20);
        assert_eq!(m.current(30).len(), 2);
        assert!(m.current(175).is_empty());
        m.observe(1230, &Book::default(), 180);
        assert!(m.current(181).is_empty());
    }
    #[test]
    fn useful_reachable_demand_beats_a_token_order() {
        let q = Order {
            bid: true,
            cents: 600,
            min: 1,
            quantity: 1000,
            ..Default::default()
        };
        let rate = |o, jumps| incentive(o, 6., 0.1, 100., jumps);
        assert!(rate(q, 0) > rate(q, 4));
        assert!(
            rate(q, 4)
                > rate(
                    Order {
                        quantity: 1,
                        cents: 500_000,
                        ..q
                    },
                    0
                )
        );
        assert_eq!(
            rate(
                Order {
                    min: 1001,
                    quantity: 1002,
                    ..q
                },
                0
            ),
            0.
        );
        assert_eq!(rate(Order { cents: 99, ..q }, 0), 0.);
    }
}

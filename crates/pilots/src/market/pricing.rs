//! Price discovery uses the local book and local receipts. No price feed,
//! manufactured candles, treasury or edits to other players' orders.
use super::{
    Order, Pilot, Result, STARTER_LIMIT, book::Book, broker_reserve, cents, nice, sales::Listings,
};
use crate::{identity::mix, settings::now, wire::Arg::*};
use std::{collections::HashMap, sync::Mutex};

#[derive(Clone, Copy, Default)]
struct Turnover {
    last: u64,
    mean: f64,
    size: f64,
    flow: f64,
}
impl Turnover {
    fn decay(self, at: u64) -> f64 {
        // The weight of a receipt halves each hour.
        (-(at.saturating_sub(self.last) as f64) / 3600.).exp2()
    }
    fn observe(&mut self, price: f64, qty: i64, bought: bool, at: u64) {
        if !price.is_finite() || price <= 0. || qty <= 0 {
            return;
        }
        let old = self.decay(at) * self.size;
        let amount = (qty as f64).sqrt().min(32.);
        self.mean = (self.mean * old + price * amount) / (old + amount);
        self.flow =
            (self.flow * self.decay(at) + if bought { amount } else { -amount }).clamp(-100., 100.);
        self.size = (old + amount).min(100.);
        self.last = at;
    }
}
#[derive(Default)]
pub(super) struct Tape(Mutex<HashMap<(i64, i64), Turnover>>);

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Prices {
    pub bid: f64,
    pub ask: f64,
    pub demand: f64,
    pub ceiling: f64,
}
#[derive(Clone, Copy)]
pub(super) struct Valuation {
    pub station: i64,
    pub ty: i64,
    pub base: f64,
    pub held: i64,
    pub owner: i64,
    pub exclude: i64,
}
impl Tape {
    pub fn fill(&self, place: i64, ty: i64, qty: i64, price: f64, bought: bool) {
        let mut data = self.0.lock().unwrap();
        let t = now();
        if data.len() >= 16_384 {
            data.retain(|_, v| v.last + 6 * 3600 > t);
        }
        if data.len() < 16_384 || data.contains_key(&(place, ty)) {
            data.entry((place, ty))
                .or_default()
                .observe(price, qty, bought, t);
        }
    }
    pub fn rates(&self, book: &Book, v: Valuation) -> Prices {
        let recent = self
            .0
            .lock()
            .unwrap()
            .get(&(v.station, v.ty))
            .copied()
            .unwrap_or_default();
        quote(book, v, recent, now())
    }
}
fn quote(book: &Book, v: Valuation, recent: Turnover, t: u64) -> Prices {
    let reference = book
        .asks
        .iter()
        .find(|o| o.stock() && o.station == v.station)
        .or_else(|| book.asks.iter().find(|o| o.stock()))
        .map_or(v.base, |o| o.price());
    if !(0.01..=1e12).contains(&reference) {
        return Prices::default();
    }
    let local = |o: &&Order| o.station == v.station && !o.stock() && o.id != v.exclude;
    let depth = |orders: &[Order]| {
        orders
            .iter()
            .filter(local)
            .filter(|o| o.price() >= reference * 0.45 && o.price() <= reference * 1.65)
            .map(|o| (o.quantity as f64).ln_1p().min(8.))
            .sum::<f64>()
            .min(80.)
    };
    let supply = depth(&book.asks);
    let demand = depth(&book.bids);
    let imbalance = (demand - supply) / (demand + supply + 3.);
    let weight = (recent.decay(t) * recent.size / 8.).min(1.);
    let paid = recent.mean.clamp(reference * 0.75, reference * 1.25);
    let centre = reference + weight * 0.45 * (paid - reference);
    let momentum = (recent.flow * recent.decay(t) / 12.).tanh();
    let pressure = (imbalance * 0.20 + momentum * 0.065).clamp(-0.24, 0.24);
    // Each character has its own patience, margin, and reservation price.
    // Identity is stable. An empty market cannot move because a timer fired.
    let variation = mix((v.owner as u64).rotate_left(31) ^ v.ty as u64);
    let taste = 0.965 + (variation % 71) as f64 * 0.001;
    let spread = 0.035 + ((variation >> 9) % 38) as f64 * 0.001;
    let overhang = (v.held.max(0) as f64).ln_1p().min(10.) * 0.008;
    let value = centre * taste * (1. + pressure - overhang);
    let ceiling = nice((centre * 1.21).min(reference * 1.32));
    Prices {
        bid: nice(value * (1. - spread)).max(0.01).min(ceiling),
        ask: nice(value * (1. + spread)).max(0.01),
        demand: imbalance,
        ceiling,
    }
}
/// Modifying an order charges at least 100 ISK, even when lowering the
/// price. A higher buy limit also needs more escrow. For a resale, include
/// every outstanding fee and tax before deciding to pay the broker again.
fn can_adjust(o: Order, desired: f64, basis: f64, cash: f64, listings: &Listings) -> bool {
    let old = o.price() * o.quantity as f64;
    let new = desired * o.quantity as f64;
    let delta = new - old;
    let fee = broker_reserve(delta.max(0.));
    if !desired.is_finite()
        || desired <= 0.
        || delta.abs() < 175.
        || (desired / o.price() - 1.).abs() < 0.04
        || cash < fee + 100.
    {
        return false;
    }
    if o.bid {
        // Small starter bids already budget for entry and exit fees. The
        // extra minimum fee and higher unit cost can consume that margin.
        cash >= STARTER_LIMIT && delta.max(0.) + fee <= cash * 0.15
    } else {
        listings.covers(o, desired, basis, cash)
    }
}
impl Pilot<'_> {
    pub(super) fn prices(
        &self,
        book: &Book,
        ty: i64,
        station: i64,
        held: i64,
        exclude: i64,
    ) -> Prices {
        let base = self.w.chart.types.get(&ty).map_or(0., |k| k.fair);
        self.exchange().tape.rates(
            book,
            Valuation {
                ty,
                station,
                base,
                held,
                exclude,
                owner: self.c.session.character,
            },
        )
    }
    /// Only reprice at the pilot's current station, after the normal five
    /// minute lock, when the value of the change warrants a real broker fee.
    pub(super) async fn reprice(&mut self) -> Result<()> {
        let t = now();
        if self.cash() < 300. || self.memory.trade.adjust_after > t {
            return Ok(());
        }
        self.memory.trade.adjust_after = t + 180 + mix(self.slot as u64 ^ t) % 210;
        let here = self.c.session.station;
        let s = &self.w.settings;
        let starter = self.cash() < STARTER_LIMIT;
        // Wait until there is a local order we could actually adjust.
        // A single personal wallet read then covers every inherited ask.
        let p = &mut self.memory.trade;
        if s.sells() && p.listings.needs_journal(&p.open, here, t) {
            let fees = super::fees::debits(self.c).await?;
            if p.changed != self.c.sight.market_change {
                p.adjust_after = now() + 10;
                return Ok(());
            }
            p.listings.recover(&p.open, &fees);
        }
        let mut orders: Vec<_> = self
            .memory
            .trade
            .open
            .iter()
            .copied()
            .filter(|o| {
                o.station == here
                    && !(starter && o.bid)
                    && o.active(t)
                    && o.age(t) > 360
                    && (if o.bid {
                        // Leave fitting bids to the equipment buyer. A price
                        // change spends a fee and restarts the five-minute
                        // cancellation lock before the fitting pass runs.
                        s.buys()
                            && self
                                .w
                                .chart
                                .types
                                .get(&o.ty)
                                .is_some_and(|k| !matches!(k.category, 7 | 8))
                    } else {
                        s.sells() && self.memory.trade.listings.tracked(*o)
                    })
            })
            .collect();
        orders.sort_unstable_by_key(|o| o.date);
        for o in orders.into_iter().take(3) {
            let Some(kind) = self.w.chart.types.get(&o.ty) else {
                continue;
            };
            if kind.civilian() {
                continue;
            }
            let book = self.w.fleet.exchange.book(self.c, o.ty).await?;
            // A partial fill can arrive while waiting for the public book.
            // A modification names only the order ID and new price, so get
            // the new personal quantity before risking another minimum fee.
            if self.memory.trade.changed != self.c.sight.market_change {
                self.memory.trade.adjust_after = now() + 10;
                return Ok(());
            }
            let prices = self.prices(&book, o.ty, here, if o.bid { 0 } else { o.quantity }, o.id);
            if prices.bid <= 0. {
                continue;
            }
            let basis = self.memory.trade.basis(here, o.ty);
            let aged = (o.age(t) as f64 / 86400.).clamp(0., 1.);
            let desired = nice(if o.bid {
                prices.bid * (1. + 0.03 * aged)
            } else {
                (prices.ask * (1. - 0.06 * aged)).max(basis * 1.035)
            });
            let available = self.c.sight.wallet.unwrap_or_else(|| self.cash());
            let available = if o.bid {
                self.trading_cash(available)
            } else {
                available
            };
            if desired > prices.ceiling
                || !can_adjust(o, desired, basis, available, &self.memory.trade.listings)
                || o.bid
                    && book.lowest(here).is_some_and(|ask| {
                        ask.price() <= desired && (ask.stock() || self.exchange().known(ask.id))
                    })
                || self.record.interrupted()
            {
                continue;
            }
            let result = self
                .send_order(
                    "ModifyCharOrder",
                    vec![
                        I(o.id),
                        F(desired),
                        B(o.bid),
                        I(here),
                        I(o.system),
                        F(o.price()),
                        I(o.range),
                        I(o.quantity),
                        I(o.date),
                    ],
                )
                .await;
            if matches!(result, Ok(false)) {
                return Ok(());
            }
            self.exchange().changed(self.c.session.region, o.ty);
            result?;
            if o.bid {
                self.memory.trade.fees.repriced(o.id, desired);
            } else {
                self.memory.trade.listings.repriced(o.id, desired);
            }
            if self.reconcile().await?.is_empty() {
                // The fee and any escrow change are real wallet movements
                // even when the modified order has no matching counterparty.
                crate::inventory::wallet(self.c, self.record).await?;
            }
            if self
                .memory
                .trade
                .open
                .iter()
                .any(|r| r.id == o.id && r.cents == cents(desired))
            {
                self.record.event(format!(
                    "Repriced {} · {:.2} to {desired:.2} ISK",
                    kind.name,
                    o.price()
                ));
            }
            break;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn value() -> Valuation {
        Valuation {
            station: 2,
            ty: 34,
            base: 100.,
            held: 0,
            owner: 10005,
            exclude: 0,
        }
    }
    fn order(id: i64, bid: bool) -> Order {
        Order {
            id,
            bid,
            station: 2,
            quantity: 1000,
            cents: 10000,
            ..Default::default()
        }
    }
    #[test]
    fn local_seed_anchors_prices_in_preference_to_a_cheaper_remote_station() {
        let remote = Order {
            station: 11,
            days: 3650,
            cents: 6000,
            ..order(1, false)
        };
        let local = Order {
            days: 3650,
            ..order(2, false)
        };
        let rates = |asks| {
            quote(
                &Book {
                    asks,
                    ..Book::default()
                },
                value(),
                Turnover::default(),
                100,
            )
        };
        assert_eq!(rates(vec![remote, local]).ask, rates(vec![local]).ask);
        assert!(rates(vec![remote]).ask < rates(vec![local]).ask);
    }
    #[test]
    fn repricing_reserves_both_broker_fees_and_any_extra_escrow() {
        let ask = Order {
            quantity: 30,
            ..order(1, false)
        };
        let mut listings = Listings::default();
        listings.listed(ask, ask.quantity, 80.);
        let allowed = |o, desired, basis, cash| can_adjust(o, desired, basis, cash, &listings);
        assert!(!allowed(ask, 90., 85., 500.));
        assert!(allowed(ask, 90., 80., 500.));
        let bid = Order { bid: true, ..ask };
        assert!(!allowed(bid, 110., 0., 2200.));
        assert!(!allowed(bid, 110., 0., 5000.));
        assert!(allowed(bid, 110., 0., 8000.));
        assert!(!allowed(bid, 100.01, 0., 8000.));
        assert!(!allowed(
            Order {
                quantity: 120,
                ..bid
            },
            110.,
            0.,
            8000.
        ));
    }
    #[test]
    fn a_round_trip_in_the_ask_price_would_burn_the_original_margin() {
        let original = Order {
            quantity: 1000,
            cents: 125,
            ..order(7, false)
        };
        let raised = Order {
            cents: 145,
            date: 155,
            ..original
        };
        let mut p = super::super::Portfolio::default();
        p.listings.listed(original, 1000, 1.);
        assert!(can_adjust(original, 1.45, 1., 5000., &p.listings));
        p.listings.repriced(original.id, 1.45);
        p.reconnect();
        p.listings.refresh(&[raised]);
        p.listings.refresh(&[raised]);
        // 1,250 less 12.50 tax and three 100 ISK fees nets only 937.50.
        // Re-reading the same order must not count the first edit twice.
        assert!(!can_adjust(raised, 1.25, 0., 5000., &p.listings));
        assert!(can_adjust(raised, 1.67, 1., 5000., &p.listings));
        let mut restarted = Listings::default();
        restarted.refresh(&[raised]);
        assert!(!can_adjust(raised, 1.67, 0., 5000., &restarted));
    }
    #[test]
    fn competition_inventory_and_fills_have_direction() {
        let empty = Book::default();
        let v = value();
        let rates = |book: &Book| quote(book, v, Turnover::default(), 100);
        let base = rates(&empty);
        let surplus = Book {
            asks: vec![order(1, false)],
            ..Book::default()
        };
        let shortage = Book {
            bids: vec![order(2, true)],
            ..Book::default()
        };
        assert!(rates(&surplus).ask < base.ask && rates(&shortage).bid > base.bid);
        assert!(
            quote(
                &empty,
                Valuation { held: 10_000, ..v },
                Turnover::default(),
                100
            )
            .ask < base.ask
        );
        assert_eq!(
            quote(
                &surplus,
                Valuation { exclude: 1, ..v },
                Turnover::default(),
                200
            )
            .ask,
            base.ask
        );
        let mut tape = Turnover::default();
        tape.observe(115., 400, true, 100);
        assert!(quote(&empty, v, tape, 110).ask > base.ask);
        assert_eq!(quote(&empty, v, tape, 86400 * 2).bid, base.bid);
    }
    #[test]
    fn implausible_orders_do_not_set_the_market() {
        let mut outlier = order(20, false);
        outlier.cents = 500_000_000;
        let book = Book {
            asks: vec![outlier],
            ..Book::default()
        };
        let mut turnover = Turnover::default();
        turnover.observe(50_000_000., 1000, true, 120);
        let prices = quote(&book, value(), turnover, 120);
        assert!(prices.ceiling <= 132. && prices.ask < 150.);
        assert_eq!(prices.demand, 0.);
    }
}

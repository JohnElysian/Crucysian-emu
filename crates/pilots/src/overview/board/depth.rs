//! Supply and demand from the latest personal order reports. The Orders
//! feed only has room for 128 lines across the whole population and cannot
//! stand in for these totals. Opening this view never queries the server.
use super::{Catalog, HashMap, LIMIT, ORDER_AGE, Order, Serialize};
use std::cmp::Reverse;

const MARKETS: usize = 32;

#[derive(Clone, Default, Debug, PartialEq, Serialize)]
pub struct Side {
    units: i64,
    orders: usize,
    pilots: usize,
    best: f64,
    station: String,
    checked: u64,
}

#[derive(Clone, Default, Debug, PartialEq, Serialize)]
pub struct Market {
    ty: i64,
    item: String,
    bids: Side,
    asks: Side,
}

#[derive(Default)]
struct Totals {
    units: i64,
    orders: usize,
    pilots: usize,
    last: Option<usize>,
    best: Option<(i64, u64, i64)>,
}

impl Totals {
    // All reports of a slot are visited together, even if the pilot has
    // multiple orders for an item across stations or on both sides.
    fn add(&mut self, slot: usize, o: &Order, checked: u64) {
        self.units = self.units.saturating_add(o.quantity);
        self.orders += 1;
        if self.last != Some(slot) {
            self.last = Some(slot);
            self.pilots += 1;
        }
        let rank = (if o.bid { o.cents } else { -o.cents }, checked, o.station);
        if self.best.is_none_or(|v| rank > v) {
            self.best = Some(rank);
        }
    }
    fn display(self, stations: &HashMap<i64, String>) -> Side {
        let Some((cents, checked, id)) = self.best else {
            return Side::default();
        };
        Side {
            units: self.units,
            orders: self.orders,
            pilots: self.pilots,
            best: cents.unsigned_abs() as f64 / 100.,
            station: stations
                .get(&id)
                .cloned()
                .unwrap_or_else(|| format!("Station {id}")),
            checked,
        }
    }
}

#[derive(Default)]
pub(super) struct Reports {
    // One bounded report per pilot. Names belong to the static catalog
    // and are shared across all reports, including the large trade hubs.
    slots: HashMap<usize, (u64, Box<[Order]>)>,
    types: HashMap<i64, String>,
    stations: HashMap<i64, String>,
    dirty: bool,
    expires: Option<u64>,
}

impl Reports {
    pub(super) fn observe(&mut self, slot: usize, chart: &Catalog, orders: &[Order], at: u64) {
        let current: Box<[_]> = orders
            .iter()
            .filter(|o| o.usable() && !o.stock() && o.active(at))
            .take(LIMIT)
            .copied()
            .collect();
        if current.is_empty() {
            self.dirty |= self.slots.remove(&slot).is_some();
            return;
        }
        for o in &current {
            self.types
                .entry(o.ty)
                .or_insert_with(|| chart.name(o.ty).to_owned());
            if let Some(label) = chart.station_names.get(&o.station) {
                self.stations
                    .entry(o.station)
                    .or_insert_with(|| label.clone());
            }
        }
        self.slots.insert(slot, (at, current));
        self.dirty = true;
    }

    pub(super) fn snapshot(&mut self, at: u64) -> Option<Vec<Market>> {
        if !self.dirty && self.expires.is_none_or(|due| due > at) {
            return None;
        }
        self.dirty = false;
        let mut next = u64::MAX;
        let mut grouped = HashMap::<i64, [Totals; 2]>::new();
        self.slots.retain(|&slot, (checked, rows)| {
            let valid = checked.saturating_add(ORDER_AGE);
            if at >= valid {
                return false;
            }
            let mut live = false;
            for o in rows.iter().filter(|o| o.active(at)) {
                live = true;
                next = next.min(valid).min(o.expires_at());
                grouped.entry(o.ty).or_default()[usize::from(o.bid)].add(slot, o, *checked);
            }
            live
        });
        self.expires = (next != u64::MAX).then_some(next);
        let mut rows: Vec<_> = grouped.into_iter().collect();
        rows.sort_unstable_by_key(|(ty, [a, b])| (Reverse(a.orders + b.orders), *ty));
        Some(
            rows.into_iter()
                .take(MARKETS)
                .map(|(ty, [asks, bids])| Market {
                    ty,
                    item: self.types[&ty].clone(),
                    bids: bids.display(&self.stations),
                    asks: asks.display(&self.stations),
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn order(id: i64, bid: bool, cents: i64, quantity: i64) -> Order {
        Order {
            id,
            ty: 34,
            station: 100 + id,
            bid,
            cents,
            quantity,
            min: 1,
            date: 116444736000000000,
            days: 1,
            ..Default::default()
        }
    }
    #[test]
    fn revisiting_a_station_replaces_the_portfolio_and_prices_come_from_the_correct_side() {
        let mut data = Reports::default();
        let c = Catalog::default();
        let first = [
            order(1, true, 170, 300),
            order(2, false, 205, 15),
            order(3, true, 173, 16),
        ];
        for at in [50, 51] {
            data.observe(1, &c, &first, at);
        }
        data.observe(
            2,
            &c,
            &[order(4, true, 171, 40), order(5, false, 199, 20)],
            52,
        );
        let view = data.snapshot(54).unwrap();
        assert_eq!(view.len(), 1);
        let r = &view[0];
        assert_eq!(
            (r.bids.units, r.bids.orders, r.bids.pilots, r.bids.best),
            (356, 3, 2, 1.73)
        );
        assert_eq!((r.asks.units, r.asks.pilots, r.asks.best), (35, 2, 1.99));
        assert_eq!(r.bids.station, "Station 103");
        assert_eq!(r.asks.station, "Station 105");
        assert!(data.snapshot(54).is_none());
        data.observe(2, &c, &[], 56);
        let r = &data.snapshot(56).unwrap()[0];
        assert_eq!((r.asks.units, r.asks.best, r.bids.checked), (15, 2.05, 51));
        assert!(data.snapshot(51 + ORDER_AGE).unwrap().is_empty());
    }
    #[test]
    fn personal_depth_outlasts_the_feed_but_never_counts_expired_or_seed_orders() {
        let c = Catalog::default();
        let mut data = Reports::default();
        for slot in 1..=LIMIT + 5 {
            let ask = order(slot as i64, false, 125, 4);
            let npc = Order { days: 365, ..ask };
            data.observe(slot, &c, &[ask, npc], 86_000);
        }
        let r = &data.snapshot(86_100).unwrap()[0];
        assert_eq!(r.asks.pilots, LIMIT + 5);
        assert_eq!(r.bids, Side::default());
        assert!(data.snapshot(86_400).unwrap().is_empty());
        assert!(data.slots.is_empty());
    }
}

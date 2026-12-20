//! Small, owner-only views over previously read client inventory and orders.
//! No polling of stations for the dashboard and no inferred transactions.
use super::{Catalog, Desk, Frame, now};
use crate::{inventory::Item, market::book::Order};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};

mod depth;

const LIMIT: usize = 128;
const STOCK_AGE: u64 = 30 * 60;
const ORDER_AGE: u64 = 10 * 60;
#[derive(Clone, Serialize, Default, Debug, PartialEq)]
pub struct Line {
    time: u64,
    slot: usize,
    item: String,
    system: String,
    location: String,
    station: i64,
    quantity: i64,
    buy: bool,
    price: f64,
}
impl Line {
    fn at(c: &Catalog, slot: usize, station: i64, ty: i64, quantity: i64) -> Self {
        let system = c.station_system.get(&station).copied().unwrap_or(0);
        Self {
            time: now(),
            slot,
            station,
            quantity,
            item: c.name(ty).to_owned(),
            system: c.system_name(system).to_owned(),
            location: c
                .station_names
                .get(&station)
                .cloned()
                .unwrap_or_else(|| format!("Station {station}")),
            ..Self::default()
        }
    }
}
#[derive(Default, Clone, Serialize)]
pub struct BoardView {
    pub offers: VecDeque<Line>,
    pub stock: VecDeque<Line>,
    pub depth: Vec<depth::Market>,
}
#[derive(Default)]
pub(super) struct Board {
    view: BoardView,
    depth: depth::Reports,
    changed: bool,
    revision: u64,
}
impl Board {
    // A station read replaces the previous stacks there. An order read
    // replaces the entire portfolio, including orders now filled or cancelled.
    fn replace(&mut self, slot: usize, station: Option<i64>, lines: Vec<Line>) {
        let rows = if station.is_some() {
            &mut self.view.stock
        } else {
            &mut self.view.offers
        };
        let before = rows.len();
        rows.retain(|r| r.slot != slot || station.is_some_and(|id| r.station != id));
        self.changed |= rows.len() != before || !lines.is_empty();
        for line in lines.into_iter().take(LIMIT).rev() {
            rows.push_front(line);
        }
        rows.truncate(LIMIT);
    }
    pub(super) fn append(&mut self, frame: &mut Frame) {
        let view = &mut self.view;
        if let Some(latest) = self.depth.snapshot(frame.time) {
            self.changed |= view.depth != latest;
            view.depth = latest;
        }
        for (rows, ttl) in [(&mut view.offers, ORDER_AGE), (&mut view.stock, STOCK_AGE)] {
            let before = rows.len();
            rows.retain(|v| frame.time.saturating_sub(v.time) < ttl);
            self.changed |= rows.len() != before;
        }
        // Full snapshots (including the CLI) cannot consume a change for
        // a subscribed owner window. Each window has its own baseline.
        if frame.revision > 0 && self.changed {
            self.revision = frame.revision;
            self.changed = false;
        }
        if frame.baseline == 0 || frame.baseline < self.revision {
            frame.board = Some(view.clone());
        }
    }
}

impl Desk {
    pub fn orders(&self, slot: usize, chart: &Catalog, rows: &[Order]) {
        let lines = rows
            .iter()
            .filter(|o| o.usable() && !o.stock())
            .take(LIMIT)
            .map(|o| Line {
                buy: o.bid,
                price: o.price(),
                ..Line::at(chart, slot, o.station, o.ty, o.quantity)
            })
            .collect();
        let mut board = self.board.lock().unwrap_or_else(|p| p.into_inner());
        board.depth.observe(slot, chart, rows, now());
        board.replace(slot, None, lines);
    }
    pub fn supplies(
        &self,
        slot: usize,
        chart: &Catalog,
        station: i64,
        items: &[Item],
        removed: Option<(i64, i64)>,
    ) {
        let mut totals = HashMap::new();
        for item in items {
            if item.flag == 4
                && item.packaged
                && item.quantity > 0
                && chart
                    .types
                    .get(&item.ty)
                    .is_some_and(|k| k.market && !k.civilian() && (k.ore() || k.mineral()))
            {
                let count = totals.entry(item.ty).or_insert(0_i64);
                *count = count.saturating_add(item.quantity);
            }
        }
        if let Some((ty, qty)) = removed
            && let Some(count) = totals.get_mut(&ty)
        {
            *count = count.saturating_sub(qty.max(0));
        }
        let mut piles = totals
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .collect::<Vec<_>>();
        piles.sort_unstable_by_key(|&(kind, n)| (std::cmp::Reverse(n), kind));
        let lines = piles
            .into_iter()
            .take(6)
            .map(|(ty, n)| Line::at(chart, slot, station, ty, n))
            .collect();
        self.board
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(slot, Some(station), lines);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog::Kind, settings::Settings};
    #[test]
    fn stock_is_physical_recent_and_separate_from_executions() {
        let mut chart = Catalog::default();
        chart.types.insert(
            34,
            Kind {
                group: 18,
                category: 4,
                name: "Tritanium".into(),
                market: true,
                ..Default::default()
            },
        );
        chart.station_names.insert(7, "Trading post".into());
        let desk = Desk::new(&Settings::default());
        desk.add("Miner");
        let ore = Item {
            id: 100,
            ty: 34,
            flag: 4,
            quantity: 175,
            packaged: true,
        };
        desk.supplies(
            1,
            &chart,
            7,
            &[ore, Item { id: 101, ..ore }, Item { flag: 5, ..ore }],
            Some((34, 100)),
        );
        let f = desk.changes(0);
        let rows = f.board.unwrap();
        assert_eq!(rows.stock[0].quantity, 250);
        assert_eq!(rows.stock[0].location, "Trading post");
        assert!(rows.offers.is_empty() && f.market.is_empty() && f.trades == 0);
        assert!(desk.changes(f.revision).board.is_none());
        desk.supplies(1, &chart, 7, &[], None);
        let bid = Order {
            id: 20,
            bid: true,
            ty: 34,
            station: 7,
            cents: 174,
            quantity: 600,
            min: 1,
            days: 3,
            ..Default::default()
        };
        desk.orders(1, &chart, &[bid]);
        let cli = desk.report(true).board.unwrap();
        assert!(cli.stock.is_empty());
        assert_eq!(cli.offers[0].price, 1.74);
        let fast = desk.changes(f.revision);
        let slow = desk.changes(f.revision);
        assert_eq!(fast.board.unwrap().offers, slow.board.unwrap().offers);
        desk.orders(1, &chart, &[]);
        assert!(desk.changes(slow.revision).board.unwrap().offers.is_empty());
    }
    #[test]
    fn each_page_is_bounded_and_supplies_outlast_orders() {
        let mut board = Board::default();
        for slot in 1..=400 {
            let line = Line {
                slot,
                station: 7,
                time: 100,
                ..Default::default()
            };
            board.replace(slot, None, vec![line.clone()]);
            board.replace(slot, Some(7), vec![line]);
        }
        let mut f = Frame {
            time: 100,
            revision: 40,
            ..Default::default()
        };
        board.append(&mut f);
        let data = f.board.take().unwrap();
        assert_eq!(data.offers.len(), LIMIT);
        assert_eq!(data.stock[0].slot, 400);
        f.baseline = 40;
        f.revision += 1;
        f.time += ORDER_AGE;
        board.append(&mut f);
        let data = f.board.take().unwrap();
        assert!(data.offers.is_empty());
        assert_eq!(data.stock.len(), LIMIT);
        f.baseline = f.revision;
        f.revision += 1;
        f.time += STOCK_AGE;
        board.append(&mut f);
        assert!(f.board.unwrap().stock.is_empty());
    }
}

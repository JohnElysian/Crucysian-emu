//! A tip is a destination, never an order. Pilots share only public offers
//! someone already saw in their region. The traveller must ask again after
//! entering the new region. Stale or depleted offers expire without a retry.
use super::*;
use std::collections::HashMap;

const FRESH: u64 = 900;

#[derive(Default)]
pub(crate) struct Suppliers {
    stock: HashMap<(i64, i64), (u64, Vec<Listing>)>,
}
impl Suppliers {
    pub(crate) fn observe(&mut self, area: i64, ty: i64, at: u64, asks: &[Listing]) {
        if !planning::STARTERS.contains(&ty) && !planning::FRIGATES.contains(&ty) {
            return;
        }
        // One long-lived public offer per system. Never suggest travelling
        // to an unverified blueprint copy or to a pilot's own sell order.
        let mut leads = Vec::<Listing>::new();
        for &o in asks {
            if o.ty == ty
                && !o.bid
                && o.usable()
                && o.stock()
                && o.count(1) == 1
                && !leads.iter().any(|r| r.system == o.system)
            {
                leads.push(o);
                if leads.len() == 12 {
                    break;
                }
            }
        }
        self.stock.retain(|_, (t, _)| at.saturating_sub(*t) < FRESH);
        self.stock.remove(&(area, ty));
        if !leads.is_empty() && self.stock.len() < 512 {
            self.stock.insert((area, ty), (at, leads));
        }
    }
    pub(crate) fn remove(&mut self, key: (i64, i64)) {
        self.stock.remove(&key);
    }
    pub(crate) fn tips(&self, area: i64, ty: i64, at: u64, budget: f64) -> Vec<Listing> {
        self.stock
            .iter()
            .filter(|&(&(region, item), (read, _))| {
                region != area && item == ty && at.saturating_sub(*read) < FRESH
            })
            .flat_map(|(_, (_, offers))| offers.iter().copied())
            .filter(|o| o.price() <= budget)
            .collect()
    }
}

impl Pilot<'_> {
    pub(super) fn supplier_visit(&mut self, prints: &[(i64, f64)]) -> bool {
        if prints.is_empty()
            || !self.w.settings.cooperation
            || !self.w.settings.hauling
            || !self.w.settings.buys()
            || self.memory.factory.next_scout > now()
            || self.record.interrupted()
            || !self.memory.trade.free_to_refit(self.c.session.station)
        {
            return false;
        }
        let chart = &self.w.chart;
        let at = now();
        let mut choices = Vec::new();
        for &(ty, limit) in prints {
            let quotes = self.w.fleet.exchange.suppliers.lock().unwrap().tips(
                self.c.session.region,
                ty,
                at,
                limit,
            );
            for q in quotes {
                if let Some(steps) = self.reachable(q.system, 12)
                    && chart.station_system.get(&q.station) == Some(&q.system)
                    && self.factory_near(q.station).is_some()
                {
                    choices.push((steps, q.cents, q.station, q.system, ty));
                }
            }
        }
        let Some((_, _, station, system, ty)) = choices.into_iter().min() else {
            return false;
        };
        let desk = &mut self.memory.factory;
        desk.next_scout = at + 1800;
        desk.scout = Some(station);
        desk.next_search = 0;
        let reason = format!(
            "Checking a report of {} for sale in {}.",
            chart.name(ty),
            chart.system_name(system)
        );
        self.record.event(reason.clone());
        self.report_factory(
            station,
            chart.industry.recipes[&ty].product,
            0,
            "Sourcing",
            reason,
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_tips_are_fresh_distinct_affordable_and_invalidated_on_change() {
        let mut traders = Suppliers::default();
        let a = Listing {
            ty: 1074,
            station: 13,
            system: 9,
            cents: 1500000,
            quantity: 1,
            min: 1,
            days: 365,
            ..Default::default()
        };
        traders.observe(
            1,
            1074,
            1,
            &[
                Listing { days: 90, ..a },
                Listing { bid: true, ..a },
                Listing { quantity: 0, ..a },
            ],
        );
        assert!(traders.tips(2, 1074, 2, 16000.).is_empty());
        traders.observe(1, 1074, 10, &[a, a]);
        assert_eq!(traders.tips(2, 1074, 10, 15000.).len(), 1);
        assert!(traders.tips(1, 1074, 10, 16000.).is_empty());
        assert!(traders.tips(2, 1074, 10, 14999.).is_empty());
        assert!(traders.tips(2, 1074, 910, 15000.).is_empty());
        traders.observe(1, 1074, 20, &[]);
        assert!(traders.tips(2, 1074, 21, 15000.).is_empty());
        traders.observe(1, 1074, 22, &[a]);
        traders.remove((1, 1074));
        assert!(traders.tips(2, 1074, 23, 15000.).is_empty());
        traders.observe(1, 946, 24, &[Listing { ty: 946, ..a }]);
        assert_eq!(traders.tips(2, 946, 25, 15000.).len(), 1);
    }
}

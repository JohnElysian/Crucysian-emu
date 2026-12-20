//! Short-lived requests from cooperative pilots. Never use the owner's
//! dashboard, another pilot's wallet or a database query for a decision.
use super::{
    Pilot,
    planning::{MODELS, models},
};
const _: () = assert!(MODELS <= 64);
use std::{collections::HashMap, sync::Mutex};

#[derive(Clone, Copy)]
struct Request {
    region: i64,
    expires: u64,
    wanted: u64,
    ready: u64,
}

#[derive(Default)]
pub(crate) struct ShipDemand(Mutex<HashMap<usize, Request>>);

#[derive(Default, Clone, Copy)]
pub(super) struct Customers {
    local: usize,
    ready: usize,
    away: usize,
}
impl Customers {
    /// Stock some ships while beginners earn, then raise production
    /// when buyers can pay. Customers often have two suitable models.
    pub(super) fn buyers(self) -> usize {
        self.ready
    }
    pub(super) fn funded(self) -> bool {
        self.ready > 0
    }
    pub(super) fn promotions(self) -> i64 {
        (self.ready.div_ceil(3).min(5)) as i64
    }
    pub(super) fn stock(self) -> i64 {
        (self.ready.div_ceil(2) + (self.local - self.ready).div_ceil(16)).clamp(1, 24) as i64
    }
    pub(super) fn priority(self, listed: i64) -> i64 {
        let shortage = (self.stock() - listed).max(0);
        let buyers = self.ready * 4 + self.local + self.away.min(6);
        shortage * 20 + buyers.min(80) as i64
    }
}
impl ShipDemand {
    pub(crate) fn remove(&self, slot: usize) {
        self.0.lock().unwrap().remove(&slot);
    }
    pub(super) fn customers(&self, region: i64, seller: usize, at: u64) -> [Customers; MODELS] {
        let mut result = [Customers::default(); MODELS];
        for (&slot, request) in self.0.lock().unwrap().iter() {
            if slot == seller || request.expires <= at {
                continue;
            }
            let mut wanted = request.wanted;
            while wanted != 0 {
                let i = wanted.trailing_zeros() as usize;
                let bit = 1_u64 << i;
                wanted &= !bit;
                let count = &mut result[i];
                if request.region == region {
                    count.local += 1;
                    count.ready += usize::from(request.ready & bit != 0);
                } else if request.ready & bit != 0 {
                    count.away += 1;
                }
            }
        }
        result
    }
}
impl Pilot<'_> {
    pub(crate) fn report_ship_interest(&mut self, at: u64) {
        let settings = &self.w.settings;
        if !settings.cooperation
            || !settings.manufacturing
            || !settings.buys()
            || self.memory.factory.next_interest > at
        {
            return;
        }
        self.memory.factory.next_interest = at + 60 + self.slot as u64 % 23;
        let mut wanted = 0u64;
        let mut ready = 0u64;
        if self.c.session.region > 0 && !self.record.interrupted() && !self.memory.end_shift {
            let cash = self.cash();
            for (i, bp) in models().enumerate() {
                let Some(recipe) = self.w.chart.industry.recipes.get(&bp) else {
                    continue;
                };
                if self.production_hull(recipe.product) {
                    wanted |= 1 << i;
                    if self.w.chart.types[&recipe.product].fair
                        <= self.upgrade_budget(cash, recipe.product)
                    {
                        ready |= 1 << i;
                    }
                }
            }
        }
        let board = &self.w.fleet.ship_demand;
        if wanted == 0 {
            board.remove(self.slot);
        } else {
            board.0.lock().unwrap().insert(
                self.slot,
                Request {
                    region: self.c.session.region,
                    expires: at + 180,
                    wanted,
                    ready,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn largest_print_has_its_own_bit_and_needs_a_local_funded_buyer() {
        let board = ShipDemand::default();
        let last = MODELS - 1;
        let buyer = Request {
            region: 1,
            expires: 1000,
            wanted: 1_u64 << last,
            ready: 1_u64 << last,
        };
        board.0.lock().unwrap().insert(2, buyer);
        let here = board.customers(1, 1, 800);
        assert_eq!(here[0].local, 0);
        assert_eq!(here[last].promotions(), 1);
        assert_eq!(board.customers(1, 2, 800)[last].promotions(), 0);
        assert_eq!(board.customers(2, 1, 800)[last].promotions(), 0);
        assert_eq!(board.customers(1, 1, 1000)[last].promotions(), 0);
    }
    #[test]
    fn only_current_pilots_who_want_the_specific_ship_drive_local_production() {
        let board = ShipDemand::default();
        let buyer = Request {
            region: 11,
            expires: 220,
            wanted: 5,
            ready: 1,
        };
        for slot in 0..11 {
            board.0.lock().unwrap().insert(slot, buyer);
        }
        let area = board.customers(11, 0, 100);
        assert_eq!((area[0].local, area[0].ready, area[0].stock()), (10, 10, 5));
        assert_eq!(area[1].local, 0);
        assert_eq!((area[2].local, area[2].stock()), (10, 1));
        assert!(area[0].priority(0) > area[0].priority(6));
        assert_eq!(board.customers(12, 0, 100)[0].stock(), 1);
        board.remove(2);
        assert_eq!(board.customers(11, 0, 101)[0].ready, 9);
        assert_eq!(board.customers(11, 0, 220)[0].local, 0);
    }
}

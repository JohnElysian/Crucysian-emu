//! Retire a fitting request for an observed replacement or reclaim old
//! discretionary escrow when a working laser already covers the job.
//! The standing bid and a new purchase are two separate server operations.
use super::*;

/// A partially filled order can already have put an item into another
/// hangar. Margin bids also make the nominal refund an unsafe estimate.
pub(super) fn intact(qty: i64, price: i64, entered: Option<i64>, escrow: Option<f64>) -> bool {
    qty > 0
        && price > 0
        && entered == Some(qty)
        && escrow.is_some_and(|cash| {
            cash.is_finite() && cash > 0. && price.checked_mul(qty) == Some(cents(cash))
        })
}

impl Portfolio {
    fn aged_laser_bid(&self, here: i64, at: u64) -> Option<Order> {
        self.supply_bid(&[483], 1, here, at)
            .filter(|o| o.quantity == 1 && o.age(at) >= 2 * 3600)
    }

    pub(crate) fn collecting_supply(&self, types: &[i64]) -> bool {
        self.pickups
            .iter()
            .chain(&self.supplies)
            .chain(&self.delivery)
            .any(|p| types.contains(&p.ty))
    }

    fn uncommitted(&self, types: &[i64], except: Option<i64>) -> bool {
        !self
            .open
            .iter()
            .any(|o| Some(o.id) != except && types.contains(&o.ty))
            && !self.collecting_supply(types)
            && !self.paid.keys().any(|(_, ty)| types.contains(ty))
    }

    /// Only request_supply creates these three-day station bids. Leave
    /// ambiguous, recently modified and partially filled orders alone.
    pub(crate) fn supply_bid(&self, types: &[i64], need: i64, here: i64, at: u64) -> Option<Order> {
        if here <= 0
            || self.supply_after > at
            || self.cursor.is_none()
            || !self.free_to_refit(here)
            || self.outfitter.is_some()
        {
            return None;
        }
        let preferred = *types.first()?;
        self.open.iter().copied().find(|o| {
            o.ty == preferred
                && o.bid
                && o.usable()
                && o.id > 0
                && o.funded_in_full
                && o.days == 3
                && o.range == -1
                && o.min == 1
                && o.quantity <= need
                && o.active(at)
                && o.age(at) >= 360
                && self.uncommitted(types, Some(o.id))
        })
    }

    fn withdrawn(&self, types: &[i64], fills: &[Fill]) -> bool {
        self.uncommitted(types, None) && !fills.iter().any(|f| f.buy && types.contains(&f.ty))
    }
}

impl Pilot<'_> {
    /// Only a standing request for an upgrade is optional. A real laser
    /// available for immediate purchase can still raise the pilot's yield.
    pub(super) fn fitting_escrow(&self, ty: i64, cash: f64) -> f64 {
        if ty != 483 || !self.fit.miner.is_some_and(|m| m.online) {
            return cash;
        }
        let funds = self.elective_cash(self.available_cash(cash));
        if self.w.settings.manufacturing && self.fit.skills.contains_key(&3380) {
            funds.min((cash - 30_000.).max(0.))
        } else {
            funds
        }
    }

    /// Give suppliers time to finish a production cycle. As with a replacement
    /// buy, never spend an expected refund or reuse a pre-cancellation quote.
    pub(crate) async fn review_miner_bid(&mut self) -> Result<bool> {
        let here = self.c.session.station;
        if !self.supply_synced()
            || self.changing_ship()
            || self.fit.ty == 670
            || self.memory.trade.aged_laser_bid(here, now()).is_none()
        {
            return Ok(false);
        }
        self.sync_orders().await?;
        let Some(bid) = self.memory.trade.aged_laser_bid(here, now()) else {
            return Ok(false);
        };
        let Some(cash) = self.c.sight.wallet else {
            return Ok(false);
        };
        if !cash.is_finite()
            || cash < 0.
            || !self.supply_synced()
            || self.fitting_escrow(bid.ty, cash + bid.price()) >= bid.price()
            || self
                .station(bid.station)
                .is_none_or(|d| d.system != bid.system)
        {
            return Ok(false);
        }
        let Some(_claim) = self
            .w
            .fleet
            .exchange
            .claim_withdrawal(bid.id, self.c.session.character)
        else {
            return Ok(false);
        };
        if self.withdraw_supply(bid, &[483]).await? {
            self.record
                .event("Cancelled a stale Miner I bid to fund a ship or workshop");
        }
        Ok(true)
    }

    pub(crate) fn supply_synced(&self) -> bool {
        self.w.settings.buys()
            && !self.record.interrupted()
            && !self.memory.end_shift
            && self.memory.trade.changed == self.c.sight.market_change
    }

    pub(crate) fn defer_supply_check(&mut self) {
        self.memory.trade.supply_after = now() + 120 + (self.slot % 47) as u64;
    }

    /// A refusal (including an order that just filled) never permits the
    /// follow-up buy. A lost reply forces a fresh sync before any retry.
    pub(crate) async fn withdraw_supply(&mut self, bid: Order, types: &[i64]) -> Result<bool> {
        let Some(region) = self.w.chart.systems.get(&bid.system).map(|s| s.region) else {
            return Ok(false);
        };
        if region <= 0 || !self.supply_synced() || !bid.active(now()) {
            return Ok(false);
        }
        let trade = &mut self.memory.trade;
        trade.check_after = 0;
        // Avoid paying another minimum if a competing buyer wins the ask.
        trade.supply_after = now() + 900 + (self.slot % 120) as u64;
        trade.bid_after = trade.bid_after.max(trade.supply_after);
        let reply = self
            .send_order("CancelCharOrder", vec![I(bid.id), I(region)])
            .await;
        if matches!(reply, Ok(false)) {
            return Ok(false);
        }
        self.exchange().changed(region, bid.ty);
        if region != self.c.session.region {
            self.exchange().changed(self.c.session.region, bid.ty);
        }
        let cancelled = match reply {
            Ok(_) => true,
            Err(e) if e.downcast_ref::<crate::wire::Refused>().is_some() => false,
            Err(e) => return Err(e),
        };
        let receipts = self.reconcile().await?;
        if receipts.is_empty() {
            inventory::wallet(self.c, self.record).await?;
        }
        Ok(cancelled && self.supply_synced() && self.memory.trade.withdrawn(types, &receipts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Order {
        Order {
            id: 8,
            station: 12,
            system: 5,
            ty: 483,
            bid: true,
            range: -1,
            min: 1,
            days: 3,
            quantity: 1,
            cents: 180_000,
            funded_in_full: true,
            date: (11_644_473_600 + 100) * 10_000_000,
        }
    }

    #[test]
    fn a_first_ship_can_reclaim_only_a_whole_stale_laser_order() {
        let bid = request();
        let mut p = Portfolio {
            cursor: Some(3),
            open: vec![bid],
            ..Default::default()
        };
        assert!(p.aged_laser_bid(12, 7299).is_none());
        assert_eq!(p.aged_laser_bid(12, 7300).unwrap().id, bid.id);
        p.open[0].funded_in_full = false;
        assert!(p.aged_laser_bid(12, 7300).is_none());
        p.open[0] = Order { ty: 561, ..bid };
        assert!(p.aged_laser_bid(12, 7300).is_none());
        p.open[0] = Order { quantity: 2, ..bid };
        assert!(p.aged_laser_bid(12, 7300).is_none());
    }
    #[test]
    fn only_untouched_personal_escrow_can_count_towards_a_quote() {
        assert!(intact(25, 333, Some(25), Some(83.25)));
        assert!(!intact(25, 333, Some(50), Some(83.25)));
        assert!(!intact(25, 333, Some(25), Some(83.24)));
        assert!(!intact(25, 333, Some(25), None));
        assert!(!intact(25, 333, None, Some(83.25)));
        assert!(!intact(25, 333, Some(25), Some(f64::NAN)));
        assert!(!intact(25, i64::MAX, Some(25), Some(83.25)));
    }

    #[test]
    fn a_mature_request_can_yield_to_a_seller_at_another_station() {
        let mut p = Portfolio {
            cursor: Some(7),
            open: vec![request()],
            ..Default::default()
        };
        let bid = |p: &Portfolio, at| p.supply_bid(&[483], 1, 31, at).map(|o| o.id);
        assert_eq!(bid(&p, 399), None);
        assert_eq!(bid(&p, 459), None);
        assert_eq!(bid(&p, 460), Some(8));
        assert_eq!(bid(&p, 100 + 3 * 86_400), None);
        for invalid in [
            Order {
                range: 0,
                ..request()
            },
            Order {
                days: 7,
                ..request()
            },
            Order {
                funded_in_full: false,
                ..request()
            },
            Order {
                quantity: 2,
                ..request()
            },
            Order {
                bid: false,
                ..request()
            },
        ] {
            p.open[0] = invalid;
            assert_eq!(bid(&p, 600), None);
        }
        p.open[0] = request();
        p.supply_after = 700;
        p.reconnect();
        assert_eq!(bid(&p, 699), None);
        p.open.push(Order { id: 9, ..request() });
        assert_eq!(bid(&p, 700), None);
        p.open.pop();
        p.add_stock(12, 483, 1, 180_000);
        assert_eq!(bid(&p, 700), None);
    }

    #[test]
    fn a_disappearing_bid_is_never_proof_that_no_delivery_arrived() {
        let mut p = Portfolio {
            open: vec![request()],
            ..Default::default()
        };
        let types = [483];
        assert!(!p.withdrawn(&types, &[]));
        p.open.clear();
        assert!(p.withdrawn(&types, &[]));
        let delivery = Fill {
            buy: true,
            qty: 1,
            station: 12,
            ty: 483,
            price: 1800.,
            ..Default::default()
        };
        assert!(!p.withdrawn(&types, &[delivery]));
        assert!(p.withdrawn(&types, &[Fill { ty: 34, ..delivery }]));
        p.book_fill(delivery, 0);
        assert!(!p.withdrawn(&types, &[]));
        let lot = Consignment {
            station: 12,
            ty: 180,
            qty: 10,
            total_cents: 42_100,
        };
        p.queue(lot);
        assert!(!p.withdrawn(&[185, 180], &[]));
        p.delivery = p.pickups.pop_front();
        assert!(!p.withdrawn(&[185, 180], &[]));
    }
}

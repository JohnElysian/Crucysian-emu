//! Replace a stale request only while the pilot still needs the fitting.
//! Public prices guide the decision. Actual receipts and inventory decide it.
use super::*;
use book::{Book, Order};

fn covers(ask: Order, bid: Order, limit: f64, budget: f64, at: u64) -> bool {
    !ask.bid
        && ask.id > 0
        && supplies(bid.ty).contains(&ask.ty)
        && ask.usable()
        && !ask.stock()
        && ask.active(at)
        && ask.count(bid.quantity) == bid.quantity
        && (ask.ty != bid.ty || ask.station != bid.station || ask.cents > bid.cents)
        && ask.price() <= limit
        && ask.price() * bid.quantity as f64 <= budget
}

fn confirm(book: &Book, ask: Order, bid: Order, fair: f64, budget: f64, at: u64) -> Option<Order> {
    book.lowest(ask.station).filter(|o| {
        o.id == ask.id
            && o.ty == ask.ty
            && o.system == ask.system
            && o.cents <= ask.cents
            && covers(*o, bid, book.max_payment(fair, None), budget, at)
    })
}

impl Pilot<'_> {
    fn supply_budget(&self, count: i64, held: f64) -> f64 {
        let cash = self.fitting_cash();
        let available = cash.min(self.c.sight.wallet.unwrap_or(cash));
        fitting_budget(available + held, count)
    }

    /// Return true after any attempted cancellation, including a lost race.
    /// Discard this pass's stock snapshot before any further fitting.
    pub(super) async fn replace_supply(&mut self, types: &[i64], need: i64) -> Result<bool> {
        let here = self.c.session.station;
        let at = now();
        let Some(bid) = self.memory.trade.supply_bid(types, need, here, at) else {
            return Ok(false);
        };
        if !self.supply_synced()
            || self.changing_ship()
            || self.fit.ty == POD
            || self.memory.work.equipment.pending.is_some()
            || self
                .station(bid.station)
                .is_none_or(|d| d.system != bid.system)
        {
            return Ok(false);
        }
        let exchange = &self.w.fleet.exchange;
        let region = self.c.session.region;
        let held = bid.price() * bid.quantity as f64;
        let budget = self.supply_budget(need, held);
        // Reuse the regular regional sweep. No additional polling for a
        // missing part, or repeated reads for an expensive or remote offer.
        let mut offers = exchange.advertised(region, types, at);
        offers.retain(|&(ty, price)| {
            supplies(bid.ty).contains(&ty) && price * bid.quantity as f64 <= budget
        });
        if offers.is_empty() {
            return Ok(false);
        }
        self.defer_supply_check();
        // This is a purchase for a real fitting need. Another managed
        // pilot's factory can supply it. Exclude the buyer's own orders.
        let mut best = None;
        for (ty, _) in offers {
            let Some(kind) = self.w.chart.types.get(&ty).filter(|k| {
                matches!(k.category, 7 | 8) && k.market && !k.civilian() && k.fair > 0.
            }) else {
                continue;
            };
            if !self.supply_synced() {
                return Ok(false);
            }
            let candidates = exchange.book(self.c, ty).await?;
            let observed = now();
            let limit = candidates.max_payment(kind.fair, None);
            let remote = self.w.settings.hauling
                && (!bring_back(&self.fit, ty)
                    || kind.volume * bid.quantity as f64 <= self.fit.capacity);
            let mut stations = HashSet::new();
            for &o in candidates.asks.iter().take_while(|o| o.price() <= limit) {
                if !stations.insert(o.station)
                    || !covers(o, bid, limit, budget, observed)
                    || self.memory.trade.has_order(o.id)
                    || exchange.unavailable(o.id)
                    || o.station != here && !remote
                    || self.station(o.station).is_none_or(|d| d.system != o.system)
                {
                    continue;
                }
                let Some(jumps) = self.reachable(o.system, 14) else {
                    continue;
                };
                let score = (o.station != here, jumps, o.ty != bid.ty, o.cents, o.id);
                if best.as_ref().is_none_or(|(key, _, _)| *key > score) {
                    best = Some((score, o, kind.fair));
                }
            }
        }
        let Some((_, ask, fair)) = best else {
            return Ok(false);
        };
        let live = exchange.live_book(self.c, ask.ty).await?;
        let Some(ask) = confirm(&live, ask, bid, fair, self.supply_budget(need, held), now())
        else {
            return Ok(false);
        };
        if !self.supply_synced() || self.memory.trade.has_order(ask.id) {
            return Ok(false);
        }
        // Leave a request standing if a hauler is already on the way.
        // Hold both IDs until the cancellation and purchase are reconciled.
        let Some(_claim) =
            exchange.claim_purchase(region, &live, self.c.session.character, ask, Some(bid))
        else {
            return Ok(false);
        };
        self.memory.work.next_fit = 0;
        self.memory.work.buy_after = now() + 90;
        if !self.withdraw_supply(bid, types).await? {
            return Ok(true);
        }
        let stock = Container::Hangar.list(self.c).await?;
        if !self.supply_synced() || compatible(&stock, bid.ty).is_some() {
            return Ok(true);
        }
        // Cancel does not buy goods. The original seller must still be
        // offering the lot, on terms affordable from the actual wallet.
        let book = exchange.live_book(self.c, ask.ty).await?;
        let Some(fresh) = confirm(&book, ask, bid, fair, self.supply_budget(need, 0.), now())
        else {
            return Ok(true);
        };
        if self.supply_synced()
            && !self.memory.trade.has_order(fresh.id)
            && !exchange.busy(fresh.id, self.c.session.character)
            && self.take_offer(fresh, bid.quantity).await?.is_some()
        {
            self.memory.work.buy_after = now() + 15;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order() -> Order {
        Order {
            id: 90,
            station: 41,
            system: 4,
            ty: 483,
            cents: 180_000,
            bid: true,
            quantity: 1,
            min: 1,
            days: 3,
            date: (11_644_473_600 + 100) * 10_000_000,
            ..Default::default()
        }
    }

    #[test]
    fn new_player_stock_needs_a_fresh_unchanged_quote_and_actual_money() {
        let bid = order();
        let ask = Order {
            id: 91,
            station: 42,
            cents: 240_000,
            bid: false,
            ..bid
        };
        let mut live = Book {
            asks: vec![ask],
            bids: vec![],
        };
        let confirmed = |b: &Book, wallet| {
            confirm(b, ask, bid, 2300., fitting_budget(wallet, 1), 500).map(|o| o.id)
        };
        assert_eq!(confirmed(&live, 2200. + bid.price()), Some(91));
        assert_eq!(confirmed(&live, 2200.), None);
        assert_eq!(confirmed(&live, 3999.99), None);
        assert_eq!(confirmed(&live, 4000.), Some(91));
        assert!(confirm(&live, ask, bid, 2000., 10000., 500).is_none());
        for changed in [
            Order { id: 93, ..ask },
            Order {
                cents: ask.cents + 1,
                ..ask
            },
            Order { quantity: 0, ..ask },
            Order { days: 365, ..ask },
            Order { station: 43, ..ask },
            Order { ty: 442, ..ask },
        ] {
            live.asks[0] = changed;
            assert_eq!(confirmed(&live, 9000.), None);
        }
        live.asks[0] = Order {
            cents: ask.cents - 1,
            ..ask
        };
        assert_eq!(confirmed(&live, 4000.), Some(91));
        live.asks.clear();
        assert_eq!(confirmed(&live, 9000.), None);
    }

    #[test]
    fn an_iron_charge_can_replace_an_unfilled_small_hybrid_request() {
        let bid = Order {
            ty: 222,
            quantity: 150,
            cents: 1600,
            ..order()
        };
        let ask = Order {
            id: 91,
            bid: false,
            ty: 215,
            cents: 550,
            quantity: 350,
            ..bid
        };
        let live = Book {
            asks: vec![ask],
            bids: vec![],
        };
        assert!(covers(ask, bid, 6., 850., 500));
        assert!(confirm(&live, ask, bid, 5.6, 850., 500).is_some());
        assert!(confirm(&live, ask, bid, 5.6, 824.99, 500).is_none());
        assert!(confirm(&live, ask, bid, 4., 2000., 500).is_none());
        // A stale hint, different size or wrong weapon family cannot
        // release a paid bid, even when cheaper and in the same station.
        assert!(confirm(&live, Order { ty: 216, ..ask }, bid, 6., 850., 500).is_none());
        for ty in [178, 223, 246, 561] {
            assert!(!covers(Order { ty, ..ask }, bid, 6., 850., 500));
        }
        assert!(!covers(
            Order {
                quantity: 149,
                ..ask
            },
            bid,
            6.,
            850.,
            500
        ));
    }

    #[test]
    fn a_small_or_already_crossing_lot_does_not_retire_the_bid() {
        let bid = Order {
            ty: 185,
            quantity: 100,
            cents: 600,
            ..order()
        };
        let ask = Order {
            id: 91,
            bid: false,
            cents: 700,
            ..bid
        };
        let acceptable = |o| covers(o, bid, 8., fitting_budget(3000., 150), 500);
        assert!(acceptable(ask));
        assert!(!acceptable(Order {
            quantity: 99,
            ..ask
        }));
        assert!(!acceptable(Order { cents: 600, ..ask }));
        assert!(acceptable(Order {
            station: 45,
            cents: 600,
            ..ask
        }));
        assert!(!acceptable(Order { cents: 751, ..ask }));
        assert!(!covers(ask, bid, 8., 1000., 100 + 3 * 86_400));
    }
}

//! Personal resale experience, order capacity and regional material demand.
//! Equipment, outright purchases and freight have their own budgets.
use super::{Fill, Offer, Order, Portfolio, broker_reserve, mining::MATERIALS, station::fair_bid};
use std::collections::VecDeque;

const MEMORY_SECONDS: u64 = 30 * 60;

// Allow two small frigate lots of competitively priced surplus per region,
// plus up to two more against visible demand. A seller risks at most one
// lot at a time. The ordinary market remains open to other stock and bids.
pub(super) fn factory_lot(
    book: &super::book::Book,
    ty: i64,
    fair: f64,
    at: u64,
) -> Option<(i64, f64)> {
    let lot: i64 = match ty {
        36 => 625, // Mexallon
        37 => 50,  // Isogen
        _ => return None,
    };
    if !fair.is_finite() || fair <= 0. {
        return None;
    }
    let ceiling = book.max_payment(fair, None).min(fair * 1.3);
    let relevant = |o: &&Order| o.ty == ty && o.usable() && o.active(at) && o.price() <= ceiling;
    let demand = book
        .bids
        .iter()
        .filter(relevant)
        .filter(|o| o.bid && !o.stock() && fair_bid(o.price(), fair, 0.) && o.min <= lot)
        .map(|o| o.quantity)
        .fold(0i64, i64::saturating_add)
        .min(2 * lot);
    let remaining = book
        .asks
        .iter()
        .filter(relevant)
        .filter(|o| !o.bid)
        .fold(2 * lot + demand, |n, o| n.saturating_sub(o.quantity));
    (remaining > 0).then_some((remaining.min(lot), ceiling))
}

#[derive(Default)]
pub(super) struct Sales(VecDeque<Fill>);

impl Sales {
    pub(super) fn remember(&mut self, fill: Fill) {
        if fill.buy
            || fill.time == 0
            || fill.qty <= 0
            || !fill.price.is_finite()
            || fill.price <= 0.
        {
            return;
        }
        if let Some(index) = self
            .0
            .iter()
            .position(|f| f.station == fill.station && f.ty == fill.ty)
        {
            if self.0[index].id >= fill.id {
                return;
            }
            self.0.remove(index);
        }
        self.0.push_front(fill);
        self.0.truncate(32);
    }
    pub(super) fn exit(&self, station: i64, ty: i64, at: u64) -> Option<f64> {
        self.0
            .iter()
            .find(|f| {
                f.station == station && f.ty == ty && at.saturating_sub(f.time) < MEMORY_SECONDS
            })
            .map(|f| f.price)
    }
}

impl Portfolio {
    // Keep a slot for local fittings, salvaged goods or finished products.
    // Immediate sales do not need a slot and bypass this test.
    pub(super) fn can_list(&self, ty: i64) -> bool {
        self.open.len() + usize::from(MATERIALS.contains(&ty)) < 5 + self.extra_orders
    }

    fn slow_asks(&self, at: u64) -> impl Iterator<Item = Order> + '_ {
        self.open.iter().copied().filter(move |order| {
            !order.bid
                && order.id > 0
                && order.usable()
                && !order.stock()
                && order.active(at)
                && order.age(at) >= 2 * MEMORY_SECONDS
                && MATERIALS.contains(&order.ty)
                && self.sales.exit(order.station, order.ty, at).is_none()
        })
    }
    // Older installs often have every order slot tied up in ore. Only
    // withdraw a stagnant ask to make way for an actual better listing.
    pub(super) fn replaceable_ask(&self, ty: i64, value: f64, at: u64) -> Option<Order> {
        if self.orders_left() || MATERIALS.contains(&ty) || !value.is_finite() || value <= 0. {
            return None;
        }
        self.slow_asks(at)
            .filter(|order| order.price() * (order.quantity as f64) < value)
            .min_by_key(|o| o.quantity.saturating_mul(o.cents))
    }
    // A factory bid is worth the finished product that it unlocks. Do
    // not value it by the cost of just the last few units. A seller, on
    // the other hand, should have more to gain than the ask it withdraws.
    pub(super) fn factory_slot(&self, offer: Offer, at: u64) -> Option<Order> {
        if self.open.len() != 5 + self.extra_orders {
            return None;
        }
        self.slow_asks(at)
            .filter(|o| !matches!(o.ty, 36 | 37) && o.ty != offer.ty)
            .filter(|o| {
                offer.sell.is_none()
                    || o.price() * (o.quantity as f64) < offer.price * offer.qty as f64
            })
            .min_by_key(|o| o.quantity.saturating_mul(o.cents))
    }
    pub(super) fn can_fund_input(&self, offer: Offer, budget: f64, cash: f64, at: u64) -> bool {
        offer.sell.is_none()
            && offer.days == 1
            && offer.qty > 0
            && offer.price.is_finite()
            && offer.price >= 0.01
            && budget >= offer.required_cash()
            && cash >= offer.required_cash()
            && self.within_bid_limit(cash)
            && !self
                .open
                .iter()
                .any(|o| o.ty == offer.ty && o.active(at) && (!o.bid || o.station == offer.station))
    }
    pub(crate) fn made_sale(&self) -> bool {
        !self.sales.0.is_empty()
    }
    /// Stock sitting on the market is outside the hangar. When most slots
    /// are tied up in old raw materials, only an actual sale suggests that
    /// mining another hold will get the pilot closer to a better ship.
    pub(crate) fn slow_materials(&self, at: u64) -> bool {
        if self.can_list(34) {
            return false;
        }
        self.open
            .iter()
            .filter(|o| {
                !o.bid
                    && o.active(at)
                    && o.age(at) >= MEMORY_SECONDS
                    && MATERIALS.contains(&o.ty)
                    && self.sales.exit(o.station, o.ty, at).is_none()
            })
            .count()
            > self.open.len() / 2
    }
    // Include goods carried toward a buyer, plus the full value of every
    // outstanding material bid. The wallet already excludes its escrow.
    // Pickups share the hangar cost basis and would double count the stock.
    fn material_capital(&self, at: u64) -> f64 {
        let stock = self
            .paid
            .iter()
            .filter(|((_, ty), _)| MATERIALS.contains(ty))
            .map(|(_, b)| b.total_cents as f64 / 100.)
            .sum::<f64>();
        let cargo = self
            .delivery
            .filter(|c| MATERIALS.contains(&c.ty))
            .map_or(0., |c| c.total_cents as f64 / 100.);
        let bids = self
            .open
            .iter()
            .filter(|o| o.bid && o.active(at) && MATERIALS.contains(&o.ty))
            .map(|o| o.price() * o.quantity as f64)
            .sum::<f64>();
        stock + cargo + bids
    }

    pub(super) fn restock(
        &self,
        mut proposed: Offer,
        guide: f64,
        cash: f64,
        at: u64,
    ) -> Option<Offer> {
        if !cash.is_finite()
            || cash < 2400.
            || !proposed.price.is_finite()
            || proposed.price < 0.01
            || proposed.qty <= 0
        {
            return None;
        }
        // A recent sale is better evidence than a guide alone. Leave one
        // percent for tax, one for margin and two conservative broker fees.
        // Keep the number of units fixed when reducing the offer.
        if let Some(last) = self.sales.exit(proposed.station, proposed.ty, at) {
            let proceeds = last * proposed.qty as f64;
            let cost_limit = proceeds * 0.98 - 2. * broker_reserve(proceeds);
            let ceiling = (cost_limit * 100. / proposed.qty as f64).floor() / 100.;
            proposed.price = proposed.price.min(ceiling);
            if !fair_bid(proposed.price, guide, 0.) {
                return None;
            }
        }
        let entry = proposed.required_cash();
        let committed = self.material_capital(at);
        // Leave at least half of working capital liquid, and preserve the
        // first-order budget while an earlier lot is still waiting to sell.
        let left = cash - entry;
        if left < committed + entry || committed > 0. && left < 2400. {
            return None;
        }
        Some(proposed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market::{Consignment, Kind, purchase_budget, purchase_lot};

    fn bid(ty: i64, qty: i64, price: f64) -> Offer {
        Offer {
            station: 44,
            ty,
            qty,
            price,
            sell: None,
            days: 3,
        }
    }

    fn regional(ty: i64, qty: i64, cents: i64) -> Order {
        Order {
            id: 81,
            ty,
            quantity: qty,
            cents,
            min: 1,
            station: 44,
            days: 7,
            date: (11_644_473_600 + 100) * 10_000_000,
            ..Default::default()
        }
    }

    #[test]
    fn only_usable_and_affordable_stock_covers_a_regional_shortage() {
        let mut book = crate::market::book::Book::default();
        let lot = |b: &crate::market::book::Book| factory_lot(b, 36, 32., 10_000);
        assert_eq!(lot(&book), Some((625, 34.56)));
        assert_eq!(factory_lot(&book, 37, 128., 10_000).unwrap().0, 50);
        assert!(factory_lot(&book, 35, 8., 10_000).is_none());
        assert!(factory_lot(&book, 36, f64::NAN, 10_000).is_none());
        book.asks = vec![
            regional(36, 1000, 3200),
            regional(36, 1000, 3457),
            regional(35, 1000, 500),
            Order {
                days: 0,
                ..regional(36, 1000, 100)
            },
            Order {
                min: 1001,
                ..regional(36, 1000, 100)
            },
        ];
        assert_eq!(lot(&book).unwrap().0, 250);
        book.asks.push(regional(36, 250, 3456));
        assert!(lot(&book).is_none());
        book.bids.push(Order {
            bid: true,
            ..regional(36, 193, 3328)
        });
        assert_eq!(lot(&book).unwrap().0, 193);
        book.bids.push(Order {
            bid: true,
            ..regional(36, i64::MAX, 1)
        });
        assert_eq!(lot(&book).unwrap().0, 193);
        book.bids.push(Order {
            bid: true,
            ..regional(36, i64::MAX, 3200)
        });
        assert_eq!(lot(&book).unwrap().0, 625);
        book.asks.push(regional(36, 1250, 3100));
        assert!(lot(&book).is_none());
    }

    #[test]
    fn a_factory_can_clear_one_idle_ore_ask_after_budgeting_for_the_broker() {
        let mut pilot = Portfolio::default();
        let at = 10_000;
        pilot.open = vec![
            regional(34, 1662, 149),
            Order {
                id: 82,
                ..regional(1230, 324, 457)
            },
            regional(35, 346, 554),
            regional(1228, 184, 1042),
            Order {
                bid: true,
                ..regional(20, 15, 17662)
            },
        ];
        let order = Offer {
            days: 1,
            ..bid(36, 194, 33.28)
        };
        assert!(pilot.can_fund_input(order, 7000., 28213., at));
        assert!(!pilot.can_fund_input(order, order.required_cash() - 0.01, 28213., at));
        assert!(!pilot.can_fund_input(order, 7000., 7100., at));
        assert_eq!(pilot.factory_slot(order, at).unwrap().id, 82);
        pilot.open.remove(1);
        assert!(pilot.factory_slot(order, at).is_none());
        assert!(pilot.can_bid(28213.));
        pilot.open.push(Order {
            bid: true,
            ..regional(36, 194, 3328)
        });
        assert!(!pilot.can_fund_input(order, 7000., 28213., at));
        pilot.open[4].bid = false;
        pilot.open[4].station = 99;
        assert!(!pilot.can_fund_input(order, 7000., 28213., at));
    }

    #[test]
    fn input_orders_protect_other_factories_recent_sales_and_fresh_asks() {
        let mut pilot = Portfolio::default();
        let at = 10_000;
        pilot.open = vec![
            regional(37, 5, 12300),
            regional(483, 1, 500),
            Order {
                bid: true,
                ..regional(34, 1, 205)
            },
            Order {
                date: (11_644_473_600 + 9999) * 10_000_000,
                ..regional(35, 200, 800)
            },
            regional(1230, 1111, 455),
        ];
        let order = Offer {
            days: 1,
            ..bid(36, 1, 33.28)
        };
        assert_eq!(pilot.factory_slot(order, at).unwrap().ty, 1230);
        pilot.sales.remember(Fill {
            id: 18,
            station: 44,
            ty: 1230,
            qty: 1,
            price: 4.55,
            time: at - 10,
            ..Default::default()
        });
        assert!(pilot.factory_slot(order, at).is_none());
    }

    #[test]
    fn only_finished_trade_levels_unlock_order_slots() {
        let mut p = Portfolio::default();
        p.open.resize(5, Order::default());
        assert!(!p.orders_left());
        p.update_allowance(&[(3443, 0), (3444, -1), (16596, 6), (18580, 0)].into());
        assert!(!p.orders_left());
        p.update_allowance(&[(3443, 1)].into());
        assert!(p.orders_left());
        p.open.resize(9, Order::default());
        assert!(!p.orders_left());
        p.update_allowance(&[(3443, 5), (3444, 5), (16596, 5), (18580, 5)].into());
        assert_eq!(p.extra_orders, 300);
        // Extra slots do not remove the limit on speculative starter bids.
        p.open[0].bid = true;
        assert!(!p.can_bid(5000.));
    }
    #[test]
    fn backlogged_asks_respond_to_real_sales_and_respect_expiry_and_new_slots() {
        let mut p = Portfolio::default();
        let ask = Order {
            station: 44,
            ty: 34,
            quantity: 800,
            cents: 200,
            days: 3,
            date: (11_644_473_600 + 100) * 10_000_000,
            ..Default::default()
        };
        p.open = (1..=5)
            .map(|id| Order {
                id,
                station: 43 + id,
                ..ask
            })
            .collect();
        p.open[3].bid = true;
        p.open[4].ty = 1302;
        let t = 100 + MEMORY_SECONDS;
        assert!(!p.slow_materials(t - 1));
        assert!(p.slow_materials(t));
        assert!(!p.slow_materials(ask.expires_at()));
        p.sales.remember(Fill {
            id: 1,
            station: 44,
            ty: 34,
            qty: 20,
            price: 2.,
            time: t,
            ..Default::default()
        });
        assert!(!p.slow_materials(t));
        assert!(p.slow_materials(t + MEMORY_SECONDS));
        p.open.pop();
        assert!(p.slow_materials(t + MEMORY_SECONDS));
        assert!(p.can_list(483) && !p.can_list(34));
        p.open.pop();
        assert!(!p.slow_materials(t + MEMORY_SECONDS));
    }
    #[test]
    fn replace_only_a_stale_smaller_ask_for_a_useful_listing() {
        let mut p = Portfolio::default();
        let at = 10_000;
        p.open = (1..=5)
            .map(|id| Order {
                id,
                station: 44,
                ty: 34,
                quantity: 100 * id,
                cents: 200,
                days: 7,
                date: (11_644_473_600 + 100) * 10_000_000,
                ..Default::default()
            })
            .collect();
        p.open[0].bid = true;
        p.open[1].ty = 483;
        p.open[2].date = (11_644_473_600 + 9_999) * 10_000_000;
        assert!(p.replaceable_ask(35, 5000., at).is_none());
        assert!(p.replaceable_ask(483, 800., at).is_none());
        assert_eq!(p.replaceable_ask(483, 1000., at).unwrap().id, 4);
        p.sales.remember(Fill {
            id: 17,
            station: 44,
            ty: 34,
            price: 2.,
            qty: 4,
            time: at - 5,
            ..Default::default()
        });
        assert!(p.replaceable_ask(483, 5000., at).is_none());
    }
    #[test]
    fn equipment_purchases_and_invalid_receipts_are_not_earned_income() {
        let mut p = Portfolio::default();
        let mut receipt = Fill {
            id: 9,
            station: 23,
            ty: 34,
            qty: 100,
            price: 1.71,
            time: 100,
            buy: true,
            ..Default::default()
        };
        p.book_fill(receipt, 0);
        assert!(!p.made_sale());
        receipt.buy = false;
        receipt.id = 10;
        p.sales.remember(Fill {
            price: f64::NAN,
            ..receipt
        });
        p.sales.remember(Fill { qty: 0, ..receipt });
        p.sales.remember(Fill { time: 0, ..receipt });
        assert!(!p.made_sale());
        p.book_fill(receipt, 0);
        assert!(p.made_sale());
    }
    #[test]
    fn recent_local_sale_must_cover_both_brokers_and_tax_before_replacing_goods() {
        let mut p = Portfolio::default();
        let sale = Fill {
            id: 7,
            time: 100,
            station: 44,
            ty: 34,
            qty: 818,
            price: 1.71,
            ..Default::default()
        };
        p.book_fill(sale, 0);
        let over = bid(34, 1180, 1.79);
        let quote = |p: &Portfolio, bid, at| p.restock(bid, 2., 10_000., at).map(|o| o.price);
        assert_eq!(quote(&p, over, 105), Some(1.50));
        assert_eq!(quote(&p, bid(34, 1180, 1.60), 105), Some(1.50));
        assert_eq!(quote(&p, bid(34, 1180, 1.35), 105), Some(1.35));
        assert_eq!(
            quote(
                &p,
                Offer {
                    station: 45,
                    ..over
                },
                105
            ),
            Some(1.79)
        );
        assert_eq!(quote(&p, Offer { ty: 35, ..over }, 105), Some(1.79));
        assert!(quote(&p, bid(34, 80, 1.79), 105).is_none());
        for id in [6, 7] {
            p.sales.remember(Fill {
                id,
                price: 20.,
                ..sale
            });
        }
        assert_eq!(quote(&p, over, 105), Some(1.50));
        assert_eq!(quote(&p, over, 100 + MEMORY_SECONDS), Some(1.79));
        p.sales.remember(Fill {
            id: 8,
            price: 1.35,
            ..sale
        });
        assert!(quote(&p, bid(34, 1180, 1.35), 105).is_none());
        for id in 8..=1000 {
            p.sales.remember(Fill {
                id,
                station: id,
                ..sale
            });
        }
        assert_eq!(p.sales.0.len(), 32);
        assert_eq!(p.sales.exit(1000, 34, 102), Some(1.71));
    }

    #[test]
    fn a_first_material_fill_does_not_trigger_a_second_drain_on_starter_cash() {
        let mut p = Portfolio::default();
        let ore = bid(1230, 307, 4.55);
        let second = bid(34, 633, 1.50);
        assert!(p.restock(ore, 6., 5000., 100).is_some());
        let bought = Fill {
            id: 7,
            time: 100,
            station: ore.station,
            ty: ore.ty,
            qty: ore.qty,
            price: ore.price,
            buy: true,
            ..Default::default()
        };
        p.book_fill(bought, 10_000);
        let cash = 5000. - ore.required_cash();
        assert_eq!(p.material_capital(101), 1496.85);
        assert!(p.restock(second, 2., cash, 101).is_none());
        assert!(p.restock(second, 2., f64::NAN, 101).is_none());
        // A reasonable outside ask can still be bought directly, without
        // paying the posting fee or adding another speculative bid.
        let ask = Order {
            ty: 34,
            station: 44,
            quantity: 400,
            min: 1,
            cents: 150,
            days: 7,
            ..Default::default()
        };
        let kind = Kind {
            category: 4,
            market: true,
            ..Default::default()
        };
        assert_eq!(
            purchase_lot(ask, &kind, purchase_budget(cash, true), 1.60, true, None, 0),
            (400, 400)
        );
        p.book_fill(
            Fill {
                id: 8,
                time: 102,
                price: 5.50,
                buy: false,
                ..bought
            },
            0,
        );
        assert!(p.restock(second, 2., cash, 103).is_some());
    }

    #[test]
    fn exposure_counts_each_hangar_in_transit_or_escrowed_unit_once() {
        let mut p = Portfolio::default();
        let shipment = Consignment {
            station: 42,
            ty: 34,
            qty: 300,
            total_cents: 48_000,
        };
        p.add_stock(42, 34, shipment.qty, shipment.total_cents);
        p.queue(shipment);
        assert_eq!(p.material_capital(100), 480.);
        let moved = p.sold(42, 34, 200);
        p.delivery = Some(Consignment {
            station: 44,
            qty: 200,
            total_cents: moved,
            ..shipment
        });
        assert_eq!(p.material_capital(100), 480.);
        p.received_units(44, 34, 125);
        assert_eq!(p.material_capital(100), 480.);
        let bid = Order {
            ty: 34,
            station: 44,
            quantity: 200,
            min: 1,
            cents: 150,
            days: 1,
            bid: true,
            date: (11_644_473_600 + 50) * 10_000_000,
            ..Default::default()
        };
        p.open
            .extend([bid, Order { bid: false, ..bid }, Order { ty: 521, ..bid }]);
        assert_eq!(p.material_capital(100), 780.);
        assert_eq!(p.material_capital(86_450), 480.);
    }
}

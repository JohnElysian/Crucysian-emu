//! Conservative attribution for NPC drops. Full stacks keep their
//! inventory ID across moves, including a haul to a different station.
//! A split or merge can destroy that evidence. Never guess from type,
//! price, balance changes, or the disappearance of a market order.
use super::{Fill, Item, Offer, Order, cents};
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Trace {
    cargo: VecDeque<Item>,
    asks: Vec<Order>,
}

#[derive(Default, Debug, PartialEq)]
pub(super) struct Sale {
    pub ty: i64,
    pub units: i64,
    pub gross_minor: i64,
}

fn same(o: &Order, station: i64, ty: i64) -> bool {
    !o.bid && o.station == station && o.ty == ty
}

fn payment(fills: &[Fill], station: i64, ty: i64, floor: i64) -> Option<Sale> {
    let mut sale = Sale {
        ty,
        ..Sale::default()
    };
    for f in fills
        .iter()
        .filter(|f| !f.buy && f.station == station && f.ty == ty)
    {
        let price = cents(f.price);
        if f.id <= 0 || f.qty <= 0 || price < floor || price <= 0 || !f.price.is_finite() {
            return None;
        }
        sale.units = sale.units.checked_add(f.qty)?;
        sale.gross_minor = sale.gross_minor.checked_add(price.checked_mul(f.qty)?)?;
    }
    Some(sale)
}

impl Trace {
    pub fn take(&mut self, item: Item) {
        if item.id <= 0 || item.quantity <= 0 || self.cargo.iter().any(|c| c.id == item.id) {
            return;
        }
        // Bounded, in-memory evidence only. A stale ID can never turn a
        // later purchase of the same type into a recorded drop.
        if self.cargo.len() == 64 {
            self.cargo.pop_front();
        }
        self.cargo.push_back(item);
    }
    pub fn listed(&self) -> u64 {
        self.asks
            .iter()
            .fold(0u64, |sum, o| sum.saturating_add(o.quantity.max(0) as u64))
    }
    /// Observe the same journal page and personal order book used for
    /// settlement. A receipt may race the order refresh. In that case
    /// conservatively forget the attribution for the uncertain units.
    pub fn reconcile(
        &mut self,
        prior: &[Order],
        open: &[Order],
        fills: &[Fill],
        placed: Option<Offer>,
    ) -> Vec<Sale> {
        let mut sales = Vec::new();
        if !self.asks.is_empty() {
            self.asks.retain_mut(|ask| {
                let key = |o: &&Order| same(o, ask.station, ask.ty);
                let mut old = prior.iter().filter(key);
                if old
                    .next()
                    .is_none_or(|o| o.id != ask.id || o.quantity != ask.quantity)
                    || old.next().is_some()
                {
                    return false;
                }
                let mut current = open.iter().filter(key);
                let live = current.next();
                if current.next().is_some()
                    || live.is_some_and(|o| {
                        o.id != ask.id || o.quantity <= 0 || o.quantity > ask.quantity
                    })
                {
                    return false;
                }
                let used = ask.quantity - live.map_or(0, |o| o.quantity);
                let overlap = placed.is_some_and(|o| {
                    o.sell.is_some() && o.station == ask.station && o.ty == ask.ty
                });
                if used > 0
                    && !overlap
                    && let Some(sale) = payment(fills, ask.station, ask.ty, ask.cents)
                    && sale.units == used
                {
                    sales.push(sale);
                }
                if let Some(o) = live {
                    *ask = *o;
                }
                live.is_some()
            });
        }
        if let Some(order) = placed
            && let Some(item) = order.sell
            && let Some(i) = self.cargo.iter().position(|lot| lot.id == item.id)
            && let Some(mut lot) = self.cargo.remove(i)
            && lot.ty == order.ty
            && item.ty == lot.ty
            && item.quantity == lot.quantity
            && order.qty > 0
            && order.qty <= lot.quantity
            && !prior.iter().any(|o| same(o, order.station, order.ty))
            && let Some(sale) = payment(fills, order.station, order.ty, cents(order.price))
            && sale.units <= order.qty
        {
            let mut placed = 0;
            if order.days > 0 && sale.units < order.qty {
                let mut asks = open.iter().filter(|o| same(o, order.station, order.ty));
                if let Some(o) = asks.next()
                    && asks.next().is_none()
                    && o.id > 0
                    && o.cents == cents(order.price)
                    && o.quantity == order.qty - sale.units
                {
                    placed = o.quantity;
                    self.asks.push(*o);
                }
            }
            lot.quantity -= sale.units + placed;
            if lot.quantity > 0 && (order.days == 0 || placed > 0 || sale.units == order.qty) {
                self.cargo.push_back(lot);
            }
            if sale.units > 0 {
                sales.push(sale);
            }
        }
        sales
    }
}

impl super::Portfolio {
    pub(crate) fn tracked_drop(&mut self, item: Item) {
        self.loot.take(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit() -> Item {
        Item {
            id: 42,
            ty: 1315,
            flag: 4,
            quantity: 3,
            packaged: true,
        }
    }
    fn proof() -> Fill {
        Fill {
            id: 7,
            ty: 1315,
            qty: 1,
            price: 742.70,
            station: 8,
            ..Fill::default()
        }
    }
    fn live(n: i64) -> Order {
        Order {
            id: 11,
            station: 8,
            ty: 1315,
            quantity: n,
            cents: 74270,
            ..Order::default()
        }
    }
    fn stand() -> Trace {
        let mut t = Trace::default();
        t.take(unit());
        let o = Offer::sell(unit(), 8, 742.70, 3, 7);
        assert!(t.reconcile(&[], &[live(3)], &[], Some(o)).is_empty());
        assert_eq!(t.listed(), 3);
        t
    }
    #[test]
    fn across_systems_a_real_receipt_and_the_original_stack_are_both_required() {
        let mut t = Trace::default();
        t.take(unit());
        let mut item = unit();
        item.id += 1;
        let submit = |item, n| Some(Offer::sell(item, 8, 742.70, n, 0));
        assert!(
            t.reconcile(&[], &[], &[proof()], submit(item, 1))
                .is_empty()
        );
        assert!(t.reconcile(&[], &[], &[], submit(unit(), 1)).is_empty());
        let fills = [
            proof(),
            Fill {
                id: 8,
                price: 744.,
                ..proof()
            },
            Fill {
                id: 9,
                buy: true,
                ..proof()
            },
        ];
        assert_eq!(
            t.reconcile(&[], &[], &fills, submit(unit(), 3)),
            vec![Sale {
                ty: 1315,
                units: 2,
                gross_minor: 148670
            }]
        );
        assert_eq!(t.cargo[0].quantity, 1);
        assert_eq!(t.listed(), 0);
        assert!(
            t.reconcile(&[], &[], &[proof()], submit(unit(), 1))
                .is_empty()
        );
    }
    #[test]
    fn immediate_partial_fill_then_two_wallet_pages_of_the_same_ask() {
        let mut t = Trace::default();
        t.take(unit());
        let o = Offer::sell(unit(), 8, 742.70, 3, 7);
        assert_eq!(
            t.reconcile(&[], &[live(2)], &[proof()], Some(o))[0].units,
            1
        );
        assert_eq!(t.listed(), 2);
        assert_eq!(
            t.reconcile(&[live(2)], &[live(1)], &[Fill { id: 8, ..proof() }], None)[0].gross_minor,
            74270
        );
        assert_eq!(t.listed(), 1);
        assert_eq!(
            t.reconcile(&[live(1)], &[], &[Fill { id: 9, ..proof() }], None)[0].gross_minor,
            74270
        );
        assert!(t.cargo.is_empty());
        assert_eq!(t.listed(), 0);
        assert!(t.reconcile(&[], &[], &[proof()], None).is_empty());
    }
    #[test]
    fn cancel_competing_ask_unmatched_or_late_receipt_never_invent_a_sale() {
        let mut t = stand();
        assert!(t.reconcile(&[live(3)], &[], &[], None).is_empty());
        assert_eq!(t.listed(), 0);
        assert!(
            t.reconcile(&[], &[], &[Fill { qty: 3, ..proof() }], None)
                .is_empty()
        );
        for fill in [
            proof(),
            Fill {
                qty: 3,
                buy: true,
                ..proof()
            },
            Fill {
                qty: 3,
                station: 10,
                ..proof()
            },
            Fill {
                qty: 3,
                ty: 1228,
                ..proof()
            },
            Fill {
                qty: 3,
                price: 2.,
                ..proof()
            },
        ] {
            assert!(stand().reconcile(&[live(3)], &[], &[fill], None).is_empty());
        }
        let conflict = Order { id: 12, ..live(3) };
        assert!(
            stand()
                .reconcile(
                    &[live(3), conflict],
                    &[],
                    &[Fill { qty: 3, ..proof() }],
                    None
                )
                .is_empty()
        );
        assert!(
            stand()
                .reconcile(
                    &[live(3)],
                    &[],
                    &[Fill { qty: 3, ..proof() }],
                    Some(Offer::sell(unit(), 8, 742.70, 3, 0))
                )
                .is_empty()
        );
    }
    #[test]
    fn repricing_maintains_identity_and_cargo_history_is_bounded() {
        let mut t = stand();
        let amended = Order {
            cents: 70600,
            ..live(3)
        };
        assert!(t.reconcile(&[live(3)], &[amended], &[], None).is_empty());
        assert_eq!(
            t.reconcile(
                &[amended],
                &[],
                &[Fill {
                    qty: 3,
                    price: 706.,
                    ..proof()
                }],
                None
            )[0]
            .gross_minor,
            211800
        );
        for id in 1..=1000 {
            t.take(Item { id, ..unit() });
        }
        assert_eq!(t.cargo.len(), 64);
        assert!(!t.cargo.iter().any(|item| item.id == 1));
    }
}

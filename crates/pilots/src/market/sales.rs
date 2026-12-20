//! Repricing spends another broker fee. Hold the cost of each open sell
//! order across reconnects. After a process restart, use the pilot's own
//! receipts and broker journal to recover eligible material listings.
use super::{Fill, Order, Portfolio, TRANSACTIONS_PER_PAGE, cents, proportional};
use std::collections::HashMap;

// Reserve the highest ordinary broker rate at minimum standings, rounded
// up to a cent, with the 100 ISK minimum even for a downward adjustment.
fn reserve(unit_cents: i64, quantity: i64) -> i128 {
    let gross = i128::from(unit_cents.max(0)) * i128::from(quantity);
    ((gross + 24) / 25).max(10_000)
}

/// A receipt names the counterparty but not the original order. NPC stock
/// was bought directly. An old player fill could be either immediate or
/// against a standing bid. Treat equal-price purchases at one station for
/// one item as potential partial fills while the position remains open.
#[derive(Default)]
struct Entry {
    units: i64,
    allowance: i128,
}
impl Entry {
    fn allocate(&mut self, qty: i64) -> i128 {
        let part = proportional(self.allowance, self.units, qty);
        self.units -= qty;
        self.allowance -= part;
        part
    }
}
impl Portfolio {
    /// Replay only the newest page already read for the initial cursor.
    /// This is a bounded resale estimate, not a reconstructed wallet. A
    /// truncated page cannot identify older stock or historical repricings.
    /// Never assign costs to unrelated hangar items, mining or loot.
    pub(super) fn restore_history(&mut self, newest_first: &[Fill]) {
        if newest_first.is_empty() {
            return;
        }
        let page = &newest_first[..newest_first.len().min(TRANSACTIONS_PER_PAGE)];
        let mut positions = HashMap::<(i64, i64), (usize, i64)>::new();
        let mut entries = HashMap::<(usize, i64), Entry>::new();
        let mut assigned = [None; TRANSACTIONS_PER_PAGE];
        // The index of the opening purchase uniquely identifies a
        // station/item position, even when a later lot has the same price.
        for (i, f) in page.iter().enumerate().rev() {
            let key = (f.station, f.ty);
            if !f.buy {
                if let Some((_, units)) = positions.get_mut(&key) {
                    *units = units.saturating_sub(f.qty);
                    if *units <= 0 {
                        positions.remove(&key);
                    }
                }
                continue;
            }
            let (first, units) = positions.entry(key).or_insert((i, 0));
            *units = units.saturating_add(f.qty);
            if !crucysian_domain::ids::is_npc_corporation(f.client) {
                let price = cents(f.price);
                let entry = entries.entry((*first, price)).or_default();
                entry.units = entry.units.saturating_add(f.qty);
                entry.allowance = reserve(price, entry.units);
                assigned[i] = Some((*first, price));
            }
        }
        // Distribute a single minimum per inferred lot before replaying
        // its sales, so only the unsold share remains in the resale floor.
        for (i, &f) in page.iter().enumerate().rev() {
            self.book_fill(f, 0);
            if let Some(id) = assigned[i]
                && let Some(entry) = entries.get_mut(&id)
                && let Some(hand) = self.paid.get_mut(&(f.station, f.ty))
            {
                hand.provision += entry.allocate(f.qty);
            }
        }
    }
}

struct Listing {
    order: Order,
    basis: f64,
    outstanding: i128,
    pending: Option<i64>,
}
impl Listing {
    fn refresh(&mut self, row: Order) -> bool {
        let old = self.order;
        if row.bid
            || row.ty != old.ty
            || row.station != old.station
            || !(1..=old.quantity).contains(&row.quantity)
        {
            return false;
        }
        let fee = match self.pending.take() {
            Some(price) if row.cents == price => reserve(price - old.cents, old.quantity),
            None if row.cents == old.cents && row.date == old.date => 0,
            // A lost reply or an unexpected update invalidates the estimate.
            _ => return false,
        };
        // Carry the remaining units' share of past fees, rounding up.
        // A simultaneous partial fill may precede the price change, so
        // reserve the whole new fee against the stock that remains.
        let before = i128::from(old.quantity);
        let left = i128::from(row.quantity);
        let cost = self.outstanding;
        self.outstanding =
            cost / before * left + (cost % before * left + before - 1) / before + fee;
        self.order = row;
        true
    }
}

#[derive(Default)]
pub(super) struct Listings {
    tracked: Vec<Listing>,
    inherited: Vec<i64>,
}
impl Listings {
    /// On first contact only, remember open asks for material this pilot
    /// has never bought, even in another region. A full transaction page
    /// cannot rule out an older purchase. Let uncertain orders fill or
    /// expire on their original terms.
    pub(super) fn remember(
        &mut self,
        open: &[Order],
        history: &[Fill],
        material: impl Fn(i64) -> bool,
    ) {
        if history.len() >= TRANSACTIONS_PER_PAGE {
            return;
        }
        self.inherited.extend(
            open.iter()
                .filter(|o| {
                    !o.bid
                        && o.id > 0
                        && o.usable()
                        && !o.stock()
                        && material(o.ty)
                        && !history.iter().any(|f| f.buy && f.ty == o.ty)
                })
                .map(|o| o.id),
        );
    }
    pub(super) fn needs_journal(&self, open: &[Order], here: i64, t: u64) -> bool {
        !self.inherited.is_empty()
            && open.iter().any(|o| {
                o.station == here && o.active(t) && o.age(t) > 360 && self.inherited.contains(&o.id)
            })
    }
    pub(super) fn recover(&mut self, open: &[Order], fees: &super::fees::Charges) {
        for id in self.inherited.drain(..) {
            if let Some(&order) = open.iter().find(|o| o.id == id && !o.bid && o.usable())
                && let Some(outstanding) = fees.full_cost(id)
                && !self.tracked.iter().any(|a| a.order.id == id)
            {
                // A past partial sale may already have covered part of
                // these fees. Budget every debit against what remains.
                self.tracked.push(Listing {
                    order,
                    basis: 0.,
                    outstanding,
                    pending: None,
                });
            }
        }
    }
    pub(super) fn listed(&mut self, order: Order, submitted: i64, basis: f64) {
        if order.bid
            || !basis.is_finite()
            || basis < 0.
            || !(1..=submitted).contains(&order.quantity)
            || self.tracked.iter().any(|a| a.order.id == order.id)
        {
            return;
        }
        self.tracked.push(Listing {
            order,
            basis,
            // A fill between placement and our first observation can make
            // the visible quantity smaller than the initially charged lot.
            outstanding: reserve(order.cents, submitted),
            pending: None,
        });
    }
    pub(super) fn refresh(&mut self, open: &[Order]) {
        self.inherited
            .retain(|&id| open.iter().any(|o| o.id == id && !o.bid));
        self.tracked.retain_mut(|ask| {
            open.iter()
                .find(|o| o.id == ask.order.id)
                .is_some_and(|&row| ask.refresh(row))
        });
    }
    pub(super) fn repriced(&mut self, id: i64, desired: f64) {
        if let Some(ask) = self.tracked.iter_mut().find(|a| a.order.id == id) {
            ask.pending = Some(cents(desired));
        }
    }
    fn find(&self, order: Order) -> Option<&Listing> {
        self.tracked.iter().find(|a| {
            a.order.id == order.id
                && a.order.cents == order.cents
                && a.order.quantity == order.quantity
                && a.order.date == order.date
                && a.pending.is_none()
        })
    }
    pub(super) fn tracked(&self, order: Order) -> bool {
        self.find(order).is_some()
    }
    pub(super) fn covers(&self, order: Order, desired: f64, basis: f64, cash: f64) -> bool {
        let Some(ask) = self.find(order) else {
            return false;
        };
        let fee = reserve(cents(desired) - order.cents, order.quantity);
        let cost = ask.basis.max(basis) * order.quantity as f64;
        cash >= fee as f64 / 100. + 100.
            && desired * order.quantity as f64 * 0.99 > cost + (ask.outstanding + fee) as f64 / 100.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{inventory::Item, market::station::fair_bid};

    fn transaction(id: i64, buy: bool, qty: i64) -> Fill {
        Fill {
            id,
            time: 100 + id as u64,
            buy,
            qty,
            price: 10.,
            client: 90_000_000 + id,
            station: 41,
            ty: 34,
        }
    }

    #[test]
    fn inherited_player_purchase_has_a_resale_allowance_not_a_wallet_charge() {
        let bought = transaction(1, true, 100);
        let mut portfolio = Portfolio::default();
        portfolio.restore_history(&[bought]);
        let hand = portfolio.paid[&(41, 34)];
        assert_eq!(hand.total_cents, 100_000);
        assert_eq!(hand.provision, 10_000);
        // 1,020 gross less tax cannot cover 1,000 plus a possible 100 fee.
        assert!(!fair_bid(10.20, 10., portfolio.basis(41, 34)));
        assert!(fair_bid(11.20, 10., portfolio.basis(41, 34)));
        portfolio.reconnect();
        portfolio.restore_history(&[]);
        assert_eq!(portfolio.basis(41, 34), 11.);

        // Immediate purchases and known broker fees keep their own cost.
        let mut direct = Portfolio::default();
        direct.book_fill(bought, 0);
        assert!(fair_bid(10.20, 10., direct.basis(41, 34)));
        direct.book_fill(
            Fill {
                station: 42,
                ..bought
            },
            12_345,
        );
        assert_eq!(direct.paid[&(42, 34)].total_cents, 112_345);
        assert_eq!(direct.paid[&(42, 34)].provision, 0);
        let mut seeded = Portfolio::default();
        seeded.restore_history(&[Fill {
            client: 1_000_001,
            ..bought
        }]);
        assert_eq!(seeded.basis(41, 34), 10.);
        assert_eq!(seeded.paid[&(41, 34)].provision, 0);
    }

    #[test]
    fn inherited_split_fills_share_one_minimum_and_follow_the_actual_shipment() {
        let mut page = (1..=25)
            .rev()
            .map(|i| transaction(i, true, 4))
            .collect::<Vec<_>>();
        page.push(Fill {
            station: 99,
            ..transaction(0, true, 500)
        });
        let mut p = Portfolio::default();
        p.restore_history(&page);
        assert_eq!(p.paid.len(), 1);
        assert_eq!(p.paid[&(41, 34)].qty, 100);
        assert_eq!(p.basis(41, 34), 11.);
        p.book_fill(transaction(26, false, 25), 0);
        assert_eq!(p.paid[&(41, 34)].provision, 7_500);
        p.move_supply(41, 42, 34, 30);
        p.received_units(42, 34, 12);
        p.received_units(42, 34, 18);
        assert_eq!(p.basis(41, 34), 11.);
        assert_eq!(p.basis(42, 34), 11.);
        assert_eq!(
            p.paid.values().map(|b| b.resale_cost()).sum::<i128>(),
            82_500
        );
    }

    #[test]
    fn inherited_partial_sales_and_reopened_lots_do_not_share_the_wrong_fee() {
        let mut p = Portfolio::default();
        p.restore_history(&[
            Fill {
                ty: 35,
                price: 100.,
                ..transaction(8, true, 100)
            },
            Fill {
                station: 42,
                ..transaction(7, true, 10)
            },
            transaction(6, false, 40),
            transaction(5, true, 60),
            transaction(4, false, 10),
            transaction(3, true, 40),
            transaction(2, false, 100),
            transaction(1, true, 100),
        ]);
        assert_eq!(p.paid[&(41, 34)].qty, 50);
        assert_eq!(p.paid[&(41, 34)].provision, 5_000);
        assert_eq!(p.paid[&(42, 34)].provision, 10_000);
        assert_eq!(p.paid[&(41, 35)].provision, 40_000);
    }

    #[test]
    fn inherited_history_never_prices_unobserved_loot_or_new_production() {
        let mut p = Portfolio::default();
        p.restore_history(&[
            transaction(3, false, 20),
            transaction(2, true, 20),
            Fill {
                ty: 35,
                ..transaction(1, false, 50)
            },
        ]);
        let ore = Item {
            id: 44,
            ty: 1230,
            quantity: 500,
            flag: 4,
            packaged: true,
        };
        p.reconcile_hangar(41, &[ore, Item { ty: 34, ..ore }, Item { ty: 442, ..ore }]);
        assert!(p.paid.is_empty());
        assert!(p.can_refine(41, 1230));
        assert!(fair_bid(9., 10., p.basis(41, 34)));
        assert_eq!(p.basis(41, 442), 0.);
    }

    #[test]
    fn partial_sales_keep_exactly_their_share_and_retire_when_closed() {
        let mut listings = Listings::default();
        let mut o = Order {
            id: 8,
            ty: 34,
            station: 20,
            cents: 125,
            quantity: 2000,
            ..Order::default()
        };
        listings.listed(o, o.quantity, 1.);
        listings.repriced(8, 1.45);
        o.cents = 145;
        o.date = 1;
        listings.refresh(&[o]);
        listings.refresh(&[o]);
        assert_eq!(listings.find(o).unwrap().outstanding, 20_000);
        o.quantity = 1000;
        assert!(!listings.tracked(o));
        listings.refresh(&[o]);
        assert_eq!(listings.find(o).unwrap().outstanding, 10_000);
        assert!(listings.covers(o, 1.25, 1., 5000.));
        // With a concurrent sale, budget the whole new charge on the residue.
        listings.repriced(8, 1.25);
        o.cents = 125;
        o.date = 2;
        o.quantity = 400;
        listings.refresh(&[o]);
        assert_eq!(listings.find(o).unwrap().outstanding, 14_000);
        assert!(!listings.covers(o, 1.45, 1., 5000.));
        listings.refresh(&[]);
        assert!(listings.tracked.is_empty());
    }

    #[test]
    fn rounding_favours_the_unsold_lot_and_ambiguous_edits_disable_repricing() {
        let mut listings = Listings::default();
        let mut o = Order {
            id: 19,
            ty: 34,
            station: 20,
            cents: 1000,
            quantity: 300,
            ..Order::default()
        };
        listings.listed(o, 301, 3.);
        assert_eq!(listings.find(o).unwrap().outstanding, 12_040);
        o.quantity = 100;
        listings.refresh(&[o]);
        assert_eq!(listings.find(o).unwrap().outstanding, 4014);
        o.date += 1;
        listings.refresh(&[o]);
        assert!(!listings.tracked(o));
        assert!(!listings.covers(o, 15., 0., 10000.));
    }
}

//! Broker debits refer to standing order IDs. Trade receipts do not. Use a
//! reduction of an already observed bid to allocate its fee to actual fills.
use super::*;

const BROKER_FEE: i64 = 46;

struct Debit {
    id: i64,
    order: i64,
    cents: i64,
}

#[derive(Default)]
pub(super) struct Charges {
    rows: usize,
    entries: Vec<Debit>,
}
impl Charges {
    /// Only a complete, well formed broker journal can establish the cost
    /// of an inherited listing. A missing or truncated page is ambiguous.
    pub(super) fn full_cost(&self, order: i64) -> Option<i128> {
        if self.rows >= TRANSACTIONS_PER_PAGE
            || self.rows != self.entries.len()
            || !self.entries.windows(2).all(|v| v[0].id > v[1].id)
            || self
                .entries
                .iter()
                .any(|d| d.id <= 0 || d.order <= 0 || d.cents <= 0)
        {
            return None;
        }
        self.entries
            .iter()
            .filter(|d| d.order == order)
            .map(|d| i128::from(d.cents))
            .reduce(|a, b| a + b)
    }
}

pub(super) async fn debits(c: &mut Client) -> Result<Charges> {
    let reply = c.recent_isk(BROKER_FEE).await?;
    let entries = reply
        .rows()
        .filter_map(|r| {
            let amount = r.num("amount")?;
            if r.int("entryTypeID")? != BROKER_FEE
                || r.int("currency")? != 0
                || !amount.is_finite()
                || amount >= 0.
            {
                return None;
            }
            Some(Debit {
                id: r.int("transactionID")?,
                order: r.int("referenceID")?,
                cents: cents(-amount),
            })
        })
        .collect();
    Ok(Charges {
        rows: reply.root().seq().len(),
        entries,
    })
}

struct Resting {
    order: Order,
    unallocated: i64,
    latest: i64,
    modified: Option<i64>,
    missing: bool,
}
impl Resting {
    fn current(&self, open: &[Order]) -> Option<Order> {
        open.iter().copied().find(|o| o.id == self.order.id)
    }
    fn matches(&self, current: Option<Order>, f: Fill) -> bool {
        let old = self.order;
        f.buy
            && old.ty == f.ty
            && old.station == f.station
            && f.qty <= old.quantity - current.map_or(0, |o| o.quantity)
            && old.active(f.time)
            && (old.cents == cents(f.price)
                || self.modified.is_some_and(|limit| cents(f.price) <= limit))
    }
    fn charge(&mut self, debits: &[Debit]) {
        let previous = self.latest;
        for d in debits {
            if d.order == self.order.id && d.id > previous {
                self.latest = self.latest.max(d.id);
                self.unallocated = self.unallocated.saturating_add(d.cents);
            }
        }
    }
    fn take(&mut self, qty: i64) -> i64 {
        let part = (i128::from(self.unallocated) * i128::from(qty)
            / i128::from(self.order.quantity)) as i64;
        self.order.quantity -= qty;
        self.unallocated -= part;
        part
    }
}

#[derive(Default)]
pub(super) struct EntryFees {
    bids: Vec<Resting>,
}
impl EntryFees {
    pub(super) fn repriced(&mut self, order: i64, price: f64) {
        if let Some(bid) = self.bids.iter_mut().find(|b| b.order.id == order) {
            bid.modified = Some(cents(price));
        }
    }
    pub(super) async fn reconcile(
        &mut self,
        c: &mut Client,
        open: &[Order],
        fills: &[Fill],
    ) -> Result<Vec<i64>> {
        // One filtered read on the first real fill of a standing bid or
        // after a modification. Empty books and immediate buys add no I/O.
        let needed = self.bids.iter().any(|bid| {
            bid.modified.is_some()
                || bid.latest == 0 && fills.iter().any(|&f| bid.matches(bid.current(open), f))
        });
        let fees = if needed {
            debits(c).await?
        } else {
            Charges::default()
        };
        Ok(self.allocate(open, fills, &fees.entries))
    }
    fn allocate(&mut self, open: &[Order], fills: &[Fill], fees: &[Debit]) -> Vec<i64> {
        let mut costs = vec![None; fills.len()];
        self.bids.retain_mut(|bid| {
            let current = bid.current(open);
            bid.charge(fees);
            for (cost, &fill) in costs.iter_mut().zip(fills) {
                if cost.is_none() && bid.matches(current, fill) {
                    *cost = Some(bid.take(fill.qty));
                }
            }
            if bid.order.quantity == 0 {
                return false;
            }
            // A fill can arrive between the transaction and open-order
            // reads. Give its receipt one more reconciliation to catch up.
            if let Some(row) = current {
                bid.order = Order {
                    quantity: bid.order.quantity,
                    ..row
                };
                bid.modified = None;
            } else if bid.missing {
                return false;
            }
            bid.missing = current.is_none();
            true
        });
        // Only the residue appears in GetCharOrders. Never allocate a fee
        // to the immediate part of a newly posted order.
        for &order in open.iter().filter(|o| o.bid) {
            if !self.bids.iter().any(|b| b.order.id == order.id) {
                self.bids.push(Resting {
                    order,
                    unallocated: 0,
                    latest: 0,
                    modified: None,
                    missing: false,
                });
            }
        }
        costs.into_iter().map(Option::unwrap_or_default).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(qty: i64) -> Order {
        Order {
            id: 43,
            station: 91,
            ty: 34,
            bid: true,
            cents: 200,
            days: 3,
            min: 1,
            quantity: qty,
            date: (11_644_473_600 + 100) * 10_000_000,
            ..Order::default()
        }
    }
    fn fill(qty: i64) -> Fill {
        Fill {
            station: 91,
            ty: 34,
            buy: true,
            price: 2.,
            qty,
            time: 101,
            ..Fill::default()
        }
    }
    fn fee(id: i64) -> Debit {
        Debit {
            id,
            order: 43,
            cents: 10_000,
        }
    }

    #[test]
    fn inherited_materials_need_local_access_and_every_broker_debit() {
        let mut listings = sales::Listings::default();
        let ask = Order {
            bid: false,
            ..order(1000)
        };
        let mut second = ask;
        second.id += 1;
        second.station += 1;
        let open = [ask, second];
        let sale = Fill {
            buy: false,
            ..fill(500)
        };
        listings.remember(&open, &[sale], |ty| ty == 34);
        assert!(!listings.needs_journal(&open, ask.station, 460));
        assert!(!listings.needs_journal(&open, 2, 461));
        assert!(listings.needs_journal(&open, ask.station, 461));
        // One local visit also reconciles the other station, even after
        // a partial fill. The more recent debit was a price modification.
        let fees = Charges {
            rows: 3,
            entries: vec![
                fee(3),
                Debit {
                    order: second.id,
                    ..fee(2)
                },
                fee(1),
            ],
        };
        listings.recover(&open, &fees);
        assert!(!listings.needs_journal(&open, second.station, 1000));
        assert!(listings.tracked(ask) && listings.tracked(second));
        // 250 ISK gross covers two minimum fees, but cannot cover three.
        assert!(!listings.covers(ask, 0.25, 0., 5000.));
        assert!(listings.covers(second, 0.25, 0., 5000.));
        assert!(listings.covers(ask, 0.31, 0., 5000.));
        assert!(!listings.covers(ask, 0.31, 0.10, 5000.));
    }
    #[test]
    fn missing_duplicate_or_truncated_fees_cannot_unlock_sales() {
        let mut fees = Charges {
            rows: 1,
            entries: vec![fee(3)],
        };
        assert_eq!(fees.full_cost(43), Some(10_000));
        assert_eq!(fees.full_cost(44), None);
        fees.rows = 2;
        assert_eq!(fees.full_cost(43), None);
        fees.entries.push(fee(3));
        assert_eq!(fees.full_cost(43), None);
        fees.entries[1] = Debit {
            cents: -500,
            ..fee(1)
        };
        assert_eq!(fees.full_cost(43), None);
        fees.rows = TRANSACTIONS_PER_PAGE;
        fees.entries = (1..=fees.rows as i64).rev().map(fee).collect();
        assert_eq!(fees.full_cost(43), None);
    }
    #[test]
    fn uncertain_basis_orders_and_closed_orders_need_no_wallet_read() {
        let mut listings = sales::Listings::default();
        let ask = Order {
            bid: false,
            ..order(1000)
        };
        let elsewhere = Fill {
            station: 123,
            ..fill(1)
        };
        let sales = [Fill {
            buy: false,
            ..fill(1)
        }; TRANSACTIONS_PER_PAGE];
        listings.remember(&[ask], &[elsewhere], |_| true);
        listings.remember(&[ask], &sales, |_| true);
        listings.remember(&[ask], &[], |_| false);
        listings.remember(&[order(1000)], &[], |_| true);
        assert!(!listings.needs_journal(&[ask], 91, 1000));
        listings.remember(&[ask], &[], |_| true);
        assert!(listings.needs_journal(&[ask], 91, 1000));
        listings.refresh(&[]);
        assert!(!listings.needs_journal(&[ask], 91, 1000));
    }
    #[test]
    fn a_new_bid_charges_only_its_resting_residue_once() {
        let mut fees = EntryFees::default();
        let mut paid = Portfolio::default();
        // 100 units bought straight away, then 200 and 300 filled from
        // the outstanding bid. Only the 500 resting units carry the fee.
        assert_eq!(fees.allocate(&[order(500)], &[fill(100)], &[fee(1)]), [0]);
        let part = fees.allocate(&[order(300)], &[fill(200)], &[fee(1)]);
        assert_eq!(part, [4_000]);
        paid.book_fill(fill(200), part[0]);
        assert_eq!(paid.basis(91, 34), 2.2);
        assert!(!station::fair_bid(2.15, 2., paid.basis(91, 34)));
        assert!(station::fair_bid(2.23, 2., paid.basis(91, 34)));
        let mixed = [
            fill(50),
            Fill {
                station: 88,
                ..fill(50)
            },
        ];
        assert_eq!(fees.allocate(&[order(300)], &mixed, &[fee(1)]), [0, 0]);
        assert_eq!(fees.allocate(&[], &[fill(300)], &[fee(1)]), [6_000]);
        assert_eq!(fees.allocate(&[], &[fill(300)], &[fee(1)]), [0]);
        assert!(fees.bids.is_empty());
    }
    #[test]
    fn a_repriced_bid_allocates_each_wallet_debit_once_even_if_it_crosses() {
        let mut fees = EntryFees::default();
        fees.allocate(&[order(500)], &[], &[]);
        assert_eq!(
            fees.allocate(&[order(300)], &[fill(200)], &[fee(1)]),
            [4_000]
        );
        fees.repriced(43, 2.5);
        let crossed = Fill {
            price: 2.35,
            ..fill(300)
        };
        let other = Debit {
            order: 44,
            ..fee(4)
        };
        assert_eq!(
            fees.allocate(&[], &[crossed], &[other, fee(2), fee(1)]),
            [16_000]
        );
    }
    #[test]
    fn a_delayed_receipt_keeps_the_paid_fee_including_fractional_unit_cost() {
        let mut fees = EntryFees::default();
        fees.allocate(&[order(20_000)], &[], &[]);
        assert!(fees.allocate(&[], &[], &[]).is_empty());
        let mut p = Portfolio::default();
        let trades = [fill(5_001), fill(14_999)];
        let costs = fees.allocate(&[], &trades, &[fee(1)]);
        assert_eq!(costs, [2_500, 7_500]);
        for (f, entry) in trades.into_iter().zip(costs) {
            p.book_fill(f, entry);
        }
        assert_eq!(p.basis(91, 34), 2.005);
        p.sold(91, 34, 10_000);
        assert_eq!(p.basis(91, 34), 2.005);
        p.move_supply(91, 92, 34, 10_000);
        p.received_units(92, 34, 4_999);
        p.received_units(92, 34, 5_001);
        assert_eq!(p.basis(91, 34), 0.);
        assert_eq!(p.basis(92, 34), 2.005);
        assert_eq!(p.paid[&(92, 34)].total_cents, 2_005_000);
    }
}

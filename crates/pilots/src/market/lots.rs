//! Match a real buyer's minimum against packaged personal hangar stock.
//! A sell order and a cargo move each name a single item ID.
use super::*;
use crate::inventory::Container;

// One docked MultiMerge chunk. A larger request can be partially committed.
const MERGE_LIMIT: usize = 128;

fn tradable_stack(i: &Item) -> bool {
    i.packaged && i.flag == 4 && i.id > 0 && i.quantity > 0
}

pub(super) fn shelf(stock: &[Item], start: usize) -> impl Iterator<Item = (usize, Item)> + '_ {
    (0..stock.len())
        .map(move |n| {
            let i = (start % stock.len() + n) % stock.len();
            ((i + 1) % stock.len(), stock[i])
        })
        .filter(|(_, i)| tradable_stack(i))
}

#[derive(Clone, Copy)]
pub(super) struct Lot {
    pub stack: Item,
    total: i64,
}
impl Lot {
    /// Cap both the direct sale and any merge to the actual surplus.
    pub(super) fn surplus(mut self, keep: i64) -> Option<Self> {
        if keep <= 0 || self.total <= keep {
            return None;
        }
        self.total -= keep;
        self.stack.quantity = self.stack.quantity.min(self.total);
        Some(self)
    }
    /// The type's largest stack may be a personal spare. Only a receipted
    /// hull from this hangar may be offered, even to a multi-unit buyer.
    pub(super) fn consigned_hull(self, outputs: &[Item], active: i64) -> Option<Self> {
        let &stack = outputs.iter().find(|i| {
            i.ty == self.stack.ty && i.id != active && i.quantity == 1 && tradable_stack(i)
        })?;
        Some(Self { stack, total: 1 })
    }

    pub fn count(self, bid: Order, room: i64) -> i64 {
        if !bid.bid || bid.ty != self.stack.ty {
            return 0;
        }
        // A viable single stack needs no inventory work.
        let direct = bid.count(room.min(self.stack.quantity));
        if direct > 0 {
            direct
        } else {
            bid.count(room.min(self.total))
        }
    }
}

/// One book per type, retaining the largest stack and the next raw index.
/// A pile of split ore should not crowd out a useful drop later on the shelf.
pub(super) fn lots(stock: &[Item], start: usize) -> Vec<(usize, Lot)> {
    let mut seen = HashMap::new();
    let mut result: Vec<(usize, Lot)> = Vec::new();
    for (next, item) in shelf(stock, start) {
        let (i, count) = seen.entry(item.ty).or_insert_with(|| {
            result.push((
                next,
                Lot {
                    stack: item,
                    total: 0,
                },
            ));
            (result.len() - 1, 0usize)
        });
        *count += 1;
        let lot = &mut result[*i].1;
        lot.total = lot.total.saturating_add(item.quantity).min(i32::MAX as i64);
        if item.quantity > lot.stack.quantity {
            lot.stack = item;
        }
    }
    // For heavily fragmented stock, count the destination plus the largest
    // 128 source stacks. Never send a pilot to collect an impossible lot.
    if seen.values().any(|&(_, n)| n > MERGE_LIMIT + 1) {
        let mut fragments: HashMap<usize, Vec<i64>> = HashMap::new();
        for (_, item) in shelf(stock, start) {
            let (i, n) = seen[&item.ty];
            if n > MERGE_LIMIT + 1 {
                fragments.entry(i).or_default().push(item.quantity);
            }
        }
        for (i, mut quantities) in fragments {
            quantities.select_nth_unstable_by(MERGE_LIMIT, |a, b| b.cmp(a));
            result[i].1.total = quantities[..=MERGE_LIMIT]
                .iter()
                .copied()
                .fold(0_i64, i64::saturating_add)
                .min(i32::MAX as i64);
        }
    }
    result
}

fn plan(stock: &[Item], target: Item, qty: i64) -> Option<Vec<(i64, i64)>> {
    if !tradable_stack(&target) || qty <= target.quantity || qty > i32::MAX as i64 {
        return None;
    }
    let mut sources: Vec<_> = stock
        .iter()
        .filter(|i| i.ty == target.ty && i.id != target.id && tradable_stack(i))
        .collect();
    sources.sort_unstable_by_key(|i| (std::cmp::Reverse(i.quantity), i.id));
    let mut need = qty - target.quantity;
    let mut moves = Vec::new();
    for i in sources.into_iter().take(MERGE_LIMIT) {
        let count = need.min(i.quantity);
        moves.push((i.id, count));
        need -= count;
        if need == 0 {
            return Some(moves);
        }
    }
    None
}

fn confirmed(rows: &[Item], target: Item, qty: i64) -> Option<Item> {
    rows.iter()
        .copied()
        .find(|i| tradable_stack(i) && i.id == target.id && i.ty == target.ty && i.quantity == qty)
}

/// Several solo trips can be needed for even one refining portion. Keep
/// paid cargo, loose equipment and other ore types out of the operation.
fn refine_batch(
    stock: &[Item],
    mut portion: impl FnMut(i64) -> Option<i64>,
) -> Option<(Item, i64)> {
    lots(stock, 0)
        .into_iter()
        .filter_map(|(_, lot)| {
            let unit = portion(lot.stack.ty).filter(|&n| n > 0)?;
            let wanted = lot.total / unit * unit;
            (wanted > lot.stack.quantity).then_some((lot.stack, wanted))
        })
        .max_by_key(|(target, qty)| (*qty - target.quantity, target.id))
}

impl Pilot<'_> {
    pub(crate) fn ore_batch(&self, stock: &[Item]) -> Option<(Item, i64)> {
        let here = self.c.session.station;
        refine_batch(stock, |ty| {
            let k = self.w.chart.types.get(&ty)?;
            (k.ore()
                && self.memory.trade.can_refine(here, ty)
                && !self.memory.factory.production_input(here, ty))
            .then_some(k.portion)
        })
    }
    pub(crate) async fn merge_for_refinery(
        &mut self,
        stock: &mut Vec<Item>,
        target: Item,
        qty: i64,
    ) -> Result<bool> {
        if self.record.interrupted()
            || !self.w.settings.reprocessing
            || !self
                .memory
                .trade
                .can_refine(self.c.session.station, target.ty)
        {
            return Ok(false);
        }
        let Some(moves) = plan(stock, target, qty) else {
            return Ok(false);
        };
        *stock = self.merge_hangar(target, moves).await?;
        Ok(confirmed(stock, target, qty).is_some())
    }
    pub(super) async fn prepare_lot(
        &mut self,
        stock: &[Item],
        target: Item,
        bid: Order,
        qty: i64,
    ) -> Result<Option<Item>> {
        if self.record.interrupted() || !self.w.settings.sells() || qty <= 0 {
            return Ok(None);
        }
        if target.quantity >= qty {
            return Ok(Some(target));
        }
        let station = self.c.session.station;
        if station <= 0 || target.quantity >= bid.min || qty < bid.min {
            return Ok(None);
        }
        let Some(moves) = plan(stock, target, qty) else {
            return Ok(None);
        };
        let quotes = self.w.fleet.exchange.live_book(self.c, target.ty).await?;
        if !quotes.bids.iter().any(|o| {
            o.id == bid.id && o.cents >= bid.cents && o.count(qty) == qty && !self.familiar(*o)
        }) || self.record.interrupted()
        {
            return Ok(None);
        }
        let rows = self.merge_hangar(target, moves).await?;
        Ok(confirmed(&rows, target, qty))
    }
    async fn merge_hangar(&mut self, target: Item, moves: Vec<(i64, i64)>) -> Result<Vec<Item>> {
        let station = self.c.session.station;
        let operations = moves
            .into_iter()
            .map(|(source, count)| Tuple(vec![I(source), I(target.id), I(count)]))
            .collect();
        self.c
            .inventory(
                Container::Hangar,
                "MultiMerge",
                vec![List(operations), I(station)],
                vec![],
            )
            .await?;
        // The reply carries no quantity. Never act on a presumed result.
        Container::Hangar.list(self.c).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stack(id: i64, ty: i64, quantity: i64) -> Item {
        Item {
            id,
            ty,
            quantity,
            flag: 4,
            packaged: true,
        }
    }

    #[test]
    fn a_partial_sale_never_merges_or_lists_the_reserved_units() {
        let stock = [stack(1, 37, 120), stack(2, 37, 15)];
        let lot = lots(&stock, 0)[0].1;
        let bid = Order {
            ty: 37,
            quantity: 130,
            min: 60,
            bid: true,
            ..Default::default()
        };
        assert!(lot.surplus(135).is_none());
        let spare = lot.surplus(80).unwrap();
        assert_eq!(spare.stack.quantity, 55);
        assert_eq!(spare.count(bid, i64::MAX), 0);
        assert_eq!(spare.count(Order { min: 1, ..bid }, i64::MAX), 55);
        assert_eq!(stock[0].quantity, 120);
    }

    #[test]
    fn ammunition_batch_can_fill_bids_without_consuming_the_reload() {
        let stock = [stack(1, 215, 250), stack(2, 215, 250)];
        let lot = lots(&stock, 0)[0].1;
        let bid = Order {
            ty: 215,
            bid: true,
            quantity: 500,
            min: 300,
            ..Default::default()
        };
        let spare = lot.surplus(150).unwrap();
        assert_eq!(spare.stack.quantity, 250);
        assert_eq!(spare.count(bid, 500), 350);
        assert_eq!(spare.count(Order { min: 351, ..bid }, 500), 0);
        let two = lot.surplus(300).unwrap();
        assert_eq!(two.stack.quantity, 200);
        assert_eq!(two.count(bid, 500), 0);
        assert!(lot.surplus(i64::MAX).is_none());
    }

    #[test]
    fn a_hull_consignment_cannot_absorb_other_outputs() {
        let first = stack(1, 583, 1);
        let second = stack(2, 583, 1);
        let stock = [first, second, stack(3, 583, 12)];
        let grouped = lots(&stock, 0)[0].1;
        for invalid in [
            stack(0, 583, 1),
            stack(1, 599, 1),
            stack(1, 583, 2),
            Item { flag: 5, ..first },
            Item {
                packaged: false,
                ..first
            },
        ] {
            assert!(grouped.consigned_hull(&[invalid], 99).is_none());
        }
        let lot = grouped.consigned_hull(&[first, second], 99).unwrap();
        assert_eq!(lot.stack.id, first.id);
        assert_eq!(lot.total, 1);
        assert!(plan(&stock, lot.stack, lot.total).is_none());
    }

    #[test]
    fn multiple_rookie_hauls_make_a_single_physical_refining_portion() {
        let omber = [
            stack(1, 1227, 167),
            stack(2, 1227, 167),
            stack(3, 1227, 167),
        ];
        let (target, qty) = refine_batch(&omber, |ty| (ty == 1227).then_some(500)).unwrap();
        assert_eq!(qty, 500);
        assert_eq!(plan(&omber, target, qty).unwrap().len(), 2);
        assert!(confirmed(&[stack(target.id, 1227, 334)], target, qty).is_none());
        assert!(refine_batch(&omber[..2], |_| Some(500)).is_none());
        let kernite = [
            stack(1, 20, 100),
            stack(2, 20, 100),
            stack(3, 20, 100),
            stack(4, 20, 100),
        ];
        let (target, qty) = refine_batch(&kernite, |_| Some(400)).unwrap();
        assert_eq!(plan(&kernite, target, qty).unwrap().len(), 3);
        let mut portfolio = Portfolio::default();
        portfolio.add_stock(61, 20, 1, 75);
        assert!(refine_batch(&kernite, |ty| portfolio.can_refine(61, ty).then_some(400)).is_none());
    }
    #[test]
    fn split_ore_can_meet_a_real_bid_without_touching_other_stacks() {
        let stock = [
            stack(1, 34, 27),
            stack(2, 34, 46),
            stack(3, 34, 34),
            stack(4, 35, 800),
            Item {
                flag: 5,
                ..stack(5, 34, 1000)
            },
            Item {
                packaged: false,
                ..stack(6, 34, 800)
            },
        ];
        let available = lots(&stock, 0);
        assert_eq!(available.len(), 2);
        let lot = available[0].1;
        let bid = Order {
            ty: 34,
            quantity: 120,
            min: 85,
            bid: true,
            ..Order::default()
        };
        assert_eq!(lot.stack.id, 2);
        assert_eq!(lot.count(bid, 84), 0);
        assert_eq!(lot.count(bid, 85), 85);
        assert_eq!(lot.count(bid, 500), 107);
        assert_eq!(lot.count(Order { min: 1, ..bid }, 500), 46);
        assert_eq!(lot.count(Order { min: 108, ..bid }, 500), 0);
        assert_eq!(lot.count(Order { ty: 35, ..bid }, 500), 0);
        assert_eq!(plan(&stock, lot.stack, 85), Some(vec![(3, 34), (1, 5)]));
        assert!(plan(&stock, lot.stack, 108).is_none());
        assert!(plan(&stock, lot.stack, 45).is_none());
        assert!(confirmed(&stock, lot.stack, 85).is_none());
        assert!(confirmed(&[stack(1, 34, 85)], lot.stack, 85).is_none());
        assert!(confirmed(&[stack(2, 35, 85)], lot.stack, 85).is_none());
        assert!(confirmed(&[stack(2, 34, 85)], lot.stack, 85).is_some());
    }

    #[test]
    fn fragmented_stock_never_plans_more_than_one_atomic_merge_chunk() {
        let mut stock: Vec<_> = (1..=180).map(|id| stack(id, 34, 1)).collect();
        stock.push(stack(181, 34, 20));
        let lot = lots(&stock, 0)[0].1;
        let bid = Order {
            bid: true,
            ty: 34,
            min: 140,
            quantity: 200,
            ..Order::default()
        };
        assert_eq!(lot.stack.id, 181);
        assert_eq!(lot.count(bid, 200), 148);
        assert_eq!(plan(&stock, lot.stack, 148).unwrap().len(), MERGE_LIMIT);
        assert_eq!(lot.count(Order { min: 149, ..bid }, 200), 0);
        assert!(plan(&stock, lot.stack, 149).is_none());
    }
    #[test]
    fn remote_windows_pass_split_materials_and_get_to_the_valuable_drop() {
        let mut stock: Vec<_> = (1..=50).map(|i| stack(i, 34, 100)).collect();
        stock.extend([
            stack(51, 35, 100),
            stack(52, 36, 50),
            stack(53, 37, 25),
            stack(54, 521, 1),
        ]);
        let first: Vec<_> = lots(&stock, 0).into_iter().take(4).collect();
        assert_eq!(
            first
                .iter()
                .map(|(_, lot)| lot.stack.ty)
                .collect::<Vec<_>>(),
            vec![34, 35, 36, 37]
        );
        let next = lots(&stock, first[3].0);
        assert_eq!(next[0].1.stack.ty, 521);
        assert!(lots(&[], 17).is_empty());
    }
}

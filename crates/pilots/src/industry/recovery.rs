//! A mineral can be absent from the regional book even when local stations
//! have cheap equipment made of it. Buy only at a refinery, verify a fresh
//! stack and its actual quote, then cost the recovered minerals. Never melt
//! fitted equipment, hangar spares, replacements or an uncertain purchase.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Recovery {
    offer: Listing,
    count: i64,
    mineral: i64,
    minimum: i64,
    until: u64,
}

fn components(mineral: i64) -> &'static [i64] {
    match mineral {
        37 => &[1315, 1242, 1292, 1949, 3469],
        38 => &[1401, 1302, 1262, 3469, 518, 1242],
        39 => &[1949, 3469, 12274, 3897, 260],
        40 => &[1192, 259, 256, 257, 260, 248, 249, 13320, 12274],
        _ => &[],
    }
}

// Expected yield is a travel estimate only. Even a perfect mineral table
// never substitutes for the character's live station quote.
fn lot(need: i64, yield_per: i64) -> Option<i64> {
    if need <= 0 || yield_per <= 0 {
        return None;
    }
    let count = (10 * need as i128 + 7 * yield_per as i128 - 1) / (7 * yield_per as i128);
    // A stack is refined where it is purchased. Only the recovered
    // minerals need to fit the hold, potentially across multiple trips.
    (1..=512).contains(&count).then_some(count as i64)
}
fn purchase(before: &[Item], after: &[Item], ty: i64, qty: i64) -> Option<Item> {
    if qty <= 0 || units(after, ty).checked_sub(units(before, ty))? != qty {
        return None;
    }
    let mut matches = after.iter().copied().filter(|i| {
        i.ty == ty
            && i.id > 0
            && i.flag == 4
            && i.packaged
            && i.quantity == qty
            && !before.iter().any(|old| old.id == i.id)
    });
    let stack = matches.next()?;
    matches.next().is_none().then_some(stack)
}

impl Pilot<'_> {
    pub(super) async fn recovery_offer(
        &mut self,
        missing: &Counts,
        port: i64,
        budget: f64,
    ) -> Result<Option<Recovery>> {
        let s = &self.w.settings;
        if !s.buys()
            || !s.reprocessing
            || !s.manufacturing
            || self.memory.factory.recovery_after > now()
            || !budget.is_finite()
            || budget <= 0.
            || self.record.interrupted()
        {
            return Ok(None);
        }
        let Some((&mineral, &need)) = missing.iter().next_back() else {
            return Ok(None);
        };
        let chart = &self.w.chart;
        let Some(&destination) = chart.station_system.get(&port) else {
            return Ok(None);
        };
        let Some(k) = chart
            .types
            .get(&mineral)
            .filter(|k| k.mineral() && k.fair > 0.)
        else {
            return Ok(None);
        };
        // Prefer actual mineral orders first. Cap both the cash outlay and
        // the premium for small or scarce lots, leaving the print and fee
        // reserved. An individual ingredient cannot empty the wallet.
        let yard = self.memory.factory.yard_print(now()).is_some();
        let limit = (k.fair * need as f64 * if mineral >= 39 { 5.0 } else { 4.0 } + 3600.)
            .min(if yard { 1_250_000. } else { 45_000. })
            .min(budget);
        let mut best = None;
        let mut score = f64::INFINITY;
        for &ty in components(mineral) {
            if self.record.interrupted() {
                break;
            }
            let Some(kind) = chart.types.get(&ty).filter(|k| {
                k.market
                    && matches!(k.category, 7 | 8)
                    && k.portion == 1
                    && !k.civilian()
                    && k.fair > 0.
            }) else {
                continue;
            };
            let Some(count) = chart
                .recovery_yield
                .get(&ty)
                .and_then(|m| m.iter().find(|r| r.0 == mineral))
                .and_then(|&(_, y)| lot(need, y))
            else {
                continue;
            };
            if self.memory.trade.awaiting(ty)
                || self.memory.trade.supplying(ty)
                || self.memory.trade.pickups.iter().any(|p| p.ty == ty)
            {
                continue;
            }
            let book = self.w.fleet.exchange.book(self.c, ty).await?;
            let ceiling = book
                .max_payment(kind.fair, None)
                .min(1.2 * kind.fair)
                .min(limit / count as f64);
            for &o in book.asks.iter().take_while(|o| o.price() <= ceiling) {
                if !o.active(now())
                    || !o.usable()
                    || o.count(count) != count
                    || self.familiar(o)
                    || !chart.refineries.contains(&o.station)
                    || !s.hauling && o.station != port
                    || self.exchange().busy(o.id, self.c.session.character)
                {
                    continue;
                }
                let Some(out) = self.reachable(o.system, 12) else {
                    continue;
                };
                let Some(back) = chart.jumps(o.system, destination, s, 12) else {
                    continue;
                };
                let value = o.price() * count as f64 + 180. * f64::from(out + back);
                if value < score {
                    score = value;
                    best = Some(Recovery {
                        offer: o,
                        count,
                        mineral,
                        minimum: (need * 2 / 3).max(1),
                        until: now() + 1200,
                    });
                }
            }
        }
        Ok(best)
    }

    pub(super) fn schedule_recovery(&mut self, product: i64, units: i64, order: Recovery) {
        let desk = &mut self.memory.factory;
        desk.run = None;
        desk.recovery = Some(order);
        desk.next = 0;
        let detail = format!(
            "Checking {} × {} for {} at a refinery.",
            order.count,
            self.w.chart.name(order.offer.ty),
            self.w.chart.name(order.mineral)
        );
        self.report_factory(order.offer.station, product, units, "Sourcing", detail);
    }

    pub(super) async fn reclaim(
        &mut self,
        order: Recovery,
        stock: &[Item],
        can_depart: bool,
    ) -> Result<bool> {
        let at = now();
        let source = order.offer;
        if at < order.until && source.station != self.c.session.station {
            return self.visit_workshop(source.station, can_depart).await;
        }
        // Consume the assignment BEFORE sending an order. On a lost reply
        // inspect wallet and physical stores again, never repeat the move.
        let desk = &mut self.memory.factory;
        desk.recovery = None;
        desk.next = 0;
        desk.scan_after = 0;
        desk.next_search = 0;
        desk.recovery_after = at + 600;
        if at >= order.until
            || self.record.interrupted()
            || !self.w.settings.buys()
            || !self.w.settings.reprocessing
            || !self.w.chart.refineries.contains(&source.station)
            || units(stock, source.ty) > 0
            || self.memory.trade.awaiting(source.ty)
            || self.memory.trade.supplying(source.ty)
        {
            return Ok(false);
        }
        let exchange = &self.w.fleet.exchange;
        let book = exchange.live_book(self.c, source.ty).await?;
        let Some(offer) = book.lowest(source.station).filter(|o| {
            o.price() <= source.price()
                && o.count(order.count) == order.count
                && !self.familiar(*o)
                && o.price() * order.count as f64 <= self.production_cash() - RESERVE
        }) else {
            return Ok(false);
        };
        let Some(_claim) = exchange.claim_purchase(
            self.c.session.region,
            &book,
            self.c.session.character,
            offer,
            None,
        ) else {
            return Ok(false);
        };
        let filled = self.place(Offer::buy(offer, order.count)).await?;
        if filled != order.count || self.record.interrupted() {
            return Ok(filled > 0);
        }
        let owned = Container::Hangar.list(self.c).await?;
        let Some(stack) = purchase(stock, &owned, source.ty, filled) else {
            return Ok(true);
        };
        let result = self
            .reprocess_lot(&owned, &[stack.id], Some((order.mineral, order.minimum)))
            .await?;
        if result.is_empty() {
            return Ok(true);
        }
        let weighted = result
            .iter()
            .map(|(&ty, &n)| {
                let value = self.w.chart.types.get(&ty).map_or(1., |k| k.fair);
                (
                    ty,
                    n,
                    (value * n as f64 * 100.).round().clamp(1., 1e15) as i64,
                )
            })
            .collect::<Vec<_>>();
        self.memory.trade.recycled(source.station, stack, &weighted);
        let desk = &mut self.memory.factory;
        desk.recovery_after = 0;
        desk.scan_after = 0;
        desk.catalogued = false;
        if let Some(&qty) = result.get(&order.mineral) {
            self.record.event(format!(
                "Recovered {qty} × {} from {filled} × {}",
                self.w.chart.name(order.mineral),
                self.w.chart.name(source.ty)
            ));
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn budget_a_bounded_whole_lot_before_travel() {
        assert_eq!(lot(1, 5), Some(1));
        assert_eq!(lot(3, 1), Some(5));
        assert_eq!(lot(60, 5), Some(18));
        assert_eq!(lot(0, 4), None);
        assert_eq!(lot(5, 0), None);
        assert_eq!(lot(i64::MAX, 1), None);
        assert!(components(34).is_empty());
        assert_eq!(lot(130, 1), Some(186));
        assert_eq!(lot(2000, 8), Some(358));
        assert_eq!(lot(359, 1), None);
    }
    #[test]
    fn never_reprocess_a_spare_a_merged_stack_or_an_unconfirmed_fill() {
        let old = Item {
            id: 1,
            ty: 1949,
            quantity: 2,
            flag: 4,
            packaged: true,
        };
        let fresh = Item { id: 2, ..old };
        assert_eq!(purchase(&[old], &[old, fresh], 1949, 2).unwrap().id, 2);
        assert!(purchase(&[old], &[old], 1949, 2).is_none());
        assert!(purchase(&[old], &[Item { quantity: 4, ..old }], 1949, 2).is_none());
        assert!(purchase(&[old], &[old, fresh], 1949, 1).is_none());
        assert!(
            purchase(
                &[],
                &[Item {
                    packaged: false,
                    ..fresh
                }],
                1949,
                2
            )
            .is_none()
        );
        assert!(purchase(&[], &[Item { flag: 5, ..fresh }], 1949, 2).is_none());
    }
}

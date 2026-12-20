//! Small, verified consignments to one chosen factory. Nothing here can
//! move ore, prints or finished goods without the current ship and hangar.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Collection {
    pub from: i64,
    pub to: i64,
    pub ty: i64,
    pub quantity: i64,
    // Other outstanding minerals on the same bill, in type order 34..=40.
    also: [i64; 7],
    fee: Option<i64>,
}
/// Reward full ingredients at a nearby depot. A tiny remainder in a
/// distant hangar no longer wins a tie over a consolidated pickup.
fn collection_score(needed: i64, qty: i64, also: &[i64; 7], stock: &Counts, hops: u8) -> u64 {
    let fraction = |count: i64, need: i64| {
        if need <= 0 {
            return 0;
        }
        count.clamp(0, need).saturating_mul(1000) as u64 / need as u64
    };
    let primary = fraction(qty, needed);
    let extra: u64 = also
        .iter()
        .enumerate()
        .map(|(i, &n)| fraction(*stock.get(&(34 + i as i64)).unwrap_or(&0), n))
        .sum();
    (primary * 2 + extra) * 10 / (10 + 4 * u64::from(hops))
}

fn extra_units(need: i64, reserved: i64, carried: i64, owned_elsewhere: i64) -> i64 {
    need.saturating_sub(reserved.max(0))
        .saturating_sub(carried.max(0))
        .saturating_sub(owned_elsewhere.max(0))
        .max(0)
}
impl Collection {
    /// Keep the original purpose of the trip first. Only fill spare room
    /// with packaged minerals actually present in the personal hangar.
    fn freight(&self, stock: &[Item], chart: &Catalog, mut free: f64) -> Vec<(Item, i64)> {
        let mut moves = Vec::new();
        let extras = self
            .also
            .iter()
            .enumerate()
            .rev()
            .map(|(i, &n)| (34 + i as i64, n))
            .filter(|&(ty, n)| n > 0 && ty != self.ty);
        for (ty, want) in std::iter::once((self.ty, self.quantity)).chain(extras) {
            if ty != self.ty && moves.is_empty() {
                break;
            }
            let Some(kind) = chart.types.get(&ty) else {
                continue;
            };
            let mut left = affordable(f64::MAX, 1., kind.volume, free, want);
            for &item in stock.iter().filter(|item| {
                item.ty == ty
                    && item.flag == 4
                    && item.quantity > 0
                    && (ty == self.ty || item.packaged)
            }) {
                if left == 0 || moves.len() >= 10 {
                    break;
                }
                let amount = left.min(item.quantity);
                moves.push((item, amount));
                left -= amount;
                free -= kind.volume * amount as f64;
            }
        }
        moves
    }
}
fn affordable(funds: f64, price: f64, volume: f64, capacity: f64, wanted: i64) -> i64 {
    if !funds.is_finite()
        || !price.is_finite()
        || !(price > 0. && funds >= price)
        || !(capacity > 0. && volume > 0. && volume.is_finite())
    {
        return 0;
    }
    wanted
        .min((funds / price).floor() as i64)
        .min((capacity / volume).floor() as i64)
        .max(0)
}
fn fill_cost(
    mut need: i64,
    budget: f64,
    lots: impl Iterator<Item = (Listing, i64)>,
) -> Option<f64> {
    if need <= 0 || !budget.is_finite() || budget <= 0. {
        return None;
    }
    let mut total = 0i128;
    for (offer, limit) in lots {
        if !offer.usable() || offer.bid || limit <= 0 {
            continue;
        }
        let units = offer.count(need.min(limit));
        total += i128::from(units) * i128::from(offer.cents);
        need -= units;
        if total > (budget * 100.).round() as i128 {
            return None;
        }
        if need == 0 {
            return Some(total as f64 / 100.);
        }
    }
    None
}
impl Pilot<'_> {
    pub(super) async fn visit_workshop(&mut self, station: i64, can_depart: bool) -> Result<bool> {
        if station == self.c.session.station {
            return Ok(false);
        }
        if !can_depart || self.record.interrupted() || self.memory.end_shift {
            return Ok(false);
        }
        let Some(dest) = self
            .station(station)
            .filter(|d| self.reachable(d.system, 28).is_some())
        else {
            self.memory.factory.next = now() + 300;
            self.factory_notice(
                "Blocked",
                "No permitted route to the station. Keeping the order on file.",
            );
            return Ok(false);
        };
        self.memory.factory.next = 0;
        self.launch(dest).await?;
        Ok(true)
    }
    pub(super) async fn route_print(
        &mut self,
        plan: &Plan,
        stock: &[Item],
        can_depart: bool,
    ) -> Result<bool> {
        self.memory.factory.pickup = Some(Collection {
            from: plan.origin,
            to: plan.station,
            ty: plan.blueprint,
            quantity: 1,
            also: [0; 7],
            fee: None,
        });
        self.collect_for_factory(stock, can_depart).await
    }
    pub(super) async fn collect_for_factory(
        &mut self,
        stock: &[Item],
        can_depart: bool,
    ) -> Result<bool> {
        let Some(pick) = self.memory.factory.pickup else {
            return Ok(false);
        };
        let here = self.c.session.station;
        if pick.from != here {
            return self.visit_workshop(pick.from, can_depart).await;
        }
        if here == pick.to {
            self.memory.factory.pickup = None;
            self.memory.factory.next = 0;
            return Ok(true);
        }
        if !can_depart || !self.w.settings.hauling || self.record.interrupted() {
            return Ok(false);
        }
        let Some(dest) = self
            .station(pick.to)
            .filter(|d| self.reachable(d.system, 28).is_some())
        else {
            self.memory.factory.next = now() + 180;
            self.factory_notice("Blocked", "No safe freight route to this factory.");
            return Ok(false);
        };
        if !stock.iter().any(|i| i.flag == 4 && i.ty == pick.ty) {
            self.memory.factory.pickup = None;
            if let Some((_, store)) = self
                .memory
                .factory
                .materials
                .iter_mut()
                .find(|(s, _)| *s == here)
            {
                store.remove(&pick.ty);
            }
            self.memory
                .trade
                .pickups
                .retain(|p| p.station != here || p.ty != pick.ty);
            self.memory.factory.catalogued = false;
            if self
                .memory
                .factory
                .plan
                .as_ref()
                .is_some_and(|p| p.blueprint == pick.ty)
            {
                self.memory.factory.plan = None;
            }
            self.factory_notice(
                "Blocked",
                "The shipment was not in the expected hangar. Rechecking assets.",
            );
            return Ok(false);
        }
        let hold = Container::Ship.list(self.c).await?;
        let free = self.fit.capacity - used(&hold, &self.w.chart);
        let freight = pick.freight(stock, &self.w.chart, free);
        if freight.is_empty() {
            self.factory_notice("Blocked", "No room for the next shipment.");
            return Ok(false);
        }
        if let Some(fee) = pick.fee
            && self.w.settings.buys()
        {
            let room = freight.iter().fold(free, |left, (i, n)| {
                left - self.w.chart.types[&i.ty].volume * *n as f64
            });
            if self.complete_shipment(pick, fee, room, &freight).await? {
                // One real purchase at a time. Re-read the hangar, cargo
                // and wallet before loading or considering a further lot.
                return Ok(true);
            }
        }
        let Some(turn) = self.departure_turn().await? else {
            return Ok(true);
        };
        let mut sent = Counts::new();
        for (item, amount) in freight {
            if self.record.interrupted() {
                break;
            }
            Container::Ship
                .add(self.c, item.id, here, item.packaged.then_some(amount))
                .await?;
            *sent.entry(item.ty).or_default() += amount;
        }
        let after = Container::Ship.list(self.c).await?;
        let mut labels = Vec::new();
        let mut main_loaded = false;
        for (ty, requested) in sent {
            let loaded = units(&after, ty) - units(&hold, ty);
            if loaded <= 0 || loaded > requested {
                continue;
            }
            main_loaded |= ty == pick.ty;
            self.memory.trade.move_supply(here, pick.to, ty, loaded);
            if let Some((_, store)) = self
                .memory
                .factory
                .materials
                .iter_mut()
                .find(|(port, _)| *port == here)
                && let Some(n) = store.get_mut(&ty)
            {
                *n = (*n - loaded).max(0);
            }
            labels.push(format!("{loaded} × {}", self.w.chart.name(ty)));
        }
        if !main_loaded {
            return Ok(true);
        }
        self.memory.factory.pickup = None;
        if let Some(plan) = self
            .memory
            .factory
            .plan
            .as_mut()
            .filter(|p| p.blueprint == pick.ty)
        {
            plan.origin = pick.to;
            plan.locate_only = true;
        }
        self.memory.factory.next = 0;
        let detail = format!(
            "Loaded {} for the factory in {}.",
            labels.join(", "),
            self.w.chart.system_name(dest.system)
        );
        self.factory_notice("Sourcing", detail.clone());
        self.record.event(detail);
        self.launch_with_turn(dest, turn).await?;
        Ok(true)
    }
    pub(super) async fn price_materials(
        &mut self,
        ty: i64,
        need: i64,
        port: i64,
        budget: f64,
    ) -> Result<Option<f64>> {
        if !self.w.settings.buys() || self.record.interrupted() || budget <= 0. {
            return Ok(None);
        }
        let Some(k) = self
            .w
            .chart
            .types
            .get(&ty)
            .filter(|k| k.market && !k.civilian() && k.fair > 0.)
        else {
            return Ok(None);
        };
        let Some(&system) = self.w.chart.station_system.get(&port) else {
            return Ok(None);
        };
        let book = self.w.fleet.exchange.book(self.c, ty).await?;
        let ceiling = book.max_payment(k.fair, None).min(k.fair * 1.3).min(budget);
        let at = now();
        let lots = book
            .asks
            .iter()
            .take_while(|o| o.price() <= ceiling)
            .filter_map(|&o| {
                if !o.active(at)
                    || self.familiar(o)
                    || self.exchange().busy(o.id, self.c.session.character)
                {
                    return None;
                }
                if o.station == port {
                    return Some((o, need));
                }
                if !self.w.settings.hauling
                    || self.reachable(o.system, 16).is_none()
                    || self
                        .w
                        .chart
                        .jumps(o.system, system, &self.w.settings, 16)
                        .is_none()
                {
                    return None;
                }
                Some((
                    o,
                    affordable(budget, o.price(), k.volume, self.fit.capacity, need),
                ))
            });
        Ok(fill_cost(need, budget, lots))
    }
    /// Use price, amount actually transportable and travel distance. A high
    /// minimum quantity or a distant one-unit scrap is rarely a good trip.
    pub(super) async fn factory_offer(
        &mut self,
        ty: i64,
        want: i64,
        funds: f64,
        port: i64,
        print: bool,
    ) -> Result<Option<Listing>> {
        if !self.w.settings.buys() || want <= 0 || funds <= 0. || self.record.interrupted() {
            return Ok(None);
        }
        let Some(kind) = self
            .w
            .chart
            .types
            .get(&ty)
            .filter(|k| k.market && !k.civilian() && k.fair > 0.)
        else {
            return Ok(None);
        };
        let Some(port_system) = self.w.chart.station_system.get(&port) else {
            return Ok(None);
        };
        let book = self.w.fleet.exchange.book(self.c, ty).await?;
        let ceiling = book
            .max_payment(kind.fair, None)
            .min(kind.fair * 1.3)
            .min(funds);
        let here = self.c.session.station;
        let mut best = None;
        let mut best_cost = f64::INFINITY;
        for &o in book.asks.iter().take_while(|o| o.price() <= ceiling) {
            if !o.active(now())
                || self.familiar(o)
                || self.exchange().busy(o.id, self.c.session.character)
            {
                continue;
            }
            let local = o.station == port;
            if !self.w.settings.hauling
                && !local
                && (!print || !self.w.chart.industry.facilities.contains_key(&o.station))
            {
                continue;
            }
            let quantity = o.count(affordable(
                funds,
                o.price(),
                kind.volume,
                if local { f64::MAX } else { self.fit.capacity },
                want,
            ));
            if quantity == 0 {
                continue;
            }
            let Some(outbound) = self.reachable(o.system, 16) else {
                continue;
            };
            let Some(haul) = self
                .w
                .chart
                .jumps(o.system, *port_system, &self.w.settings, 16)
            else {
                continue;
            };
            let jumps = outbound + if print { 0 } else { haul };
            let penalty = if local {
                0.
            } else {
                (if o.station == here { 45. } else { 125. }) + 85. * f64::from(jumps)
            };
            let score = o.price() + penalty / (quantity as f64);
            if score < best_cost {
                best = Some(o);
                best_cost = score
            }
        }
        Ok(best)
    }
    async fn order_supplies(
        &mut self,
        offer: Listing,
        want: i64,
        budget: f64,
        port: i64,
        can_depart: bool,
    ) -> Result<bool> {
        let exchange = &self.w.fleet.exchange;
        let book = exchange.live_book(self.c, offer.ty).await?;
        let Some(order) = book
            .lowest(offer.station)
            .filter(|o| o.price() <= offer.price() && !self.familiar(*o))
        else {
            return Ok(false);
        };
        let c = self.c.session.character;
        let Some(_claim) = exchange.claim_purchase(self.c.session.region, &book, c, order, None)
        else {
            return Ok(false);
        };
        let Some(k) = self.w.chart.types.get(&order.ty) else {
            return Ok(false);
        };
        let capacity = if order.station == port {
            f64::MAX
        } else {
            self.fit.capacity
        };
        let quantity = order.count(affordable(
            budget.min(self.production_cash() - RESERVE),
            order.price(),
            k.volume,
            capacity,
            want,
        ));
        if quantity <= 0 || (order.station != port && !self.w.settings.hauling) {
            return Ok(false);
        }
        let filled = self.place(Offer::buy(order, quantity)).await?;
        if filled <= 0 {
            return Ok(false);
        }
        self.memory.factory.next = 0;
        self.factory_notice(
            "Sourcing",
            format!("Bought {filled} × {} for the next batch.", k.name),
        );
        if order.station != port {
            self.memory.factory.pickup = Some(Collection {
                from: order.station,
                to: port,
                ty: order.ty,
                quantity: filled,
                also: [0; 7],
                fee: None,
            });
        }
        if order.station != self.c.session.station {
            self.visit_workshop(order.station, can_depart).await?;
        }
        Ok(true)
    }
    pub(super) async fn acquire_print(&mut self, plan: &Plan, can_depart: bool) -> Result<bool> {
        let budget = plan
            .budget
            .min(self.elective_cash(self.production_cash()) - RESERVE - 1000.);
        let Some(offer) = self
            .factory_offer(plan.blueprint, 1, budget, plan.station, true)
            .await?
        else {
            self.memory.factory.plan = None;
            self.memory.factory.catalogued = false;
            self.factory_notice("Planning", "Waiting for an affordable original blueprint.");
            return Ok(false);
        };
        if self
            .memory
            .trade
            .pickups
            .iter()
            .any(|p| p.ty == plan.blueprint)
        {
            self.memory.factory.plan = None;
            self.memory.factory.catalogued = false;
            return Ok(false);
        }
        // Never retry an uncertain order on a reconnect. Recover from
        // ListStationBlueprintItems before deciding to buy another print.
        self.memory.factory.catalogued = false;
        self.memory.factory.plan = None;
        if self
            .order_supplies(offer, 1, budget, plan.station, can_depart)
            .await?
        {
            if let Some(p) = self.memory.factory.yard.as_mut()
                && p.plan.blueprint == plan.blueprint
            {
                p.purchased = true;
                self.record.event(format!(
                    "Purchased {} with pooled ISK",
                    self.w.chart.name(plan.blueprint)
                ));
            }
            self.memory.factory.plan = Some(Plan {
                locate_only: true,
                origin: offer.station,
                ..plan.clone()
            });
            return Ok(true);
        }
        Ok(false)
    }
    fn extra_inputs(&self, q: &Quote, main: i64) -> [i64; 7] {
        let station = self.c.session.station;
        std::array::from_fn(|i| {
            let ty = 34 + i as i64;
            if ty == main || !q.consume.contains_key(&ty) || self.memory.trade.supplying(ty) {
                return 0;
            }
            extra_units(
                q.missing.get(&ty).copied().unwrap_or(0),
                self.memory.trade.incoming_at(station, ty, now()),
                0,
                0,
            )
        })
    }
    async fn complete_shipment(
        &mut self,
        pick: Collection,
        fee: i64,
        room: f64,
        freight: &[(Item, i64)],
    ) -> Result<bool> {
        if freight.len() >= 10
            || room < 0.01
            || self.record.interrupted()
            || self.memory.end_shift
            || self.c.session.station != pick.from
            || pick.from == pick.to
        {
            return Ok(false);
        }
        let budget = self.production_cash() - RESERVE - fee.max(0) as f64 / 100.;
        if !budget.is_finite() || budget <= 0. {
            return Ok(false);
        }
        for (i, &outstanding) in pick.also.iter().enumerate().rev() {
            let ty = 34 + i as i64;
            if outstanding <= 0
                || ty == pick.ty
                || self.memory.trade.awaiting(ty)
                || self.memory.trade.supplying(ty)
            {
                continue;
            }
            let on_trip = freight
                .iter()
                .filter(|(item, _)| item.ty == ty)
                .map(|(_, n)| *n)
                .sum();
            let elsewhere = self
                .memory
                .factory
                .materials
                .iter()
                .filter(|(s, _)| *s != pick.from && *s != pick.to)
                .filter_map(|(_, m)| m.get(&ty))
                .copied()
                .fold(0, i64::saturating_add);
            let need = extra_units(outstanding, 0, on_trip, elsewhere);
            if need <= 0 {
                continue;
            }
            let Some(k) = self
                .w
                .chart
                .types
                .get(&ty)
                .filter(|k| k.mineral() && k.market && k.fair > 0.)
            else {
                continue;
            };
            let book = self.w.fleet.exchange.book(self.c, ty).await?;
            let Some(ask) = book.lowest(pick.from).filter(|o| {
                o.active(now())
                    && o.usable()
                    && !self.familiar(*o)
                    && o.price() <= book.max_payment(k.fair, None).min(k.fair * 1.3)
            }) else {
                continue;
            };
            let count = ask.count(affordable(budget, ask.price(), k.volume, room, need));
            if count > 0 && self.memory.factory.pickup.is_some() && !self.record.interrupted() {
                // Reuse the same live-book check and local purchase path.
                // Buying at this port keeps the original pickup intact.
                return self
                    .order_supplies(ask, count, budget, pick.from, false)
                    .await;
            }
        }
        Ok(false)
    }
    pub(super) async fn source_inputs(
        &mut self,
        q: &Quote,
        stock: &[Item],
        can_depart: bool,
    ) -> Result<bool> {
        let here = self.c.session.station;
        let available = self.production_cash() - RESERVE - q.cost_minor as f64 / 100.;
        let mut first = None;
        // Collect rare minerals first. A lucrative plan cannot consume all
        // the pilot's funds on common ore while its scarce input is missing.
        for (&ty, &needed) in q.missing.iter().rev() {
            if !q.consume.contains_key(&ty) || needed <= 0 {
                continue;
            }
            let also = self.extra_inputs(q, ty);
            let label = format!("{needed} × {}", self.w.chart.name(ty));
            first.get_or_insert(label.clone());
            if self.w.settings.hauling
                && can_depart
                && let Some((_, from, qty)) = self
                    .memory
                    .factory
                    .materials
                    .iter()
                    .filter_map(|(s, m)| {
                        let qty = *m.get(&ty)?;
                        if *s == here || qty <= 0 {
                            return None;
                        }
                        let hops = self.reachable(self.station(*s)?.system, 28)?;
                        Some((collection_score(needed, qty, &also, m, hops), *s, qty))
                    })
                    .max()
            {
                self.memory.factory.pickup = Some(Collection {
                    from,
                    to: here,
                    ty,
                    quantity: qty.min(needed),
                    also,
                    fee: Some(q.cost_minor),
                });
                self.factory_notice(
                    "Sourcing",
                    format!("Collecting {label} from personal stores."),
                );
                return self.visit_workshop(from, can_depart).await;
            }
            if self.w.settings.hauling
                && let Some(p) = self
                    .memory
                    .trade
                    .pickups
                    .iter()
                    .find(|p| p.ty == ty && p.station != here && p.qty > 0)
            {
                self.memory.factory.pickup = Some(Collection {
                    from: p.station,
                    to: here,
                    ty,
                    quantity: p.qty.min(needed),
                    also,
                    fee: Some(q.cost_minor),
                });
                return self.visit_workshop(p.station, can_depart).await;
            }
            // A bid can prevent a second purchase. It must not prevent
            // collection of materials we already own at another station.
            let needed = needed.saturating_sub(self.memory.trade.incoming_at(here, ty, now()));
            if needed <= 0 {
                continue;
            }
            let Some(offer) = self
                .factory_offer(ty, needed, available, here, false)
                .await?
            else {
                continue;
            };
            self.factory_notice("Sourcing", format!("Collecting {label}."));
            let result = self
                .order_supplies(offer, needed, available, here, can_depart)
                .await;
            if let Some(pick) = self.memory.factory.pickup.as_mut()
                && pick.ty == ty
                && pick.to == here
                && pick.from == offer.station
            {
                pick.also = also;
                pick.fee = Some(q.cost_minor);
            }
            return result;
        }
        // The public book may have emptied since the print was purchased.
        // Mining is also possible for an owner with market access disabled.
        let missing = q
            .missing
            .iter()
            .filter_map(|(&ty, &need)| {
                let inbound = self.memory.trade.incoming_at(here, ty, now());
                (need > inbound && q.consume.contains_key(&ty) && !self.memory.trade.supplying(ty))
                    .then_some((ty, need.saturating_sub(inbound)))
            })
            .collect();
        if let Some(order) = self.recovery_offer(&missing, here, available).await? {
            // The print remains in its own station. Re-read supplies and
            // personal prints after weighing actual refinery output.
            self.memory.factory.plan = None;
            self.memory.factory.catalogued = false;
            self.schedule_recovery(q.product, q.units, order);
            return self.reclaim(order, stock, can_depart).await;
        }
        if self.plan_mining(
            mining::Requirement {
                station: here,
                product: q.product,
                units: q.units,
                inputs: q.consume.clone(),
                missing,
            },
            stock,
        ) {
            // The original remains in its hangar. Resolve its actual
            // location again once the refinery has issued the minerals.
            let desk = &mut self.memory.factory;
            desk.plan = None;
            desk.catalogued = false;
            desk.next_search = now() + 150;
            desk.next = 0;
            return Ok(false);
        }
        if let Some(what) = first {
            self.factory_notice(
                "Sourcing",
                format!("Looking for {what}. Earning while supplies arrive."),
            );
        } else {
            self.factory_notice("Blocked", "Waiting for a required skill.");
        }
        self.memory.factory.next = now() + 100;
        if self.w.settings.buys() && available >= 200. {
            for (&ty, &n) in q.missing.iter().rev() {
                if self.memory.trade.incoming_at(here, ty, now()) > 0
                    || self.memory.trade.supplying(ty)
                    || !q.consume.contains_key(&ty)
                {
                    continue;
                }
                let Some(k) = self
                    .w
                    .chart
                    .types
                    .get(&ty)
                    .filter(|k| k.mineral() && k.fair > 0.)
                else {
                    continue;
                };
                let price = (k.fair * 104.).round() / 100.;
                let qty = affordable(available * 0.7, price, k.volume, f64::MAX, n);
                if qty > 0 {
                    let bid = Offer {
                        station: here,
                        ty,
                        qty,
                        price,
                        sell: None,
                        days: 1,
                    };
                    if self.bid_for_input(bid, available).await? {
                        self.memory.factory.next = 0;
                        return Ok(true);
                    }
                    break;
                }
            }
        }
        Ok(false)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pickup_orders_prefer_a_consolidated_source_and_respect_other_supplies() {
        let needs = [3594, 382, 624, 0, 0, 0, 0];
        let one = Counts::from([(37, 1)]);
        let combined = Counts::from([(37, 1), (34, 4000), (35, 382), (36, 624)]);
        let score = |stock, hops| collection_score(1, 1, &needs, stock, hops);
        assert!(score(&combined, 2) > score(&one, 1));
        assert!(score(&one, 1) > score(&one, 12));
        assert_eq!(extra_units(624, 100, 24, 500), 0);
        assert_eq!(extra_units(624, 100, 24, 400), 100);
        assert_eq!(extra_units(1, 2, 0, 0), 0);
    }

    #[test]
    fn one_burst_shipment_takes_three_minerals_but_never_uses_non_hangar_stock() {
        let mut chart = Catalog::default();
        for t in 34..=37 {
            chart.types.insert(
                t,
                crate::catalog::Kind {
                    volume: 0.01,
                    ..Default::default()
                },
            );
        }
        let pick = Collection {
            from: 1,
            to: 2,
            ty: 36,
            quantity: 624,
            also: [3594, 382, 999, 0, 0, 0, 0],
            fee: Some(110000),
        };
        let mut stock: Vec<_> = (34..=37)
            .map(|ty| Item {
                id: ty + 100,
                ty,
                quantity: 10000,
                flag: 4,
                packaged: true,
            })
            .collect();
        let contents = |stock: &[Item], space| {
            pick.freight(stock, &chart, space)
                .iter()
                .map(|(i, n)| (i.ty, *n))
                .collect::<Vec<_>>()
        };
        assert_eq!(contents(&stock, 120.), [(36, 624), (35, 382), (34, 3594)]);
        assert_eq!(contents(&stock, 7.005), [(36, 624), (35, 76)]);
        stock[1].flag = 5;
        stock[0].packaged = false;
        assert_eq!(contents(&stock, 120.), [(36, 624)]);
        stock[2].quantity = 0;
        stock[1].flag = 4;
        assert!(contents(&stock, 120.).is_empty());
    }

    #[test]
    fn an_unfillable_or_over_budget_mineral_list_cannot_justify_a_print() {
        let a = Listing {
            id: 1,
            station: 61,
            ty: 34,
            min: 1,
            quantity: 2,
            cents: 100,
            ..Default::default()
        };
        let b = Listing {
            id: 2,
            station: 62,
            quantity: 100,
            cents: 110,
            min: 10,
            ..a
        };
        let quote = |n, budget, capacity| fill_cost(n, budget, [(a, n), (b, capacity)].into_iter());
        assert_eq!(quote(12, 13., 10), Some(13.));
        assert_eq!(quote(12, 12.99, 10), None);
        assert_eq!(quote(12, 100., 9), None);
        assert_eq!(quote(11, 100., 10), None);
        assert_eq!(quote(200, 1000., 200), None);
    }
    #[test]
    fn no_phantom_freight_or_overspending() {
        assert_eq!(affordable(139., 20., 0.1, 2., 18), 6);
        assert_eq!(affordable(1000., 1., 0.1, 2., 55), 20);
        assert_eq!(affordable(1000., 1., 0.1, 2., 4), 4);
        assert_eq!(affordable(1000., 0., 0.1, 2., 4), 0);
        assert_eq!(affordable(1000., 2., 0., 2., 4), 0);
        assert_eq!(affordable(1000., 2., 0.1, 0., 4), 0);
    }
}

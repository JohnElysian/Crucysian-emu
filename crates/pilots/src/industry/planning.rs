use super::*;
use crate::identity::mix;

// Produce early upgrades and their consumables. Select hulls separately from
// the pilot's actual boarding skills. An owner with a blueprint can also use
// the full range of supported Tech I station recipes.
pub(super) const STARTERS: &[i64] = &[
    1074, 785, 1318, 819, 834, 1112, 1113, 1114, 1130, 879, 1155, 886, 1137, 1161, 1010, 2047, 822,
    836, 1116, 1032, 1072, 883, 1135, 1157,
];
// Boarding skills limit personal upgrades. The factory instead checks
// Industry and the requirements of the actual print. A Caldari builder
// can therefore sell an affordable Burst or Tormentor to another pilot.
pub(super) const FRIGATES: &[i64] = &[683, 684, 689, 936, 938, 939, 946, 955];
// The second shelf requires actual regional customers, training and cash.
// The four empires each have a cargo and combat frigate, an industrial,
// destroyer, cruiser, battlecruiser and battleship in this list.
pub(super) const ADVANCED: &[i64] = &[
    690, 937, 952, 954, 691, 941, 944, 950, 983, 985, 988, 1945, 16237, 16239, 16241, 16243, 686,
    970, 976, 979, 16228, 16230, 16232, 16234, 994, 997, 998, 999,
];
pub(super) const MODELS: usize = FRIGATES.len() + ADVANCED.len();
pub(super) fn models() -> impl Iterator<Item = i64> {
    FRIGATES.iter().chain(ADVANCED).copied()
}
const OUTFITS: &[i64] = &[
    3830, 3840, 840, 844, 824, 829, 1118, 1123, 894, 902, 1145, 1153, 1169, 1177, 10837, 10839,
    12057, 12067,
];
fn restock_target(bp: i64, batch: i64) -> i64 {
    if FRIGATES.contains(&bp) {
        3
    } else if ADVANCED.contains(&bp) {
        1
    } else if STARTERS.contains(&bp) || OUTFITS.contains(&bp) {
        batch.saturating_mul(2)
    } else {
        0
    }
}

fn unsold(stock: &[Item], product: i64, ship: bool) -> bool {
    // An assembled hull may be the builder's own active ship. Only a
    // packaged hull in the hangar competes with the next factory run.
    stock
        .iter()
        .any(|i| i.ty == product && i.quantity > 0 && (!ship || i.packaged))
}

fn batch(portion: i64) -> i64 {
    if portion >= 100 { 5 } else { 1 }
}

// Fittings and ammunition compete for the same lines as one-off tools.
// Count full batches covered by real regional bids, net of open supply.
// A single expensive order cannot dominate by raising its unit price.
fn order_pressure(units: i64, depth: i64, basis: f64, bids: impl Iterator<Item = Listing>) -> i64 {
    if units <= 0 || !basis.is_finite() || basis <= 0. {
        return 0;
    }
    let demand = bids
        .filter(|o| o.bid && !o.stock() && o.usable() && o.min <= units)
        .filter(|o| o.price() * 0.99 * units as f64 >= basis * 1.03)
        .fold(0i64, |n, o| n.saturating_add(o.quantity));
    (demand.saturating_sub(depth) / units).clamp(0, 6)
}

fn visible_proceeds(mut left: i64, bids: impl Iterator<Item = (Listing, i64)>) -> f64 {
    let mut total = 0.;
    for (o, limit) in bids {
        if left <= 0 {
            break;
        }
        if !o.bid || !o.usable() || limit <= 0 {
            continue;
        }
        let sold = o.count(left.min(limit));
        total += sold as f64 * o.price() * 0.99;
        left -= sold;
    }
    total
}
fn initial_supply(bp: i64, units: i64, guide: f64, basis: f64, offered: bool) -> bool {
    !offered
        && (FRIGATES.contains(&bp)
            || ADVANCED.contains(&bp)
            || matches!(
                bp,
                1074 | 785
                    | 819
                    | 834
                    | 1112
                    | 1113
                    | 1318
                    | 1130
                    | 879
                    | 1155
                    | 1010
                    | 1032
                    | 1072
                    | 883
                    | 1135
                    | 1157
                    | 822
                    | 836
                    | 1116
                    | 886
                    | 1137
                    | 1161
            ))
        && guide.is_finite()
        && basis.is_finite()
        && basis > 0.
        && guide * units as f64 * 0.99 >= basis + 100. + basis * 0.03
}

// Reserve the first five slots for leading choices. Rotate the remaining
// three, so unavailable high-value products cannot starve cheap alternatives.
fn vary_search<T>(ranked: &mut [T], turn: usize) {
    if ranked.len() > 8 {
        let rest = &mut ranked[5..];
        rest.rotate_left(turn % rest.len());
    }
}

/// A type's book value can predate a fee, be below the input bill, or
/// assume perfect research. Use a reproducible independent replacement
/// estimate to bootstrap bids. Actual prices still move with public orders,
/// receipts and history. Do not raise NPC, civilian or blueprint prices.
pub(crate) fn cost_anchors(c: &mut Catalog) {
    let levels = Levels(Counts::from([(3380, 1)]));
    let empty = Counts::new();
    let mut prices = vec![];
    for (&bp, r) in &c.industry.recipes {
        let Some(k) = c.types.get(&r.product) else {
            continue;
        };
        if r.tech != 1
            || !r.station_allowed
            || !k.market
            || k.civilian()
            || !(STARTERS.contains(&bp)
                || OUTFITS.contains(&bp)
                || k.category == 6 && matches!(k.group, 25 | 26 | 27 | 28 | 31 | 419 | 420))
            || !r.materials.keys().all(|ty| matches!(ty, 34..=40))
        {
            continue;
        }
        let Ok(cost) = c.industry.plan(
            Blueprint::original(bp),
            batch(r.portion),
            &levels,
            &empty,
            0,
        ) else {
            continue;
        };
        let Some(inputs) = input_value(c, &cost.consume) else {
            continue;
        };
        let replacement = (inputs + cost.cost_minor as f64 / 100.) / cost.units as f64;
        if replacement > 0. && replacement.is_finite() {
            prices.push((r.product, replacement * 1.12));
        }
    }
    for (ty, value) in prices {
        if let Some(k) = c.types.get_mut(&ty) {
            k.fair = k.fair.max(value)
        }
    }
}
pub(super) fn input_value(c: &Catalog, inputs: &Counts) -> Option<f64> {
    inputs
        .iter()
        .map(|(ty, &n)| {
            let k = c.types.get(ty)?;
            (k.fair.is_finite() && k.fair > 0.).then_some(k.fair * n as f64)
        })
        .sum()
}

#[derive(Clone)]
pub(super) struct Plan {
    pub station: i64,
    pub origin: i64,
    pub blueprint: i64,
    pub product: i64,
    pub runs: i64,
    pub inputs: Counts,
    pub budget: f64,
    pub locate_only: bool,
    pub expires: u64,
}
fn minerals(stock: &[Item]) -> Counts {
    let mut counts = count_stock(stock);
    counts.retain(|ty, _| (34..=40).contains(ty));
    counts
}

impl Pilot<'_> {
    /// Only scan this character's own loose hangar minerals on a planning
    /// visit. Never issue a sweep of all personal assets on every trip.
    pub(super) async fn mineral_stores(&mut self, stock: &[Item]) -> Result<()> {
        if !self.w.settings.hauling {
            return Ok(());
        }
        let here = self.c.session.station;
        let desk = &mut self.memory.factory;
        desk.materials.retain(|(s, _)| *s != here);
        let local = minerals(stock);
        if !local.is_empty() {
            desk.materials.insert(0, (here, local));
            desk.materials.truncate(10);
        }
        if desk.scan_after > now() {
            return Ok(());
        }
        desk.scan_after = now() + 720 + (self.slot % 179) as u64;
        let reply = self
            .c
            .bound("charMgr", "ListStations", vec![B(false), B(false)])
            .await?;
        let mut sites = reply
            .rows()
            .filter_map(|r| {
                let id = r.int("stationID")?;
                let dest = self.station(id)?;
                if id == here {
                    return None;
                }
                Some((self.reachable(dest.system, 12)?, id))
            })
            .collect::<Vec<_>>();
        sites.sort_unstable();
        self.memory.factory.materials.retain(|(s, _)| *s == here);
        for (_, station) in sites.into_iter().take(8) {
            if self.record.interrupted() {
                break;
            }
            let content = self
                .c
                .bound("charMgr", "ListStationItems", vec![I(station)])
                .await?;
            let supply = minerals(&inventory::items(&content, Some(self.c.session.character))?);
            if !supply.is_empty() {
                self.memory.factory.materials.push((station, supply))
            }
        }
        Ok(())
    }
    pub(super) fn industry_levels(&self) -> Levels {
        Levels(
            self.fit
                .skills
                .iter()
                .map(|(&ty, &level)| (ty, level))
                .collect(),
        )
    }
    pub(super) fn factory_near(&self, station: i64) -> Option<i64> {
        let chart = &self.w.chart;
        if chart.industry.facilities.contains_key(&station) {
            return Some(station);
        }
        if !self.w.settings.hauling {
            return None;
        }
        let &source = chart.station_system.get(&station)?;
        let system = chart.systems.get(&source)?;
        chart
            .industry
            .facilities
            .values()
            .filter(|p| p.region == system.region)
            .filter_map(|p| {
                let steps = chart.jumps(source, p.system, &self.w.settings, 8)?;
                Some((steps, mix((p.station ^ self.slot as i64) as u64), p.station))
            })
            .min()
            .map(|(_, _, port)| port)
    }
    async fn owned_prints(&mut self, stock: &[Item]) -> Result<Vec<(i64, i64)>> {
        let here = self.c.session.station;
        let chart = &self.w.chart;
        let mut prints = stock
            .iter()
            .filter(|i| i.flag == 4 && chart.industry.recipes.contains_key(&i.ty))
            .map(|i| (i.ty, here))
            .collect::<Vec<_>>();
        if !self.w.settings.hauling
            || self.memory.factory.catalogued
            || self.memory.factory.yard_print(now()).map_or_else(
                || prints.iter().any(|(bp, _)| FRIGATES.contains(bp)),
                |desired| prints.iter().any(|(bp, _)| *bp == desired),
            )
        {
            return Ok(prints);
        }
        let sites = self
            .c
            .bound("charMgr", "ListStations", vec![I(1), I(0)])
            .await?;
        let mut other = sites
            .rows()
            .filter_map(|r| {
                let station = r.int("stationID")?;
                if station == here || r.int("blueprintCount")? <= 0 {
                    return None;
                }
                let dest = self.station(station)?;
                Some((self.reachable(dest.system, 28)?, station))
            })
            .collect::<Vec<_>>();
        other.sort_unstable();
        for (_, station) in other.into_iter().take(5) {
            let rows = self
                .c
                .bound(
                    "charMgr",
                    "ListStationBlueprintItems",
                    vec![I(station), I(station), I(0)],
                )
                .await?;
            prints.extend(rows.rows().filter_map(|r| {
                let ty = r.int("typeID")?;
                (r.int("ownerID") == Some(self.c.session.character)
                    && r.int("flagID") == Some(4)
                    && r.int("locationID") == Some(station)
                    && r.int("copy") != Some(1)
                    && chart.industry.recipes.contains_key(&ty))
                .then_some((ty, station))
            }));
        }
        // A local print can become remote as soon as we haul the output.
        // Only a survey with no prints anywhere is location independent.
        self.memory.factory.catalogued = prints.is_empty();
        Ok(prints)
    }
    pub(super) async fn find_plan(&mut self, stock: &[Item]) -> Result<bool> {
        let chart = &self.w.chart;
        let at = now();
        let here = self.c.session.station;
        let trained = self.industry_levels();
        let holdings = count_stock(stock);
        let funds = (self.production_cash() - RESERVE).max(0.);
        let owned = self.owned_prints(stock).await?;
        let shipyard = owned.iter().any(|(bp, _)| FRIGATES.contains(bp));
        let demand = (self.w.settings.cooperation && self.w.settings.sells()).then(|| {
            self.w
                .fleet
                .ship_demand
                .customers(self.c.session.region, self.slot, at)
        });
        if let Some(customers) = &demand {
            Box::pin(self.propose_yard(customers, &owned, at)).await?;
        }
        let commissioned = self.memory.factory.yard_print(at);
        if commissioned.is_some() {
            self.mineral_stores(stock).await?;
            if let Some(plan) = self.charter_order(&owned, stock, at) {
                self.report_factory(
                    plan.station,
                    plan.product,
                    1,
                    "Planning",
                    "Corporation shipyard supplying the regional market.".into(),
                );
                self.memory.factory.plan = Some(plan);
                return Ok(true);
            }
        }
        let requested = |bp: i64| {
            demand
                .as_ref()
                .and_then(|d| models().position(|id| id == bp).map(|i| d[i]))
                .is_some_and(|c| c.funded())
        };
        let expansion = self.w.settings.sells()
            && funds > 400_000.
            && ADVANCED.iter().any(|&bp| {
                requested(bp) && chart.types.get(&bp).is_some_and(|k| k.fair * 1.12 < funds)
            });
        let mut choices = owned.clone();
        let mut hulls = self.hulls();
        hulls.retain(|&ty| self.production_hull(ty));
        // Never spend a yard's working capital on another print because
        // its last ship is still listed. Old prints still work while poor.
        let buying = self.w.settings.buys()
            && commissioned.is_none()
            && (!shipyard || expansion)
            && self.elective_cash(funds) > 15_000.;
        if buying || !owned.is_empty() {
            self.mineral_stores(stock).await?;
        }
        if buying {
            let components = self.memory.factory.first_product(at) == Some(false);
            let mut options = if self.w.settings.sells() && funds >= 240_000. && !components {
                Vec::new()
            } else {
                STARTERS.to_vec()
            };
            if funds >= 200_000. && self.w.settings.sells() && !components && !shipyard {
                options.extend_from_slice(FRIGATES);
            }
            if expansion && !components {
                options.extend(ADVANCED.iter().copied().filter(|&bp| requested(bp)));
            }
            if !shipyard
                && funds > 200_000.
                && self.w.settings.sells()
                && demand
                    .as_ref()
                    .is_some_and(|d| d[FRIGATES.len()..].iter().any(|c| c.funded()))
            {
                options.extend_from_slice(OUTFITS);
            }
            if !components && self.rookie() && funds >= 200_000. {
                options.extend(
                    chart
                        .industry
                        .recipes
                        .iter()
                        .filter(|(bp, r)| {
                            r.tech == 1
                                && hulls.contains(&r.product)
                                && !(self.w.settings.sells() && FRIGATES.contains(bp))
                        })
                        .map(|(&bp, _)| bp),
                );
            }
            for ty in options {
                if !owned.iter().any(|(bp, _)| *bp == ty)
                    && chart.types.get(&ty).is_some_and(|k| {
                        k.market && k.fair > 0. && k.fair <= self.elective_cash(funds) * 1.12
                    })
                {
                    choices.push((ty, 0));
                }
            }
        }
        let mut ranked = Vec::new();
        let can_mine = self.can_supply();
        for (bp, origin) in choices {
            if commissioned.is_some_and(|b| b != bp) {
                continue;
            }
            let Some(r) = chart.industry.recipes.get(&bp) else {
                continue;
            };
            let Some(kind) = chart.types.get(&r.product) else {
                continue;
            };
            if r.tech != 1
                || r.skills.iter().any(|(&ty, &n)| trained.get(ty) < n)
                || (self.memory.trade.outstanding_product(r.product)
                    && !(origin > 0
                        && restock_target(bp, r.portion) > 0
                        && self.memory.trade.can_restock(r.product)))
                || self.memory.trade.awaiting(r.product)
                || self.memory.trade.awaiting(bp)
                || self.memory.trade.pickups.iter().any(|p| p.ty == bp)
                || unsold(stock, r.product, kind.category == 6)
            {
                continue;
            }
            let personal =
                self.reserved_module(r.product) || self.rookie() && hulls.contains(&r.product);
            if kind.civilian() || !personal && !self.w.settings.sells() {
                continue;
            }
            let runs = batch(r.portion);
            let Ok(q) = chart
                .industry
                .plan(Blueprint::original(bp), runs, &trained, &holdings, 0)
            else {
                continue;
            };
            let Some(estimated) = input_value(chart, &q.consume) else {
                continue;
            };
            let basis = estimated + q.cost_minor as f64 / 100.;
            let deficits: Counts = q
                .missing
                .iter()
                .filter_map(|(&ty, &n)| {
                    let need = n - self.memory.factory.available(here, ty);
                    (need > 0).then_some((ty, need))
                })
                .collect();
            let shortfall = input_value(chart, &deficits).unwrap_or(estimated);
            let cost = shortfall + q.cost_minor as f64 / 100.;
            let book = if origin == 0 {
                chart.types[&bp].fair
            } else {
                0.
            };
            let prospect = can_mine
                && !deficits.is_empty()
                && deficits.keys().all(|ty| (34..=37).contains(ty));
            let minimum = if prospect {
                q.cost_minor as f64 / 100.
            } else {
                cost
            };
            if self.elective_cash(funds) < minimum + book * 0.94 && origin == 0 {
                continue;
            }
            // Prefilter by personal utility, investment already made and
            // available cash before doing any network work.
            let score = (
                ADVANCED.contains(&bp) && requested(bp),
                kind.category == 6,
                origin > 0,
                personal,
                funds >= cost + book,
                if kind.category == 6 {
                    mix(self.slot as u64 ^ bp as u64)
                } else {
                    0
                },
                kind.fair * q.units as f64 - basis,
            );
            ranked.push((score, bp, origin, personal, minimum, basis, q, runs));
        }
        ranked.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.1.cmp(&b.1))
        });
        vary_search(
            &mut ranked,
            self.slot.wrapping_add(self.memory.factory.turn),
        );
        self.memory.factory.turn = self.memory.factory.turn.wrapping_add(3);
        let exchange = &self.w.fleet.exchange;
        let mut best = None;
        let mut search = Vec::new();
        let mut mine = None;
        let mut mine_quality = f64::NEG_INFINITY;
        let mut high = f64::NEG_INFINITY;
        for (_, bp, origin, personal, cost, basis, q, runs) in ranked.into_iter().take(8) {
            if self.record.interrupted() {
                return Ok(false);
            }
            let (source, port, print_price) = if origin > 0 {
                let Some(port) = self.factory_near(origin) else {
                    continue;
                };
                (origin, port, 0.)
            } else {
                let Some(offer) = self
                    .factory_offer(
                        bp,
                        1,
                        (self.elective_cash(funds) - cost).max(0.),
                        here,
                        true,
                    )
                    .await?
                else {
                    search.push((
                        bp,
                        (self.elective_cash(funds) - cost).min(chart.types[&bp].fair * 1.3),
                    ));
                    continue;
                };
                let Some(port) = self.factory_near(offer.station) else {
                    continue;
                };
                (offer.station, port, offer.price())
            };
            let kind = &chart.types[&q.product];
            let mut gain = -basis;
            let mut trial = false;
            let mut urgency = 0.;
            if self.w.settings.sells() {
                let orders = exchange.book(self.c, q.product).await?;
                let system = chart.industry.facilities[&port].system;
                let transportable = if self.w.settings.hauling && kind.volume > 0. {
                    (self.fit.capacity / kind.volume).floor() as i64
                } else {
                    0
                };
                let proceeds = visible_proceeds(
                    q.units,
                    orders.bids.iter().filter_map(|&o| {
                        if !o.active(at) || self.familiar(o) {
                            return None;
                        }
                        if self.bid_at(o, port, system) {
                            return Some((o, q.units));
                        }
                        if transportable <= 0
                            || chart
                                .jumps(system, o.system, &self.w.settings, 18)
                                .is_none()
                        {
                            return None;
                        }
                        Some((o, transportable))
                    }),
                );
                gain = proceeds - basis;
                // Maintain a small regional shelf. Deeper production
                // requires real sales or executable demand at a profit.
                let depth = orders
                    .asks
                    .iter()
                    .filter(|o| o.active(at) && o.usable())
                    .fold(0i64, |n, o| n.saturating_add(o.quantity));
                let mut target = restock_target(bp, q.units);
                if matches!(kind.category, 7 | 8) {
                    let pressure = order_pressure(
                        q.units,
                        depth,
                        basis,
                        orders
                            .bids
                            .iter()
                            .copied()
                            .take(48)
                            .filter(|o| o.active(at) && !self.familiar(*o)),
                    );
                    // Leave hull expansion ahead of speculative restocking.
                    // Different builders favour different profitable gaps.
                    let weight = 38 + mix(self.slot as u64 ^ bp as u64) % 26;
                    urgency = pressure as f64 * weight as f64;
                }
                if let Some(customers) = demand
                    .as_ref()
                    .and_then(|d| models().position(|id| id == bp).map(|index| d[index]))
                {
                    target = if ADVANCED.contains(&bp) {
                        customers.promotions()
                    } else {
                        customers.stock()
                    };
                    urgency = customers.priority(depth) as f64;
                }
                trial = initial_supply(
                    bp,
                    q.units,
                    kind.fair,
                    basis,
                    depth >= target || ADVANCED.contains(&bp) && !requested(bp),
                );
            }
            if !personal && gain < basis * 0.03 && !trial {
                continue;
            }
            let quality = if origin > 0 { 500. } else { 0. }
                + if ADVANCED.contains(&bp) && requested(bp) {
                    1500. + urgency
                } else if FRIGATES.contains(&bp) {
                    800. + urgency
                } else {
                    urgency
                }
                + if personal { 150. } else { 0. }
                + if gain > 0. {
                    100. + gain / basis.max(1.)
                } else {
                    0.
                };
            if quality <= high.max(mine_quality) {
                continue;
            }
            let mut committed = q.cost_minor as f64 / 100.;
            if origin == 0 {
                // Budget one wallet once, including all missing quantities
                // and the installation fee. A one-unit ask proves very little.
                let mut budget =
                    self.elective_cash(funds) - print_price - q.cost_minor as f64 / 100.;
                let mut missing = Counts::new();
                for (&ty, &qty) in &q.consume {
                    let mut need = qty;
                    if here == port || self.w.settings.hauling {
                        need = need.saturating_sub(holdings.get(&ty).copied().unwrap_or(0));
                        need = need.saturating_sub(self.memory.factory.available(here, ty));
                    }
                    if need <= 0 {
                        continue;
                    }
                    let Some(spending) = self.price_materials(ty, need, port, budget).await? else {
                        missing.insert(ty, need);
                        continue;
                    };
                    committed += spending;
                    budget -= spending;
                }
                if !missing.is_empty() {
                    if budget >= 0. && quality > mine_quality {
                        let supply = self.recovery_offer(&missing, port, budget).await?;
                        if !(can_mine && missing.keys().all(|ty| (34..=37).contains(ty)))
                            && supply.is_none()
                        {
                            continue;
                        }
                        mine_quality = quality;
                        mine = Some((
                            mining::Requirement {
                                station: port,
                                product: q.product,
                                units: q.units,
                                inputs: q.consume,
                                missing,
                            },
                            supply,
                        ));
                    }
                    continue;
                }
                if budget < 0. {
                    continue;
                }
            }
            high = quality;
            best = Some((
                Plan {
                    station: port,
                    origin: source,
                    blueprint: bp,
                    product: q.product,
                    runs,
                    inputs: q.consume,
                    budget: (self.elective_cash(funds) - committed).max(0.),
                    locate_only: origin > 0,
                    expires: at + 3600,
                },
                q.units,
            ));
        }
        // Source the materials for the preferred job before committing
        // the print price. A cheap side job must not consume its capital.
        if mine_quality > high
            && let Some((need, recovery)) = mine
        {
            if let Some(order) = recovery {
                self.schedule_recovery(need.product, need.units, order);
                return Ok(false);
            }
            if self.plan_mining(need, stock) {
                return Ok(false);
            }
        }
        if let Some((plan, n)) = best {
            self.memory.factory.run = None;
            self.report_factory(
                plan.station,
                plan.product,
                n,
                "Planning",
                if plan.locate_only {
                    "Using a personal blueprint."
                } else {
                    "Pricing the blueprint and inputs."
                }
                .into(),
            );
            self.memory.factory.plan = Some(plan);
            return Ok(true);
        }
        self.memory.factory.run = None;
        if self.supplier_visit(&search) {
            return Ok(false);
        }
        if self
            .record
            .row()
            .factory
            .as_ref()
            .is_none_or(|f| f.phase != "Delivered")
        {
            let detail = if funds < 18_000. {
                "Saving for a first blueprint, materials and station fees."
            } else {
                "Looking for supply and a worthwhile product in this region."
            };
            self.record.row().factory = Some(Factory {
                phase: "Planning",
                detail: detail.into(),
                ..Default::default()
            });
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_builders_assembled_ship_does_not_count_as_unsold_output() {
        let personal = Item {
            id: 800,
            ty: 599,
            flag: 4,
            quantity: 1,
            packaged: false,
        };
        let packed = Item {
            id: 801,
            packaged: true,
            ..personal
        };
        assert!(!unsold(&[personal], 599, true));
        assert!(unsold(&[personal, packed], 599, true));
        assert!(!unsold(&[packed], 591, true));
        assert!(unsold(&[personal], 599, false));
    }
    #[test]
    fn late_recipes_take_a_turn_without_an_extra_market_call() {
        for n in 9..=31 {
            let mut choices = std::collections::HashSet::new();
            for pass in 0..n {
                let mut ranked = (0..n).collect::<Vec<_>>();
                vary_search(&mut ranked, 43 + 3 * pass);
                assert_eq!(ranked[..5], [0, 1, 2, 3, 4]);
                choices.extend(ranked.into_iter().take(8));
            }
            assert_eq!(choices.len(), n);
        }
    }
    #[test]
    fn order_pressure_counts_profitable_uncovered_batches_and_caps_the_signal() {
        let bid = Listing {
            station: 71,
            bid: true,
            cents: 600,
            quantity: 150,
            min: 1,
            days: 3,
            ..Default::default()
        };
        let pressure =
            |depth, bids: &[Listing]| order_pressure(500, depth, 2500., bids.iter().copied());
        assert_eq!(pressure(0, &[bid; 4]), 1);
        assert_eq!(pressure(200, &[bid; 4]), 0);
        assert_eq!(pressure(500, &[bid; 10]), 2);
        assert_eq!(pressure(0, &[bid; 40]), 6);
        assert_eq!(pressure(0, &[Listing { cents: 500, ..bid }; 10]), 0);
        assert_eq!(pressure(0, &[Listing { bid: false, ..bid }; 10]), 0);
        assert_eq!(pressure(0, &[Listing { days: 365, ..bid }; 10]), 0);
        assert_eq!(
            pressure(
                0,
                &[Listing {
                    min: 501,
                    quantity: 600,
                    ..bid
                }]
            ),
            0
        );
    }
    #[test]
    fn bootstrap_and_sale_profit_are_separate_decisions() {
        assert!(initial_supply(946, 1, 35_000., 30_000., false));
        assert!(!initial_supply(946, 1, 35_000., 30_000., true));
        assert!(!initial_supply(946, 1, 35_000., 40_000., false));
        assert_eq!(restock_target(946, 1), 3);
        assert_eq!(restock_target(1130, 500), 1000);
        assert_eq!(restock_target(0, 1), 0);
        assert!(initial_supply(1112, 1, 4201., 3751., false));
        assert!(initial_supply(1130, 500, 4., 1750., false));
        assert!(!initial_supply(1112, 1, 4201., 3751., true));
        assert!(!initial_supply(1112, 1, 1800., 3751., false));
        let bid = Listing {
            station: 71,
            bid: true,
            cents: 1000,
            quantity: 1,
            min: 1,
            ..Default::default()
        };
        let other = Listing {
            station: 80,
            cents: 500,
            quantity: 600,
            min: 50,
            ..bid
        };
        assert_eq!(visible_proceeds(500, [(bid, 500)].into_iter()), 9.9);
        assert_eq!(
            visible_proceeds(500, [(bid, 500), (other, 49)].into_iter()),
            9.9
        );
        assert!(
            (visible_proceeds(500, [(bid, 500), (other, 600)].into_iter()) - 2505. * 0.99).abs()
                < 0.001
        );
    }
}

//! Personal assets and recovery. Never create replacement ships by rolling
//! characters. A missing module, book, hull or affordable offer is real.
mod mission_fit;
mod progression;
mod supply;
use super::*;
use crate::{
    catalog::Catalog,
    inventory,
    market::{Consignment, Offer, book},
    settings::Settings,
    wire::Refused,
};
pub(super) use progression::Progress;
use std::collections::BTreeMap;

const POD: i64 = 670;
const MINING_FRIGATES: [i64; 4] = [582, 591, 592, 599];
const LIGHT_FRIGATES: [i64; 4] = [583, 585, 589, 608];
const COMBAT_FRIGATES: [i64; 4] = [603, 587, 597, 594];
const CARGO_FRIGATES: [i64; 4] = [605, 586, 590, 607];
const SHUTTLES: [i64; 4] = [672, 11129, 11132, 11134];
const SCHOOL_SHIPS: [i64; 4] = [588, 596, 601, 606];
const BASIC_EXPANDER: i64 = 1315;
const BASIC_PLATING: i64 = 1302;

// The ordinary NPC market can stock these entry-level modules even
// when nobody has built a frigate or a better mining laser. The four
// school ships each have one low slot. Do not displace an existing fit.
fn starter_module(career: Career, s: &Settings, fit: &Fit) -> Option<i64> {
    if !SCHOOL_SHIPS.contains(&fit.ty) || fit.low_slot.is_some() {
        return None;
    }
    match career {
        Career::Miner if s.mining => Some(BASIC_EXPANDER),
        Career::Hauler if s.hauling || s.distribution_missions => Some(BASIC_EXPANDER),
        Career::Hunter if s.ratting || s.security_missions => Some(BASIC_PLATING),
        Career::Salvager if s.ratting && (s.looting || s.salvage) => Some(BASIC_PLATING),
        Career::Scout if s.pvp => Some(BASIC_PLATING),
        _ => None,
    }
}

fn spare_cash(wallet: f64, unreserved: f64) -> f64 {
    if !wallet.is_finite() || !unreserved.is_finite() {
        return 0.;
    }
    (wallet - 5000.).min(wallet * 0.25).min(unreserved).max(0.)
}

/// Keep recovery progress with the pilot across reconnects. An uncertain
/// purchase must be checked in the delivery hangar before placing another.
#[derive(Default)]
pub(super) struct Equipment {
    pending: Option<Delivery>,
    declined: BTreeMap<i64, u64>,
    incompatible: BTreeMap<i64, u64>,
    searched: HashSet<i64>,
    spare_sale: Option<Consignment>,
    capsule: i64,
    return_attempts: u8,
    return_retry_at: Option<u64>,
}

#[derive(Clone, Copy)]
struct Delivery {
    station: i64,
    ty: i64,
    sent: u64,
    ship: i64,
    origin: i64,
    quantity: i64,
}

#[derive(PartialEq, Eq, Debug)]
enum DeliveryState {
    Checking,
    Missing,
    Remote,
    Here,
}

impl Delivery {
    fn state(self, station: i64, rows: &[Item], at: u64) -> DeliveryState {
        if rows
            .iter()
            .any(|i| i.ty == self.ty && i.flag == 4 && i.id != self.ship && i.quantity > 0)
        {
            if station == self.station {
                DeliveryState::Here
            } else {
                DeliveryState::Remote
            }
        } else if at.saturating_sub(self.sent) < 120 {
            DeliveryState::Checking
        } else {
            DeliveryState::Missing
        }
    }
}

impl Equipment {
    // Fitting and bringing a module online are separate server actions.
    // After an interruption, a full slot is not proof that the module works.
    fn offline_utility(&self, fit: &Fit, chart: &Catalog, at: u64) -> Option<Module> {
        fit.low_slot.filter(|m| {
            SCHOOL_SHIPS.contains(&fit.ty)
                && m.id > 0
                && !m.online
                && matches!(m.ty, BASIC_PLATING | BASIC_EXPANDER)
                && self
                    .incompatible
                    .get(&m.ty)
                    .is_none_or(|&retry| retry <= at)
                && fit.meets(m.ty, chart)
        })
    }

    fn begin_recovery(&mut self, capsule: i64) -> bool {
        if capsule == self.capsule {
            return false;
        }
        self.capsule = capsule;
        self.return_attempts = 0;
        self.return_retry_at = None;
        self.searched.clear();
        self.spare_sale = None;
        true
    }

    fn can_return(&self, active: i64, stock: &[Item], chart: &Catalog) -> bool {
        self.searched.is_empty() && self.needs_ship(active, stock, chart)
    }

    fn needs_ship(&self, active: i64, stock: &[Item], chart: &Catalog) -> bool {
        active > 0
            && self.capsule == active
            && (self.return_attempts == 0 || self.return_retry_at.is_some())
            && self.pending.is_none()
            // Boarding eligibility and ownership are different. A packaged
            // hull, a refused boarding or an untrained ship all count here.
            && !stock.iter().any(|item| {
                item.flag == 4
                    && item.id > 0
                    && item.quantity > 0
                    && item.ty != POD
                    && chart.types.get(&item.ty).is_some_and(|kind| kind.category == 6)
            })
    }

    fn begin_return(&mut self) {
        self.return_attempts += 1;
        self.return_retry_at = None;
    }

    // A failed connection leaves the result unknown. Only an explicit busy
    // refusal while still in the same docked capsule can reopen this trip.
    fn retry_busy_return(
        &mut self,
        error: &anyhow::Error,
        station: i64,
        session: &crate::wire::Session,
        at: u64,
    ) -> Option<u64> {
        let refusal = error.downcast_ref::<Refused>()?;
        if !refusal.busy()
            || !matches!(
                refusal.method,
                "Undock" | "MachoResolveObject" | "MachoBindObject"
            )
            || station <= 0
            || session.station != station
            || session.ship != self.capsule
        {
            return None;
        }
        let delay = match self.return_attempts {
            1 => 15,
            2 => 35,
            3 => 75,
            _ => return None,
        };
        let retry = at + delay + crate::identity::mix(self.capsule as u64) % 15;
        self.return_retry_at = Some(retry);
        Some(retry)
    }

    pub(super) fn checking_delivery(&self) -> bool {
        self.pending.is_some()
    }

    fn available(&self, item: i64, at: u64) -> bool {
        self.declined.get(&item).is_none_or(|&until| until <= at)
    }

    fn defer(&mut self, item: i64, at: u64) {
        self.declined.retain(|_, until| *until > at);
        self.declined.insert(item, at + 900);
    }

    fn more_hangars(&mut self, stations: &[(u8, i64)]) -> bool {
        if stations.iter().any(|(_, id)| !self.searched.contains(id)) {
            return true;
        }
        self.searched.clear();
        false
    }
}

fn boardable(fit: &Fit, chart: &Catalog, hauling: bool, ty: i64) -> bool {
    chart.types.get(&ty).is_some_and(|k| {
        k.category == 6 && (matches!(k.group, 25 | 237 | 420 | 28) || k.group == 31 && hauling)
    }) && fit.meets(ty, chart)
}

/// RepairItems charges only the identities named in its first argument.
/// A ship quote also shows fitted modules, which are billed separately.
fn hull_quote(ship: i64, rows: impl Iterator<Item = (i64, f64, f64)>) -> Option<f64> {
    rows.filter(|&(item, _, _)| item == ship)
        .find_map(|(_, damage, unit)| {
            let cost = (damage * (unit * 100.)).ceil();
            (damage > 0. && unit >= 0. && cost.is_finite()).then_some(cost / 100.)
        })
}

fn upgrades(career: Career, duty: Career, lookout: bool, s: &Settings, fit: &Fit) -> Vec<i64> {
    let mut types = vec![];
    if SHUTTLES.contains(&fit.ty) || fit.ty == POD {
        return types;
    }
    if career == Career::Scout
        && s.pvp
        && s.piracy
        && s.ambushes
        && !lookout
        && fit.scanner.is_none()
    {
        types.push(442);
    }
    if career == Career::Salvager && s.salvage && fit.salvager.is_none() {
        types.push(25861);
    }
    // A temporary source of income should not hide the equipment that
    // lets this pilot return to its assigned profession.
    for job in [career, duty] {
        let ty = match job {
            Career::Hunter | Career::Scout | Career::Salvager
                if (s.ratting || s.pvp || s.security_missions && job == Career::Hunter)
                    && fit
                        .turret
                        .is_none_or(|m| matches!(m.ty, 3634 | 3636 | 3638 | 3640)) =>
            {
                small_turret(fit)
            }
            Career::Miner if s.mining && fit.miner.is_none_or(|m| m.ty == 3651) => 483,
            _ => continue,
        };
        if !types.contains(&ty) {
            types.push(ty);
        }
    }
    types
}

fn hull_from_stack(item: Item, current: i64, before: &[Item], after: &[Item]) -> Option<i64> {
    // A single packaged ship changes in place. Splitting a stack creates
    // another ID. Never confuse an older assembled ship with the new one.
    after
        .iter()
        .find(|i| {
            i.flag == 4
                && !i.packaged
                && i.ty == item.ty
                && i.id != current
                && (i.id == item.id || !before.iter().any(|old| old.id == i.id))
        })
        .map(|i| i.id)
}

#[cfg(test)]
fn fitted(fit: &Fit, ty: i64) -> Option<Module> {
    [
        fit.turret,
        fit.scanner,
        fit.miner,
        fit.salvager,
        fit.low_slot,
    ]
    .into_iter()
    .flatten()
    .find(|m| m.ty == ty)
    .or_else(|| fit.equipment.iter().find(|m| m.ty == ty).copied())
}

fn spare_tool(stock: &[Item], fit: &Fit, chart: &Catalog, s: &Settings) -> Option<Item> {
    // A pilot that just boarded a bare replacement may still own serviceable
    // civilian gear. Keep using it while saving for a market upgrade.
    if fit.salvager.is_some() && (fit.miner.is_some() || fit.turret.is_some()) {
        return None;
    }
    stock.iter().copied().find(|i| {
        let needed = match i.ty {
            3651 => {
                s.mining
                    && fit.miner.is_none()
                    && (fit.guns.is_empty() || mission_fit::free_gun_slot(fit, chart))
            }
            3634 | 3636 | 3638 | 3640 => {
                (s.ratting || s.pvp || s.security_missions)
                    && fit.turret.is_none()
                    && chart.types.get(&i.ty).is_some_and(|k| k.attack.is_some())
            }
            _ => false,
        };
        i.flag == 4 && needed && fit.meets(i.ty, chart)
    })
}

// Keep the number of inventory calls bounded even if a pilot has been
// spreading their possessions across the region for months.
fn asset_stations(stations: &mut [(u8, i64)], cursor: &mut usize) -> usize {
    let n = stations.len();
    if n == 0 {
        *cursor = 0;
        return 0;
    }
    stations.sort_unstable();
    let first = *cursor % n;
    stations.rotate_left(first);
    let count = 4.min(n);
    *cursor = (first + count) % n;
    count
}

pub fn ammo(ty: i64) -> Option<(i64, i64)> {
    match ty {
        484 | 487 => Some((185, 150)),
        489 => Some((193, 120)),
        494 => Some((201, 90)),
        567 => Some((230, 120)),
        572 => Some((238, 90)),
        456 => Some((254, 1)),
        460 => Some((262, 1)),
        450 | 452 => Some((246, 1)),
        561..=563 | 565 => Some((222, 150)),
        _ => None,
    }
}
/// Complementary purchases have to meet in one hangar. A fitted module
/// travels with its own ship and can use supplies at the seller directly.
fn bring_back(fit: &Fit, ty: i64) -> bool {
    ammo(ty).is_some()
        || [185, 193, 201, 222, 230, 238, 246, 254, 262]
            .into_iter()
            .any(|family| {
                supplies(family).contains(&ty)
                    && fit
                        .turret
                        .and_then(|m| ammo(m.ty))
                        .is_none_or(|(t, _)| t != family)
            })
}

fn supplies(ammo_type: i64) -> std::ops::RangeInclusive<i64> {
    match ammo_type {
        185 | 193 | 201 | 222 | 230 | 238 | 246 | 254 | 262 => ammo_type - 7..=ammo_type,
        _ => ammo_type..=ammo_type,
    }
}

// One reload for each gun aboard, plus one for the next slot. The
// fitting plan can include two alternatives for that same slot. A pilot
// who made 500 rounds shouldn't lock the entire batch in the hangar.
fn fitting_reserve(ty: i64, wanted: &[i64], guns: &[Module], career: Career) -> i64 {
    if wanted.contains(&ty) || matches!(ty, 562 | 563) && wanted.contains(&561) {
        // Keep tools, fittings and compatible weapon substitutions intact.
        return i64::MAX;
    }
    if !matches!(ty, 178..=201 | 215..=262) {
        return 0;
    }
    let reload = |gun| {
        ammo(gun)
            .filter(|&(family, _)| supplies(family).contains(&ty))
            .map_or(0, |(_, n)| n)
    };
    let aboard: i64 = guns.iter().map(|m| reload(m.ty)).sum();
    let planned = wanted.iter().copied().map(reload).max().unwrap_or(0);
    if aboard + planned > 0 {
        return aboard + planned;
    }
    if matches!(career, Career::Hunter | Career::Scout | Career::Salvager) {
        match ty {
            185 | 222 => 150,
            246 => 1,
            _ => 0,
        }
    } else {
        0
    }
}

fn compatible(stock: &[Item], preferred: i64) -> Option<i64> {
    let types = supplies(preferred);
    stock
        .iter()
        .filter(|i| i.quantity > 0 && types.contains(&i.ty))
        .max_by_key(|i| (i.ty == preferred, i.quantity, i.ty))
        .map(|i| i.ty)
}
fn fitting_budget(cash: f64, count: i64) -> f64 {
    cash * if count > 1 { 0.25 } else { 0.60 }
}
fn pair_budget(cash: f64, supplies: i64) -> f64 {
    fitting_budget(cash - fitting_budget(cash, supplies), 1)
}
pub fn small_turret(f: &Fit) -> i64 {
    if f.skills.get(&3302).is_some_and(|&n| n > 0) {
        484
    } else if f.skills.get(&3303).is_some_and(|&n| n > 0) {
        450
    } else {
        561
    }
}
fn owned_alternative(preferred: i64, stock: &[Item]) -> i64 {
    if preferred == 561 && !stock.iter().any(|i| i.flag == 4 && i.ty == preferred) {
        return stock
            .iter()
            .find(|i| i.flag == 4 && matches!(i.ty, 562 | 563))
            .map_or(preferred, |i| i.ty);
    }
    preferred
}
impl Pilot<'_> {
    pub(crate) fn hulls(&self) -> Vec<i64> {
        let basic = matches!(
            self.career,
            Career::Miner | Career::Hauler | Career::Trader | Career::Salvager
        );
        let mut ids = if basic {
            MINING_FRIGATES.to_vec()
        } else {
            LIGHT_FRIGATES.to_vec()
        };
        ids.extend(if basic {
            LIGHT_FRIGATES
        } else {
            MINING_FRIGATES
        });
        ids.extend(COMBAT_FRIGATES);
        ids.retain(|id| self.replacement(*id));
        ids
    }
    fn replacement(&self, ty: i64) -> bool {
        boardable(&self.fit, &self.w.chart, self.w.settings.hauling, ty)
    }
    fn spare(&self, stock: &[Item], preferred: &[i64]) -> Option<Item> {
        let at = now();
        stock
            .iter()
            .copied()
            .filter(|i| {
                i.id != self.c.session.ship
                    && i.flag == 4
                    && self.replacement(i.ty)
                    && self.memory.work.equipment.available(i.id, at)
            })
            .min_by_key(|i| {
                (
                    SHUTTLES.contains(&i.ty),
                    i.packaged,
                    preferred.iter().position(|&ty| ty == i.ty).unwrap_or(99),
                    i.id,
                )
            })
    }
    pub(crate) async fn stored(&mut self, station: i64) -> Result<Vec<Item>> {
        let reply = self
            .c
            .bound("charMgr", "ListStationItems", vec![I(station)])
            .await?;
        inventory::items(&reply, Some(self.c.session.character))
    }
    pub(super) async fn refresh_fit(&mut self) -> Result<()> {
        self.fit = Fit::inspect(self.c, &self.w.chart).await?;
        self.record.row().ship = self.w.chart.name(self.fit.ty).into();
        Ok(())
    }
    pub(super) async fn check_assets(&mut self) -> Result<Option<Consignment>> {
        self.inspect_hangars(true).await
    }
    async fn inspect_hangars(&mut self, look_for_sales: bool) -> Result<Option<Consignment>> {
        if now() < self.memory.work.next_assets {
            return Ok(None);
        }
        let pod = self.fit.ty == POD;
        // A dropped ListStations/ListStationItems reply must not look like
        // a completed inspection when the same capsule reconnects.
        let rescan = now() + 420 + (self.slot % 59) as u64;
        self.memory.work.next_assets = if pod { 0 } else { rescan };
        if !pod && !self.w.settings.hauling {
            return Ok(None);
        }
        let result = self
            .c
            .bound("charMgr", "ListStations", vec![B(false), B(false)])
            .await?;
        let mut stations = result
            .rows()
            .filter_map(|r| r.int("stationID"))
            .filter(|&i| i != self.c.session.station)
            .filter_map(|id| {
                let dest = self.station(id)?;
                self.reachable(dest.system, 28).map(|n| (n, id))
            })
            .collect::<Vec<_>>();
        let count = asset_stations(&mut stations, &mut self.memory.work.asset_from);
        for &(hops, station) in stations.iter().take(count) {
            if self.record.interrupted() {
                self.memory.work.next_assets = 0;
                return Ok(None);
            }
            let assets = self.stored(station).await?;
            if pod {
                self.memory.work.equipment.searched.insert(station);
                if self.spare(&assets, &[]).is_some() {
                    self.memory.trade.outfitter = Some(station);
                    self.memory.work.equipment.searched.clear();
                    self.memory.work.equipment.spare_sale = None;
                    return Ok(None);
                }
            }
            if !look_for_sales
                || !self.w.settings.sells()
                || self
                    .memory
                    .trade
                    .pickups
                    .iter()
                    .any(|p| p.station == station)
                || (pod && self.memory.work.equipment.spare_sale.is_some())
            {
                continue;
            }
            // Visiting every hangar regardless of demand makes haulers
            // shuttle indefinitely between the same unsold stacks.
            if let Some(job) = self
                .asset_sale(station, &assets, hops, self.fit.ty == POD)
                .await?
            {
                if pod {
                    self.memory.work.equipment.spare_sale = Some(job);
                } else {
                    self.memory.trade.queue(job);
                }
            }
        }
        if pod {
            // Keep the four-station rotation. Finish one pass before paying
            // for a hull while there could still be a spare further away.
            if self.memory.work.equipment.more_hangars(&stations) {
                self.memory.work.next_assets = now() + 5;
                self.memory.work.next_station = self.memory.work.next_assets;
                return Ok(None);
            }
            self.memory.work.next_assets = rescan;
            return Ok(self.memory.work.equipment.spare_sale.take());
        }
        Ok(None)
    }
    /// Prefer local offers, then the shortest safe trip. A distant outright
    /// purchase delivers to the seller's station. Move there before use.
    async fn purchase(&mut self, types: &[i64], count: i64, budget: f64) -> Result<Option<i64>> {
        if !self.w.settings.buys()
            || !budget.is_finite()
            || budget < 0.01
            || self.record.interrupted()
            || self.memory.end_shift
            || self.memory.work.equipment.pending.is_some()
        {
            return Ok(None);
        }
        let here = self.c.session.station;
        let mut best: Option<progression::Candidate> = None;
        let mut promotions = Vec::new();
        for &ty in types {
            if self.record.interrupted() || self.memory.end_shift {
                return Ok(None);
            }
            let Some(k) = self.w.chart.types.get(&ty) else {
                continue;
            };
            if !k.market
                || k.civilian()
                || k.category == 6 && !self.replacement(ty)
                || self.fit.ty == POD && k.category != 6
                || self.memory.trade.awaiting(ty)
            {
                continue;
            }
            let q = self.w.fleet.exchange.book(self.c, ty).await?;
            let recent = if !q.asks.is_empty() && q.max_payment(k.fair, None) == 0. {
                self.w.fleet.exchange.history(self.c, ty).await?
            } else {
                None
            };
            let limit = q.max_payment(k.fair, recent).min(budget);
            // Remote offers can fill pages in a busy region. Never hide a
            // local seller behind the first few dozen cheap distant orders.
            for o in q.asks.iter().take_while(|o| o.price() <= limit) {
                if o.station != here
                    && (self.memory.work.progress.trial.is_some()
                        || !self.w.settings.hauling && self.fit.ty != POD
                        || best.as_ref().is_some_and(|(key, _, _)| !key.0))
                {
                    continue;
                }
                if self.memory.trade.has_order(o.id)
                    || o.count(count) == 0
                    || self.station(o.station).is_none_or(|d| d.system != o.system)
                {
                    continue;
                }
                let Some(steps) = self.reachable(o.system, 14) else {
                    continue;
                };
                if matches!(ty, BASIC_EXPANDER | BASIC_PLATING) && steps > 3 {
                    continue;
                }
                let mut qty = count.min((budget / o.price()).floor() as i64);
                if o.station != here && bring_back(&self.fit, ty) && k.volume > 0. {
                    qty = qty.min((self.fit.capacity / k.volume).floor() as i64);
                }
                let qty = o.count(qty);
                if qty < 1 {
                    continue;
                }
                let cost = (o.station != here, steps, o.cents);
                if k.category == 6 && self.fit.ty != POD && !SHUTTLES.contains(&self.fit.ty) {
                    progression::offer(&mut promotions, (cost, *o, qty));
                } else if best.as_ref().is_none_or(|(score, _, _)| *score > cost) {
                    best = Some((cost, *o, qty));
                }
            }
        }
        // Recovery keeps the nearest available ship. A working pilot can
        // wait for an offer with usable supplies at the same station.
        let promotion = !promotions.is_empty();
        for candidate in promotions {
            if Box::pin(self.can_outfit_at(candidate.1)).await? {
                best = Some(candidate);
                break;
            }
        }
        let Some((_, o, qty)) = best else {
            return Ok(None);
        };
        let hull = self
            .w
            .chart
            .types
            .get(&o.ty)
            .is_some_and(|k| k.category == 6);
        let live = self.w.fleet.exchange.live_book(self.c, o.ty).await?;
        let Some(fresh) = live.lowest(o.station).filter(|x| {
            x.price() <= o.price() && x.count(qty) > 0 && !self.memory.trade.has_order(x.id)
        }) else {
            return Ok(None);
        };
        if self.record.interrupted()
            || self.memory.end_shift
            || promotion && !self.can_still_afford(fresh.ty, fresh.price())
            || matches!(fresh.ty, 3380 | 3363 | 3394 | 3416 | 3425 | 3450 | 12097)
                && fresh.price() > self.vocational_budget().max(self.study_budget())
            || matches!(fresh.ty, BASIC_EXPANDER | BASIC_PLATING)
                && (fresh.price() > self.starter_budget() || self.fit.low_slot.is_some())
            // A standing bid can fill while an equipment quote is in
            // flight. Let the normal journal and hangar pass run first.
            || self.w.chart.types.get(&fresh.ty).is_some_and(|k| matches!(k.category, 7 | 8))
                && (!self.supply_synced() || self.memory.trade.collecting_supply(types))
        {
            return Ok(None);
        }
        if hull {
            self.clear_request();
        }
        self.take_offer(fresh, qty).await
    }
    async fn take_offer(&mut self, fresh: book::Order, qty: i64) -> Result<Option<i64>> {
        let here = self.c.session.station;
        self.memory.work.equipment.pending = Some(Delivery {
            station: fresh.station,
            ty: fresh.ty,
            sent: now(),
            ship: self.fit.id,
            origin: here,
            quantity: fresh.count(qty),
        });
        // Setting pending before the call covers a lost reply or a disconnect
        // during the transaction/journal read. A refusal did not buy anything.
        let receipt = self.place(Offer::buy(fresh, fresh.count(qty))).await;
        if receipt
            .as_ref()
            .is_err_and(|e| e.downcast_ref::<Refused>().is_some())
        {
            self.memory.work.equipment.pending = None;
            self.exchange().changed(self.c.session.region, fresh.ty);
        }
        let filled = receipt?;
        if filled > 0 {
            self.memory.work.next_station = 0;
            if let Some(pending) = self.memory.work.equipment.pending.as_mut() {
                pending.quantity = filled;
            }
            if fresh.station != here {
                self.memory.trade.outfitter = Some(fresh.station);
            }
            return Ok(Some(fresh.station));
        }
        Ok(None)
    }
    async fn board(&mut self, item: Item, stock: &[Item]) -> Result<bool> {
        if self.record.interrupted() || self.memory.end_shift || !self.replacement(item.ty) {
            return Ok(false);
        }
        self.clear_request();
        let result = self.board_owned(item, stock).await;
        if result.as_ref().is_ok_and(|ok| !ok)
            || result
                .as_ref()
                .is_err_and(|e| e.downcast_ref::<Refused>().is_some())
        {
            self.memory.work.equipment.defer(item.id, now());
        }
        result
    }
    async fn board_owned(&mut self, item: Item, stock: &[Item]) -> Result<bool> {
        let current = self.c.session.ship;
        let assembled = if item.packaged {
            self.c
                .bound("ship", "AssembleShip", vec![List(vec![I(item.id)])])
                .await?;
            let ready = Container::Hangar.list(self.c).await?;
            let Some(new) = hull_from_stack(item, current, stock, &ready) else {
                return Ok(false);
            };
            if let Some(trial) = &mut self.memory.work.progress.trial {
                trial.assembled(current, item, new);
            }
            new
        } else {
            item.id
        };
        if self.record.interrupted() || self.memory.end_shift || self.c.session.ship != current {
            return Ok(false);
        }
        self.c
            .bound("ship", "ActivateShip", vec![I(assembled), I(current)])
            .await?;
        if self.c.session.ship != assembled {
            return Ok(false);
        }
        self.refresh_fit().await?;
        if self.fit.id != assembled || self.fit.ty != item.ty {
            return Ok(false);
        }
        self.memory.work.equipment = Equipment::default();
        self.memory.work.duty = None;
        self.memory.work.repairs_after = 0;
        self.memory.work.buy_after = 0;
        self.memory.work.next_fit = 0;
        self.memory.trade.outfitter = None;
        self.clear_request();
        self.observe();
        self.record
            .event(format!("Boarded {}", self.w.chart.name(self.fit.ty)));
        Ok(true)
    }
    async fn replacement_quote(&mut self, preferred: &[i64]) -> Result<Option<(i64, f64)>> {
        let s = &self.w.settings;
        if !s.cooperation || !s.buys() || self.record.interrupted() {
            return Ok(None);
        }
        let mut best = None;
        // The entry-level shuttle is an inexpensive way back into freight.
        // If it is unavailable, consider eligible frigates in the same region.
        let cheap = if s.hauling { &SHUTTLES[..] } else { &[] };
        for group in [cheap, preferred] {
            for &ty in group {
                let Some(k) = self.w.chart.types.get(&ty) else {
                    continue;
                };
                if !self.replacement(ty)
                    || k.civilian()
                    || !k.market
                    || self.memory.trade.awaiting(ty)
                {
                    continue;
                }
                let quotes = self.w.fleet.exchange.book(self.c, ty).await?;
                let recent = if !quotes.asks.is_empty() && quotes.max_payment(k.fair, None) == 0. {
                    self.w.fleet.exchange.history(self.c, ty).await?
                } else {
                    None
                };
                let fair = quotes.max_payment(k.fair, recent).min(132_000.);
                let Some(order) = quotes
                    .asks
                    .iter()
                    .take_while(|o| o.price() <= fair)
                    .find(|o| {
                        o.count(1) == 1
                            && !self.memory.trade.has_order(o.id)
                            && self
                                .station(o.station)
                                .is_some_and(|d| d.system == o.system)
                            && self.reachable(o.system, 14).is_some()
                    })
                else {
                    continue;
                };
                if best.is_none_or(|(_, price)| price > order.price()) {
                    best = Some((ty, order.price()));
                }
            }
            if best.is_some() {
                break;
            }
        }
        Ok(best)
    }

    /// A payment receipt and a ship in the hangar are different facts. Wait
    /// for the latter before retrying an uncertain purchase, including after
    /// reconnecting. A remote purchase always delivers to the seller.
    async fn awaiting_delivery(&mut self, local: &[Item]) -> Result<bool> {
        let Some(delivery) = self.memory.work.equipment.pending else {
            return Ok(false);
        };
        if delivery.ship != self.fit.id {
            // A lost ship must never send its replacement capsule shopping
            // for modules. The old purchase remains in personal assets.
            self.memory.work.equipment.pending = None;
            self.memory.trade.outfitter = None;
            return Ok(false);
        }
        let station = delivery.station;
        let here = self.c.session.station;
        let remote;
        let rows = if station == here {
            local
        } else {
            remote = self.stored(station).await?;
            &remote
        };
        match delivery.state(here, rows, now()) {
            DeliveryState::Checking => {
                self.record.idle(format!(
                    "Checking delivery of {}",
                    self.w.chart.name(delivery.ty)
                ));
                self.memory.work.next_station = now() + 15;
                self.memory.work.next_fit = 0;
                return Ok(true);
            }
            DeliveryState::Remote
                if (self.fit.ty == POD || self.w.settings.hauling)
                    && self
                        .station(station)
                        .is_some_and(|dest| self.reachable(dest.system, 28).is_some()) =>
            {
                self.memory.trade.outfitter = Some(station);
                return Ok(false);
            }
            DeliveryState::Remote => {
                self.record
                    .event("Delivery kept in personal assets · no permitted route");
            }
            DeliveryState::Missing => {
                self.memory.work.next_assets = 0;
                self.record
                    .event("Delivery unavailable · checking personal assets again");
            }
            DeliveryState::Here => {
                if self
                    .w
                    .chart
                    .types
                    .get(&delivery.ty)
                    .is_some_and(|k| k.category == 6)
                {
                    self.memory.work.progress.delivered_hull();
                }
            }
        }
        self.memory.work.equipment.pending = None;
        self.memory.trade.outfitter = None;
        if here == station
            && delivery.origin != here
            && self.w.settings.hauling
            && self.fit.ty != POD
            && super::dock::ready_to_work(self.rookie(), &self.fit)
            && bring_back(&self.fit, delivery.ty)
        {
            return self.collect_supplies(delivery, local).await;
        }
        Ok(false)
    }

    async fn collect_supplies(&mut self, job: Delivery, stock: &[Item]) -> Result<bool> {
        let Some(dest) = self.station(job.origin) else {
            return Ok(false);
        };
        if self.reachable(dest.system, 28).is_none()
            || self.record.interrupted()
            || self.memory.trade.delivery.is_some()
        {
            return Ok(false);
        }
        let Some(item) = stock
            .iter()
            .filter(|i| i.ty == job.ty && i.packaged && i.flag == 4)
            .max_by_key(|i| i.quantity)
        else {
            return Ok(false);
        };
        let hold = Container::Ship.list(self.c).await?;
        let volume = self.w.chart.types[&job.ty].volume;
        let mut count = item.quantity.min(job.quantity);
        if volume > 0. {
            let room = (self.fit.capacity - used(&hold, &self.w.chart)).max(0.);
            count = count.min((room / volume).floor() as i64);
        }
        if count <= 0 || self.record.interrupted() {
            return Ok(false);
        }
        Container::Ship
            .add(self.c, item.id, job.station, Some(count))
            .await?;
        let loaded =
            (units(&Container::Ship.list(self.c).await?, job.ty) - units(&hold, job.ty)).min(count);
        if loaded <= 0 {
            return Ok(false);
        }
        self.memory
            .trade
            .move_supply(job.station, job.origin, job.ty, loaded);
        let remaining = Container::Hangar.list(self.c).await?;
        self.w
            .desk
            .supplies(self.slot, &self.w.chart, job.station, &remaining, None);
        self.memory.trade.reconcile_hangar(job.station, &remaining);
        self.record.event(format!(
            "Collected {loaded} × {} for fitting",
            self.w.chart.name(job.ty)
        ));
        if !self.record.interrupted() {
            self.launch(dest).await?;
        }
        Ok(true)
    }

    /// An older character can already be docked in a capsule when the
    /// station first offers rookie ships. Return to this same NPC station
    /// once. Only the subsequent hangar read can establish what arrived.
    async fn return_capsule(&mut self, stock: &[Item]) -> Result<bool> {
        use std::sync::atomic::Ordering::Relaxed;
        let station = self.c.session.station;
        let capsule = self.fit.id;
        if self.fit.ty != POD
            || self.c.session.ship != capsule
            || self.memory.trade.outfitter.is_some()
            || !self
                .memory
                .work
                .equipment
                .can_return(capsule, stock, &self.w.chart)
        {
            return Ok(false);
        }
        let Some(dest) = self
            .station(station)
            .filter(|d| d.system == self.c.session.system && self.reachable(d.system, 0).is_some())
        else {
            return Ok(false);
        };
        self.clear_request();
        if self.record.interrupted() || self.memory.end_shift {
            return Ok(true);
        }
        if let Some(retry) = self.memory.work.equipment.return_retry_at
            && now() < retry
        {
            self.memory.work.next_station = retry;
            return Ok(true);
        }
        if self.w.desk.pressure.load(Relaxed) {
            self.memory.work.next_station = now() + 3 + (self.slot % 7) as u64;
            self.record.idle("Waiting for a clear undock");
            return Ok(true);
        }
        let Some(turn) = self.departure_turn().await? else {
            self.memory.work.next_station = 0;
            return Ok(true);
        };
        // A remote asset search or a delivery can span several calls. Do
        // not undock if a ship has appeared in the meantime.
        if !Container::Ship.list(self.c).await?.is_empty() {
            return Ok(false);
        }
        let fresh = Container::Hangar.list(self.c).await?;
        if self.c.session.station != station
            || self.c.session.ship != capsule
            || self.record.interrupted()
            || self.memory.end_shift
            || self.w.desk.shutdown.load(Relaxed)
            || self.w.desk.pressure.load(Relaxed)
            || !self
                .memory
                .work
                .equipment
                .can_return(capsule, &fresh, &self.w.chart)
        {
            self.memory.work.next_station = 0;
            return Ok(true);
        }
        // Mark the attempt before the RPC. Losing the reply or reconnecting
        // must not turn this into a repeated launch at an empty station.
        self.memory.work.equipment.begin_return();
        self.memory.work.next_station = now() + 15;
        self.memory.work.next_assets = 0;
        if let Err(error) = self.launch_with_turn(dest, turn).await {
            if let Some(retry) = self.memory.work.equipment.retry_busy_return(
                &error,
                station,
                &self.c.session,
                now(),
            ) {
                self.memory.helm.course = None;
                self.memory.work.next_station = retry;
            }
            return Err(error);
        }
        if self.c.session.station == 0 && self.c.session.ship == capsule {
            self.record
                .event("Returning in capsule to check for a rookie ship");
        }
        Ok(true)
    }

    pub(super) async fn recover(&mut self) -> Result<()> {
        if self.fit.ty != POD || self.record.interrupted() || self.memory.end_shift {
            return Ok(());
        }
        let station = self.c.session.station;
        if self.memory.work.equipment.begin_recovery(self.fit.id) {
            self.memory.work.next_assets = 0;
            self.memory.trade.outfitter = None;
        }
        self.record.idle("Looking for a replacement ship");
        self.memory.work.next_station = now() + 55 + (self.slot % 60) as u64;
        let stock = Container::Hangar.list(self.c).await?;
        if self.w.settings.trading {
            self.w
                .desk
                .supplies(self.slot, &self.w.chart, station, &stock, None);
        }
        let preferred = self.hulls();
        if let Some(item) = self.spare(&stock, &preferred) {
            self.board(item, &stock).await?;
            return Ok(());
        }
        if self.awaiting_delivery(&stock).await? {
            return Ok(());
        }
        if self.memory.trade.outfitter == Some(station) {
            self.memory.trade.outfitter = None;
        }
        if self.memory.trade.outfitter.is_some_and(|id| {
            self.station(id)
                .is_none_or(|dest| self.reachable(dest.system, 28).is_none())
        }) {
            self.memory.trade.outfitter = None;
        }
        let recovery = if self.memory.trade.outfitter.is_none() {
            // Check every reachable spare first. A market outage must not
            // prevent the return trip or a pilot boarding an owned hull.
            let needs_ship =
                self.memory
                    .work
                    .equipment
                    .needs_ship(self.fit.id, &stock, &self.w.chart);
            self.inspect_hangars(!needs_ship).await?
        } else {
            None
        };
        if self.record.interrupted() || !self.memory.work.equipment.searched.is_empty() {
            self.clear_request();
            return Ok(());
        }
        if self.return_capsule(&stock).await? {
            return Ok(());
        }
        if self.memory.trade.outfitter.is_none() && self.w.settings.trading {
            self.sync_orders().await?;
        }
        let held = stock.iter().any(|item| self.replacement(item.ty));
        if self.memory.trade.outfitter.is_none() && !held && self.w.settings.buys() {
            let cash = inventory::wallet(self.c, self.record).await?;
            let room = (cash * 100.).round() * 88. / 10_000.;
            let mut bought = self.purchase(&preferred, 1, room).await?;
            if bought.is_none()
                && self.w.settings.hauling
                && self.memory.work.equipment.pending.is_none()
            {
                bought = self.purchase(&SHUTTLES, 1, room).await?;
            }
            if bought == Some(station)
                || bought.is_none() && self.memory.work.equipment.pending.is_some()
            {
                self.memory.work.next_station = 0;
                return Ok(());
            }
        }
        if let Some(id) = self.memory.trade.outfitter
            && let Some(dest) = self.station(id)
            && self.reachable(dest.system, 28).is_some()
            && !self.record.interrupted()
        {
            self.clear_request();
            self.record.event(format!(
                "Collecting a ship in {}",
                self.w.chart.system_name(dest.system)
            ));
            self.launch(dest).await?;
            return Ok(());
        }
        if self.w.settings.sells() {
            if self.sell_stock(&stock).await? {
                let after = Container::Hangar.list(self.c).await?;
                self.w
                    .desk
                    .supplies(self.slot, &self.w.chart, station, &after, None);
                self.clear_request();
                self.memory.work.next_station = now() + 3;
                return Ok(());
            }
            self.memory.trade.pickups.retain(|p| p.station != station);
            if let Some(job) = recovery
                && let Some(dest) = self.station(job.station)
                && self.reachable(dest.system, 28).is_some()
                && !self.record.interrupted()
            {
                self.clear_request();
                self.record.event(format!(
                    "Found a buyer for stored {} in {}",
                    self.w.chart.name(job.ty),
                    self.w.chart.system_name(dest.system)
                ));
                self.launch(dest).await?;
                return Ok(());
            }
        }
        if held {
            self.clear_request();
            self.record.idle("Spare ship awaiting boarding retry");
            return Ok(());
        }
        if let Some((ty, price)) = self.replacement_quote(&preferred).await? {
            inventory::wallet(self.c, self.record).await?;
            let remaining = self.request_help(price);
            if remaining > 0 {
                self.record
                    .idle(format!("{} · needs {remaining} ISK", self.w.chart.name(ty)));
                return Ok(());
            }
        } else {
            self.clear_request();
        }
        self.record.idle(if self.cash() < 1. {
            "Needs a ship · out of ISK"
        } else {
            "Waiting for an affordable hull"
        });
        Ok(())
    }
    async fn service_ship(&mut self) -> Result<()> {
        if !self.fit.damaged || self.memory.work.repairs_after > now() {
            return Ok(());
        }
        self.memory.work.repairs_after = now() + 400;
        let station = self.c.session.station;
        let svc = self
            .c
            .service("stationSvc", "GetStation", vec![I(station)])
            .await?;
        if svc.root().int("serviceMask").unwrap_or(0) & 4096 == 0 {
            return Ok(());
        }
        let ship = self.c.session.ship;
        let ask = List(vec![I(ship)]);
        let data = self
            .c
            .bound("repairSvc", "GetDamageReports", vec![ask.clone()])
            .await?;
        let Some(lines) = data.root().key(ship).and_then(|r| r.get("quote")) else {
            return Ok(());
        };
        let Some(pay) = hull_quote(
            ship,
            lines.items().filter_map(|line| {
                Some((
                    line.int("itemID")?,
                    line.get("damage")?.float()?,
                    line.get("costToRepairOneUnitOfDamage")?.float()?,
                ))
            }),
        ) else {
            return Ok(());
        };
        // The service accepts zero for a genuine zero-cost quote.
        if pay <= self.cash() * 0.35 && !self.record.interrupted() {
            self.c
                .bound("repairSvc", "RepairItems", vec![ask, F(pay)])
                .await?;
            inventory::wallet(self.c, self.record).await?;
            self.refresh_fit().await?;
            if !self.fit.damaged {
                self.record.event("Repaired ship at station");
            }
        }
        Ok(())
    }
    pub(crate) fn equipment_reserve(&self, ty: i64) -> i64 {
        fitting_reserve(ty, &self.wants(), &self.fit.guns, self.career)
    }
    pub fn reserved_module(&self, ty: i64) -> bool {
        self.equipment_reserve(ty) > 0
    }
    pub(crate) fn requested_supply(&self, ty: i64) -> bool {
        // The preferred cartridge and its substitutes fill one need.
        let preferred = match ty {
            178..=185 => 185,
            215..=222 => 222,
            239..=246 => 246,
            186..=193 => 193,
            194..=201 => 201,
            223..=230 => 230,
            231..=238 => 238,
            247..=254 => 254,
            255..=262 => 262,
            _ => ty,
        };
        self.memory.trade.awaiting(preferred)
            || self.memory.trade.collecting_supply(&[ty, preferred])
    }
    fn starter_budget(&self) -> f64 {
        let wallet = self.cash();
        let funds = wallet.min(self.c.sight.wallet.unwrap_or(wallet));
        spare_cash(funds, self.trading_cash(funds))
    }
    fn wants(&self) -> Vec<i64> {
        let mut types = if self.changing_ship() {
            progression::essential_tool(self.career, &self.w.settings, &self.w.chart, &self.fit)
                .into_iter()
                .collect()
        } else {
            upgrades(
                self.career,
                self.duty(),
                self.career == Career::Scout && self.lookout(),
                &self.w.settings,
                &self.fit,
            )
        };
        if !self.changing_ship()
            && let Some(ty) = starter_module(self.career, &self.w.settings, &self.fit)
        {
            types.push(ty);
        }
        if !self.changing_ship() {
            mission_fit::extend(
                &mut types,
                self.career,
                &self.w.settings,
                &self.fit,
                &self.w.chart,
            );
        }
        types.retain(|ty| {
            (*ty != 483
                || self.fit.miner.is_some()
                || mission_fit::free_gun_slot(&self.fit, &self.w.chart))
                && self.fit.meets(*ty, &self.w.chart)
                && (ammo(*ty).is_none()
                    || self
                        .w
                        .chart
                        .types
                        .get(ty)
                        .is_some_and(|k| k.attack.is_some()))
        });
        types
    }
    /// A rookie fit already works. Do not spend its owner's small wallet
    /// on consumables for a future upgrade with no affordable supplier.
    async fn upgrade_available(&mut self, ty: i64, count: i64) -> Result<bool> {
        if !self.w.settings.buys()
            || self.memory.work.buy_after > now()
            || self.memory.trade.awaiting(ty)
            || self.cash() <= 1.
            || self.record.interrupted()
        {
            return Ok(false);
        }
        let Some(kind) = self
            .w
            .chart
            .types
            .get(&ty)
            .filter(|k| k.market && !k.civilian())
        else {
            return Ok(false);
        };
        let q = self.w.fleet.exchange.book(self.c, ty).await?;
        let budget = pair_budget(self.fitting_cash(), count).min(q.max_payment(kind.fair, None));
        Ok(q.asks.iter().take_while(|o| o.price() <= budget).any(|o| {
            !self.memory.trade.has_order(o.id)
                && o.count(1) == 1
                && (o.station == self.c.session.station
                    || self.w.settings.hauling && kind.volume <= self.fit.capacity)
                && self
                    .station(o.station)
                    .is_some_and(|d| d.system == o.system)
                && self.reachable(o.system, 14).is_some()
        }))
    }
    fn vocational_goal(&self, ty: i64) -> bool {
        self.w.settings.training
            && !self.fit.skills.contains_key(&ty)
            && match ty {
                3380 => self.w.settings.manufacturing,
                3363 => self.w.settings.corporations,
                3394 => self.career == Career::Hauler && self.w.settings.distribution_missions,
                3416 | 3425 | 3450 | 12097 => {
                    self.career == Career::Hunter && self.w.settings.security_missions
                }
                3328..=3331 => {
                    self.rookie()
                        && (3328..=3331)
                            .filter(|id| self.fit.skills.contains_key(id))
                            .count()
                            == 1
                }
                _ => false,
            }
            && self.fit.meets(ty, &self.w.chart)
    }
    fn factory_before_school(&self) -> bool {
        self.w.settings.manufacturing
            && self.fit.skills.get(&3380).copied().unwrap_or(0) > 0
            && self.memory.factory.defer_school_trip(now())
    }
    async fn find_school_book(&mut self, stock: &[Item]) -> Result<bool> {
        if !self.w.settings.training
            || self.memory.end_shift
            || self.record.interrupted()
            || self.changing_ship()
            || self.memory.work.equipment.pending.is_some()
        {
            return Ok(false);
        }
        if stock
            .iter()
            .any(|i| i.packaged && i.flag == 4 && self.vocational_goal(i.ty))
        {
            return self.study(stock).await;
        }
        let at = now();
        if !self.w.settings.hauling
            || self.factory_before_school()
            || self.memory.work.progress.next_school > at
            || !self.memory.trade.free_to_refit(self.c.session.station)
        {
            return Ok(false);
        }
        let here = self.c.session.station;
        // A school visit costs an actual trip. Verify the exact book was
        // left there first. A sale, injection or prior pickup invalidates it.
        for ty in [
            3380, 3363, 3394, 3416, 3425, 3450, 12097, 3328, 3329, 3330, 3331,
        ] {
            if !self.vocational_goal(ty) {
                continue;
            }
            let Some((_, station)) = self
                .memory
                .trade
                .book_stations(ty)
                .filter(|&s| s != here)
                .filter_map(|s| Some((self.reachable(self.station(s)?.system, 28)?, s)))
                .min()
            else {
                continue;
            };
            self.memory.work.progress.next_school = at + 300;
            let assets = self.stored(station).await?;
            if self.record.interrupted() || self.c.session.station != here {
                return Ok(false);
            }
            if !assets
                .iter()
                .any(|i| i.ty == ty && i.flag == 4 && i.packaged && i.quantity > 0)
            {
                self.memory.trade.reconcile_hangar(station, &assets);
                return Ok(false);
            }
            self.memory.trade.outfitter = Some(station);
            self.record.event(format!(
                "Collecting the {} book I already own",
                self.w.chart.name(ty)
            ));
            return Ok(false);
        }
        Ok(false)
    }
    async fn study(&mut self, stock: &[Item]) -> Result<bool> {
        if !self.w.settings.training || self.record.interrupted() || self.memory.end_shift {
            return Ok(false);
        }
        let goals = self
            .skill_goals()
            .into_iter()
            .filter(|&ty| {
                !self.fit.skills.contains_key(&ty)
                    && self.fit.meets(ty, &self.w.chart)
                    && (!matches!(ty, 3301..=3303) || self.fit.turret.is_none())
            })
            .collect::<Vec<_>>();
        // The book itself may have brought the wallet below the threshold
        // that made this profession attractive. It is already paid for.
        if let Some(book) = stock
            .iter()
            .filter(|i| i.packaged && i.flag == 4)
            .find(|i| self.vocational_goal(i.ty))
            .or_else(|| {
                stock
                    .iter()
                    .find(|i| i.packaged && i.flag == 4 && goals.contains(&i.ty))
            })
        {
            self.c
                .bound(
                    "skillMgr",
                    "InjectSkillIntoBrain",
                    vec![List(vec![I(book.id)]), I(self.c.session.station)],
                )
                .await?;
            self.refresh_fit().await?;
            if self.fit.skills.contains_key(&book.ty) {
                self.record
                    .event(format!("Learned {}", self.w.chart.name(book.ty)));
                self.memory.work.next_fit = 0;
                if matches!(
                    book.ty,
                    3380 | 3363 | 3394 | 3328..=3331 | 3416 | 3425 | 3450 | 12097
                ) && !self.record.interrupted()
                {
                    inventory::first_level(self.c, book.ty, self.record, &self.w.chart).await?;
                }
                return Ok(true);
            }
            return Ok(false);
        }
        if self.w.settings.buys()
            && !goals.is_empty()
            && !self.factory_before_school()
            && self.cash() >= 4000.
            && self.memory.work.buy_after <= now()
            && self.memory.work.progress.next_study <= now()
            && !self.record.interrupted()
            && !self.memory.end_shift
        {
            let funds = self.study_budget();
            let mut choices = self.affordable_books(&goals, funds);
            // School sell orders are often outside the regional price
            // summary. A bounded book read still has to confirm price,
            // quantity, a route and the identity of the seller.
            let vocational = self.vocational_budget();
            if let Some(ty) = goals.iter().copied().find(|ty| {
                matches!(ty, 3380 | 3363 | 3394 | 3416 | 3425 | 3450 | 12097)
                    && self
                        .w
                        .chart
                        .types
                        .get(ty)
                        .is_some_and(|k| k.fair > 0. && vocational >= k.fair * 0.8)
            }) {
                if self.purchase(&[ty], 1, vocational).await?.is_some()
                    || self.memory.work.equipment.pending.is_some()
                {
                    self.memory.work.buy_after = now() + 180;
                    self.memory.work.next_fit = 0;
                    return Ok(true);
                }
                choices.retain(|other| *other != ty);
            }
            if self.purchase(&choices, 1, funds).await?.is_some()
                || self.memory.work.equipment.pending.is_some()
            {
                self.memory.work.buy_after = now() + 180;
                self.memory.work.next_fit = 0;
                return Ok(true);
            }
        }
        Ok(false)
    }
    async fn load_ammo(&mut self, stock: &[Item], m: Module, ty: i64, count: i64) -> Result<bool> {
        if m.loaded > 0 {
            return Ok(true);
        }
        let Some(ty) = compatible(stock, ty) else {
            return Ok(false);
        };
        let Some(rounds) = stock
            .iter()
            .filter(|i| i.ty == ty)
            .max_by_key(|i| i.quantity)
        else {
            return Ok(false);
        };
        self.c
            .bound_kw(
                "dogmaIM",
                "LoadAmmoToModules",
                vec![
                    I(self.fit.id),
                    List(vec![I(m.id)]),
                    I(ty),
                    I(rounds.id),
                    I(self.c.session.station),
                ],
                vec![("qty", I(rounds.quantity.min(count)))],
            )
            .await?;
        let after = Container::Hangar.list(self.c).await?;
        if units(&after, ty) < units(stock, ty) {
            self.refresh_fit().await?;
            if !self.fit.guns.iter().any(|g| g.id == m.id && g.loaded > 0) {
                return Ok(false);
            }
            self.record
                .event(format!("Loaded {}", self.w.chart.name(ty)));
            return Ok(true);
        }
        Ok(false)
    }
    async fn fit_online(&mut self, item: Item) -> Result<bool> {
        let before: HashSet<i64> = self.fit.equipment.iter().map(|m| m.id).collect();
        Container::install(self.c, item.id).await?;
        self.refresh_fit().await?;
        let Some(m) = self
            .fit
            .equipment
            .iter()
            .copied()
            .find(|m| m.ty == item.ty && !before.contains(&m.id))
        else {
            return Ok(false);
        };
        self.verify_online(m).await
    }
    async fn verify_online(&mut self, m: Module) -> Result<bool> {
        let ship = self.fit.id;
        if !m.online {
            self.c
                .bound(
                    "dogmaIM",
                    "Activate",
                    vec![I(m.id), tag("online"), Nil, I(0)],
                )
                .await?;
            self.refresh_fit().await?;
        }
        Ok(self.fit.id == ship
            && self
                .fit
                .equipment
                .iter()
                .any(|after| after.id == m.id && after.ty == m.ty && after.online))
    }
    async fn resume_utility(&mut self) -> Result<bool> {
        if self.c.session.station <= 0
            || self.fit.id != self.c.session.ship
            || self.record.interrupted()
        {
            return Ok(false);
        }
        let at = now();
        let Some(m) = self
            .memory
            .work
            .equipment
            .offline_utility(&self.fit, &self.w.chart, at)
        else {
            return Ok(false);
        };
        // Keep the installed item and honour ordinary CPU, power and skill
        // rejections. Never buy a duplicate or retry an uncertain activation.
        self.memory
            .work
            .equipment
            .incompatible
            .insert(m.ty, at + 900);
        if !self.verify_online(m).await? {
            return Ok(false);
        }
        self.memory.work.equipment.incompatible.remove(&m.ty);
        self.record
            .event(format!("Brought {} online", self.w.chart.name(m.ty)));
        Ok(true)
    }
    async fn install(&mut self, item: Item) -> Result<bool> {
        if self.record.interrupted() {
            return Ok(false);
        }
        // Free a high slot only once we own the replacement. Keep the old
        // module available to refit if the power or CPU check fails.
        let old = match item.ty {
            483 => self.fit.miner,
            25861 => self
                .fit
                .miner
                .filter(|m| m.ty == 3651 && self.career == Career::Salvager),
            ty if ammo(ty).is_some() => mission_fit::replaceable_miner(
                self.career,
                &self.w.settings,
                &self.fit,
                &self.w.chart,
            )
            .or_else(|| {
                self.fit
                    .turret
                    .filter(|m| matches!(m.ty, 3634 | 3636 | 3638 | 3640))
            }),
            _ => None,
        };
        if let Some(m) = old {
            Container::Hangar
                .add(self.c, m.id, self.c.session.ship, None)
                .await?;
        }
        let before: HashSet<_> = self.fit.equipment.iter().map(|m| m.id).collect();
        let result = self.fit_online(item).await;
        match result {
            Ok(true) => {
                self.record
                    .event(format!("Fitted {}", self.w.chart.name(item.ty)));
                return Ok(true);
            }
            Err(e) if e.downcast_ref::<Refused>().is_none() => return Err(e),
            _ => {}
        }
        // A fit and its online check are separate server actions. If either
        // failed, refresh before touching anything and put back the old tool.
        self.memory
            .work
            .equipment
            .incompatible
            .insert(item.ty, now() + 900);
        self.refresh_fit().await?;
        if let Some(m) = self
            .fit
            .equipment
            .iter()
            .find(|m| m.ty == item.ty && !m.online && !before.contains(&m.id))
            .copied()
        {
            Container::Hangar
                .add(self.c, m.id, self.fit.id, None)
                .await?;
            self.refresh_fit().await?;
        }
        if let Some(old) = old {
            let stock = Container::Hangar.list(self.c).await?;
            if let Some(&previous) = stock.iter().find(|i| i.id == old.id && i.ty == old.ty)
                && self.fit_online(previous).await?
            {
                self.record
                    .event(format!("Restored {}", self.w.chart.name(old.ty)));
            }
        }
        // Propagate the original server refusal even after a successful restore.
        result
    }
    pub(super) async fn outfit(&mut self, stock: &[Item]) -> Result<bool> {
        if let Some(trial) = self.memory.work.progress.trial {
            return Box::pin(self.finish_trial(stock, trial)).await;
        }
        self.outfit_current(stock).await
    }
    async fn outfit_current(&mut self, stock: &[Item]) -> Result<bool> {
        if self.memory.work.next_fit > now() {
            return Ok(false);
        }
        self.memory.work.next_fit = now() + 105 + (self.slot % 25) as u64;
        if self.awaiting_delivery(stock).await? {
            return Ok(true);
        }
        self.service_ship().await?;
        if self.resume_utility().await? {
            return Ok(true);
        }
        let here = self.c.session.station;
        if self.memory.trade.outfitter == Some(here) {
            self.memory.trade.outfitter = None;
        }
        if self.memory.trade.outfitter.is_some() {
            return Ok(false);
        }
        if self.memory.work.equipment.pending.is_none() && self.review_miner_bid().await? {
            self.memory.work.next_fit = 0;
            return Ok(true);
        }
        let shopping = self.memory.work.progress.shopping_here(here, now());
        if shopping
            && self
                .w
                .desk
                .pressure
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(self.wait_for_survey());
        }
        if !shopping && self.find_school_book(stock).await? {
            return Ok(true);
        }
        if self.memory.trade.outfitter.is_some() {
            return Ok(false);
        }
        if !self.memory.work.missions.committed() && self.consider_hull(now()) {
            if Box::pin(self.progress_hull(stock)).await? {
                return Ok(true);
            }
            if self.memory.trade.outfitter.is_some()
                || self.record.interrupted()
                || self.memory.end_shift
            {
                return Ok(false);
            }
        } else if shopping && self.wait_for_survey() {
            return Ok(true);
        }
        if SHUTTLES.contains(&self.fit.ty) {
            let preferred = self.hulls();
            if let Some(item) = self
                .spare(stock, &preferred)
                .filter(|i| !SHUTTLES.contains(&i.ty))
            {
                return self.board(item, stock).await;
            }
            if self.cash() > 1. && self.memory.work.buy_after <= now() {
                self.memory.work.buy_after = now() + 300;
                if self
                    .purchase(&preferred, 1, self.cash() * 0.7)
                    .await?
                    .is_some()
                    || self.memory.work.equipment.pending.is_some()
                {
                    self.memory.work.next_fit = 0;
                    return Ok(true);
                }
            }
        }
        let mut needs = BTreeMap::<i64, i64>::new();
        let mut speculative = HashSet::new();
        for index in 0..self.fit.guns.len() {
            let gun = self.fit.guns[index];
            if gun.loaded > 0 {
                continue;
            }
            let Some((ty, n)) = ammo(gun.ty) else {
                continue;
            };
            if self.load_ammo(stock, gun, ty, n).await? {
                self.memory.work.next_fit = 0;
                return Ok(true);
            }
            needs.insert(ty, n);
        }
        let at = now();
        self.memory
            .work
            .equipment
            .incompatible
            .retain(|_, expires| *expires > at);
        for preferred in self.wants() {
            let ty = owned_alternative(preferred, stock);
            if self.memory.work.equipment.incompatible.contains_key(&ty) {
                continue;
            }
            if let Some((rounds, n)) = ammo(ty)
                && compatible(stock, rounds).is_none()
            {
                if !stock.iter().any(|i| i.ty == ty) {
                    if !self.upgrade_available(ty, n).await? {
                        continue;
                    }
                    speculative.insert(rounds);
                }
                needs.insert(rounds, n);
                continue;
            }
            if let Some(item) = stock.iter().find(|i| i.ty == ty) {
                let changed = self.install(*item).await?;
                if changed {
                    self.memory.work.next_fit = 0;
                }
                return Ok(changed);
            }
            needs.insert(ty, 1);
        }
        if !SHUTTLES.contains(&self.fit.ty)
            && let Some(item) = spare_tool(stock, &self.fit, &self.w.chart, &self.w.settings)
            && !self
                .memory
                .work
                .equipment
                .incompatible
                .contains_key(&item.ty)
        {
            let changed = self.install(item).await?;
            if changed {
                self.memory.work.next_fit = 0;
            }
            return Ok(changed);
        }
        if self.cash() > 1. && self.memory.work.buy_after <= now() {
            for (&ty, &n) in &needs {
                let budget = if matches!(ty, BASIC_EXPANDER | BASIC_PLATING) {
                    // Optional gear is bought outright. Leave the initial
                    // balance, savings and scarce order slots for real needs.
                    speculative.insert(ty);
                    self.starter_budget()
                } else {
                    fitting_budget(self.fitting_cash(), n)
                };
                if budget <= 0. {
                    continue;
                }
                let sources = if matches!(ty, 185 | 193 | 201 | 222 | 230 | 238 | 246 | 254 | 262) {
                    supplies(ty).rev().collect::<Vec<_>>()
                } else {
                    vec![ty]
                };
                if !self.supply_synced() || self.memory.trade.collecting_supply(&sources) {
                    speculative.insert(ty);
                    continue;
                }
                if self.memory.trade.awaiting(ty) {
                    // A compatible substitute still fills the same need.
                    // Never buy one while a matching request can fill.
                    if !speculative.contains(&ty) && self.replace_supply(&sources, n).await? {
                        return Ok(true);
                    }
                    continue;
                }
                if self.purchase(&sources, n, budget).await?.is_some()
                    || self.memory.work.equipment.pending.is_some()
                {
                    self.memory.work.next_fit = 0;
                    self.memory.work.buy_after = now() + 15;
                    return Ok(true);
                }
            }
            // A matching module only seen in a quote can disappear while
            // a standing bid waits. Reserve escrow for owned equipment.
            needs.retain(|ty, _| !speculative.contains(ty));
            if self.memory.work.progress.trial.is_none()
                && !needs.is_empty()
                && self.request_supply(&needs).await?
            {
                self.memory.work.next_fit = 0;
                return Ok(true);
            }
        }
        if self.memory.work.progress.trial.is_some() {
            return Ok(false);
        }
        self.study(stock).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Kind;

    #[test]
    fn a_fitted_utility_can_recover_without_buying_another_one() {
        let mut equipment = Equipment::default();
        let mut chart = Catalog::default();
        let rules = Settings {
            mining: true,
            ratting: true,
            ..Default::default()
        };
        for (ty, level, job) in [
            (BASIC_EXPANDER, 1, Career::Miner),
            (BASIC_PLATING, 2, Career::Hunter),
        ] {
            chart.types.insert(
                ty,
                Kind {
                    requirements: vec![(3392, level)],
                    ..Default::default()
                },
            );
            let m = Module {
                id: 123,
                ty,
                flag: 11,
                ..Default::default()
            };
            let mut fit = Fit {
                ty: 601,
                low_slot: Some(m),
                ..Default::default()
            };
            assert!(starter_module(job, &rules, &fit).is_none());
            assert!(equipment.offline_utility(&fit, &chart, 0).is_none());
            fit.skills.insert(3392, level);
            equipment.incompatible.insert(ty, 920);
            assert!(equipment.offline_utility(&fit, &chart, 919).is_none());
            assert_eq!(
                equipment.offline_utility(&fit, &chart, 920).unwrap().id,
                m.id
            );
            fit.low_slot = Some(Module { online: true, ..m });
            assert!(equipment.offline_utility(&fit, &chart, 921).is_none());
            fit.low_slot = Some(m);
            fit.ty = 582;
            assert!(equipment.offline_utility(&fit, &chart, 921).is_none());
        }
        chart.types.insert(1317, Kind::default());
        let other = Fit {
            ty: 601,
            low_slot: Some(Module {
                id: 456,
                ty: 1317,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(equipment.offline_utility(&other, &chart, 1000).is_none());
    }

    #[test]
    fn school_ship_utility_uses_only_uncommitted_surplus_and_an_empty_slot() {
        let mut rules = Settings {
            mining: true,
            hauling: true,
            ratting: true,
            pvp: true,
            ..Default::default()
        };
        let mut fit = Fit::default();
        for hull in [588, 596, 601, 606] {
            fit.ty = hull;
            assert_eq!(starter_module(Career::Miner, &rules, &fit), Some(1315));
            assert_eq!(starter_module(Career::Hauler, &rules, &fit), Some(1315));
            assert_eq!(starter_module(Career::Hunter, &rules, &fit), Some(1302));
            assert_eq!(starter_module(Career::Trader, &rules, &fit), None);
        }
        rules.mining = false;
        assert_eq!(starter_module(Career::Miner, &rules, &fit), None);
        fit.low_slot = Some(Module {
            ty: 1317,
            ..Default::default()
        });
        assert_eq!(starter_module(Career::Hunter, &rules, &fit), None);
        assert_eq!(fitted(&fit, 1317).unwrap().ty, 1317);
        fit.low_slot = None;
        fit.ty = 672;
        assert_eq!(starter_module(Career::Hauler, &rules, &fit), None);
        assert_eq!(spare_cash(5000., 5000.), 0.);
        assert_eq!(spare_cash(6000., 6000.), 1000.);
        assert_eq!(spare_cash(12000., 12000.), 3000.);
        assert_eq!(spare_cash(12000., 375.), 375.);
        assert_eq!(spare_cash(f64::NAN, 15000.), 0.);
    }

    fn item(id: i64, ty: i64, packaged: bool) -> Item {
        Item {
            id,
            ty,
            packaged,
            flag: 4,
            quantity: 1,
        }
    }

    #[test]
    fn an_older_docked_capsule_gets_only_one_return_even_after_reconnecting() {
        let chart = Catalog::default();
        let mut work = super::super::Work::default();
        let empty = [item(41, POD, false), item(73, 34, true)];
        assert!(work.equipment.begin_recovery(41));
        assert!(!work.equipment.can_return(0, &empty, &chart));
        assert!(!work.equipment.can_return(42, &empty, &chart));
        assert!(work.equipment.can_return(41, &empty, &chart));
        work.equipment.searched.insert(100);
        assert!(work.equipment.needs_ship(41, &empty, &chart));
        assert!(!work.equipment.can_return(41, &empty, &chart));
        work.equipment.searched.clear();
        work.equipment.pending = Some(Delivery {
            station: 100,
            ty: 672,
            sent: 10,
            ship: 41,
            origin: 98,
            quantity: 1,
        });
        assert!(!work.equipment.can_return(41, &empty, &chart));
        work.equipment.pending = None;
        assert!(work.equipment.can_return(41, &empty, &chart));
        work.equipment.begin_return();
        work.reconnect();
        assert!(!work.equipment.begin_recovery(41));
        assert!(!work.equipment.needs_ship(41, &empty, &chart));
        assert!(!work.equipment.can_return(41, &empty, &chart));
        assert!(work.equipment.begin_recovery(42));
        assert!(work.equipment.can_return(42, &[], &chart));
    }

    fn refused(method: &'static str, busy: bool) -> anyhow::Error {
        anyhow::Error::new(Refused {
            method,
            reason: "Server busy".into(),
            error: busy.then_some(crucysian_protocol::exceptions::PublicError::Busy),
        })
        .context("Calling ship service")
    }

    #[test]
    fn capsule_busy_retries_back_off_and_stop_across_reconnects() {
        let chart = Catalog::default();
        let mut work = super::super::Work::default();
        let mut session = crate::wire::Session::default();
        session.station = 100;
        session.ship = 41;
        work.equipment.begin_recovery(41);
        let mut at = 1000;
        for (method, delay) in [
            ("MachoResolveObject", 15),
            ("MachoBindObject", 35),
            ("Undock", 75),
        ] {
            assert!(work.equipment.can_return(41, &[], &chart));
            work.equipment.begin_return();
            let retry = work
                .equipment
                .retry_busy_return(&refused(method, true), 100, &session, at)
                .unwrap();
            assert!((delay..delay + 15).contains(&(retry - at)));
            work.reconnect();
            assert!(!work.equipment.begin_recovery(41));
            assert_eq!(work.equipment.return_retry_at, Some(retry));
            at = retry;
        }
        work.equipment.begin_return();
        assert_eq!(
            work.equipment
                .retry_busy_return(&refused("Undock", true), 100, &session, at),
            None
        );
        work.reconnect();
        assert!(!work.equipment.can_return(41, &[], &chart));
        assert!(work.equipment.begin_recovery(42));
        assert!(work.equipment.can_return(42, &[], &chart));
    }

    #[test]
    fn capsule_return_is_spent_on_success_ambiguity_or_changed_session() {
        let chart = Catalog::default();
        for (error, station, ship) in [
            (None, 100, 41),
            (Some(anyhow::anyhow!("Server busy")), 100, 41),
            (Some(refused("Undock", false)), 100, 41),
            (Some(refused("CmdDock", true)), 100, 41),
            (Some(refused("Undock", true)), 0, 41),
            (Some(refused("Undock", true)), 101, 41),
            (Some(refused("Undock", true)), 100, 42),
        ] {
            let mut session = crate::wire::Session::default();
            session.station = 100;
            session.ship = 41;
            let mut recovery = Equipment::default();
            recovery.begin_recovery(41);
            recovery.begin_return();
            let retry = recovery
                .retry_busy_return(&refused("Undock", true), 100, &session, 50)
                .unwrap();
            assert!(recovery.can_return(41, &[], &chart));
            recovery.begin_return();
            session.station = station;
            session.ship = ship;
            if let Some(error) = error {
                assert_eq!(
                    recovery.retry_busy_return(&error, 100, &session, retry),
                    None
                );
            }
            assert!(!recovery.begin_recovery(41));
            assert!(!recovery.can_return(41, &[], &chart));
        }
    }

    #[test]
    fn any_owned_hull_blocks_a_return_even_if_it_cannot_be_boarded() {
        let mut chart = Catalog::default();
        chart.types.insert(
            POD,
            Kind {
                category: 6,
                group: 29,
                ..Kind::default()
            },
        );
        chart.types.insert(
            672,
            Kind {
                category: 6,
                group: 31,
                ..Kind::default()
            },
        );
        let mut recovery = Equipment::default();
        recovery.begin_recovery(41);
        recovery.defer(92, 100);
        assert!(recovery.can_return(41, &[item(41, POD, false)], &chart));
        for packaged in [true, false] {
            assert!(!recovery.can_return(41, &[item(92, 672, packaged)], &chart));
        }
        let mut pilot = Fit::default();
        for (ty, skill) in [(588, 3329), (596, 3331), (601, 3330), (606, 3328)] {
            chart.types.insert(
                ty,
                Kind {
                    category: 6,
                    group: 237,
                    requirements: vec![(skill, 1)],
                    ..Kind::default()
                },
            );
            assert!(!recovery.can_return(41, &[item(92, ty, false)], &chart));
            assert!(!boardable(&pilot, &chart, false, ty));
            pilot.skills.insert(skill, 1);
            assert!(boardable(&pilot, &chart, false, ty));
            assert!(chart.types[&ty].civilian());
        }
    }

    #[test]
    fn skill_and_activity_gates_apply_even_to_the_cheapest_ship() {
        let mut chart = Catalog::default();
        chart.types.insert(
            672,
            Kind {
                category: 6,
                group: 31,
                requirements: vec![(3327, 1)],
                ..Default::default()
            },
        );
        chart.types.insert(
            582,
            Kind {
                category: 6,
                group: 25,
                requirements: vec![(3330, 2)],
                ..Default::default()
            },
        );
        let mut fit = Fit::default();
        assert!(!boardable(&fit, &chart, true, 672));
        fit.skills.insert(3327, 1);
        assert!(boardable(&fit, &chart, true, 672));
        assert!(!boardable(&fit, &chart, false, 672));
        assert!(!boardable(&fit, &chart, true, 582));
        fit.skills.insert(3330, 2);
        assert!(boardable(&fit, &chart, false, 582));
        assert!(!boardable(&fit, &chart, true, POD));
    }

    #[test]
    fn split_hull_cannot_be_confused_with_an_existing_ship() {
        let old = item(1, 582, false);
        let stack = Item {
            quantity: 2,
            ..item(2, 582, true)
        };
        let before = [old, stack];
        assert_eq!(hull_from_stack(stack, 9, &before, &before), None);
        let after = [old, stack, item(3, 582, false)];
        assert_eq!(hull_from_stack(stack, 9, &before, &after), Some(3));
        assert_eq!(
            hull_from_stack(stack, 9, &before, &[old, item(2, 582, false)]),
            Some(2)
        );
        assert_eq!(hull_from_stack(stack, 3, &before, &after), None);
    }

    #[test]
    fn uncertain_purchase_checks_the_seller_before_authorizing_a_retry() {
        let job = Delivery {
            station: 24,
            origin: 31,
            ty: 672,
            ship: 40,
            sent: 100,
            quantity: 1,
        };
        assert_eq!(job.state(31, &[], 219), DeliveryState::Checking);
        assert_eq!(
            job.state(31, &[item(10, 673, false)], 220),
            DeliveryState::Missing
        );
        let inventory = [item(10, 672, true)];
        assert_eq!(job.state(31, &inventory, 320), DeliveryState::Remote);
        assert_eq!(job.state(24, &inventory, 320), DeliveryState::Here);
        let in_cargo = [Item {
            flag: 5,
            ..inventory[0]
        }];
        assert_eq!(job.state(24, &in_cargo, 180), DeliveryState::Checking);
    }

    #[test]
    fn assets_are_checked_in_pages_before_spending_and_rejected_spares_back_off() {
        let mut plan = Equipment::default();
        let stations = [(1, 10), (1, 20), (2, 30), (2, 40), (3, 50)];
        plan.searched.extend([10, 20, 30, 40]);
        assert!(plan.more_hangars(&stations));
        plan.searched.insert(50);
        assert!(!plan.more_hangars(&stations));
        assert!(plan.searched.is_empty());
        plan.defer(31, 100);
        assert!(!plan.available(31, 180));
        assert!(plan.available(32, 180));
        assert!(plan.available(31, 1000));
    }

    #[test]
    fn scan_equipment_requires_authorized_scanning_work() {
        let mut s = Settings {
            pvp: true,
            piracy: false,
            ambushes: true,
            ..Default::default()
        };
        let fit = Fit {
            ty: 588,
            ..Default::default()
        };
        let wants = |s: &Settings, lookout| {
            upgrades(Career::Scout, Career::Miner, lookout, s, &fit).contains(&442)
        };
        assert!(!wants(&s, false));
        s.piracy = true;
        assert!(wants(&s, false));
        assert!(!wants(&s, true));
        s.ambushes = false;
        assert!(!wants(&s, false));
    }
    #[test]
    fn temporary_income_does_not_hide_primary_upgrades_or_override_toggles() {
        let mut settings = Settings {
            mining: true,
            ratting: true,
            pvp: false,
            ..Default::default()
        };
        let mut fit = Fit {
            ty: 588,
            ..Default::default()
        };
        fit.skills.insert(3302, 3);
        assert_eq!(
            upgrades(Career::Hunter, Career::Miner, false, &settings, &fit),
            vec![484, 483]
        );
        assert_eq!(
            upgrades(Career::Miner, Career::Hunter, false, &settings, &fit),
            vec![483, 484]
        );
        assert_eq!(
            upgrades(Career::Miner, Career::Miner, false, &settings, &fit),
            vec![483]
        );
        settings.ratting = false;
        // Mission runners still need weapons with belt hunting disabled.
        assert_eq!(
            upgrades(Career::Hunter, Career::Miner, false, &settings, &fit),
            vec![484, 483]
        );
        settings.security_missions = false;
        assert_eq!(
            upgrades(Career::Hunter, Career::Miner, false, &settings, &fit),
            vec![483]
        );
        fit.ty = 672;
        assert!(upgrades(Career::Miner, Career::Hunter, false, &settings, &fit).is_empty());
        fit.ty = POD;
        assert!(upgrades(Career::Miner, Career::Hunter, false, &settings, &fit).is_empty());
    }

    #[test]
    fn keep_reload_per_gun_and_only_one_for_alternative_upgrades() {
        let gun = |ty| Module {
            ty,
            ..Default::default()
        };
        let career = Career::Hunter;
        let rails = [gun(561), gun(562)];
        assert_eq!(fitting_reserve(215, &[561, 565], &[], career), 150);
        assert_eq!(fitting_reserve(215, &[561, 565], &rails, career), 450);
        assert_eq!(fitting_reserve(222, &[], &rails, career), 300);
        assert_eq!(fitting_reserve(222, &[], &[], career), 150);
        assert_eq!(fitting_reserve(215, &[], &[], Career::Miner), 0);
        assert_eq!(fitting_reserve(178, &[484], &rails, career), 150);
        assert_eq!(fitting_reserve(178, &[], &rails, career), 0);
        assert_eq!(fitting_reserve(240, &[450, 452], &[gun(450)], career), 2);
        assert_eq!(fitting_reserve(230, &[567], &rails, career), 120);
        assert_eq!(fitting_reserve(201, &[], &[gun(494)], career), 90);
        assert_eq!(fitting_reserve(562, &[561], &[], career), i64::MAX);
        assert_eq!(fitting_reserve(377, &[377], &[], career), i64::MAX);
    }

    #[test]
    fn hybrid_rookies_can_use_the_cheaper_rail_or_their_existing_blaster() {
        assert_eq!(small_turret(&Fit::default()), 561);
        assert_eq!(ammo(561), ammo(562));
        let old = Item {
            id: 1,
            flag: 4,
            ty: 563,
            quantity: 1,
            packaged: true,
        };
        assert_eq!(owned_alternative(561, &[old]), 563);
        assert_eq!(owned_alternative(561, &[old, Item { ty: 561, ..old }]), 561);
        assert_eq!(owned_alternative(484, &[old]), 484);
    }

    #[test]
    fn starter_supplies_must_leave_room_for_their_matching_upgrade() {
        for n in [1, 150] {
            let first = fitting_budget(5000., n);
            let partner = pair_budget(5000., n);
            assert!(first + partner < 5000.);
            assert_eq!(partner, fitting_budget(5000. - first, 1));
        }
        assert_eq!(pair_budget(5000., 150), 2250.);
        assert_eq!(pair_budget(0., 150), 0.);
    }

    #[test]
    fn owned_starter_tool_makes_an_empty_replacement_useful_without_spending() {
        let mut chart = Catalog::default();
        chart.types.insert(
            3651,
            Kind {
                category: 7,
                group: 54,
                ..Default::default()
            },
        );
        let mut fit = Fit {
            ty: 582,
            ..Default::default()
        };
        let mut settings = Settings {
            mining: false,
            ..Default::default()
        };
        let stock = [item(11, 3651, false)];
        assert!(spare_tool(&stock, &fit, &chart, &settings).is_none());
        settings.mining = true;
        assert_eq!(spare_tool(&stock, &fit, &chart, &settings).unwrap().id, 11);
        fit.miner = Some(Module {
            id: 15,
            ty: 483,
            ..Default::default()
        });
        assert!(spare_tool(&stock, &fit, &chart, &settings).is_none());
    }

    #[test]
    fn paired_supplies_travel_to_the_module_unless_it_is_already_installed() {
        let mut fit = Fit::default();
        assert!(bring_back(&fit, 185));
        assert!(bring_back(&fit, 484));
        assert!(!bring_back(&fit, 483));
        assert!(!bring_back(&fit, 672));
        fit.turret = Some(Module {
            ty: 484,
            ..Default::default()
        });
        assert!(!bring_back(&fit, 178));
        assert!(bring_back(&fit, 246));
    }

    #[test]
    fn zero_cost_hull_damage_can_be_repaired_without_paying_for_unrequested_modules() {
        let rows = [(5, 10., 0.), (9, 1., 80.)];
        assert_eq!(hull_quote(5, rows.into_iter()), Some(0.));
        assert_eq!(hull_quote(7, rows.into_iter()), None);
        assert_eq!(hull_quote(5, [(5, 0., 0.)].into_iter()), None);
        assert_eq!(hull_quote(5, [(5, 1., f64::NAN)].into_iter()), None);
        assert_eq!(hull_quote(5, [(5, 1.125, 0.5)].into_iter()), Some(0.57));
    }

    #[test]
    fn a_distant_spare_is_not_permanently_hidden_by_four_nearby_stations() {
        let mut cursor = 0;
        let mut visited = vec![];
        for _ in 0..3 {
            let mut stations = (1..=11).rev().map(|id| (id as u8, id)).collect::<Vec<_>>();
            let count = asset_stations(&mut stations, &mut cursor);
            assert!(count <= 4);
            visited.extend(stations[..count].iter().map(|&(_, id)| id));
        }
        assert_eq!(&visited[..11], &(1..=11).collect::<Vec<_>>());
        assert_eq!(asset_stations(&mut [], &mut cursor), 0);
        assert_eq!(asset_stations(&mut [(1, 2)], &mut cursor), 1);
    }
    #[test]
    fn recovered_supplies_are_used_only_in_their_compatible_group() {
        let stock = [
            Item {
                id: 10,
                ty: 178,
                flag: 4,
                quantity: 53,
                packaged: true,
            },
            Item {
                id: 15,
                ty: 221,
                flag: 4,
                quantity: 90,
                packaged: true,
            },
        ];
        assert_eq!(compatible(&stock, 185), Some(178));
        assert_eq!(compatible(&stock, 222), Some(221));
        assert_eq!(compatible(&stock, 246), None);
        let mut fit = Fit {
            turret: Some(Module {
                ty: 484,
                effect: Some("projectileFired"),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(fit.ready_turret().is_none());
        fit.turret.as_mut().unwrap().loaded = 50;
        assert!(fit.ready_turret().is_some());
        fit.turret = Some(Module {
            ty: 3636,
            effect: Some("targetAttack"),
            ..Default::default()
        });
        assert!(fit.ready_turret().is_some());
    }
}

//! Saving for a purchase does not move ISK. Only the ordinary market,
//! assembly and boarding requests change the wallet or active ship.
use super::*;
use crate::{identity::mix, social::FOUNDER_RESERVE};
use crucysian_domain::ids::is_player_corporation;
use std::sync::atomic::Ordering::Relaxed;

const FIRST_SAVINGS: f64 = 7_800.;
const RETRY: u64 = 900;
const HULL_STAKE: f64 = 5_000.;
const HULL_FRACTION: f64 = 0.65;
// A first ship competes with optional classes, speculative orders and new
// blueprints even when the pilot is temporarily outside a seller's region.
// Leave enough for one entry frigate and repairs through a quiet book.
const FIRST_SHIP: f64 = 55_000.;
const BOOK_FRACTION: f64 = 0.28;

// A first profession can unlock a source of income. Leave real working
// capital for transport, repairs and orders. Later levels use the normal cap.
fn first_book_budget(cash: f64) -> f64 {
    (cash - FIRST_SAVINGS).max(0.).min(cash * 0.75)
}

#[derive(Default)]
pub(in crate::work) struct Progress {
    pub(super) next_study: u64,
    pub(super) next_school: u64,
    next_hull: u64,
    next_shopping_trip: u64,
    inspect: Option<Inspection>,
    book: Option<Goal>,
    ship: Option<Goal>,
    next_type: usize,
    recover_after: u64,
    survey: Option<Survey>,
    pub(super) trial: Option<Trial>,
}

#[derive(Clone, Copy)]
struct Goal {
    ty: i64,
    target: f64,
    until: u64,
}

impl Goal {
    fn ship(ty: i64, price: f64, at: u64, ready: bool) -> Self {
        Self {
            ty,
            target: if price > 0. {
                HULL_STAKE + if ready { price } else { price / HULL_FRACTION }
            } else {
                0.
            },
            until: at + RETRY,
        }
    }
}

struct Survey {
    region: i64,
    ship: i64,
    remaining: Vec<i64>,
    waiting: Option<i64>,
}

/// A trip may take much longer than the stock check. Start the bounded
/// wait only on arrival and never extend it when the disk is busy.
#[derive(Clone, Copy)]
struct Inspection {
    station: i64,
    ty: i64,
    until: u64,
    resume: u64,
}

impl Inspection {
    fn new(station: i64, ty: i64) -> Self {
        Self {
            station,
            ty,
            until: 0,
            resume: 0,
        }
    }
    fn here(&mut self, station: i64, at: u64) -> bool {
        if self.station != station {
            return false;
        }
        if self.until == 0 {
            self.until = at + 120;
        }
        at < self.until
    }
}

enum Spares {
    Clear,
    Owned,
    Incomplete,
}

#[derive(Clone, Copy)]
pub(super) struct Trial {
    station: i64,
    previous: i64,
    target: i64,
    capacity: f64,
    ty: i64,
    tool: Option<(i64, i64)>,
    until: u64,
    turns: u8,
    returns: u8,
    wait: u64,
}

impl Trial {
    fn aboard(self, station: i64, fit: &Fit) -> bool {
        self.station == station
            && fit.id != self.previous
            && fit.id == self.target
            && fit.ty == self.ty
    }
    pub(super) fn assembled(&mut self, current: i64, stack: Item, assembled: i64) {
        if current == self.previous && stack.id == self.target && stack.ty == self.ty {
            self.target = assembled;
        }
    }
    fn loose_tool(self, stock: &[Item]) -> Option<Item> {
        let (id, ty) = self.tool?;
        stock
            .iter()
            .copied()
            .find(|i| i.id == id && i.ty == ty && i.flag == 4 && i.quantity == 1)
    }
    fn continues(self, at: u64) -> bool {
        self.returns == 0 && self.turns < 6 && at < self.until
    }
    fn retry(self, at: u64) -> Option<Self> {
        (self.returns < 2).then(|| Self {
            returns: self.returns + 1,
            wait: at + 15,
            ..self
        })
    }
}

fn hull_budget(cash: f64) -> f64 {
    // Keep at least a new pilot's stake and leave room to outfit the ship.
    if cash.is_finite() {
        (cash - HULL_STAKE).max(0.) * HULL_FRACTION
    } else {
        0.
    }
}

fn first_ship_budget(cash: f64, ready: bool) -> f64 {
    // A working tool that can move with us costs nothing. Keep the normal
    // fitting allowance when we would have to buy anything for the new ship.
    if ready && cash.is_finite() {
        (cash - HULL_STAKE).max(0.)
    } else {
        hull_budget(cash)
    }
}

fn optional_cash(cash: f64, saving: bool) -> f64 {
    if saving {
        (cash - FIRST_SHIP).max(0.)
    } else {
        cash
    }
}

fn working_cash(cash: f64, saving: bool) -> f64 {
    // A starter bid and small, profitable hauls can help fund the ship.
    // Stop tying up more capital once we approach entry hull prices.
    if saving && cash < 30_000. {
        cash.min(FIRST_SAVINGS)
    } else {
        optional_cash(cash, saving)
    }
}

impl Progress {
    // A factory may have delivered the only local supply of an upgrade
    // before the last shutdown. Looking for it does not require an ask.
    fn recover_due(&self, settings: &Settings, fit: &Fit, at: u64) -> bool {
        settings.hauling
            && (self.survey.is_some()
                || settings.manufacturing
                    && fit.skills.get(&3380).is_some_and(|&level| level > 0)
                    && at >= self.recover_after)
    }
    pub(in crate::work) fn delivered_hull(&mut self) {
        self.ship = None;
        self.inspect = None;
        self.survey = None;
        self.next_hull = 0;
    }
    pub(in crate::work) fn delayed_refit(&self, at: u64) -> bool {
        self.trial.is_some_and(|t| t.wait > at) || self.inspect.is_some_and(|i| i.resume > at)
    }
    pub(super) fn shopping_here(&mut self, station: i64, at: u64) -> bool {
        if self
            .inspect
            .is_some_and(|i| i.until > 0 && (i.until <= at || i.station != station))
        {
            self.inspect = None;
        }
        self.inspect.as_mut().is_some_and(|i| i.here(station, at))
    }
    fn resume_shopping(&mut self, station: i64, at: u64, delay: u64) -> Option<u64> {
        if !self.shopping_here(station, at) {
            return None;
        }
        let visit = self.inspect.as_mut()?;
        visit.resume = (at + delay).min(visit.until);
        self.next_hull = visit.resume;
        Some(visit.resume)
    }
    fn trading_cash(&self, cash: f64, founder: bool, at: u64) -> f64 {
        if !cash.is_finite() || cash <= 0. {
            return 0.;
        }
        let targets = [self.book, self.ship]
            .into_iter()
            .flatten()
            .filter(|g| g.until > at && g.target.is_finite() && g.target > 0.)
            .map(|g| g.target)
            .chain(founder.then_some(FOUNDER_RESERVE));
        let mut held: f64 = 0.;
        for target in targets {
            // Protect the buying threshold, not just the ticket price.
            // Without this an affordable purchase can disappear into a
            // speculative order between the wallet and fitting turns.
            let reserve = if cash >= target {
                target
            } else {
                (cash - FIRST_SAVINGS).max(0.) * 0.75
            };
            held = held.max(reserve);
        }
        cash - held
    }
}

fn study_plan(advertised: &[(i64, f64)], funds: f64, at: u64) -> (Option<Goal>, Vec<i64>) {
    let saving = advertised
        .iter()
        .find(|(_, price)| *price > funds)
        .map(|&(ty, price)| Goal {
            ty,
            target: price / BOOK_FRACTION,
            until: at + RETRY,
        });
    let choices = advertised
        .iter()
        .filter(|(_, price)| *price <= funds)
        .map(|(ty, _)| *ty)
        .take(3)
        .collect();
    (saving, choices)
}

/// Rotate through real affordable listings when the cheapest types are
/// inaccessible, rather than polling those same three books forever.
fn shortlist(mut types: Vec<i64>, cursor: &mut usize) -> Vec<i64> {
    if types.len() > 3 {
        let first = *cursor % types.len();
        types.rotate_left(first);
        *cursor = (first + 3) % types.len();
        types.truncate(3);
    } else {
        *cursor = 0;
    }
    types
}

pub(super) type Candidate = ((bool, u8, i64), book::Order, i64);

/// A cheaper bare hull at a station without supplies should not hide a
/// working alternative a jump away. Bound the number of station checks.
pub(super) fn offer(candidates: &mut Vec<Candidate>, candidate: Candidate) {
    let (score, order, _) = candidate;
    if let Some(previous) = candidates
        .iter_mut()
        .find(|(_, o, _)| o.station == order.station)
    {
        if previous.0 <= score {
            return;
        }
        *previous = candidate;
    } else if candidates.len() < 3 {
        candidates.push(candidate);
    } else if candidates[2].0 > score {
        candidates[2] = candidate;
    } else {
        return;
    }
    candidates.sort_unstable_by_key(|entry| entry.0);
}

fn leadership(s: &Settings, career: Career, fit: &Fit, cash: f64) -> bool {
    s.corporations
        && (fit.skills.contains_key(&3363)
            || s.training && (career == Career::Trader || cash >= FOUNDER_RESERVE / 10.))
}

/// Training and book purchases follow the same prerequisite graph. The
/// graph is read from the installed catalog, including racial requirements.
fn add_goal(goals: &mut Vec<i64>, ty: i64, chart: &Catalog, fit: &Fit, depth: usize) {
    if depth > 6 || goals.len() >= 40 || goals.contains(&ty) {
        return;
    }
    let Some(k) = chart.types.get(&ty).filter(|k| k.category == 16) else {
        return;
    };
    goals.push(ty);
    for &(needed, level) in &k.requirements {
        if fit.skills.get(&needed).copied().unwrap_or(0) < level {
            add_goal(goals, needed, chart, fit, depth + 1);
        }
    }
}

fn goals(
    career: Career,
    fit: &Fit,
    chart: &Catalog,
    lead: bool,
    next_ship: Option<i64>,
) -> Vec<i64> {
    let mut result = Vec::with_capacity(16);
    if lead {
        add_goal(&mut result, 3363, chart, fit, 0);
    }
    for &ty in career.skills() {
        add_goal(&mut result, ty, chart, fit, 0);
    }
    if let Some(hull) = next_ship.and_then(|ty| chart.types.get(&ty)) {
        for &(ty, level) in &hull.requirements {
            if fit.skills.get(&ty).copied().unwrap_or(0) < level {
                add_goal(&mut result, ty, chart, fit, 0);
            }
        }
    }
    if lead {
        for ty in inventory::MANAGEMENT {
            add_goal(&mut result, ty, chart, fit, 0);
        }
    }
    result
}

fn freight(career: Career, s: &Settings) -> bool {
    matches!(career, Career::Hauler | Career::Trader) && s.hauling
        || career == Career::Hauler && s.distribution_missions
        || career == Career::Salvager && !s.salvage && s.looting
}

fn active(career: Career, s: &Settings) -> bool {
    s.buys()
        && match career {
            Career::Miner => s.mining,
            Career::Trader => s.hauling,
            Career::Hauler => s.hauling || s.distribution_missions,
            Career::Hunter => s.ratting || s.security_missions,
            Career::Scout => s.pvp,
            Career::Salvager => s.salvage || s.looting,
            Career::Student => false,
        }
}

/// No sidegrades. A shuttle is a recovery option, never a promotion.
fn improvement(career: Career, s: &Settings, fit: &Fit, chart: &Catalog, ty: i64) -> bool {
    career_upgrade(career, s, fit, chart, ty)
        && chart.types[&ty]
            .requirements
            .iter()
            .all(|(skill, _)| !(3328..=3331).contains(skill) || fit.skills.contains_key(skill))
}

fn career_upgrade(career: Career, s: &Settings, fit: &Fit, chart: &Catalog, ty: i64) -> bool {
    let Some(current) = chart.types.get(&fit.ty) else {
        return false;
    };
    let Some(k) = chart.types.get(&ty) else {
        return false;
    };
    if !active(career, s)
        || !(matches!(current.group, 237 | 25)
            || career == Career::Hunter
                && s.security_missions
                && matches!(current.group, 420 | 26 | 419))
        || k.category != 6
        || !k.market
        || k.civilian()
        || k.capacity <= 0.
        || !k.capacity.is_finite()
        || (freight(career, s) && k.capacity < fit.capacity * 1.2)
    {
        return false;
    }
    match k.group {
        25 if current.group == 237 => {
            MINING_FRIGATES.contains(&ty)
                || LIGHT_FRIGATES.contains(&ty)
                || COMBAT_FRIGATES.contains(&ty)
                || career == Career::Hauler
                    && s.distribution_missions
                    && CARGO_FRIGATES.contains(&ty)
        }
        25 if current.group == 25 => {
            career == Career::Hauler
                && s.distribution_missions
                && fit.capacity <= 250.
                && CARGO_FRIGATES.contains(&ty)
        }
        28 => matches!(career, Career::Hauler | Career::Trader),
        420 => {
            matches!(current.group, 237 | 25)
                && matches!(career, Career::Hunter | Career::Scout | Career::Salvager)
        }
        26 | 419 | 27 if career == Career::Hunter && s.security_missions && k.turrets >= 3 => {
            matches!(
                (current.group, k.group),
                (25 | 420, 26) | (26, 419 | 27) | (419, 27)
            )
        }
        _ => false,
    }
}

/// A first frigate from a second school can open a local market. Do not
/// train every race or reserve money for an unaffordable two-part upgrade.
fn second_school(
    career: Career,
    s: &Settings,
    fit: &Fit,
    chart: &Catalog,
    ty: i64,
    price: f64,
    cash: f64,
) -> Option<(i64, f64)> {
    if !s.training
        || !SCHOOL_SHIPS.contains(&fit.ty)
        || !career_upgrade(career, s, fit, chart, ty)
        || (3328..=3331)
            .filter(|id| fit.skills.contains_key(id))
            .count()
            != 1
        || !price.is_finite()
        || price <= 0.
        || !cash.is_finite()
    {
        return None;
    }
    let hull = chart.types.get(&ty)?;
    let &(skill, _) = hull
        .requirements
        .iter()
        .find(|(id, _)| (3328..=3331).contains(id))?;
    let book = chart.types.get(&skill)?;
    if fit.skills.contains_key(&skill)
        || !fit.meets(skill, chart)
        || price > hull.fair * 1.08
        || !book.market
        || book.category != 16
        || book.fair <= 0.
        || hull
            .requirements
            .iter()
            .any(|&(key, level)| key != skill && fit.skills.get(&key).copied().unwrap_or(0) < level)
    {
        return None;
    }
    let room = (cash - HULL_STAKE - price / HULL_FRACTION).min(cash * BOOK_FRACTION);
    (room >= book.fair).then_some((skill, room))
}

fn useful(career: Career, s: &Settings, fit: &Fit, old_capacity: f64) -> bool {
    if fit.damaged {
        return false;
    }
    if freight(career, s) {
        return fit.capacity > 0. && fit.capacity >= old_capacity * 1.2;
    }
    match career {
        Career::Miner => fit.miner.is_some_and(|m| m.online),
        Career::Salvager => {
            s.salvage && fit.salvager.is_some_and(|m| m.online)
                || s.looting && s.ratting && fit.ready_turret().is_some_and(|m| m.online)
        }
        Career::Hunter | Career::Scout => fit.ready_turret().is_some_and(|m| m.online),
        _ => false,
    }
}

/// A working civilian tool can move without a separate ammunition transfer.
fn school_tool(career: Career, s: &Settings, fit: &Fit) -> Option<Module> {
    if !SCHOOL_SHIPS.contains(&fit.ty) || fit.damaged {
        return None;
    }
    let m = match career {
        Career::Miner if s.mining => fit.miner.filter(|m| m.ty == 3651),
        Career::Hunter if s.ratting || s.security_missions => fit.ready_turret(),
        Career::Salvager if s.looting && s.ratting => fit.ready_turret(),
        Career::Scout if s.pvp => fit.ready_turret(),
        _ => None,
    }?;
    (m.id > 0 && m.online && matches!(m.ty, 3651 | 3634 | 3636 | 3638 | 3640)).then_some(m)
}

// Keep a working tool on the old ship. Buying the first proper gun
// replaces the civilian gun and leaves the starter miner aboard. That
// should not force a hunter to find *two* guns to upgrade to a frigate.
fn spare_weapon(fit: &Fit) -> Option<Module> {
    let mut ready = fit.guns.iter().filter(|g| {
        g.online
            && g.loaded > 0
            && g.id > 0
            && g.effect.is_some()
            && matches!(g.ty, 450 | 484 | 561..=563)
            && ammo(g.ty).is_some_and(|(family, _)| supplies(family).contains(&g.charge))
    });
    let first = ready.next()?;
    let second = ready
        .find(|g| g.id != first.id && g.flag != first.flag)
        .copied();
    second.or_else(|| {
        fit.miner
            .filter(|m| m.id > 0 && m.id != first.id && m.flag != first.flag && m.online)
            .map(|_| *first)
    })
}

fn transfer_candidate(career: Career, s: &Settings, fit: &Fit) -> Option<Module> {
    school_tool(career, s, fit).or_else(|| {
        if !SCHOOL_SHIPS.contains(&fit.ty)
            || fit.damaged
            || career != Career::Hunter
            || !s.security_missions
        {
            return None;
        }
        spare_weapon(fit)
    })
}

#[test]
fn a_spare_weapon_needs_an_independent_slot_and_a_matching_charge() {
    let gun = Module {
        id: 12,
        flag: 27,
        ty: 484,
        loaded: 50,
        charge: 178,
        online: true,
        effect: Some("projectileFired"),
        ..Default::default()
    };
    let mut f = Fit {
        guns: vec![gun, gun],
        ..Default::default()
    };
    assert!(spare_weapon(&f).is_none());
    f.guns[1].id = 13;
    f.guns[1].flag = 28;
    assert_eq!(spare_weapon(&f).unwrap().id, 13);
    f.guns[1].charge = 215;
    assert!(spare_weapon(&f).is_none());
}

#[test]
fn hunter_can_move_a_loaded_gun_if_the_old_rookie_can_still_mine() {
    let gun = Module {
        id: 12,
        flag: 27,
        ty: 561,
        loaded: 140,
        charge: 215,
        online: true,
        effect: Some("projectileFired"),
        ..Default::default()
    };
    let miner = Module {
        id: 13,
        flag: 28,
        ty: 3651,
        online: true,
        ..Default::default()
    };
    let settings = Settings {
        security_missions: true,
        ..Default::default()
    };
    let mut fit = Fit {
        ty: 601,
        miner: Some(miner),
        turret: Some(gun),
        guns: vec![gun],
        ..Default::default()
    };
    let candidate = |f: &Fit| transfer_candidate(Career::Hunter, &settings, f);
    assert_eq!(candidate(&fit).unwrap().id, gun.id);
    assert!(transfer_candidate(Career::Miner, &settings, &fit).is_some());
    assert!(transfer_candidate(Career::Scout, &settings, &fit).is_none());
    let mut disabled = settings.clone();
    disabled.security_missions = false;
    assert!(transfer_candidate(Career::Hunter, &disabled, &fit).is_none());
    fit.damaged = true;
    assert!(candidate(&fit).is_none());
    fit.damaged = false;
    fit.ty = 583;
    assert!(candidate(&fit).is_none());
    fit.ty = 601;
    for unusable in [
        None,
        Some(Module {
            online: false,
            ..miner
        }),
        Some(Module {
            id: gun.id,
            ..miner
        }),
        Some(Module {
            flag: gun.flag,
            ..miner
        }),
    ] {
        fit.miner = unusable;
        assert!(candidate(&fit).is_none());
    }
    fit.miner = Some(miner);
    fit.guns[0].loaded = 0;
    assert!(candidate(&fit).is_none());
}

/// The shopping list and the actual fitting trial must agree. A salvager
/// without Salvaging can still hunt and loot when both jobs are enabled.
pub(super) fn essential_tool(
    career: Career,
    s: &Settings,
    chart: &Catalog,
    fit: &Fit,
) -> Option<i64> {
    upgrades(career, career, true, s, fit)
        .into_iter()
        .find(|&ty| {
            fit.meets(ty, chart)
                && (ammo(ty).is_none() || chart.types[&ty].attack.is_some())
                && (career != Career::Salvager || ty == 25861 || s.looting && s.ratting)
        })
}

/// Essential purchases for a bare hull. A trial may not fly away to
/// fetch the necessary parts, so check the seller's station first.
fn essentials(
    career: Career,
    s: &Settings,
    chart: &Catalog,
    empty: &Fit,
    stock: &[Item],
) -> Option<Vec<(i64, i64)>> {
    let mut missing = Vec::new();
    if freight(career, s) {
        return Some(missing);
    }
    let tool = owned_alternative(essential_tool(career, s, chart, empty)?, stock);
    if !empty.meets(tool, chart) {
        return None;
    }
    if let Some((supply, count)) = ammo(tool) {
        chart.types.get(&tool)?.attack?;
        if compatible(stock, supply).is_none() {
            missing.push((supply, count));
        }
    }
    if !stock
        .iter()
        .any(|i| i.ty == tool && i.flag == 4 && i.quantity > 0)
    {
        missing.push((tool, 1));
    }
    Some(missing)
}

fn affordable_supply(
    book: &book::Book,
    station: i64,
    base: f64,
    count: i64,
    cash: f64,
    owned: impl Fn(i64) -> bool,
) -> Option<f64> {
    let ask = book.lowest(station)?;
    let quantity = ask.count(count);
    let cost = ask.price() * quantity as f64;
    (quantity > 0
        && ask.usable()
        && !owned(ask.id)
        && ask.price() <= book.max_payment(base, None)
        && cost <= fitting_budget(cash, count))
    .then_some(cash - cost)
}

fn promoted_asset(
    career: Career,
    s: &Settings,
    fit: &Fit,
    chart: &Catalog,
    stock: &[Item],
    available: impl Fn(i64) -> bool,
    for_sale: impl Fn(&Item) -> bool,
) -> Option<(Item, bool)> {
    stock
        .iter()
        .copied()
        .filter(|i| {
            i.id > 0
                && i.id != fit.id
                && i.flag == 4
                && i.quantity > 0
                && improvement(career, s, fit, chart, i.ty)
                && !for_sale(i)
        })
        .filter_map(|i| {
            let ready = boardable(fit, chart, s.hauling, i.ty);
            (ready || s.training).then_some((i, ready && available(i.id)))
        })
        .min_by_key(|(i, ready)| (!ready, i.packaged, i.id))
}

impl Pilot<'_> {
    pub(crate) fn saving_for_ship(&self) -> bool {
        self.rookie()
            && active(self.career, &self.w.settings)
            && (self.w.settings.manufacturing && self.w.settings.ratting
                || self
                    .memory
                    .work
                    .progress
                    .ship
                    .is_some_and(|g| g.until > now()))
    }
    pub(crate) fn elective_cash(&self, cash: f64) -> f64 {
        optional_cash(cash, self.saving_for_ship())
    }
    fn ready_for_frigate(&self) -> bool {
        self.rookie()
            && (freight(self.career, &self.w.settings)
                || transfer_candidate(self.career, &self.w.settings, &self.fit)
                    .is_some_and(|tool| self.fit.meets(tool.ty, &self.w.chart)))
    }
    pub(crate) fn upgrade_budget(&self, cash: f64, ty: i64) -> f64 {
        let ready =
            self.w.chart.types.get(&ty).is_some_and(|k| k.group == 25) && self.ready_for_frigate();
        first_ship_budget(
            self.memory
                .factory
                .discretionary(self.available_cash(cash), now()),
            ready,
        )
    }
    pub(crate) fn industrialist(&self) -> bool {
        let s = &self.w.settings;
        // A first agent payment should not turn every courier or hunter
        // into a full-time builder. Keep established yards and startup
        // wallets, and let a subset of runners diversify with savings.
        if (self.career == Career::Hunter && s.security_missions
            || self.career == Career::Hauler && s.distribution_missions)
            && !self.fit.skills.contains_key(&3380)
            && !self.memory.factory.setting_up(now())
            && !self.memory.factory.earning()
            && !(self.cash() >= 375_000. && self.memory.work.missions.newcomer())
            && !mix(self.slot as u64).is_multiple_of(6)
        {
            return false;
        }
        self.w.settings.manufacturing
            && (self.fit.skills.contains_key(&3380)
                || matches!(
                    self.career,
                    Career::Miner | Career::Hauler | Career::Student
                )
                || mix(self.slot as u64).is_multiple_of(5)
                || self.cash() >= 30_000. && self.career != Career::Trader)
    }
    fn leadership(&self) -> bool {
        leadership(&self.w.settings, self.career, &self.fit, self.cash())
    }
    pub(crate) fn skill_goals(&self) -> Vec<i64> {
        let next = self
            .memory
            .work
            .progress
            .ship
            .filter(|g| g.until > now())
            .map(|g| g.ty);
        let mut plan = goals(
            self.career,
            &self.fit,
            &self.w.chart,
            self.leadership(),
            next,
        );
        let s = &self.w.settings;
        if (self.career == Career::Hunter && s.security_missions)
            || (self.career == Career::Hauler && s.distribution_missions)
        {
            let race = (3328..=3331)
                .filter(|id| self.fit.skills.contains_key(id))
                .max_by_key(|id| self.fit.skills[id]);
            let mut mission_skills = vec![3327, 3355, 3359, 3392];
            if let Some(frigate) = race {
                mission_skills.push(frigate);
                if self.career == Career::Hauler {
                    if !self.rookie() {
                        mission_skills.push(3394);
                    }
                    mission_skills.push(frigate + 12);
                } else {
                    let family = small_turret(&self.fit);
                    let gun = match family {
                        484 => 3302,
                        450 => 3303,
                        _ => 3301,
                    };
                    mission_skills.extend([
                        3300,
                        gun,
                        3416,
                        3425,
                        3450,
                        3419,
                        12097,
                        frigate + 4,
                        gun + 3,
                        12099,
                        frigate + 8,
                        gun + 6,
                    ]);
                }
            }
            for ty in mission_skills {
                add_goal(&mut plan, ty, &self.w.chart, &self.fit, 0);
            }
        }
        if self.industrialist() {
            let mut work = Vec::new();
            add_goal(&mut work, 3380, &self.w.chart, &self.fit, 0);
            // When starting a yard, finish Industry and its prerequisites
            // before buying unrelated leadership or weapon skillbooks.
            if !self.memory.factory.setting_up(now()) {
                work.append(&mut plan);
            }
            plan = work;
        }
        plan
    }
    pub(crate) fn trading_cash(&self, cash: f64) -> f64 {
        let builder = self.w.settings.manufacturing
            && self.fit.skills.contains_key(&3380)
            && !self.memory.factory.earning();
        self.memory
            .work
            .progress
            .trading_cash(cash, self.founding(), now())
            .min(self.memory.factory.discretionary(cash, now()))
            .min(working_cash(cash, self.saving_for_ship()))
            .min((cash - self.patrol_savings()).max(0.))
            .min(if builder {
                (cash - 30_000.).max(0.)
            } else {
                cash
            })
    }
    fn founding(&self) -> bool {
        !is_player_corporation(self.c.session.corp)
            && self.w.settings.corporations
            && self.fit.skills.get(&3363).is_some_and(|&n| n > 0)
    }
    pub(crate) fn available_cash(&self, cash: f64) -> f64 {
        if self.founding() && cash >= FOUNDER_RESERVE {
            cash - FOUNDER_RESERVE
        } else {
            cash
        }
    }
    pub(crate) fn production_hull(&self, ty: i64) -> bool {
        improvement(self.career, &self.w.settings, &self.fit, &self.w.chart, ty)
            && self.fit.meets(ty, &self.w.chart)
    }
    fn transferable_tool(&self, hull: i64) -> Option<Module> {
        let ship = self.w.chart.types.get(&hull)?;
        if !matches!(ship.group, 25 | 420) {
            return None;
        }
        transfer_candidate(self.career, &self.w.settings, &self.fit)
            .filter(|m| ship.turrets > 0 && self.fit.meets(m.ty, &self.w.chart))
    }
    pub(crate) fn keep_delivery(&mut self, ty: i64, stock: &[Item]) -> bool {
        if self.w.settings.sells() {
            if !self.production_hull(ty) {
                return false;
            }
            let empty = Fit {
                ty,
                skills: self.fit.skills.clone(),
                ..Default::default()
            };
            if self.transferable_tool(ty).is_none()
                && !essentials(self.career, &self.w.settings, &self.w.chart, &empty, stock)
                    .is_some_and(|needs| needs.is_empty())
            {
                return false;
            }
        }
        self.memory.work.progress.next_hull = 0;
        self.memory.work.next_fit = 0;
        self.memory.work.buy_after = 0;
        true
    }
    pub(super) fn study_budget(&self) -> f64 {
        let cash = self.available_cash(self.cash());
        let allowance = (cash * BOOK_FRACTION).min(self.elective_cash(cash));
        if self.fit.skills.contains_key(&3380) {
            allowance.min(self.memory.factory.discretionary(cash, now()))
        } else {
            allowance
        }
    }
    pub(super) fn vocational_budget(&self) -> f64 {
        let cash = self.cash();
        let funds = self.available_cash(cash.min(self.c.sight.wallet.unwrap_or(cash)));
        let allowance = first_book_budget(funds).min(self.elective_cash(funds));
        if self.fit.skills.contains_key(&3380) {
            allowance.min(self.memory.factory.discretionary(funds, now()))
        } else {
            allowance
        }
    }
    pub(super) fn can_still_afford(&self, ty: i64, price: f64) -> bool {
        let cash = self.cash();
        let observed = self.c.sight.wallet.unwrap_or(cash);
        price <= self.upgrade_budget(cash.min(observed), ty) && !self.paused_upgrade()
    }
    pub(crate) fn changing_ship(&self) -> bool {
        self.memory.work.progress.trial.is_some()
    }
    pub(super) fn fitting_cash(&self) -> f64 {
        if self.changing_ship() {
            (self.available_cash(self.cash()) - HULL_STAKE).max(0.)
        } else {
            self.cash()
        }
    }
    pub(super) async fn can_outfit_at(&mut self, order: book::Order) -> Result<bool> {
        if self.paused_upgrade() || !self.memory.trade.free_to_refit(self.c.session.station) {
            return Ok(false);
        }
        if freight(self.career, &self.w.settings) || self.transferable_tool(order.ty).is_some() {
            return Ok(true);
        }
        let stock = if order.station == self.c.session.station {
            Container::Hangar.list(self.c).await?
        } else {
            self.stored(order.station).await?
        };
        let empty = Fit {
            ty: order.ty,
            skills: self.fit.skills.clone(),
            ..Default::default()
        };
        let Some(needs) = essentials(self.career, &self.w.settings, &self.w.chart, &empty, &stock)
        else {
            return Ok(false);
        };
        let mut funds = self.available_cash(self.cash()) - order.price() - HULL_STAKE;
        for (ty, count) in needs {
            if self.paused_upgrade() || self.memory.trade.awaiting(ty) {
                return Ok(false);
            }
            let family: Vec<_> = supplies(ty).collect();
            let mut offers = self
                .exchange()
                .advertised(self.c.session.region, &family, now());
            offers.sort_by(|a, b| {
                (a.0 != ty)
                    .cmp(&(b.0 != ty))
                    .then_with(|| a.1.total_cmp(&b.1))
            });
            let mut remaining = None;
            for (candidate, _) in offers {
                let Some(kind) = self.w.chart.types.get(&candidate) else {
                    continue;
                };
                if !kind.market || kind.civilian() || self.memory.trade.awaiting(candidate) {
                    continue;
                }
                if self.paused_upgrade() || self.record.interrupted() {
                    return Ok(false);
                }
                let live = self.w.fleet.exchange.live_book(self.c, candidate).await?;
                if let Some(left) =
                    affordable_supply(&live, order.station, kind.fair, count, funds, |id| {
                        self.memory.trade.has_order(id)
                    })
                {
                    remaining = Some(left);
                    break;
                }
            }
            let Some(left) = remaining else {
                return Ok(false);
            };
            funds = left;
        }
        Ok(!self.paused_upgrade() && funds >= 0.)
    }
    pub(super) fn affordable_books(&mut self, types: &[i64], funds: f64) -> Vec<i64> {
        let at = now();
        let mut advertised = self.exchange().advertised(self.c.session.region, types, at);
        advertised.retain(|&(ty, price)| {
            self.w.chart.types.get(&ty).is_some_and(|k| {
                k.market && !k.civilian() && (k.fair <= 0. || price <= k.fair * 1.32)
            })
        });
        let progress = &mut self.memory.work.progress;
        progress.next_study = at + 300 + mix(self.slot as u64 ^ at) % 180;
        let (saving, choices) = study_plan(&advertised, funds, at);
        progress.book = saving;
        choices
    }
    fn spare_upgrade(&self, station: i64, stock: &[Item]) -> Option<(Item, bool)> {
        let at = now();
        promoted_asset(
            self.career,
            &self.w.settings,
            &self.fit,
            &self.w.chart,
            stock,
            |id| self.memory.work.equipment.available(id, at),
            |item| self.memory.factory.for_sale(station, item),
        )
    }
    fn paused_upgrade(&self) -> bool {
        self.record.interrupted()
            || self.memory.end_shift
            || self.c.session.station <= 0
            || self.c.session.ship != self.fit.id
    }
    pub(super) fn consider_hull(&self, at: u64) -> bool {
        active(self.career, &self.w.settings)
            && (self.rookie()
                || self.w.chart.types.get(&self.fit.ty).is_some_and(|k| {
                    k.group == 25
                        || self.career == Career::Hunter
                            && self.w.settings.security_missions
                            && matches!(k.group, 420 | 26 | 419)
                }))
            && self.memory.work.progress.trial.is_none()
            && self.memory.work.progress.next_hull <= at
            && self.memory.work.buy_after <= at
            && self.memory.trade.free_to_refit(self.c.session.station)
            && !self.fit.damaged
            && !self.paused_upgrade()
            && !self.w.desk.pressure.load(Relaxed)
    }
    /// Check personal assets first, at most four station reads per pass.
    /// A partial survey is not permission to buy a duplicate.
    async fn check_spares(&mut self) -> Result<Spares> {
        if !self.w.settings.hauling {
            return Ok(Spares::Clear);
        }
        let region = self.c.session.region;
        if self.paused_upgrade() || self.w.desk.pressure.load(Relaxed) {
            return Ok(Spares::Incomplete);
        }
        if self
            .memory
            .work
            .progress
            .survey
            .as_ref()
            .is_none_or(|s| s.region != region || s.ship != self.fit.id)
        {
            let stations = self
                .c
                .bound("charMgr", "ListStations", vec![B(false), B(false)])
                .await?;
            let mut places: Vec<_> = stations
                .rows()
                .filter_map(|r| r.int("stationID"))
                .filter(|&id| id != self.c.session.station)
                .filter_map(|id| Some((self.reachable(self.station(id)?.system, 14)?, id)))
                .collect();
            places.sort_unstable_by(|a, b| b.cmp(a));
            self.memory.work.progress.survey = Some(Survey {
                region,
                ship: self.fit.id,
                remaining: places.into_iter().map(|(_, id)| id).collect(),
                waiting: None,
            });
        }
        // A slow disk can persist. Advance one hangar at a time until
        // recovery, and leave the page intact under critical pressure.
        let limit = if self.w.desk.slow.load(Relaxed) { 1 } else { 4 };
        for _ in 0..limit {
            let Some(&station) = self
                .memory
                .work
                .progress
                .survey
                .as_ref()
                .and_then(|s| s.remaining.last())
            else {
                break;
            };
            if self.paused_upgrade() || self.w.desk.pressure.load(Relaxed) {
                return Ok(Spares::Incomplete);
            }
            if station == self.c.session.station
                || self
                    .station(station)
                    .and_then(|d| self.reachable(d.system, 14))
                    .is_none()
            {
                if let Some(scan) = &mut self.memory.work.progress.survey {
                    scan.remaining.pop();
                }
                continue;
            }
            let items = self.stored(station).await?;
            if self.paused_upgrade() || self.w.desk.pressure.load(Relaxed) {
                return Ok(Spares::Incomplete);
            }
            self.memory.factory.reconcile_outputs(station, &items);
            self.recover_outputs(station, &items);
            let spare = self.spare_upgrade(station, &items);
            if let Some((item, true)) = spare {
                self.memory.work.progress.ship = Some(Goal::ship(item.ty, 0., now(), false));
                self.memory.work.progress.survey = None;
                self.memory.work.progress.next_hull = 0;
                self.memory.trade.outfitter = Some(station);
                return Ok(Spares::Owned);
            }
            if let Some(scan) = &mut self.memory.work.progress.survey {
                // A pilot may own another ship they can already use.
                if let Some((item, false)) = spare {
                    scan.waiting.get_or_insert(item.ty);
                }
                scan.remaining.pop();
            }
        }
        if self
            .memory
            .work
            .progress
            .survey
            .as_ref()
            .is_some_and(|s| !s.remaining.is_empty())
        {
            self.memory.work.progress.next_hull = now() + 90 + (self.slot % 31) as u64;
            return Ok(Spares::Incomplete);
        }
        let at = now();
        let progress = &mut self.memory.work.progress;
        progress.recover_after = at + RETRY + mix(self.slot as u64 ^ at) % 180;
        if let Some(ty) = progress.survey.take().and_then(|s| s.waiting) {
            // An untrained or temporarily refused ship is still owned.
            progress.ship = Some(Goal::ship(ty, 0., at, false));
            return Ok(Spares::Owned);
        }
        Ok(Spares::Clear)
    }
    pub(super) fn wait_for_survey(&mut self) -> bool {
        if self.paused_upgrade() {
            return false;
        }
        let delay = if self.w.desk.pressure.load(Relaxed) {
            6
        } else {
            2
        };
        let Some(when) =
            self.memory
                .work
                .progress
                .resume_shopping(self.c.session.station, now(), delay)
        else {
            return false;
        };
        self.memory.work.next_station = when;
        self.memory.work.next_fit = when;
        self.record
            .idle("Checking remaining hangars before buying a ship");
        true
    }
    async fn train_for_local_hull(&mut self, stock: &[Item], at: u64) -> Result<bool> {
        let settings = &self.w.settings;
        let chart = &self.w.chart;
        let cash = self.cash();
        let funds = self.available_cash(cash.min(self.c.sight.wallet.unwrap_or(cash)));
        if !settings.training
            || !self.rookie()
            || self.factory_before_school()
            || self.memory.work.progress.next_study > at
            || self.paused_upgrade()
            || self.w.desk.slow.load(Relaxed)
            || !(3328..=3331).any(|sk| {
                chart
                    .types
                    .get(&sk)
                    .is_some_and(|k| k.fair > 0. && k.fair <= funds * BOOK_FRACTION)
            })
        {
            return Ok(false);
        }
        let mut choices = self
            .exchange()
            .advertised(self.c.session.region, &MINING_FRIGATES, at);
        choices.extend(
            self.exchange()
                .advertised(self.c.session.region, &LIGHT_FRIGATES, at),
        );
        choices.sort_by(|a, b| a.1.total_cmp(&b.1));
        let Some((ty, price, sk, budget)) = choices.into_iter().find_map(|(ty, price)| {
            let (sk, room) =
                second_school(self.career, settings, &self.fit, chart, ty, price, funds)?;
            Some((ty, price, sk, room))
        }) else {
            return Ok(false);
        };
        if stock
            .iter()
            .any(|i| i.ty == sk && i.flag == 4 && i.packaged)
            || self.memory.trade.book_stations(sk).next().is_some()
            || self.memory.trade.awaiting(sk)
            || self.memory.trade.awaiting(ty)
        {
            return Ok(false);
        }
        // The regional summary is a hint. Verify another seller has an
        // attainable ship here before paying for its prerequisite.
        let book = self.w.fleet.exchange.live_book(self.c, ty).await?;
        let limit = book.max_payment(chart.types[&ty].fair, None).min(price);
        let Some(offer) = book.asks.iter().copied().find(|o| {
            o.price() <= limit
                && o.count(1) == 1
                && !self.memory.trade.has_order(o.id)
                && (o.station == self.c.session.station || settings.hauling)
                && self
                    .station(o.station)
                    .is_some_and(|d| d.system == o.system)
                && self.reachable(o.system, 14).is_some()
        }) else {
            return Ok(false);
        };
        if !self.can_outfit_at(offer).await? || self.paused_upgrade() {
            return Ok(false);
        }
        let current = inventory::wallet(self.c, self.record).await?;
        let Some((_, room)) = second_school(
            self.career,
            settings,
            &self.fit,
            chart,
            ty,
            price,
            self.available_cash(current),
        ) else {
            return Ok(false);
        };
        self.memory.work.progress.next_study = at + 300 + (self.slot % 91) as u64;
        if self.purchase(&[sk], 1, budget.min(room)).await?.is_some()
            || self.memory.work.equipment.pending.is_some()
        {
            self.memory.work.progress.ship = Some(Goal::ship(ty, price, at, false));
            self.memory.work.next_fit = 0;
            return Ok(true);
        }
        Ok(false)
    }
    fn visit_frigate_market(&mut self, types: &[i64], at: u64) -> bool {
        let s = &self.w.settings;
        if !s.cooperation
            || !s.hauling
            || !s.buys()
            || !self.ready_for_frigate()
            || self.memory.work.progress.next_shopping_trip > at
            || self.factory_before_school()
            || self.paused_upgrade()
            || self.w.desk.slow.load(Relaxed)
            || !self.memory.trade.free_to_refit(self.c.session.station)
        {
            return false;
        }
        let cash = self.cash().min(self.c.sight.wallet.unwrap_or(self.cash()));
        let mut options = Vec::new();
        for (region, ty, station, cents) in
            self.exchange().ship_leads(self.c.session.region, types, at)
        {
            let Some(k) = self.w.chart.types.get(&ty) else {
                continue;
            };
            let price = cents as f64 / 100.;
            if k.group != 25
                || price > self.upgrade_budget(cash, ty)
                || price > k.fair * 1.32
                || !self.replacement(ty)
                || self.memory.trade.awaiting(ty)
            {
                continue;
            }
            if let Some(d) = self.station(station)
                && self
                    .w
                    .chart
                    .systems
                    .get(&d.system)
                    .is_some_and(|sys| sys.region == region)
                && let Some(steps) = self.reachable(d.system, 12)
            {
                options.push((steps, cents, ty, station, region, d.system));
            }
        }
        options.sort_unstable();
        for (steps, cents, ty, station, region, system) in options {
            if self
                .exchange()
                .visit_ship(region, ty, station, cents, at, steps)
            {
                self.memory.trade.outfitter = Some(station);
                self.memory.work.progress.next_shopping_trip = at + 1800;
                self.memory.work.progress.inspect = Some(Inspection::new(station, ty));
                self.memory.work.progress.next_hull = 0;
                self.record.event(format!(
                    "Checking a {} offer in {}",
                    self.w.chart.name(ty),
                    self.w.chart.system_name(system)
                ));
                return true;
            }
        }
        false
    }
    pub(super) async fn progress_hull(&mut self, stock: &[Item]) -> Result<bool> {
        let at = now();
        self.memory.work.progress.next_hull = at + 360 + mix(self.slot as u64 ^ at) % 180;
        let here = self.c.session.station;
        let local = self.spare_upgrade(here, stock);
        if let Some((next, _)) = local {
            self.memory.work.progress.inspect = None;
            self.memory.work.progress.ship = Some(Goal::ship(next.ty, 0., at, false));
        }
        if let Some((next, true)) = local {
            // A failed activation can leave an assembled but empty ship.
            // Stage only one working school tool and remember its identity
            // before moving it, in case the connection drops.
            let tool = self.transferable_tool(next.ty).filter(|tool| {
                tool.loaded > 0
                    || !stock
                        .iter()
                        .any(|i| i.flag == 4 && i.ty == tool.ty && i.quantity > 0)
            });
            let trial = Trial {
                station: here,
                previous: self.fit.id,
                target: next.id,
                capacity: self.fit.capacity,
                ty: next.ty,
                tool: tool.map(|m| (m.id, m.ty)),
                until: at + 240,
                turns: 0,
                returns: 0,
                wait: 0,
            };
            self.memory.work.progress.survey = None;
            self.memory.work.progress.trial = Some(trial);
            self.memory.work.next_fit = 0;
            if let Some(tool) = tool {
                // Unload first. Verify the slot and the hangar receipt
                // before moving this specific gun to the new ship.
                if tool.loaded > 0 {
                    self.c
                        .inventory(
                            Container::Ship,
                            "RemoveChargeToHangar",
                            vec![
                                Tuple(vec![I(trial.previous), I(tool.flag), I(tool.charge)]),
                                Nil,
                            ],
                            vec![],
                        )
                        .await?;
                    self.refresh_fit().await?;
                    let after = Container::Hangar.list(self.c).await?;
                    if self.paused_upgrade()
                        || self.fit.id != trial.previous
                        || self.c.session.station != here
                        || !self
                            .fit
                            .guns
                            .iter()
                            .any(|m| m.id == tool.id && m.flag == tool.flag && m.loaded == 0)
                        || units(&after, tool.charge) < units(stock, tool.charge) + tool.loaded
                    {
                        return Ok(true);
                    }
                }
                Container::Hangar
                    .add(self.c, tool.id, self.fit.id, None)
                    .await?;
                self.refresh_fit().await?;
                let moved = Container::Hangar.list(self.c).await?;
                if self.paused_upgrade()
                    || self.c.session.station != here
                    || self.fit.id != trial.previous
                    || trial.loose_tool(&moved).is_none()
                {
                    return Ok(true);
                }
            }
            self.board(next, stock).await?;
            return Ok(true);
        }
        let recover = self
            .memory
            .work
            .progress
            .recover_due(&self.w.settings, &self.fit, at);
        if recover || self.memory.work.progress.shopping_here(here, at) {
            match self.check_spares().await? {
                Spares::Incomplete => return Ok(self.wait_for_survey()),
                Spares::Owned => {
                    self.memory.work.progress.inspect = None;
                    return Ok(false);
                }
                Spares::Clear => {}
            }
        }
        if local.is_some() {
            return Ok(false);
        }
        let settings = &self.w.settings;
        let chart = &self.w.chart;
        let cash = self.cash();
        let budget = first_ship_budget(
            self.memory
                .factory
                .discretionary(self.available_cash(cash), now()),
            self.ready_for_frigate(),
        );
        if budget <= 0. {
            return Ok(false);
        }
        let types: Vec<_> = MINING_FRIGATES
            .iter()
            .chain(&LIGHT_FRIGATES)
            .chain(&COMBAT_FRIGATES)
            .chain(&CARGO_FRIGATES)
            .chain(&chart.larger_hulls)
            .copied()
            .filter(|&ty| improvement(self.career, settings, &self.fit, chart, ty))
            .collect();
        let mut quotes = self
            .exchange()
            .advertised(self.c.session.region, &types, at);
        let visit = self
            .memory
            .work
            .progress
            .inspect
            .take()
            .filter(|i| i.station == here);
        if let Some(Inspection { ty, .. }) = visit
            && types.contains(&ty)
        {
            // A border crossing can beat the next regional summary. Check
            // the actual seller's book even when that summary is empty.
            let fresh = self.w.fleet.exchange.live_book(self.c, ty).await?;
            if let Some(order) = fresh.lowest(here)
                && order.usable()
                && !self.memory.trade.has_order(order.id)
            {
                quotes.retain(|&(kind, _)| kind != ty);
                quotes.push((ty, order.price()));
            }
        }
        quotes.retain(|&(ty, price)| {
            let base = chart.types[&ty].fair;
            (base <= 0. || price <= base * 1.32) && (settings.training || self.replacement(ty))
        });
        if quotes.is_empty() {
            if self.visit_frigate_market(&types, at) {
                return Ok(false);
            }
            return self.train_for_local_hull(stock, at).await;
        }
        quotes.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
        self.memory.work.progress.ship = quotes.first().map(|&(ty, price)| {
            Goal::ship(
                ty,
                price,
                at,
                chart.types[&ty].group == 25 && self.ready_for_frigate(),
            )
        });
        let affordable = quotes
            .into_iter()
            .filter(|&(ty, price)| price <= self.upgrade_budget(cash, ty) && self.replacement(ty))
            .map(|(ty, _)| ty)
            .collect::<Vec<_>>();
        if affordable.is_empty() {
            self.visit_frigate_market(&types, at);
            return Ok(false);
        }
        if !recover && visit.is_none() {
            match self.check_spares().await? {
                Spares::Incomplete => {
                    self.memory.work.progress.inspect = Some(Inspection::new(here, affordable[0]));
                    return Ok(self.wait_for_survey());
                }
                Spares::Owned => return Ok(false),
                Spares::Clear => {}
            }
        }
        if self.paused_upgrade() {
            return Ok(false);
        }
        let available = inventory::wallet(self.c, self.record).await?;
        if self.paused_upgrade() {
            return Ok(false);
        }
        let budget = budget.min(first_ship_budget(
            self.memory
                .factory
                .discretionary(self.available_cash(available), now()),
            self.ready_for_frigate(),
        ));
        let affordable = shortlist(affordable, &mut self.memory.work.progress.next_type);
        self.memory.work.progress.next_hull = at + RETRY;
        let bought = self.purchase(&affordable, 1, budget).await?;
        if bought.is_some() || self.memory.work.equipment.pending.is_some() {
            self.memory.work.next_fit = 0;
            return Ok(true);
        }
        if let Some(i) = visit {
            self.record.event(format!(
                "No usable {} offer after the price and fitting check",
                self.w.chart.name(i.ty)
            ));
        }
        self.visit_frigate_market(&types, at);
        Ok(false)
    }
    pub(super) async fn finish_trial(&mut self, stock: &[Item], trial: Trial) -> Result<bool> {
        if self.paused_upgrade() {
            return Ok(true);
        }
        if !trial.aboard(self.c.session.station, &self.fit) {
            self.memory.work.progress.trial = None;
            if self.c.session.station != trial.station || self.fit.id != trial.previous {
                return Ok(false);
            }
            // The previous ship is still active, including after a lost
            // reply to a return. Check the exact loose tool before another
            // trip. An assembled split may have a different ID to the stack.
            let at = now();
            self.memory.work.equipment.defer(trial.target, at);
            self.memory.work.progress.next_hull = at + RETRY;
            self.memory.work.progress.recover_after = 0;
            self.memory.work.next_fit = 0;
            if let Some(tool) = trial.loose_tool(stock)
                && (spare_tool(&[tool], &self.fit, &self.w.chart, &self.w.settings).is_some()
                    || ammo(tool.ty).is_some()
                        && mission_fit::free_gun_slot(&self.fit, &self.w.chart))
                && self
                    .memory
                    .work
                    .equipment
                    .incompatible
                    .get(&tool.ty)
                    .is_none_or(|&t| t <= at)
            {
                self.install(tool).await?;
            }
            return Ok(true);
        }
        if useful(self.career, &self.w.settings, &self.fit, trial.capacity) {
            self.memory.work.progress = Progress::default();
            self.record
                .event(format!("Upgraded to {}", self.w.chart.name(self.fit.ty)));
            return Ok(false);
        }
        let at = now();
        if trial.wait > at {
            self.memory.work.next_station = trial.wait;
            return Ok(true);
        }
        if trial.continues(at) {
            self.memory.work.next_fit = 0;
            if self.memory.work.buy_after > at && self.memory.work.equipment.pending.is_none() {
                let wait = self.memory.work.buy_after.min(trial.until);
                self.memory.work.progress.trial = Some(Trial { wait, ..trial });
                self.memory.work.next_station = wait;
                return Ok(true);
            }
            self.memory.work.progress.trial = Some(Trial {
                turns: trial.turns + 1,
                ..trial
            });
            if self.outfit_current(stock).await?
                || self.paused_upgrade()
                || useful(self.career, &self.w.settings, &self.fit, trial.capacity)
            {
                return Ok(true);
            }
        }
        self.memory.work.progress.next_hull = at + RETRY;
        let Some((next, &previous)) = trial.retry(at).zip(
            stock
                .iter()
                .find(|i| i.id == trial.previous && i.flag == 4 && !i.packaged),
        ) else {
            self.memory.work.progress.trial = None;
            self.record
                .event("Previous ship unavailable · resuming normal fitting");
            self.memory.work.next_fit = 0;
            return Ok(false);
        };
        // Record every attempt before sending it. A lost reply must not
        // restart a tight loop of boarding calls after a reconnect.
        self.memory.work.progress.trial = Some(next);
        self.memory.work.next_station = next.wait;
        if self.board(previous, stock).await? {
            // Observe the hangar again before restoring the school tool.
            self.record
                .event("Returned to previous ship while waiting for a suitable outfit");
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Kind;

    fn ship(group: i64, capacity: f64) -> Kind {
        Kind {
            group,
            category: 6,
            market: true,
            capacity,
            ..Default::default()
        }
    }
    fn rookie() -> (Catalog, Fit) {
        let mut chart = Catalog::default();
        chart.types.extend([
            (601, ship(237, 100.)),
            (672, ship(31, 10.)),
            (582, ship(25, 120.)),
            (591, ship(25, 119.)),
            (648, ship(28, 3_000.)),
            (16240, ship(420, 400.)),
        ]);
        let fit = Fit {
            id: 10,
            ty: 601,
            capacity: 100.,
            ..Default::default()
        };
        (chart, fit)
    }

    #[test]
    fn promotion_needs_a_real_career_gain_and_explicit_activity_switches() {
        let (chart, mut fit) = rookie();
        let mut s = Settings::default();
        let eligible = |c, s: &Settings, f: &Fit, ty| improvement(c, s, f, &chart, ty);
        assert!(!eligible(Career::Hauler, &s, &fit, 672));
        assert!(!eligible(Career::Hauler, &s, &fit, 591));
        assert!(eligible(Career::Hauler, &s, &fit, 582));
        assert!(!eligible(Career::Miner, &s, &fit, 648));
        assert!(!eligible(Career::Student, &s, &fit, 582));
        fit.ty = 582;
        fit.capacity = 120.;
        assert!(!eligible(Career::Miner, &s, &fit, 591));
        assert!(eligible(Career::Trader, &s, &fit, 648));
        assert!(eligible(Career::Salvager, &s, &fit, 16240));
        assert!(!eligible(Career::Trader, &s, &fit, 16240));
        s.hauling = false;
        assert!(!eligible(Career::Trader, &s, &fit, 648));
        s.buying = false;
        assert!(!eligible(Career::Salvager, &s, &fit, 16240));
        s.buying = true;
        s.trading = false;
        assert!(!eligible(Career::Salvager, &s, &fit, 16240));
    }

    #[test]
    fn only_working_combat_paths_unlock_larger_hulls() {
        let (mut map, mut fit) = rookie();
        for (id, group) in [(620, 26), (16227, 419), (640, 27)] {
            map.types.insert(
                id,
                Kind {
                    turrets: 4,
                    ..ship(group, 400.)
                },
            );
        }
        let mut s = Settings::default();
        let ok = |fit: &Fit, s: &Settings, ty| improvement(Career::Hunter, s, fit, &map, ty);
        assert!(!ok(&fit, &s, 640));
        fit.ty = 582;
        assert!(ok(&fit, &s, 620));
        assert!(!ok(&fit, &s, 640));
        fit.ty = 620;
        assert!(ok(&fit, &s, 16227));
        assert!(!ok(&fit, &s, 16240));
        fit.ty = 16227;
        assert!(ok(&fit, &s, 640));
        s.security_missions = false;
        assert!(!ok(&fit, &s, 640));
    }

    #[test]
    fn a_second_frigate_school_requires_a_useful_ship_and_two_affordable_purchases() {
        let (mut chart, mut fit) = rookie();
        let mut s = Settings::default();
        let mut burst = ship(25, 160.);
        burst.fair = 35_500.;
        burst.requirements = vec![(3329, 1), (3327, 1)];
        chart.types.insert(599, burst);
        chart.types.insert(
            3329,
            Kind {
                category: 16,
                market: true,
                fair: 40_000.,
                requirements: vec![(3327, 2)],
                ..Default::default()
            },
        );
        fit.skills.insert(3330, 2);
        fit.skills.insert(3327, 1);
        let target = |s: &Settings, fit: &Fit, price, cash| {
            second_school(Career::Miner, s, fit, &chart, 599, price, cash)
        };
        assert_eq!(target(&s, &fit, 35_500., 170_000.), None);
        fit.skills.insert(3327, 2);
        let (book, budget) = target(&s, &fit, 35_500., 170_000.).unwrap();
        assert_eq!(book, 3329);
        assert!((43_000.0..=170_000. * BOOK_FRACTION).contains(&budget));
        assert!(hull_budget(170_000. - budget) >= 35_500.);
        for (price, cash) in [
            (35_500., 100_000.),
            (39_000., 170_000.),
            (0., 170_000.),
            (f64::NAN, 170_000.),
        ] {
            assert_eq!(target(&s, &fit, price, cash), None);
        }
        assert!(!improvement(Career::Miner, &s, &fit, &chart, 599));
        s.training = false;
        assert_eq!(target(&s, &fit, 35_500., 170_000.), None);
        s.training = true;
        s.buying = false;
        assert_eq!(target(&s, &fit, 35_500., 170_000.), None);
        s.buying = true;
        fit.skills.insert(3328, 1);
        assert_eq!(target(&s, &fit, 35_500., 170_000.), None);
        fit.skills.remove(&3328);
        fit.skills.insert(3329, 0);
        assert_eq!(target(&s, &fit, 35_500., 170_000.), None);
        assert!(!boardable(&fit, &chart, true, 599));
        fit.skills.insert(3329, 1);
        assert!(boardable(&fit, &chart, true, 599));
    }

    #[test]
    fn an_unreachable_low_offer_cannot_hide_every_later_hull() {
        let mut cursor = 0;
        let available = vec![582, 591, 592, 599, 648];
        assert_eq!(shortlist(available.clone(), &mut cursor), [582, 591, 592]);
        assert_eq!(shortlist(available, &mut cursor), [599, 648, 582]);
        assert_eq!(shortlist(vec![591], &mut cursor), [591]);
        assert_eq!(cursor, 0);
        let mut offers = Vec::new();
        for (station, hops, price) in [(1, 7, 80), (2, 2, 90), (3, 3, 70), (4, 0, 95), (4, 0, 92)] {
            let order = book::Order {
                station,
                cents: price,
                ..Default::default()
            };
            offer(&mut offers, ((hops != 0, hops, price), order, 1));
        }
        assert_eq!(
            offers
                .iter()
                .map(|(_, order, _)| (order.station, order.cents))
                .collect::<Vec<_>>(),
            [(4, 92), (2, 90), (3, 70)]
        );
    }

    #[test]
    fn an_owned_hull_can_need_training_or_a_retry_without_needing_another_purchase() {
        let (mut chart, mut fit) = rookie();
        let s = Settings::default();
        chart
            .types
            .get_mut(&582)
            .unwrap()
            .requirements
            .push((3330, 2));
        let personal = Item {
            id: 11,
            ty: 582,
            flag: 4,
            quantity: 1,
            packaged: false,
        };
        let stored = [
            personal,
            Item {
                id: 13,
                flag: 5,
                ..personal
            },
        ];
        let mut plan = Equipment::default();
        let lookup = |fit: &Fit, p: &Equipment, at| {
            promoted_asset(
                Career::Hauler,
                &s,
                fit,
                &chart,
                &stored,
                |id| p.available(id, at),
                |_| false,
            )
            .map(|(i, ready)| (i.id, ready))
        };
        // Do not make every pilot train every racial frigate.
        assert_eq!(lookup(&fit, &plan, 100), None);
        fit.skills.insert(3330, 1);
        assert_eq!(lookup(&fit, &plan, 100), Some((11, false)));
        fit.skills.insert(3330, 2);
        assert_eq!(lookup(&fit, &plan, 100), Some((11, true)));
        plan.defer(11, 100);
        assert_eq!(lookup(&fit, &plan, 110), Some((11, false)));
        assert_eq!(lookup(&fit, &plan, 1000), Some((11, true)));
    }

    #[test]
    fn a_restarted_builder_checks_owned_ships_without_market_supply_or_cash() {
        let (_, mut fit) = rookie();
        let mut s = Settings::default();
        let mut p = Progress::default();
        assert!(!p.recover_due(&s, &fit, 100));
        fit.skills.insert(3380, 1);
        assert!(p.recover_due(&s, &fit, 100));
        p.recover_after = 1000;
        assert!(!p.recover_due(&s, &fit, 999));
        assert!(p.recover_due(&s, &fit, 1000));
        s.manufacturing = false;
        assert!(!p.recover_due(&s, &fit, 1000));
        p.survey = Some(Survey {
            region: 1,
            ship: fit.id,
            remaining: vec![22],
            waiting: Some(582),
        });
        assert!(p.recover_due(&s, &fit, 999));
        s.hauling = false;
        assert!(!p.recover_due(&s, &fit, 1000));
    }

    #[test]
    fn a_consigned_or_refused_hull_cannot_hide_a_ready_personal_upgrade() {
        let (chart, fit) = rookie();
        let settings = Settings::default();
        let item = Item {
            id: 11,
            ty: 582,
            flag: 4,
            quantity: 1,
            packaged: true,
        };
        let personal = Item { id: 12, ..item };
        let assembled = Item {
            id: 13,
            packaged: false,
            ..item
        };
        let pick = |station, deferred| {
            promoted_asset(
                Career::Hauler,
                &settings,
                &fit,
                &chart,
                &[item, personal, assembled],
                |id| id != deferred,
                |i| station == 22 && i.id == item.id,
            )
            .map(|(i, ready)| (i.id, ready))
        };
        assert_eq!(pick(22, 0), Some((13, true)));
        assert_eq!(pick(22, 13), Some((12, true)));
        assert_eq!(pick(23, 13), Some((11, true)));
    }

    #[test]
    fn study_respects_group_opt_in_and_real_catalog_prerequisites() {
        let (mut chart, mut fit) = rookie();
        for ty in [3327, 3340, 3363, 3364, 3365, 3731] {
            chart.types.insert(
                ty,
                Kind {
                    category: 16,
                    ..Default::default()
                },
            );
        }
        for (ty, req) in [
            (648, 3340),
            (3340, 3327),
            (3731, 3365),
            (3365, 3364),
            (3364, 3363),
        ] {
            chart
                .types
                .get_mut(&ty)
                .unwrap()
                .requirements
                .push((req, 3));
        }
        let mut s = Settings::default();
        assert!(!leadership(&s, Career::Miner, &fit, 5_000.));
        assert!(leadership(&s, Career::Trader, &fit, 5_000.));
        assert!(leadership(&s, Career::Miner, &fit, FOUNDER_RESERVE / 10.));
        let next = goals(Career::Trader, &fit, &chart, true, Some(648));
        assert_eq!(next.first(), Some(&3363));
        assert!(next.contains(&3340) && next.contains(&3327));
        assert!(next.contains(&3364) && next.contains(&3365) && next.contains(&3731));
        assert!(!fit.meets(3340, &chart));
        fit.skills.insert(3327, 3);
        assert!(fit.meets(3340, &chart));
        s.corporations = false;
        fit.skills.insert(3363, 1);
        assert!(!leadership(&s, Career::Trader, &fit, FOUNDER_RESERVE));
        assert_eq!(
            goals(Career::Trader, &fit, &chart, false, Some(648)),
            [3340]
        );
    }

    #[test]
    fn realistic_goals_preserve_wallet_thresholds_then_release_the_reserve() {
        assert_eq!(hull_budget(5_000.), 0.);
        assert_eq!(hull_budget(f64::INFINITY), 0.);
        assert_eq!(hull_budget(35_000.), 19_500.);
        let mut p = Progress {
            ship: Some(Goal::ship(582, 19_500., 100, false)),
            ..Default::default()
        };
        assert_eq!(p.trading_cash(5_000., false, 100), 5_000.);
        assert_eq!(p.trading_cash(19_800., false, 100), 10_800.);
        assert_eq!(p.trading_cash(35_500., false, 100), 500.);
        assert_eq!(p.trading_cash(35_500., false, 1_000), 35_500.);
        p.delivered_hull();
        assert_eq!(p.trading_cash(35_500., false, 101), 35_500.);
        assert_eq!(p.trading_cash(FOUNDER_RESERVE + 5_000., true, 101), 5_000.);
        let (saving, books) = study_plan(&[(3363, 28_000.), (3340, 4_000.)], 10_000., 100);
        assert_eq!(books, [3340]);
        p.book = saving;
        assert!((p.trading_cash(101_000., false, 101) - 1_000.).abs() < 0.01);
        assert_eq!(p.trading_cash(101_000., false, 1_000), 101_000.);
    }

    #[test]
    fn a_long_trip_and_multiple_survey_pages_have_one_bounded_station_wait() {
        let mut p = Progress {
            inspect: Some(Inspection::new(41, 599)),
            ..Default::default()
        };
        assert!(!p.shopping_here(40, 100));
        assert!(p.shopping_here(41, 900));
        assert_eq!(p.resume_shopping(41, 900, 6), Some(906));
        assert!(p.delayed_refit(905));
        assert!(!p.delayed_refit(906));
        assert_eq!(p.next_hull, 906);
        assert_eq!(p.resume_shopping(41, 906, 2), Some(908));
        assert_eq!(p.resume_shopping(41, 1018, 6), Some(1020));
        assert_eq!(p.resume_shopping(41, 1020, 6), None);
        assert!(p.inspect.is_none());
        p.inspect = Some(Inspection::new(42, 591));
        assert!(p.shopping_here(42, 1030));
        p.delivered_hull();
        assert!(!p.shopping_here(42, 1031));
        assert_eq!(p.next_hull, 0);
    }

    #[test]
    fn a_looter_can_refit_a_spare_gun_before_learning_salvaging() {
        let (mut chart, mut fit) = rookie();
        fit.ty = 599;
        fit.skills.insert(3302, 1);
        chart.types.insert(
            25861,
            Kind {
                requirements: vec![(25863, 1)],
                ..Default::default()
            },
        );
        chart.types.insert(
            484,
            Kind {
                requirements: vec![(3302, 1)],
                attack: Some("projectileFired"),
                ..Default::default()
            },
        );
        let mut s = Settings {
            looting: true,
            ratting: true,
            salvage: true,
            ..Default::default()
        };
        let gun = Item {
            id: 77,
            flag: 4,
            ty: 484,
            quantity: 1,
            packaged: true,
        };
        let stock = [
            gun,
            Item {
                ty: 178,
                id: 78,
                quantity: 100,
                ..gun
            },
        ];
        assert_eq!(
            essential_tool(Career::Salvager, &s, &chart, &fit),
            Some(484)
        );
        assert_eq!(
            essentials(Career::Salvager, &s, &chart, &fit, &stock),
            Some(vec![])
        );
        assert_eq!(
            essentials(Career::Salvager, &s, &chart, &fit, &[gun]),
            Some(vec![(185, 150)])
        );
        s.looting = false;
        assert!(essential_tool(Career::Salvager, &s, &chart, &fit).is_none());
        s.looting = true;
        s.ratting = false;
        assert!(essential_tool(Career::Salvager, &s, &chart, &fit).is_none());
        fit.skills.insert(25863, 1);
        assert_eq!(
            essential_tool(Career::Salvager, &s, &chart, &fit),
            Some(25861)
        );
    }

    #[test]
    fn only_an_affordable_outfit_at_the_ship_station_can_support_a_bare_hull() {
        let (mut chart, mut fit) = rookie();
        let s = Settings::default();
        fit.ty = 582;
        assert!(essentials(Career::Miner, &s, &chart, &fit, &[]).is_none());
        chart.types.insert(
            483,
            Kind {
                category: 7,
                market: true,
                ..Default::default()
            },
        );
        assert_eq!(
            essentials(Career::Miner, &s, &chart, &fit, &[]).unwrap(),
            [(483, 1)]
        );
        let own = Item {
            id: 731,
            ty: 483,
            flag: 4,
            quantity: 1,
            packaged: true,
        };
        assert!(
            essentials(Career::Miner, &s, &chart, &fit, &[own])
                .unwrap()
                .is_empty()
        );
        assert!(
            essentials(Career::Hauler, &s, &chart, &fit, &[])
                .unwrap()
                .is_empty()
        );
        let market = book::Book {
            asks: vec![book::Order {
                ty: 483,
                station: 10,
                id: 43,
                quantity: 1,
                min: 1,
                cents: 250_000,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            affordable_supply(&market, 10, 2_500., 1, 5_000., |_| false),
            Some(2_500.)
        );
        assert_eq!(
            affordable_supply(&market, 11, 2_500., 1, 5_000., |_| false),
            None
        );
        assert_eq!(
            affordable_supply(&market, 10, 2_500., 1, 4_000., |_| false),
            None
        );
        assert_eq!(
            affordable_supply(&market, 10, 2_000., 1, 5_000., |_| false),
            None
        );
        assert_eq!(
            affordable_supply(&market, 10, 2_500., 1, 5_000., |id| id == 43),
            None
        );
    }

    #[test]
    fn a_working_first_ship_preserves_repair_cash_and_small_income_trades() {
        let price = 33_419.82;
        assert_eq!(Goal::ship(599, price, 100, true).target, 38_419.82);
        assert!(first_ship_budget(38_419.81, true) < price);
        assert!(first_ship_budget(38_419.82, true) >= price);
        assert!(first_ship_budget(38_419.82, false) < price);
        assert_eq!(first_ship_budget(4_999., true), 0.);
        assert_eq!(first_ship_budget(f64::NAN, true), 0.);
        assert_eq!(optional_cash(15_000., true), 0.);
        assert_eq!(working_cash(15_000., true), FIRST_SAVINGS);
        assert_eq!(working_cash(38_420., true), 0.);
        assert_eq!(optional_cash(75_000., true), 20_000.);
        assert_eq!(working_cash(15_000., false), 15_000.);
    }

    #[test]
    fn a_transfer_uses_one_working_school_tool_and_never_a_paid_upgrade() {
        let mut fit = Fit {
            ty: 601,
            ..Default::default()
        };
        let mut s = Settings::default();
        let tool = Module {
            id: 19,
            ty: 3651,
            online: true,
            ..Default::default()
        };
        fit.miner = Some(tool);
        assert_eq!(school_tool(Career::Miner, &s, &fit).unwrap().id, 19);
        s.mining = false;
        assert!(school_tool(Career::Miner, &s, &fit).is_none());
        s.mining = true;
        fit.miner = Some(Module { ty: 483, ..tool });
        assert!(school_tool(Career::Miner, &s, &fit).is_none());
        fit.turret = Some(Module { ty: 3634, ..tool });
        assert!(school_tool(Career::Hunter, &s, &fit).is_none());
        fit.turret = Some(Module {
            ty: 3634,
            effect: Some("targetAttack"),
            ..tool
        });
        assert!(school_tool(Career::Hunter, &s, &fit).is_some());
        assert!(school_tool(Career::Salvager, &s, &fit).is_some());
        assert!(useful(Career::Salvager, &s, &fit, 0.));
        s.looting = false;
        assert!(school_tool(Career::Salvager, &s, &fit).is_none());
        assert!(!useful(Career::Salvager, &s, &fit, 0.));
        s.looting = true;
        s.ratting = false;
        assert!(!useful(Career::Salvager, &s, &fit, 0.));
        s.ratting = true;
        fit.turret.as_mut().unwrap().online = false;
        assert!(!useful(Career::Salvager, &s, &fit, 0.));
        fit.turret.as_mut().unwrap().online = true;
        fit.ty = 582;
        assert!(school_tool(Career::Hunter, &s, &fit).is_none());
    }
    #[test]
    fn a_split_upgrade_and_its_loose_school_tool_keep_their_exact_ids() {
        let (_, mut fit) = rookie();
        let stack = Item {
            id: 11,
            ty: 582,
            flag: 4,
            quantity: 2,
            packaged: true,
        };
        let tool = Item {
            id: 19,
            ty: 3651,
            flag: 4,
            quantity: 1,
            packaged: false,
        };
        let mut trial = Trial {
            station: 9,
            previous: fit.id,
            target: stack.id,
            capacity: fit.capacity,
            ty: stack.ty,
            tool: Some((tool.id, tool.ty)),
            turns: 0,
            returns: 0,
            wait: 0,
            until: 240,
        };
        trial.assembled(fit.id, stack, 21);
        assert!(!trial.aboard(9, &fit));
        assert!(trial.loose_tool(&[Item { id: 20, ..tool }]).is_none());
        assert!(trial.loose_tool(&[Item { flag: 5, ..tool }]).is_none());
        assert_eq!(trial.loose_tool(&[stack, tool]).unwrap().id, 19);
        fit.ty = stack.ty;
        fit.id = 22;
        assert!(!trial.aboard(9, &fit));
        fit.id = 21;
        assert!(trial.aboard(9, &fit));
    }

    #[test]
    fn a_trial_confirms_the_role_or_allows_only_two_returns_even_on_lost_replies() {
        let (_, mut fit) = rookie();
        let s = Settings::default();
        let trial = Trial {
            station: 9,
            previous: fit.id,
            target: 21,
            capacity: fit.capacity,
            ty: 582,
            tool: None,
            turns: 0,
            returns: 0,
            wait: 0,
            until: 240,
        };
        assert!(!trial.aboard(9, &fit));
        fit.id = 21;
        fit.ty = 582;
        fit.capacity = 120.;
        assert!(trial.aboard(9, &fit));
        assert!(!trial.aboard(10, &fit));
        assert!(useful(Career::Hauler, &s, &fit, trial.capacity));
        assert!(!useful(Career::Miner, &s, &fit, trial.capacity));
        fit.miner = Some(Module {
            ty: 483,
            online: true,
            ..Default::default()
        });
        assert!(useful(Career::Miner, &s, &fit, trial.capacity));
        fit.damaged = true;
        assert!(!useful(Career::Miner, &s, &fit, trial.capacity));
        assert!(!trial.continues(240));
        assert!(!Trial { turns: 6, ..trial }.continues(40));
        let retry = trial.retry(40).unwrap();
        assert!(!retry.continues(41));
        assert_eq!(retry.wait, 55);
        assert!(retry.retry(55).unwrap().retry(70).is_none());
    }
}

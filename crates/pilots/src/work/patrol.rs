//! Local cooperation between ordinary pilots. A sighting is useful only
//! while both pilots are present. No party receives inventory or loot rights
//! from this coordination.
use super::*;
use crate::{identity::mix, settings::Settings};
use std::{collections::HashMap, sync::Mutex};

// The same safety stake is used when planning a patrol and protecting its
// savings from speculative orders. Recovery gear and earned cargo are separate.
pub(super) const ROOKIE_STAKE: f64 = 22_500.;
const SKIRMISH_STAKE: f64 = 25_000.;
const WATCH_STAKE: f64 = 10_000.;
// A first payout or sale and twice the starting wallet can cover a short
// watch. This doesn't relax the price, equipment or partner checks on raids.
fn earned_watch(s: &Settings, rookie: bool, cash: f64, paid: bool) -> bool {
    rookie
        && paid
        && s.pvp
        && (s.null_sec || s.low_sec && s.piracy)
        && (WATCH_STAKE..=SKIRMISH_STAKE).contains(&cash)
}
pub(super) fn patrol_stake(s: &Settings, scanner: bool, lookout: bool) -> f64 {
    if !lookout && (s.low_sec || s.null_sec) && !(scanner && s.piracy && s.ambushes) {
        SKIRMISH_STAKE + 500.
    } else {
        ROOKIE_STAKE
    }
}
pub(crate) fn prefer_lower_security(s: &Settings, scanner: bool) -> bool {
    (s.low_sec || s.null_sec)
        && !(scanner && s.ambushes && s.piracy && s.cooperation && s.looting && s.high_sec_raids)
}

#[derive(Clone, Copy)]
struct Lookout {
    character: i64,
    system: i64,
    available: u64,
    room: f64,
}
#[derive(Clone, Copy)]
struct Signal {
    character: i64,
    system: i64,
    until: u64,
}
#[derive(Clone, Copy)]
struct Lead {
    mark: i64,
    ship: i64,
    system: i64,
    expires: u64,
    actor: i64,
}
#[derive(Default)]
pub struct Teams {
    lookouts: Mutex<HashMap<usize, Lookout>>,
    signals: Mutex<HashMap<usize, Signal>>,
    leads: Mutex<HashMap<usize, Lead>>,
    posts: Mutex<HashMap<(usize, i64), (u64, Destination)>>,
}
impl Teams {
    fn meet(&self, wing: usize, region: i64, proposed: Destination, at: u64) -> Destination {
        let mut posts = self.posts.lock().unwrap();
        if posts.len() > 512 {
            posts.retain(|_, (end, _)| *end > at);
        }
        let entry = posts.entry((wing, region)).or_insert((at + 720, proposed));
        if entry.0 <= at {
            *entry = (at + 720, proposed);
        }
        entry.1
    }
}
#[derive(Default)]
pub struct Watch {
    short: bool,
    end: Option<u64>,
    scanning: Option<(i64, u64)>,
    pending: Option<(i64, u64)>,
    missed: HashMap<i64, u64>,
    next_choice: u64,
    hold: Option<(u64, f64)>,
}
impl Watch {
    fn until(&mut self, since: u64, slot: usize, short: bool) -> u64 {
        // Earnings can arrive while a scout is away. They must never turn
        // a short watch into a long one or enable a raid during the trip.
        self.short |= short;
        let duration = if self.short {
            90 + mix(slot as u64) % 90
        } else {
            300 + mix(slot as u64) % 420
        };
        let end = since.saturating_add(duration);
        self.end = Some(end);
        end
    }
}
fn ambush_allowed(s: &Settings, security: i32, known: bool) -> bool {
    s.pvp
        && s.piracy
        && s.ambushes
        && (s.attack_players || known)
        && match security {
            5.. => s.high_sec && s.high_sec_raids,
            1..=4 => s.low_sec,
            _ => s.null_sec,
        }
}
// Recognising a roster pilot only identifies who is protected by the
// human-player switch. It never grants a right to attack in low security.
fn skirmish_allowed(s: &Settings, security: i32, known: bool) -> bool {
    s.pvp
        && (s.attack_players || known)
        && match security {
            5.. => false,
            1..=4 => s.low_sec && s.piracy,
            _ => s.null_sec,
        }
}
// A short patrol needs a legal skirmish destination even if a wingmate
// has already selected a different post. Contact checks still apply there.
pub(crate) fn watch_space(s: &Settings, security: i32, short: bool, lower: bool) -> bool {
    if short {
        return skirmish_allowed(s, security, true);
    }
    security < 5
        || !lower
            && (!s.gate_camps && !s.station_camps || s.high_sec_raids && s.ambushes && s.piracy)
}
fn worth_risking(value: f64, cost: f64, security: i32, collector: bool, roll: u64) -> bool {
    if !(value.is_finite() && cost.is_finite() && cost > 0.) {
        return false;
    }
    // Only some stacks survive a loss, the collector's hold is finite, and
    // the group can lose a ship. A valuable cargo is no guarantee of a fight.
    let likely = value * if collector { 0.38 } else { 0.19 };
    let minimum = cost * if security >= 5 { 1.65 } else { 0.85 };
    if likely <= minimum || security >= 5 && !collector {
        return false;
    }
    let chance = (0.14 + (likely / minimum).ln() * 0.21).clamp(0.14, 0.72);
    ((roll % 1000) as f64) < chance * 1000.
}
impl Pilot<'_> {
    pub(crate) fn short_watch(&self) -> bool {
        earned_watch(
            &self.w.settings,
            self.rookie(),
            self.cash(),
            self.earned_income(),
        )
    }
    pub(crate) fn short_watch_due(&self) -> bool {
        self.short_watch() && self.memory.work.next_watch <= now()
    }
    // Keep the larger reserve for high-security operations and recovery
    // duty. Even a solvent novice is cautious on a normal hunting trip.
    pub(super) fn patrol_ready(&self) -> bool {
        now() >= self.memory.work.watch_loss_until
            && (!self.cautious_rookie()
                || self.duty() == Career::Scout && self.security() < 5 && self.short_watch())
    }
    pub(crate) fn pursue_from_post(&self, post: Destination) -> bool {
        if self.duty() != Career::Scout
            || self.memory.work.since == 0
            || self.c.session.system != post.system
            || self.memory.work.target == 0
            || self.record.interrupted()
            || self.memory.end_shift
        {
            return false;
        }
        let (origin, distance) = match post.place {
            Place::Perimeter(id) | Place::Gate(id) => (id, 24_000.),
            Place::Belt(id) => (id, 90_000.),
            Place::Station(_) | Place::Mission(_) => return false,
        };
        self.range(origin).is_some_and(|d| d <= distance)
            && self.still_authorized(self.memory.work.target)
    }
    pub fn wing(&self) -> usize {
        (self.slot - 1) / 24
    }
    fn security(&self) -> i32 {
        self.system().map_or(10, |s| s.security)
    }
    fn candidate(&self, c: &Contact) -> bool {
        let s = &self.w.settings;
        if !s.pvp
            || self.c.session.character == c.character
            || c.ty == 670
            || c.hidden
            || c.warping
            || !crucysian_domain::ids::is_player_character(c.character)
            || !self.system().is_some_and(|sys| sys.allowed(s))
        {
            return false;
        }
        if c.corp == self.c.session.corp && crucysian_domain::ids::is_player_corporation(c.corp) {
            return false;
        }
        if c.alliance > 0 && c.alliance == self.c.session.alliance {
            return false;
        }
        // Character to slot is indexed at login. Looking up a visible pilot
        // must not walk every session for every ship on the grid.
        if !s.attack_players || s.cooperation {
            match self.w.fleet.known.lock().unwrap().get(&c.character) {
                Some(&slot) if s.cooperation && (slot - 1) / 24 == self.wing() => return false,
                None if !s.attack_players => return false,
                _ => {}
            }
        }
        true
    }
    pub fn watch_post(&self, proposed: Destination) -> Destination {
        if !self.w.settings.cooperation || self.short_watch() {
            return proposed;
        }
        let post = self
            .w
            .fleet
            .patrols
            .meet(self.wing(), self.c.session.region, proposed, now());
        let s = &self.w.settings;
        if matches!(post.place, Place::Belt(id) if !self.memory.work.can_visit_belt(id, true, now()))
            || self.w.chart.systems.get(&post.system).is_none_or(|sys| {
            !sys.allowed(s) || !watch_space(s, sys.security, self.short_watch(), false)
        }) {
            return proposed;
        }
        if post.system == proposed.system || self.reachable(post.system, 16).is_some() {
            post
        } else {
            proposed
        }
    }
    pub(super) fn lookout(&self) -> bool {
        let s = &self.w.settings;
        s.cooperation && s.looting && s.ambushes && s.piracy && (self.slot - 1) % 24 >= 12
    }
    /// Reserve a collector only for a real signal from the local scanner
    /// pilot or an outstanding recovery at this post. An empty wing still
    /// gets to patrol. The pilot must also be able to see the sender.
    pub(super) fn recovery_needed(&self, at: u64) -> bool {
        if !self.lookout() || self.cautious_rookie() {
            return false;
        }
        let teams = &self.w.fleet.patrols;
        let wing = self.wing();
        let here = self.c.session.system;
        if teams.leads.lock().unwrap().get(&wing).is_some_and(|l| {
            l.system == here && at < l.expires && l.actor != self.c.session.character
        }) {
            return true;
        }
        let Some(signal) = teams.signals.lock().unwrap().get(&wing).copied() else {
            return false;
        };
        signal.system == here
            && at < signal.until
            && signal.character != self.c.session.character
            && self
                .c
                .sight
                .contacts
                .values()
                .any(|c| c.character == signal.character && !c.hidden && !c.warping && c.ty != 670)
    }
    pub(super) fn patrol_savings(&self) -> f64 {
        let s = &self.w.settings;
        if self.career != Career::Scout || !s.pvp || !self.rookie() {
            return 0.;
        }
        // A scout dependent on trade for income must retain its working
        // capital. Never strand it without a way to earn the safety stake.
        if !(s.ratting && self.fit.ready_turret().is_some()
            || s.mining && s.sells() && self.fit.miner.is_some())
        {
            return 0.;
        }
        patrol_stake(s, self.fit.scanner.is_some(), self.lookout())
    }
    fn collector_room(&self) -> Option<f64> {
        if !self.w.settings.cooperation || !self.w.settings.looting {
            return None;
        }
        let l = self
            .w
            .fleet
            .patrols
            .lookouts
            .lock()
            .unwrap()
            .get(&self.wing())
            .copied()?;
        (l.system == self.c.session.system
            && l.available >= now()
            && l.character != self.c.session.character
            && l.room > 0.
            && self
                .c
                .sight
                .contacts
                .values()
                .any(|c| c.character == l.character && !c.hidden && c.ty != 670 && !c.warping))
        .then_some(l.room)
    }
    async fn free_hold(&mut self) -> Result<f64> {
        let version = self.c.sight.inventory_change;
        if let Some((old, room)) = self.memory.work.watch.hold
            && old == version
        {
            return Ok(room);
        }
        let cargo = Container::Ship.list(self.c).await?;
        let room = (self.fit.capacity - used(&cargo, &self.w.chart)).max(0.);
        self.memory.work.watch.hold = Some((version, room));
        Ok(room)
    }
    async fn value_cargo(&mut self, items: &[(i64, i64)], mut space: f64) -> Result<f64> {
        let mut value = 0.;
        let mut available = items
            .iter()
            .filter_map(|&(ty, qty)| {
                let k = self.w.chart.types.get(&ty)?;
                (qty > 0 && k.market && !k.civilian() && k.volume > 0. && k.fair > 0.)
                    .then_some((ty, qty, k.volume, k.fair))
            })
            .collect::<Vec<_>>();
        available.sort_by(|a, b| (b.3 / b.2).total_cmp(&(a.3 / a.2)));
        for (n, (ty, qty, volume, fair)) in available.into_iter().enumerate() {
            let amount = qty.min((space / volume).floor() as i64);
            if amount <= 0 {
                continue;
            }
            // When the owner disabled market access use only the type guide.
            let price = if n < 4 && self.w.settings.trading {
                let book = self.w.fleet.exchange.book(self.c, ty).await?;
                book.bids
                    .first()
                    .map_or(fair * 0.65, |o| o.price().min(fair * 1.2))
            } else {
                fair * 0.65
            };
            value += price * amount as f64;
            space -= volume * amount as f64;
        }
        Ok(value)
    }
    async fn decide_scan(&mut self, mark: Contact, goods: &[(i64, i64)]) -> Result<()> {
        let here = self.security();
        let known = self
            .w
            .fleet
            .known
            .lock()
            .unwrap()
            .contains_key(&mark.character);
        if !ambush_allowed(&self.w.settings, here, known) || !self.candidate(&mark) {
            return Ok(());
        }
        let room = self.collector_room();
        let free = match room {
            Some(space) => space,
            None => self.free_hold().await?,
        };
        let value = self.value_cargo(goods, free).await?;
        let collector = room.is_some();
        let at = now();
        let dice = mix(self.slot as u64 ^ mark.id as u64 ^ (at / 600).rotate_left(13));
        let mut cost = self
            .w
            .chart
            .types
            .get(&self.fit.ty)
            .map_or(0., |k| k.fair)
            .max(ROOKIE_STAKE);
        for m in [
            self.fit.turret,
            self.fit.scanner,
            self.fit.miner,
            self.fit.salvager,
        ]
        .into_iter()
        .flatten()
        {
            cost += self.w.chart.types.get(&m.ty).map_or(0., |k| k.fair);
        }
        let funded = self.cash() >= cost;
        let realistic = self.w.chart.types.get(&mark.ty).is_some_and(|k| {
            k.hit_points > 0. && k.hit_points <= (if here >= 5 { 900. } else { 2800. })
        });
        if funded && realistic && worth_risking(value, cost, here, collector, dice) {
            self.memory.work.watch.pending = Some((mark.id, at + 35));
            self.record.event(format!(
                "Cargo scan · {:.0} ISK estimated recoverable cargo",
                value
            ));
        } else {
            self.record.event("Cargo scan · let the ship pass");
        }
        self.memory.work.watch.missed.insert(mark.id, at + 900);
        Ok(())
    }
    async fn scoop(&mut self) -> Result<Option<u64>> {
        let at = now();
        let wing = self.wing();
        let me = self.c.session.character;
        let room = self.free_hold().await?;
        if room <= 0. {
            self.return_to_station();
            return Ok(Some(600));
        }
        let teams = &self.w.fleet.patrols;
        teams.lookouts.lock().unwrap().insert(
            wing,
            Lookout {
                character: me,
                system: self.c.session.system,
                available: at + 8,
                room,
            },
        );
        let Some(lead) = teams.leads.lock().unwrap().get(&wing).copied() else {
            return Ok(None);
        };
        if lead.expires <= at
            || lead.actor == me
            || lead.system != self.c.session.system
            || self.visible(lead.ship).is_some()
        {
            return Ok(None);
        }
        let known = self.w.fleet.known.lock().unwrap().contains_key(&lead.mark);
        if !ambush_allowed(&self.w.settings, self.security(), known) {
            return Ok(None);
        }
        let Some(wreck) = self.c.sight.nearest(|c| {
            c.owner == lead.mark
                && !c.empty
                && c.launcher == Some(lead.ship)
                && self
                    .w
                    .chart
                    .types
                    .get(&c.ty)
                    .is_some_and(|k| k.group == 186)
        }) else {
            return Ok(None);
        };
        if !self.approach(wreck.id, 1700., false).await? {
            return Ok(Some(1100));
        }
        let allowed = self
            .c
            .bound(
                "aggressionMgr",
                "CheckLootRightExceptions",
                vec![I(wreck.id)],
            )
            .await?;
        match allowed.root().integer() {
            Some(1) => {}
            Some(0) if self.w.settings.piracy && !self.cautious_rookie() => {
                self.record
                    .event("Taking a risk · the victim retains loot rights");
            }
            _ => return Ok(None),
        }
        teams.leads.lock().unwrap().remove(&wing);
        let delay = self.collect(wreck).await?;
        self.return_to_station();
        Ok(Some(delay))
    }
    pub(super) fn still_authorized(&self, id: i64) -> bool {
        let Some(target) = self.visible(id) else {
            return false;
        };
        if self.on_mission_grid() {
            return self.mission_enemy(&target);
        }
        if self.rat(&target) {
            // The lock reply can arrive after an escort has withdrawn or
            // a second pirate has moved into range.
            return self.group_hunt() && self.risk(&target).is_none();
        }
        if self.duty() != Career::Scout || !self.patrol_ready() || !self.candidate(&target) {
            return false;
        }
        let at = now();
        if self.memory.work.watch.end.is_none_or(|end| at >= end) {
            return false;
        }
        if self
            .c
            .sight
            .aggressor
            .is_some_and(|(other, t)| other == id && at.saturating_sub(t) < 45)
        {
            return true;
        }
        let known = self
            .w
            .fleet
            .known
            .lock()
            .unwrap()
            .contains_key(&target.character);
        let s = &self.w.settings;
        self.memory
            .work
            .watch
            .pending
            .is_some_and(|(other, end)| other == id && end > at)
            && if self.security() < 5 {
                skirmish_allowed(s, self.security(), known)
            } else {
                ambush_allowed(s, self.security(), known) && self.collector_room().is_some()
            }
    }
    pub(super) async fn on_patrol(&mut self) -> Result<u64> {
        // Civilian guns are for the watch's chosen target. Don't sit
        // under an NPC group waiting for the first hit before retreating.
        if matches!(self.memory.helm.course, Some(Destination { place: Place::Belt(_), .. }))
            && self.unsafe_worksite(None)
        {
            self.mark_bad_belt(35 * 60);
            self.withdraw_to_station("pirates guarding the watch post").await?;
            return Ok(300);
        }
        let s = &self.w.settings;
        let at = now();
        let novice = self.short_watch();
        let work = &mut self.memory.work;
        let end = work.watch.until(work.since, self.slot, novice);
        let short = work.watch.short;
        if short {
            // Also covers an early retreat, an owner recall or a disconnect.
            work.next_watch = end.saturating_add(12 * 60);
        }
        if at >= end {
            self.memory.work.turn = self.memory.work.turn.wrapping_add(1);
            self.return_to_station();
            return Ok(600);
        }
        if !self.lookout()
            && !self.cautious_rookie()
            && self.fit.scanner.is_some()
            && s.cooperation
            && s.piracy
            && s.ambushes
            && s.looting
        {
            self.w.fleet.patrols.signals.lock().unwrap().insert(
                self.wing(),
                Signal {
                    character: self.c.session.character,
                    system: self.c.session.system,
                    until: at + 8,
                },
            );
        }
        if self.recovery_needed(at) {
            self.record.activity("Watching for the recovery signal");
            if let Some(ms) = self.scoop().await? {
                return Ok(ms);
            }
            return Ok(1750);
        }
        let Some(turret) = self.fit.ready_turret() else {
            self.return_to_station();
            return Ok(600);
        };
        if let Some((id, _)) = self
            .c
            .sight
            .aggressor
            .filter(|(_, t)| at.saturating_sub(*t) < 45)
            && let Some(target) = self.visible(id).filter(|c| self.candidate(c))
        {
            if !self.patrol_ready() {
                self.return_to_station();
                return Ok(300);
            }
            return self.pursue(turret, target).await;
        }
        if let Some((id, until)) = self.memory.work.watch.pending {
            if at < until
                && (self.security() < 5 || self.collector_room().is_some())
                && let Some(target) = self.visible(id).filter(|c| self.candidate(c))
            {
                let ms = self.pursue(turret, target).await?;
                if self.memory.work.firing > at && self.collector_room().is_some() {
                    self.w.fleet.patrols.leads.lock().unwrap().insert(
                        self.wing(),
                        Lead {
                            system: self.c.session.system,
                            ship: target.id,
                            mark: target.character,
                            actor: self.c.session.character,
                            expires: at + 180,
                        },
                    );
                }
                return Ok(ms);
            }
            self.memory.work.watch.pending = None;
        }
        let sec = self.security();
        if let Some((watched, expiry)) = self.memory.work.watch.scanning {
            if let Some((id, data)) = self.c.sight.scan.take()
                && id == watched
            {
                self.memory.work.watch.scanning = None;
                if let Some(mark) = self.visible(id) {
                    self.decide_scan(mark, &data).await?;
                }
            } else if expiry <= at || self.visible(watched).is_none() {
                self.memory.work.watch.scanning = None;
            } else {
                self.record.activity("Scanning a ship's cargo");
            }
            return Ok(900);
        }
        if self.memory.work.watch.next_choice > at {
            return Ok(1900);
        }
        let watch = &mut self.memory.work.watch;
        watch.next_choice = at + 3;
        watch.missed.retain(|_, until| *until > at);
        let pick = self
            .c
            .sight
            .nearest(|c| self.candidate(c) && !self.memory.work.watch.missed.contains_key(&c.id));
        let Some(target) = pick else { return Ok(1500) };
        let known = self
            .w
            .fleet
            .known
            .lock()
            .unwrap()
            .contains_key(&target.character);
        if !short
            && ambush_allowed(s, sec, known)
            && let Some(scanner) = self.fit.scanner
            && self
                .range(target.id)
                .is_some_and(|d| d <= (scanner.range + scanner.falloff).max(1000.))
        {
            self.c.sight.scan = None;
            self.memory.work.watch.missed.insert(target.id, at + 60);
            if self.operate(scanner, "cargoScan", target.id, 0).await? {
                self.memory.work.watch.scanning = Some((target.id, now() + 20));
            }
            return Ok(1200);
        }
        // Low security skirmishes do not disclose anything about cargo.
        // Do not infer contents or value from the ship's profession.
        if skirmish_allowed(s, sec, known)
            && open_skirmish(sec, self.memory.helm.course.map(|d| d.place))
            && (!short && self.cash() > SKIRMISH_STAKE
                || short
                    && self
                        .w
                        .chart
                        .types
                        .get(&target.ty)
                        .is_some_and(|k| k.group == 237))
            && self.range(target.id).is_some_and(|d| d < 14_000.)
        {
            self.memory.work.watch.missed.insert(target.id, at + 300);
            let chance = mix((at / 300) ^ self.slot as u64 ^ target.id as u64);
            if chance.is_multiple_of(9) {
                self.memory.work.watch.pending = Some((target.id, at + 35));
            }
        }
        Ok(1700)
    }
}
fn open_skirmish(security: i32, post: Option<Place>) -> bool {
    security <= 0 || matches!(post, Some(Place::Belt(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_speculative_fights_under_low_security_sentries() {
        assert!(!open_skirmish(4, Some(Place::Gate(42))));
        assert!(!open_skirmish(2, Some(Place::Perimeter(42))));
        assert!(!open_skirmish(4, None));
        assert!(open_skirmish(3, Some(Place::Belt(42))));
        assert!(open_skirmish(0, Some(Place::Gate(42))));
    }
    #[test]
    fn a_payout_during_a_short_watch_does_not_extend_it() {
        let mut watch = Watch::default();
        let end = watch.until(300, 17, true);
        assert!((390..480).contains(&end));
        assert_eq!(watch.until(300, 17, false), end);
        assert!(watch.short);
        let mut longer = Watch::default();
        assert!(longer.until(300, 17, false) >= 600);
        assert_eq!(longer.until(300, 17, true), end);
    }
    #[test]
    fn rotating_to_belts_or_a_partners_post_preserves_the_early_watch_limits() {
        let mut s = Settings {
            pvp: true,
            low_sec: true,
            null_sec: true,
            piracy: false,
            gate_camps: false,
            station_camps: false,
            ..Default::default()
        };
        assert!(!watch_space(&s, 7, true, false));
        assert!(!watch_space(&s, 4, true, false));
        assert!(watch_space(&s, 0, true, false));
        assert!(watch_space(&s, 7, false, false));
        s.piracy = true;
        assert!(watch_space(&s, 4, true, true));
        s.station_camps = true;
        s.high_sec_raids = false;
        assert!(!watch_space(&s, 7, false, false));
        s.high_sec_raids = true;
        s.ambushes = true;
        assert!(watch_space(&s, 7, false, false));
        assert!(!watch_space(&s, 7, true, false));
    }
    #[test]
    fn early_watch_needs_real_earnings_cash_and_an_allowed_destination() {
        let mut s = Settings {
            pvp: true,
            piracy: true,
            low_sec: true,
            null_sec: false,
            ..Default::default()
        };
        assert!(!earned_watch(&s, true, 5_000., true));
        assert!(!earned_watch(&s, true, 10_000., false));
        assert!(earned_watch(&s, true, 10_000., true));
        assert!(!earned_watch(&s, false, 15_000., true));
        assert!(!earned_watch(&s, true, f64::NAN, true));
        assert!(!earned_watch(&s, true, 26_000., true));
        s.piracy = false;
        assert!(!earned_watch(&s, true, 15_000., true));
        s.null_sec = true;
        assert!(earned_watch(&s, true, 15_000., true));
        s.pvp = false;
        assert!(!earned_watch(&s, true, 15_000., true));
    }
    #[test]
    fn a_scout_without_a_scanner_can_save_for_an_allowed_low_security_patrol() {
        let mut s = Settings {
            high_sec: true,
            low_sec: true,
            null_sec: false,
            cooperation: true,
            looting: true,
            piracy: true,
            ambushes: true,
            high_sec_raids: true,
            ..Default::default()
        };
        assert!(prefer_lower_security(&s, false));
        assert!(!prefer_lower_security(&s, true));
        assert!(patrol_stake(&s, false, false) > SKIRMISH_STAKE);
        assert_eq!(patrol_stake(&s, false, true), ROOKIE_STAKE);
        s.piracy = false;
        assert!(prefer_lower_security(&s, true));
        s.low_sec = false;
        assert!(!prefer_lower_security(&s, false));
        assert_eq!(patrol_stake(&s, false, false), ROOKIE_STAKE);
    }
    #[test]
    fn partners_choose_the_same_post_and_change_on_rotation() {
        let teams = Teams::default();
        let a = Destination {
            system: 9,
            place: Place::Gate(20),
        };
        let b = Destination {
            system: 5,
            place: Place::Perimeter(21),
        };
        assert_eq!(teams.meet(0, 1, a, 20), a);
        assert_eq!(teams.meet(0, 1, b, 360), a);
        assert_eq!(teams.meet(1, 1, b, 360), b);
        assert_eq!(teams.meet(0, 2, b, 361), b);
        assert_eq!(teams.meet(0, 1, b, 741), b);
    }
    #[test]
    fn recognising_a_pilot_does_not_override_piracy_or_security_choices() {
        let mut s = Settings {
            pvp: true,
            low_sec: true,
            null_sec: true,
            piracy: false,
            attack_players: false,
            ..Default::default()
        };
        assert!(!skirmish_allowed(&s, 4, true));
        assert!(skirmish_allowed(&s, 0, true));
        assert!(!skirmish_allowed(&s, 0, false));
        s.piracy = true;
        assert!(skirmish_allowed(&s, 4, true));
        assert!(!skirmish_allowed(&s, 4, false));
        s.attack_players = true;
        assert!(skirmish_allowed(&s, 4, false));
        assert!(!skirmish_allowed(&s, 5, true));
        s.low_sec = false;
        assert!(!skirmish_allowed(&s, 4, true));
        s.pvp = false;
        assert!(!skirmish_allowed(&s, 0, true));
    }
    #[test]
    fn independent_permissions_and_costs() {
        let mut s = Settings::default();
        assert!(ambush_allowed(&s, 9, false));
        s.attack_players = false;
        assert!(!ambush_allowed(&s, 7, false));
        assert!(ambush_allowed(&s, 7, true));
        s.high_sec_raids = false;
        assert!(!ambush_allowed(&s, 5, true));
        assert!(ambush_allowed(&s, 4, true));
        s.piracy = false;
        assert!(!ambush_allowed(&s, 3, true));
        assert!(!worth_risking(100., 900., 9, true, 1));
        assert!(!worth_risking(1_000_000., 900., 8, false, 1));
        assert!(worth_risking(1_000_000., 900., 8, true, 1));
        assert!(!worth_risking(1_000_000., 900., 8, true, 999));
    }
}

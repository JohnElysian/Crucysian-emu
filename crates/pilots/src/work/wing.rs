//! Agree on a destination before leaving the relative safety of the gate.
//! Reports cover a particular belt for a limited time. Every pilot still
//! evaluates what is actually on its own grid before engaging.
use super::*;
use std::{collections::HashMap, sync::{Arc, Mutex}};
mod plans;
pub(super) mod requests;

/// Keep a short baseline for the current hull. Several small hits between
/// two pilot decisions can be just as dangerous as a single large one.
#[derive(Default)]
pub(super) struct DamageWatch {
    sample: Option<(i64, u64, [f64; 3])>,
}
impl DamageWatch {
    fn falling_fast(&mut self, ship: i64, at: u64, hp: [f64; 3]) -> bool {
        let Some((old, when, base)) = self.sample else {
            self.sample = Some((ship, at, hp));
            return false;
        };
        if ship != old || at.saturating_sub(when) > 6 {
            self.sample = Some((ship, at, hp));
            return false;
        }
        let loss = base[0] - hp[0] >= 0.26 || base[1] - hp[1] >= 0.12 || base[2] - hp[2] >= 0.03;
        if loss || at.saturating_sub(when) >= 5 || hp[0] > base[0] {
            self.sample = Some((ship, at, hp));
        }
        loss
    }
}

fn fallback_needed(
    rookie: bool,
    fighting: bool,
    attacked: bool,
    outnumbered: bool,
    falling_fast: bool,
) -> Option<&'static str> {
    if !fighting && attacked {
        return Some("under attack while working");
    }
    if rookie && outnumbered {
        return Some("multiple pirates targeting us");
    }
    if falling_fast && (rookie || !fighting) {
        return Some("taking damage too quickly");
    }
    None
}

#[derive(Default)]
struct Gathering {
    started: u64,
    ready: HashMap<usize, u64>,
    departure: u64,
    course: i64,
    volunteer: Option<usize>,
}
impl Gathering {
    fn leaving(&self, at: u64) -> bool {
        self.departure != 0 && at.saturating_sub(self.departure) <= 16
    }
    fn attending(&self, slot: usize, at: u64) -> bool {
        self.ready.get(&slot).is_some_and(|&last| {
            self.leaving(at) || self.departure == 0 && at.saturating_sub(last) < 7
        })
    }
    fn present(&self, at: u64) -> usize {
        if self.leaving(at) {
            self.ready.len()
        } else if self.departure != 0 {
            0
        } else {
            self.ready
                .values()
                .filter(|&&last| at.saturating_sub(last) < 7)
                .count()
        }
    }
    fn join(&mut self, slot: usize, at: u64, belt: i64) -> Option<i64> {
        self.muster(slot, at, belt, false)
    }
    fn muster(&mut self, slot: usize, at: u64, belt: i64, clustered: bool) -> Option<i64> {
        if self.departure != 0 && at <= self.departure + 16 {
            return Some(self.course);
        }
        self.ready.retain(|_, last| at.saturating_sub(*last) < 7);
        if self.ready.is_empty() || self.departure != 0 {
            *self = Self {
                started: at,
                course: belt,
                ..Default::default()
            };
        }
        self.ready.insert(slot, at);
        let wait = match self.ready.len() {
            0 | 1 if self.volunteer.is_some() => 168,
            0 | 1 => 95,
            // A partial team cannot take a pair of guarded targets.
            // Give arrivals from the next gate time to join instead of
            // repeatedly flying two ships out to reject the same belt.
            2..=4 if clustered && self.volunteer.is_none() => 45,
            2..=4 => 14,
            _ => 4,
        };
        if at.saturating_sub(self.started) < wait {
            return None;
        }
        self.departure = at;
        Some(self.course)
    }
    fn offer(&mut self, slot: usize, at: u64, course: i64) -> bool {
        // Only pull a worker away from industry for one lone waiting pilot.
        // A volunteer extends the wait but does not count as present.
        if self.course != course
            || self.departure != 0
            || self.volunteer.is_some()
            || self.ready.contains_key(&slot)
            || at.saturating_sub(self.started) > 94
            || self
                .ready
                .values()
                .filter(|&&t| at.saturating_sub(t) < 7)
                .count()
                != 1
        {
            return false;
        }
        self.volunteer = Some(slot);
        true
    }
}
#[derive(Default)]
pub struct Wings {
    plans: Mutex<plans::Plans>,
    pub(crate) requests: requests::Requests,
    searches: Mutex<Arc<HashMap<i64, Search>>>,
    groups: Mutex<HashMap<(usize, i64), Gathering>>,
    onward: Mutex<HashMap<(i64, i64), Leg>>,
    invitations: Mutex<HashMap<usize, (usize, Destination, u64)>>,
    present: Mutex<HashMap<i64, HashMap<i64, Report>>>,
}
/// A belt can be too well guarded for a new patrol without posing a
/// threat to one already fighting there. Use failed searches only when
/// choosing the next destination, never to cancel anyone's fight.
#[derive(Clone, Copy)]
struct Search {
    slot: usize,
    until: u64,
    repeated: bool,
    escorts: Option<usize>,
}

// Route planners hold an immutable view while looking for a destination.
// Only the small set of updates overlapping a search need a fresh copy.
pub(crate) struct Survey {
    sites: Arc<HashMap<i64, Search>>,
    at: u64,
}

impl Survey {
    pub(crate) fn contains(&self, id: &i64) -> bool {
        self.sites.get(id).is_some_and(|s| s.repeated && self.at < s.until)
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.sites.values().any(|s| s.repeated && self.at < s.until)
    }

    /// A previous crew saw a target it could not tackle alone. A
    /// travelling ship can change the route, never the safety decision.
    pub(crate) fn reinforce(&self, id: i64, assigned: usize) -> bool {
        self.sites.get(&id).is_some_and(|s| {
            self.at < s.until && s.escorts.is_some_and(|n| assigned == n)
        })
    }

    pub(crate) fn opportunity(&self, id: i64, nearby: usize) -> bool {
        self.sites.get(&id).is_some_and(|s| {
            self.at < s.until && s.escorts.is_some_and(|n| n <= 3 && n <= nearby)
        })
    }
}
#[derive(Default)]
struct Leg {
    to: i64,
    expires: u64,
    members: HashSet<usize>,
}
#[derive(Clone, Copy)]
struct Report {
    at: u64,
    pos: [f64; 3],
    ship: i64,
    target: i64,
}
impl Report {
    fn nearby(&self, other: &Self) -> bool {
        self.ship != other.ship
            && self.target == other.target
            && self.at.abs_diff(other.at) < 7
            && self
                .pos
                .iter()
                .zip(other.pos)
                .map(|(a, b)| (a - b).powi(2))
                .sum::<f64>()
                < 30_000f64.powi(2)
    }
}
impl Wings {
    fn missed(&self, belt: i64, slot: usize, at: u64, escorts: Option<usize>) {
        let mut reports = self.searches.lock().unwrap();
        let searches = Arc::make_mut(&mut reports);
        if searches.len() >= 1024 {
            searches.retain(|_, s| at < s.until);
        }
        let repeated = searches
            .get(&belt)
            .is_some_and(|s| at < s.until && (s.slot != slot || s.repeated));
        let duration = if !repeated {
            150
        } else if escorts.is_none() {
            // Even a full patrol could not approach from this direction.
            900
        } else if escorts.is_some_and(|n| n >= 4) {
            600
        } else {
            270
        };
        searches.insert(
            belt,
            Search {
                slot,
                until: at + duration,
                repeated,
                escorts,
            },
        );
    }
    pub(crate) fn searched(&self, at: u64) -> Survey {
        Survey { at, sites: Arc::clone(&self.searches.lock().unwrap()) }
    }
    pub(super) fn engaged(&self, belt: i64) {
        let mut reports = self.searches.lock().unwrap();
        if reports.contains_key(&belt) {
            Arc::make_mut(&mut reports).remove(&belt);
        }
    }
    // The same departure station or gate is a better meeting point than
    // the number of a pilot's original training group. Only real ships
    // calling in on the destination grid can subsequently supply cover.
    fn assemble(&self, origin: i64, system: i64, slot: usize, at: u64, belt: i64) -> Option<i64> {
        let key = (origin.max(0) as usize, system);
        let mut groups = self.groups.lock().unwrap();
        if groups.len() > 512 {
            groups.retain(|_, g| g.present(at) != 0);
        }
        let same = groups.get(&key);
        // Crews can assemble across multiple origins. Once a pilot joins,
        // keep the assignment even when the group fills or the leader leaves.
        let cohort = if same.is_some_and(|g| g.attending(slot, at)) {
            key
        } else if let Some((&assigned, _)) = groups
            .iter()
            .find(|((_, s), g)| *s == system && g.attending(slot, at))
        {
            assigned
        } else if same.is_some_and(|g| (1..8).contains(&g.present(at))) {
            key
        } else if let Some((&other, _)) = groups
            .iter()
            .filter(|((_, s), g)| {
                *s == system
                    && g.departure == 0
                    && at.saturating_sub(g.started) >= 8
                    && (1..8).contains(&g.present(at))
            })
            .min_by_key(|(id, g)| (g.started, **id))
        {
            other
        } else {
            key
        };
        let group = groups.entry(cohort).or_default();
        if !group.attending(slot, at) && group.present(at) >= 8 {
            return Some(belt);
        }
        if group.leaving(at) {
            group.ready.insert(slot, at);
        }
        group.muster(slot, at, belt, true)
    }
    /// Keep a newly formed patrol together on the *next* warp, too.
    /// A destination is only a suggestion for 18 s, not a combat report.
    pub(crate) fn share_leg(
        &self,
        from: Option<Destination>,
        to: Destination,
        slot: usize,
        at: u64,
    ) {
        let Some(Destination {
            system,
            place: Place::Belt(start),
        }) = from
        else {
            return;
        };
        let Place::Belt(end) = to.place else { return };
        if system != to.system || start == end {
            return;
        }
        let mut legs = self.onward.lock().unwrap();
        if legs.len() > 256 {
            legs.retain(|_, leg| leg.expires > at)
        }
        let leg = legs.entry((system, start)).or_default();
        if leg.expires <= at || leg.members.len() >= 8 {
            *leg = Leg {
                to: end,
                expires: at + 18,
                members: HashSet::from([slot]),
            };
        }
    }
    pub(crate) fn local_route(
        &self,
        system: i64,
        slot: usize,
        at: u64,
        from: Option<Destination>,
        usable: impl Fn(i64) -> bool,
    ) -> Option<Destination> {
        if let Some(Destination {
            system: here,
            place: Place::Belt(start),
        }) = from
            && here == system
            && let Some(leg) = self.onward.lock().unwrap().get_mut(&(system, start))
            && leg.expires > at
            && leg.members.len() < 8
            && usable(leg.to)
            && leg.members.insert(slot)
        {
            return Some(Destination {
                system,
                place: Place::Belt(leg.to),
            });
        }
        let candidate = self
            .groups
            .lock()
            .unwrap()
            .iter()
            .filter(|((_, s), g)| {
                *s == system
                    && g.departure == 0
                    && g.ready
                        .iter()
                        .any(|(&m, &t)| m != slot && at.saturating_sub(t) < 7)
                    && usable(g.course)
            })
            .min_by_key(|(key, g)| (g.started, **key))
            .map(|(key, _)| key.0)?;
        let dest = self.meet_waiting(candidate, system, slot, at, usable)?;
        self.share_leg(from, dest, slot, at);
        Some(dest)
    }
    // Share one nearby hunting destination across a wing. A route is only
    // an invitation. Cover is counted separately from live positions.
    pub(crate) fn propose(
        &self,
        wing: usize,
        slot: usize,
        system: i64,
        belts: &[i64],
        at: u64,
    ) -> Option<Destination> {
        // An invitation uses no exclusive game resource. Prefer the least
        // crowded usable belt, retaining route order for ties. Decide and
        // publish together so simultaneous arrivals can split up.
        let mut routes = self.invitations.lock().unwrap();
        let mut traffic = HashMap::<i64, usize>::new();
        routes.retain(|_, (_, _, end)| *end > at);
        for (&group, (_, dest, _)) in routes.iter() {
            if group != wing
                && dest.system == system
                && let Place::Belt(id) = dest.place
            {
                *traffic.entry(id).or_default() += 1;
            }
        }
        let belt = belts
            .iter()
            .copied()
            .min_by_key(|id| traffic.get(id).copied().unwrap_or_default())?;
        let dest = Destination {
            system,
            place: Place::Belt(belt),
        };
        routes.insert(wing, (slot, dest, at + 240));
        Some(dest)
    }
    /// Return the post and the number of jumps a newcomer can reasonably
    /// finish before the invitation expires. This only limits rendezvous.
    /// It never predicts arrival or counts a distant pilot as cover.
    pub(crate) fn invitation(
        &self,
        wing: usize,
        slot: usize,
        at: u64,
        previous: Option<Destination>,
    ) -> Option<(Destination, u8)> {
        let (lead, dest, expires) = self.invitations.lock().unwrap().get(&wing).copied()?;
        if lead == slot || Some(dest) == previous {
            return None;
        }
        // Across 2,676 consecutive hunting legs the median was 64 s.
        // Leave another 40 s for the rendezvous and local warp. A nearby
        // opportunity can still be selected independently after expiry.
        let travel = expires.checked_sub(at)?.checked_sub(40)?;
        Some((dest, (travel / 64).min(3) as u8))
    }
    fn call_in(&self, belt: i64, pilot: i64, me: Report) -> usize {
        let mut by_belt = self.present.lock().unwrap();
        if by_belt.len() > 192 {
            by_belt.retain(|_, reports| reports.values().any(|r| me.at.saturating_sub(r.at) < 10));
        }
        let present = by_belt.entry(belt).or_default();
        present.retain(|_, r| me.at.saturating_sub(r.at) < 7);
        present.insert(pilot, me);
        present.values().filter(|r| me.nearby(r)).count()
    }
    // Comparing possible approaches must never tell another pilot we
    // have committed to a target. Only call_in publishes a commitment.
    fn cover(&self, belt: i64, me: Report) -> usize {
        self.present
            .lock()
            .unwrap()
            .get(&belt)
            .map_or(0, |reports| {
                reports.values().filter(|r| me.nearby(r)).count()
            })
    }
    fn focus(&self, belt: i64, at: u64) -> Option<i64> {
        let live = self.present.lock().unwrap();
        live.get(&belt)?
            .values()
            .filter(|r| at.saturating_sub(r.at) < 7)
            .min_by_key(|r| (r.at, r.ship))
            .map(|r| r.target)
    }
    fn leave(&self, belt: i64, pilot: i64) {
        if let Some(group) = self.present.lock().unwrap().get_mut(&belt) {
            group.remove(&pilot);
        }
    }
}
impl Wings {
    // A pilot already out among the belts cannot wait at a gate again.
    // When it next plots a course, let it release a waiting group to the
    // same belt. A flight plan is never counted as a ship on the grid.
    pub(crate) fn meet_waiting(
        &self,
        group: usize,
        system: i64,
        slot: usize,
        at: u64,
        usable: impl FnOnce(i64) -> bool,
    ) -> Option<Destination> {
        let mut groups = self.groups.lock().unwrap();
        let g = groups.get_mut(&(group, system))?;
        if g.departure != 0
            || !g
                .ready
                .iter()
                .any(|(&member, &seen)| member != slot && at.saturating_sub(seen) < 7)
            || !usable(g.course)
        {
            return None;
        }
        g.departure = at;
        Some(Destination {
            system,
            place: Place::Belt(g.course),
        })
    }
    fn gather(&self, group: usize, system: i64, slot: usize, at: u64, belt: i64) -> Option<i64> {
        let mut groups = self.groups.lock().unwrap();
        if groups.len() > 512 {
            groups.retain(|_, g| {
                at.saturating_sub(g.departure) <= 16
                    || g.ready.values().any(|&seen| at.saturating_sub(seen) < 7)
            });
        }
        groups
            .entry((group, system))
            .or_default()
            .join(slot, at, belt)
    }
}
fn safe_for_starter(hp: f64, volley: f64, bounty: f64, friends: usize) -> bool {
    // A rare pirate can carry a premium for the same size and damage.
    // A high reward can never excuse taking on a stronger ship.
    let (max_hp, max_volley) = match friends {
        0 => (165., 3.),
        1 => (190., 5.),
        2 => (250., 9.),
        3..=5 => (400., 16.),
        _ => (620., 28.),
    };
    hp > 0. && hp <= max_hp && volley > 0. && volley <= max_volley && bounty > 0.
}
fn manageable(k: &crate::catalog::Kind, friends: usize) -> bool {
    if let Some(launcher) = k.launcher {
        // Rockets can arrive between gun cycles. Count full damage even
        // when signature and velocity might reduce it in this fight.
        let Some(pressure) = launcher.pressure() else { return false };
        let guns = if k.damage == 0. {
            0.
        } else if k.damage > 0. && k.weapon_cycle_ms > 0. {
            k.damage * 1000. / k.weapon_cycle_ms
        } else {
            return false;
        };
        return friends >= 6
            && k.bounty > 0.
            && k.hit_points > 0.
            && k.hit_points <= 325.
            && k.damage + launcher.volley <= 36.5
            && pressure + guns <= 5.9;
    }
    if safe_for_starter(k.hit_points, k.damage, k.bounty, friends) {
        return true;
    }
    // The same raw volley fired every 2.5 or 3 seconds is less dangerous
    // than a fast gun. Bound burst damage, health AND sustained pressure.
    // Unknown weapons never qualify. No stacking these limits across rats.
    let (hp, volley, dps) = match friends {
        0 => (180., 4.2, 1.7),
        1 => (250., 6., 2.4),
        2 => (325., 11.25, 4.5),
        3..=5 => (400., 17.5, 5.9),
        _ => return false,
    };
    k.bounty > 0.
        && k.hit_points > 0.
        && k.hit_points <= hp
        && k.damage > 0.
        && k.damage <= volley
        && (2000.0..=5000.).contains(&k.weapon_cycle_ms)
        && k.damage * 1000. <= dps * k.weapon_cycle_ms
}
pub(super) fn required_cover(k: &crate::catalog::Kind) -> u8 {
    [0, 1, 2, 3, 6]
        .into_iter()
        .find(|&n| manageable(k, n as usize))
        .unwrap_or(u8::MAX)
}
// A mining frigate can have only slightly more protection than a
// rookie ship. Use its actual published hull, armour and shield total
// and give no credit for unverified resistances, repairs or evasion.
fn frigate_engagement(k: &crate::catalog::Kind, friends: usize, hp: f64) -> bool {
    if !hp.is_finite() || hp <= 0. || k.bounty <= 0. || k.hit_points <= 0. {
        return false;
    }
    let guns = if k.damage > 0. && k.weapon_cycle_ms > 0. {
        1000. * k.damage / k.weapon_cycle_ms
    } else if k.damage == 0. && k.launcher.is_some() {
        0.
    } else {
        return false;
    };
    let rockets = match k.launcher {
        None => 0.,
        Some(m) => match m.pressure() {
            Some(dps) => dps,
            None => return false,
        },
    };
    // A partner can shorten a fight but cannot absorb a volley aimed at
    // this ship. Bound both the largest salvo and sustained incoming fire.
    let (target, seconds, salvo) = match friends {
        0 => (0.50, 180., 0.025),
        1 => (0.75, 120., 0.04),
        2 => (0.90, 90., 0.05),
        3..=5 => (1.10, 70., 0.07),
        _ => (1.40, 50., 0.10),
    };
    k.hit_points <= hp * target
        && guns + rockets <= hp / seconds
        && incoming_volley(k) <= hp * salvo
}
fn incoming_volley(k: &crate::catalog::Kind) -> f64 {
    (k.damage + k.launcher.map_or(0., |l| l.volley)).max(1.)
}
fn supported_approach(k: &crate::catalog::Kind, friends: usize, hp: Option<f64>) -> bool {
    match hp {
        None => manageable(k, friends),
        Some(points) => frigate_engagement(k, friends, points),
    }
}
fn patrol_risk(k: &crate::catalog::Kind, friends: usize, hp: Option<f64>) -> Option<&'static str> {
    if supported_approach(k, friends, hp) {
        None
    } else if supported_approach(k, requests::ESCORTS, hp) {
        // Reports arrive one ship at a time. The second arrival should
        // not rule out a belt that a larger patrol can safely handle.
        Some("no cover")
    } else {
        Some("too strong for patrol")
    }
}
fn path_clear(start: [f64; 3], end: [f64; 3], other: [f64; 3], buffer: f64) -> bool {
    let mut sq = 0.;
    let mut dot = 0.;
    for i in 0..3 {
        let d = end[i] - start[i];
        sq += d * d;
        dot += d * (other[i] - start[i]);
    }
    let t = (dot / sq.max(1.)).clamp(0., 1.);
    (0..3)
        .map(|i| (start[i] + t * (end[i] - start[i]) - other[i]).powi(2))
        .sum::<f64>()
        > buffer * buffer
}
pub(super) fn blocks_pickup(
    me: &Contact,
    destination: Option<&Contact>,
    other: &Contact,
    kind: &crate::catalog::Kind,
) -> bool {
    // A stationary guard with a documented 3–6 km detection range need
    // not strand every wreck in the belt. Allow for motion in addition to
    // both ranges. Unknowns keep the conservative industrial buffer.
    let buffer = if kind.acquire > 0. && kind.optimal > 0. {
        (kind.acquire.max(kind.optimal) * 1.12 + 5_000.).max(13_000.)
    } else {
        (kind.acquire.max(kind.optimal) + 5_000.).max(35_000.)
    };
    me.distance(other) < buffer
        || destination.is_some_and(|end| !path_clear(me.pos, end.pos, other.pos, buffer))
}
impl Pilot<'_> {
    pub(super) fn share_search(&self, target: &Contact, at: u64) {
        if self.rookie()
            && self.group_hunt()
            && self.w.settings.clustered
            && self.w.settings.cooperation
            && self.memory.work.firing == 0
            && let Some(Destination {
                place: Place::Belt(id),
                ..
            }) = self.memory.helm.course
            && let Some(me) = self.c.sight.me()
        {
            self.w.fleet.wings.missed(id, self.slot, at, self.escorts_for(me, target));
        }
    }
    // Each school cohort has two sets of twelve careers. Separate their
    // hunting trips while preserving the existing corporation and watch teams.
    pub(crate) fn belt_group(&self) -> usize {
        (self.slot - 1) / 12
    }
    pub(crate) fn cautious_rookie(&self) -> bool {
        self.rookie() && self.cash() < patrol::ROOKIE_STAKE
    }

    pub(crate) fn taking_fire(&self) -> bool {
        let at = now();
        self.c
            .sight
            .aggressor
            .is_some_and(|(id, hit)| at.saturating_sub(hit) < 8 && self.visible(id).is_some())
    }

    /// Leave immediately, including after a slow lock reply. Do not start
    /// a new course for a capsule or disturb an existing local docking run.
    pub(super) async fn seek_safety(&mut self) -> Result<bool> {
        if self.c.session.station != 0 || self.fit.id != self.c.session.ship {
            return Ok(true);
        }
        let Some(dest) = self.memory.helm.course else {
            return Ok(false);
        };
        let station_run = matches!(dest.place, Place::Station(_));
        if self.fit.ty == 670 || station_run && dest.system == self.c.session.system {
            return Ok(false);
        }
        let at = now();
        let fast = self
            .c
            .sight
            .damage
            .is_some_and(|hp| self.memory.work.strain.falling_fast(self.fit.id, at, hp));
        // A diversion to a repair yard can put several jumps between us
        // and the encounter. Transit uses the usual travel precautions.
        if matches!(dest.place, Place::Mission(_)) && dest.system == self.c.session.system {
            if let Some(reason) = self.mission_retreat(fast) {
                self.failed_sortie();
                self.withdraw_to_station(reason).await?;
                return Ok(true);
            }
            return Ok(false);
        }
        let pirates = self
            .c
            .sight
            .incoming
            .iter()
            .filter(|&&id| self.visible(id).is_some_and(|c| self.rat(&c)))
            .take(2)
            .count();
        let hunting = matches!(dest.place, Place::Belt(_)) && self.group_hunt();
        let fighting = hunting
            || (!station_run
                && self.duty() == Career::Scout
                && self.w.settings.pvp
                && self.patrol_ready()
                && !self.recovery_needed(at)
                && self.fit.ready_turret().is_some());
        let under_fire = self.taking_fire();
        // A bounty patrol does not volunteer for a player fight. Extra
        // opponents require real, current cover, never a route invitation.
        let outside_attack = hunting
            && under_fire
            && self
                .c
                .sight
                .aggressor
                .and_then(|(id, _)| self.visible(id))
                .is_some_and(|c| !self.rat(&c));
        let outnumbered = pirates > 1
            && !(hunting
                && self.memory.work.target > 0
                && self
                    .c
                    .sight
                    .damage
                    .is_some_and(|hp| hp[0] >= 0.7 && hp[1] >= 0.95)
                && self
                    .c
                    .sight
                    .me()
                    .is_some_and(|me| self.neighbours(me, self.memory.work.target) > 0));
        let reason = fallback_needed(
            self.rookie() || hunting && self.light_frigate().is_some(),
            fighting && !outside_attack,
            under_fire || pirates > 0,
            outnumbered,
            fast,
        )
        .or_else(|| {
            (!station_run && self.damaged_in_space() && !self.can_check_wreck())
                .then_some("low defenses")
        });
        let Some(reason) = reason else {
            return Ok(false);
        };
        // A courier without a local port can still divert to a nearer
        // station. Keep flying if already headed there.
        if station_run && self.haven().is_none_or(|nearest| nearest == dest) {
            return Ok(false);
        }
        self.mark_bad_belt(2100);
        self.withdraw_to_station(reason).await?;
        Ok(true)
    }

    pub(super) async fn withdraw_to_station(&mut self, reason: &str) -> Result<()> {
        self.memory.work.stay_safe_until = now() + if self.cautious_rookie() { 600 } else { 300 };
        self.record
            .event(if let Some([shield, armor, _]) = self.c.sight.damage {
                format!(
                    "Withdrawing · {reason} · {:.0}% shield · {:.0}% armor",
                    shield * 100.,
                    armor * 100.
                )
            } else {
                format!("Withdrawing · {reason}")
            });
        self.return_to_station();
        if let Some(home) = self.memory.helm.course {
            self.navigate(home).await?;
        }
        Ok(())
    }

    pub(super) fn volunteer(&mut self) -> bool {
        let s = &self.w.settings;
        let t = now();
        if !s.clustered
            || !s.cooperation
            || !s.ratting
            || !s.sells()
            || self.career != Career::Miner
            || !self.saving_for_ship() && self.cash() >= 1400.
            || self.memory.factory.mining_system().is_some()
            || self.fit.ready_turret().is_none()
            || self.fit.armor < 0.90
            || self.fit.hull < 0.99
            || self.fit.shield < 0.88
            || self.memory.work.stay_safe_until > t
            || self.memory.work.help_after > t
            || self.record.interrupted()
            || self.memory.end_shift
        {
            return false;
        }
        let wing = self.belt_group();
        let wings = &self.w.fleet.wings;
        let Some((dest, range)) = wings.invitation(wing, self.slot, t, None) else {
            return false;
        };
        let Place::Belt(belt) = dest.place else {
            return false;
        };
        if self.reachable(dest.system, range).is_none()
            || self
                .memory
                .work
                .avoid
                .get(&belt)
                .is_some_and(|&until| until > t)
            || self
                .w
                .fleet
                .danger
                .lock()
                .unwrap()
                .get(&belt)
                .is_some_and(|until| *until > t)
        {
            return false;
        }
        if !wings
            .groups
            .lock()
            .unwrap()
            .iter_mut()
            .any(|((_, system), g)| *system == dest.system && g.offer(self.slot, t, belt))
        {
            return false;
        }
        self.memory.work.help_after = t + 900;
        self.memory.work.join_until = t + 200;
        self.record.event(format!(
            "Joining a solo patrol in {}",
            self.w.chart.system_name(dest.system)
        ));
        true
    }
    pub(crate) fn group_hunt(&self) -> bool {
        self.w.settings.ratting
            && matches!(self.duty(), Career::Hunter | Career::Salvager)
            && self.fit.ready_turret().is_some()
    }
    pub(super) fn rally(&mut self, dest: Destination) -> Option<Destination> {
        let Place::Belt(id) = dest.place else {
            return Some(dest);
        };
        if !self.group_hunt()
            || !self.w.settings.cooperation
            || self.memory.work.group_ready
            || dest.system != self.c.session.system
        {
            return Some(dest);
        }
        if self.c.sight.me().is_some_and(|me| me.warping)
            || self.system().is_some_and(|s| {
                s.belts
                    .iter()
                    .any(|&b| self.range(b).is_some_and(|d| d < 100_000.))
            })
        {
            self.memory.work.group_ready = true;
            return Some(dest);
        }
        let at = now();
        if self.w.settings.clustered {
            let requests = &self.w.fleet.wings.requests;
            // A new request may have arrived during a gate crossing or
            // while waiting for a group. Look again before the first warp.
            let aid = if requests.responding(dest.system, id, self.slot, at) {
                Some(dest)
            } else {
                let reports = Arc::clone(&self.w.fleet.danger.lock().unwrap());
                requests.join(dest.system, self.slot, at, |belt| {
                    self.memory.work.can_visit_belt(belt, true, at)
                        && reports.get(&belt).is_none_or(|&until| until <= at)
                        && self.system().is_some_and(|s| s.belts.contains(&belt))
                })
            };
            if let Some(site) = aid {
                self.memory.work.group_ready = true;
                self.memory.helm.course = Some(site);
                self.record.event("On the way to help a nearby patrol");
                return Some(site);
            }
        }
        let rendezvous = if self.w.settings.clustered {
            self.w
                .fleet
                .wings
                .assemble(self.memory.helm.origin, dest.system, self.slot, at, id)
        } else {
            self.w
                .fleet
                .wings
                .gather((self.slot - 1) / 144, dest.system, self.slot, at, id)
        };
        let Some(belt) = rendezvous else {
            self.record.activity("Forming a belt patrol");
            return None;
        };
        self.memory.work.group_ready = true;
        if self
            .memory
            .work
            .avoid
            .get(&belt)
            .is_some_and(|&until| until > now())
            || self
                .w
                .fleet
                .danger
                .lock()
                .unwrap()
                .get(&belt)
                .is_some_and(|&until| until > now())
        {
            return Some(dest);
        }
        let dest = Destination {
            system: dest.system,
            place: Place::Belt(belt),
        };
        self.memory.helm.course = Some(dest);
        Some(dest)
    }
    pub(crate) fn rookie(&self) -> bool {
        self.w
            .chart
            .types
            .get(&self.fit.ty)
            .is_some_and(|k| k.group == 237)
    }
    fn light_frigate(&self) -> Option<f64> {
        self.w.chart.types.get(&self.fit.ty)
            .filter(|kind| kind.group == 25)
            .map(|kind| kind.hit_points)
    }
    pub(super) fn shared_target(&self) -> Option<Contact> {
        if !self.w.settings.cooperation {
            return None;
        }
        let Place::Belt(belt) = self.memory.helm.course?.place else {
            return None;
        };
        let id = self.w.fleet.wings.focus(belt, now())?;
        self.visible(id)
            .filter(|c| self.rat(c) && self.range(id).is_some_and(|d| d < 82_000.))
    }
    pub(super) fn belt_rejected(&self) -> bool {
        self.memory.work.firing == 0 && self.reported_danger()
    }
    pub(super) fn reported_danger(&self) -> bool {
        self.w.settings.cooperation
            && self.memory.helm.course.is_some_and(|d| {
                matches!(d.place,Place::Belt(belt)
                if self.w.fleet.danger.lock().unwrap().get(&belt).is_some_and(|&t|t>now()))
            })
    }
    fn report(&self, me: &Contact, target: i64) -> Option<(i64, Report)> {
        if !self.w.settings.cooperation {
            return None;
        }
        let Some(Destination {
            place: Place::Belt(belt),
            ..
        }) = self.memory.helm.course
        else {
            return None;
        };
        // Other ships' position snapshots may predate their warp. Use the
        // positions the pilots themselves report after leaving warp. Never
        // count a ship still travelling, docked, unarmed, or withdrawing.
        if me.warping
            || !self.group_hunt()
            || self.fit.ready_turret().is_none_or(|module| !module.online)
            || self.damaged_in_space()
            || self.record.interrupted()
            || self.memory.end_shift
            || self.fit.ty == 670
            || self.range(belt).is_none_or(|r| r > 75_000.)
        {
            return None;
        }
        Some((
            belt,
            Report {
                at: now(),
                pos: me.pos,
                ship: me.id,
                target,
            },
        ))
    }
    pub(super) fn neighbours(&self, me: &Contact, target: i64) -> usize {
        self.report(me, target).map_or(0, |(belt, report)| {
            self.w
                .fleet
                .wings
                .call_in(belt, self.c.session.character, report)
        })
    }
    pub(super) fn current_cover(&self, me: &Contact, target: &Contact) -> usize {
        self.report(me, target.id)
            .map_or(0, |(belt, report)| self.w.fleet.wings.cover(belt, report))
    }
    pub(super) fn supported(&self, me: &Contact, target: &Contact) -> bool {
        self.approach_risk(me, target, self.current_cover(me, target))
            .is_none()
    }
    pub(super) fn stand_down(&self) {
        if self.w.settings.cooperation
            && let Some(Destination {
                place: Place::Belt(belt),
                ..
            }) = self.memory.helm.course
        {
            self.w.fleet.wings.leave(belt, self.c.session.character);
        }
    }

    /// Industrial pilots have no reason to cross a pirate's approach to
    /// reach a rock or wreck. Use only contacts visible on this grid.
    pub(super) fn unsafe_worksite(&self, destination: Option<&Contact>) -> bool {
        let Some(me) = self.c.sight.me() else {
            return true;
        };
        self.c.sight.contacts.values().any(|other| {
            if other.hidden || !self.rat(other) {
                return false;
            }
            blocks_pickup(me, destination, other, &self.w.chart.types[&other.ty])
        })
    }
    /// A strong pirate on the other side of a belt does not automatically
    /// prevent hunting a weaker one. Check the whole approach, and allow
    /// room for both ships to move before the next observation.
    pub(super) fn risk(&self, target: &Contact) -> Option<&'static str> {
        let Some(me) = self.c.sight.me() else {
            return Some("waiting for grid");
        };
        // A patrol member who has already ruled this belt out has
        // stopped offering cover. Follow the report without waiting for a
        // ship that is already in warp to the next belt.
        if self.belt_rejected() {
            return Some("patrol moving on");
        }
        let friends = self.neighbours(me, target.id);
        self.approach_risk(me, target, friends)
    }
    pub(super) fn approach_risk(
        &self,
        me: &Contact,
        target: &Contact,
        friends: usize,
    ) -> Option<&'static str> {
        let hull = self.light_frigate();
        if hull.is_none() && !self.rookie() {
            return None;
        }
        let k = &self.w.chart.types[&target.ty];
        if let Some(reason) = patrol_risk(k, friends, hull) {
            return Some(reason);
        }
        let mut combined = incoming_volley(k);
        for c in
            self.c.sight.contacts.values().filter(|c| {
                c.id != target.id && !c.hidden && self.rat(c) && me.distance(c) < 90_000.
            })
        {
            let other = &self.w.chart.types[&c.ty];
            if !self.c.sight.incoming.contains(&c.id)
                && path_clear(
                    me.pos,
                    target.pos,
                    c.pos,
                    other.acquire.max(other.optimal).max(5500.) + 2500.,
                )
            {
                continue;
            }
            if !supported_approach(other, friends, hull) {
                return Some("route guarded");
            }
            combined += incoming_volley(other);
        }
        let limit = hull.map_or(5. + (friends.min(8) as f64) * 5., |hp| {
            hp * (0.025 + 0.015 * friends.min(6) as f64)
        });
        (combined > limit).then_some("too much opposition")
    }
    pub(super) fn damaged_in_space(&self) -> bool {
        let target = self.memory.work.target;
        let remaining = self
            .c
            .sight
            .opponent
            .filter(|(id, _)| {
                *id == target
                    && self.c.sight.targets.contains(id)
                    && self.memory.work.firing > 0
                    && self.c.sight.incoming.iter().all(|id| *id == target)
                    && self.memory.work.best_health < 3.
                    && now().saturating_sub(self.memory.work.last_progress) < 10
            })
            .map(|(_, hp)| hp.iter().sum::<f64>());
        self.c.sight.damage.is_some_and(|hp| {
            let rookie = self.rookie();
            if rookie && !self.group_hunt() {
                // A damaged pilot may still mine for repair money. A new
                // loss on that trip is reason to go home straight away.
                return hp[0] < 0.48
                    || hp[1] + 0.01 < self.fit.armor
                    || hp[2] + 0.01 < self.fit.hull;
            }
            withdraw(hp, rookie, remaining)
        })
    }
}
fn withdraw([shield, armor, hull]: [f64; 3], rookie: bool, opponent: Option<f64>) -> bool {
    if hull < 0.65 {
        return true;
    }
    if !rookie {
        return shield < 0.23 && armor < 0.90;
    }
    // Starter frigates often have far more armor than shields. Let a
    // pilot stay through a close finish only when the last few hits
    // are taking a single, actively locked opponent toward destruction.
    if hull < 0.99 || armor < 0.70 {
        return true;
    }
    let (shield_margin, armor_margin) = match opponent {
        Some(left) if left <= 1.1 => (0., 0.75),
        Some(left) if left <= 2.0 => (0.08, 0.88),
        Some(left) if left <= 2.65 => (0.24, 0.94),
        _ => (0.53, 0.96),
    };
    shield < shield_margin || armor < armor_margin && shield < 0.53
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn another_station_can_follow_the_group_even_after_the_leader_leaves() {
        let w = Wings::default();
        for t in [100, 105, 108] {
            assert_eq!(w.assemble(6001, 31, 1, t, 42), None);
        }
        assert_eq!(w.assemble(6002, 31, 2, 108, 48), None);
        for t in (114..145).step_by(5) {
            assert_eq!(w.assemble(6001, 31, 1, t, 42), None);
            assert_eq!(w.assemble(6002, 31, 2, t, 48), None);
        }
        assert_eq!(w.assemble(6001, 31, 1, 145, 42), Some(42));
        assert_eq!(w.assemble(6002, 31, 2, 146, 48), Some(42));
        assert_eq!(w.assemble(6002, 31, 2, 162, 48), None);
        assert_eq!(w.focus(42, 146), None);
    }

    #[test]
    fn a_known_slow_gun_is_assessed_by_volley_and_rate_not_reward() {
        let mut pirate = crate::catalog::Kind {
            hit_points: 180.,
            damage: 4.17,
            bounty: 5_000.,
            weapon_cycle_ms: 2500.,
            ..Default::default()
        };
        assert_eq!(required_cover(&pirate), 0);
        pirate.weapon_cycle_ms = 2000.;
        assert_eq!(required_cover(&pirate), 1);
        pirate.weapon_cycle_ms = 0.;
        assert_eq!(required_cover(&pirate), 1);
        pirate.weapon_cycle_ms = 2500.;
        pirate.damage = 10.;
        pirate.hit_points = 300.;
        assert_eq!(required_cover(&pirate), 2);
        pirate.damage = 0.;
        assert_eq!(required_cover(&pirate), u8::MAX);
        pirate.damage = 32.;
        pirate.bounty = 100_000.;
        assert_eq!(required_cover(&pirate), u8::MAX);
    }

    #[test]
    fn stale_attendance_cannot_block_a_fresh_pilot_or_inflate_cover() {
        let w = Wings::default();
        for slot in 1..=8 {
            assert_eq!(w.assemble(6001, 31, slot, 100, 42), None);
        }
        assert_eq!(w.assemble(6001, 31, 9, 108, 49), None);
        assert_eq!(w.groups.lock().unwrap()[&(6001, 31)].present(108), 1);
        assert_eq!(w.focus(49, 108), None);
    }

    #[test]
    fn a_clustered_pair_waits_for_help_but_can_still_leave_in_a_quiet_system() {
        let w = Wings::default();
        for t in 100..120 {
            assert_eq!(w.assemble(61, 31, 1, t, 42), None);
            assert_eq!(w.assemble(61, 31, 2, t, 43), None);
        }
        for slot in [3, 4] {
            assert_eq!(w.assemble(62, 31, slot, 120, 44), None);
        }
        assert_eq!(w.assemble(62, 31, 5, 120, 45), Some(42));
        assert_eq!(w.assemble(61, 31, 1, 121, 43), Some(42));
        assert_eq!(w.focus(42, 121), None);
        for t in 100..145 {
            assert_eq!(w.assemble(61, 32, 1, t, 48), None);
            assert_eq!(w.assemble(61, 32, 2, t, 49), None);
        }
        assert_eq!(w.assemble(61, 32, 1, 145, 48), Some(48));
    }

    #[test]
    fn shared_departure_and_next_warp_are_not_proof_of_cover() {
        let w = Wings::default();
        for t in 100..104 {
            for slot in [2, 23, 400, 577, 818] {
                assert_eq!(w.assemble(6001, 31, slot, t, 42 + slot as i64), None);
            }
        }
        assert_eq!(w.assemble(6001, 31, 577, 104, 48), Some(44));
        assert_eq!(w.assemble(6001, 31, 818, 104, 47), Some(44));
        assert_eq!(w.assemble(6001, 32, 47, 104, 42), None);
        assert_eq!(w.focus(44, 104), None);
        let from = Some(Destination {
            system: 31,
            place: Place::Belt(44),
        });
        let next = Destination {
            system: 31,
            place: Place::Belt(47),
        };
        w.share_leg(from, next, 577, 155);
        assert_eq!(w.local_route(31, 818, 156, from, |_| false), None);
        assert_eq!(w.local_route(31, 818, 156, from, |_| true), Some(next));
        assert_eq!(w.local_route(31, 818, 157, from, |_| true), None);
        assert_eq!(w.local_route(31, 23, 173, from, |_| true), None);
        assert_eq!(w.focus(47, 158), None);
    }
    #[test]
    fn pickups_require_a_clear_corridor_even_with_short_range_guards() {
        let me = Contact::default();
        let at = |x| Contact {
            pos: [x, 0., 0.],
            ..Default::default()
        };
        let guard = crate::catalog::Kind {
            acquire: 5400.,
            optimal: 800.,
            ..Default::default()
        };
        assert!(!blocks_pickup(&me, Some(&at(3000.)), &at(19000.), &guard));
        assert!(blocks_pickup(&me, Some(&at(35000.)), &at(19000.), &guard));
        assert!(blocks_pickup(&me, None, &at(19000.), &Default::default()));
        assert!(blocks_pickup(
            &me,
            None,
            &at(41000.),
            &crate::catalog::Kind {
                acquire: 41250.,
                ..guard
            }
        ));
    }
    #[test]
    fn a_late_arrival_and_a_pilot_already_searching_can_leave_together() {
        let w = Wings::default();
        assert_eq!(w.gather(0, 31, 1, 100, 42), None);
        assert_eq!(w.meet_waiting(1, 31, 6, 101, |_| true), None);
        assert_eq!(w.meet_waiting(0, 32, 6, 101, |_| true), None);
        assert_eq!(w.meet_waiting(0, 31, 1, 101, |_| true), None);
        assert_eq!(w.meet_waiting(0, 31, 6, 101, |_| false), None);
        assert_eq!(w.meet_waiting(0, 31, 6, 107, |_| true), None);
        assert_eq!(w.gather(0, 31, 1, 111, 45), None);
        let meeting = w.meet_waiting(0, 31, 6, 113, |_| true).unwrap();
        assert_eq!(meeting.place, Place::Belt(45));
        assert_eq!(w.gather(0, 31, 1, 114, 53), Some(45));
        assert_eq!(w.meet_waiting(0, 31, 6, 115, |_| true), None);
        assert_eq!(w.focus(45, 114), None);
    }
    #[test]
    fn one_available_miner_may_answer_a_current_solo_call() {
        let mut g = Gathering::default();
        assert_eq!(g.join(2, 100, 50), None);
        assert!(!g.offer(2, 101, 50));
        assert!(!g.offer(3, 101, 51));
        assert!(!g.offer(3, 108, 50));
        assert_eq!(g.join(2, 112, 50), None);
        assert!(g.offer(3, 113, 50));
        assert!(!g.offer(4, 114, 50));
        for time in 113..214 {
            assert_eq!(g.join(2, time, 50), None);
        }
        assert_eq!(g.join(3, 215, 50), Some(50));
        assert!(!g.offer(5, 215, 50));
        assert!(safe_for_starter(160., 3.13, 30000., 1));
        assert!(!safe_for_starter(160., 3.13, 30000., 0));
        assert!(!safe_for_starter(160., 0., 30000., 1));
    }
    #[test]
    fn a_late_patrol_member_has_a_destination_but_never_counts_as_cover() {
        let w = Wings::default();
        let d = Destination {
            system: 7,
            place: Place::Belt(42),
        };
        assert_eq!(w.propose(1, 27, 7, &[42], 100), Some(d));
        assert_eq!(w.invitation(1, 29, 101, None), Some((d, 3)));
        assert_eq!(w.invitation(1, 27, 101, None), None);
        assert_eq!(w.invitation(2, 52, 101, None), None);
        assert_eq!(w.invitation(1, 29, 101, Some(d)), None);
        assert_eq!(w.invitation(1, 29, 340, None), None);
        assert_eq!(w.focus(42, 101), None);
    }
    #[test]
    fn patrols_budget_the_remaining_invitation_time_for_travel_and_arrival() {
        let w = Wings::default();
        let dest = w.propose(7, 85, 4, &[42], 100).unwrap();
        let hops = |now| w.invitation(7, 86, now, None);
        assert_eq!(hops(108), Some((dest, 3)));
        assert_eq!(hops(109), Some((dest, 2)));
        assert_eq!(hops(172), Some((dest, 2)));
        assert_eq!(hops(173), Some((dest, 1)));
        assert_eq!(hops(236), Some((dest, 1)));
        assert_eq!(hops(237), Some((dest, 0)));
        assert_eq!(hops(300), Some((dest, 0)));
        assert_eq!(hops(301), None);
        assert_eq!(hops(341), None);
        assert_eq!(w.focus(42, 150), None);
    }
    #[test]
    fn fresh_sightings_bring_reinforcements_but_never_count_as_weapons() {
        let w = Wings::default();
        w.missed(71, 2, 100, Some(2));
        w.missed(71, 4, 115, Some(2));
        let plans = w.searched(116);
        assert!(plans.contains(&71));
        assert!(!plans.reinforce(71, 1));
        assert!(plans.reinforce(71, 2));
        assert!(plans.opportunity(71, 3));
        assert!(!w.searched(385).reinforce(71, 2));
        assert_eq!(w.focus(71, 116), None);
        w.engaged(71);
        assert!(plans.reinforce(71, 2));
        assert!(!w.searched(117).reinforce(71, 2));
        w.missed(72, 6, 118, None);
        assert!(!w.searched(119).opportunity(72, 16));
    }

    #[test]
    fn two_distinct_failed_searches_change_routing_until_a_real_engagement_or_expiry() {
        let w = Wings::default();
        w.missed(71, 5, 100, Some(6));
        w.missed(71, 5, 101, Some(6));
        assert!(w.searched(102).is_empty());
        w.missed(71, 6, 103, Some(6));
        assert!(w.searched(702).contains(&71));
        assert!(w.searched(703).is_empty());
        w.missed(72, 7, 800, Some(2));
        w.missed(72, 8, 1000, Some(2));
        assert!(w.searched(1001).is_empty());
        w.missed(72, 9, 1020, Some(2));
        assert!(w.searched(1021).contains(&72));
        w.engaged(72);
        assert!(w.searched(1022).is_empty());
    }

    #[test]
    fn simultaneous_patrols_choose_clear_belts_then_share_and_release_them() {
        let w = Wings::default();
        let choose = |group, now| {
            w.propose(group, group * 12 + 1, 9, &[71, 72], now)
                .unwrap()
                .place
        };
        assert_eq!(choose(0, 10), Place::Belt(71));
        assert_eq!(choose(1, 10), Place::Belt(72));
        assert_eq!(choose(2, 10), Place::Belt(71));
        assert_eq!(choose(3, 12), Place::Belt(72));
        assert_eq!(
            w.propose(4, 49, 9, &[71], 13).unwrap().place,
            Place::Belt(71)
        );
        assert_eq!(choose(5, 253), Place::Belt(71));
        assert!(w.propose(6, 73, 9, &[], 253).is_none());
        assert!(w.invitation(0, 2, 253, None).is_none());
    }
    #[test]
    fn pilots_leave_together_but_stale_slots_never_supply_cover() {
        let mut g = Gathering::default();
        assert_eq!(g.join(1, 100, 12), None);
        assert_eq!(g.join(2, 104, 14), None);
        assert_eq!(g.join(1, 106, 12), None);
        assert_eq!(g.join(2, 110, 14), None);
        assert_eq!(g.join(1, 112, 12), None);
        assert_eq!(g.join(2, 114, 14), Some(12));
        assert_eq!(g.join(1, 116, 15), Some(12));
        assert_eq!(g.join(3, 150, 15), None);
        for time in 151..245 {
            assert_eq!(g.join(3, time, 15), None);
        }
        assert_eq!(g.join(3, 245, 15), Some(15));
    }
    #[test]
    fn checking_alternate_contacts_never_publishes_or_refreshes_cover() {
        let w = Wings::default();
        let me = Report {
            at: 100,
            ship: 50,
            pos: [0.; 3],
            target: 70,
        };
        let other = Report { ship: 51, ..me };
        assert_eq!(w.cover(11, me), 0);
        assert!(w.focus(11, 100).is_none());
        assert_eq!(w.call_in(11, 1, other), 0);
        assert_eq!(w.cover(11, me), 1);
        assert_eq!(w.cover(11, Report { target: 71, ..me }), 0);
        assert_eq!(w.cover(11, Report { at: 107, ..me }), 0);
        assert!(w.focus(11, 107).is_none());
    }
    #[test]
    fn cover_is_volunteered_by_nearby_ships_and_expires() {
        let w = Wings::default();
        let a = Report {
            at: 100,
            ship: 5,
            pos: [0.; 3],
            target: 99,
        };
        let b = Report {
            at: 103,
            ship: 7,
            pos: [1100., 700., 900.],
            target: 99,
        };
        assert_eq!(w.call_in(11, 1, a), 0);
        assert_eq!(w.call_in(12, 2, b), 0);
        assert_eq!(w.focus(11, 103), Some(99));
        assert_eq!(w.focus(11, 120), None);
        assert_eq!(w.call_in(11, 2, Report { target: 100, ..b }), 0);
        assert_eq!(w.call_in(11, 2, b), 1);
        assert_eq!(w.call_in(11, 1, a), 1);
        w.leave(11, 1);
        assert_eq!(w.call_in(11, 2, b), 0);
        assert_eq!(
            w.call_in(
                11,
                1,
                Report {
                    pos: [41_000., 0., 0.],
                    ..a
                }
            ),
            0
        );
        assert_eq!(w.call_in(11, 1, Report { at: 110, ..a }), 0);
    }
    #[test]
    fn a_new_mining_frigate_can_take_small_opponents_but_not_an_elite_patrol() {
        let mut enemy = crate::catalog::Kind {
            bounty: 5000., hit_points: 180., damage: 5.2, weapon_cycle_ms: 2500.,
            ..Default::default()
        };
        assert_eq!(patrol_risk(&enemy, 0, Some(494.)), None);
        assert_eq!(patrol_risk(&enemy, 0, None), Some("no cover"));
        enemy.hit_points = 1950.;
        enemy.damage = 41.67;
        assert_eq!(patrol_risk(&enemy, 7, Some(494.)), Some("too strong for patrol"));
    }

    #[test]
    fn avoid_combined_salvos_and_only_engage_known_small_rockets_with_cover() {
        use crate::catalog::{Kind, Launcher};
        let mut target = Kind {
            launcher: Some(Launcher { volley: 33., period_ms: 7_500. }),
            hit_points: 225.,
            bounty: 6000.,
            ..Default::default()
        };
        assert_eq!(required_cover(&target), 6);
        target.damage = 8.;
        target.weapon_cycle_ms = 2000.;
        assert_eq!(required_cover(&target), u8::MAX);
        target.launcher = Some(Launcher { volley: 0., period_ms: 7_500. });
        assert_eq!(required_cover(&target), u8::MAX);
        target.launcher = None;
        assert_eq!(required_cover(&target), 2);
    }

    #[test]
    fn a_partial_patrol_can_wait_for_real_cover_without_lowering_the_safety_limit() {
        let wings = Wings::default();
        let report = |ship, at| Report {
            ship,
            at,
            pos: [0.; 3],
            target: 55,
        };
        let pirate = |hit_points, damage, bounty| crate::catalog::Kind {
            hit_points, damage, bounty, ..Default::default()
        };
        let risk = |friends| patrol_risk(&pirate(280., 10., 7000.), friends, None);
        for i in 0..3 {
            let friends = wings.call_in(42, i, report(100 + i, 1000 + i as u64));
            assert_eq!(risk(friends), Some("no cover"));
        }
        assert_eq!(risk(wings.call_in(42, 3, report(103, 1003))), None);
        assert_eq!(
            risk(wings.call_in(42, 3, report(103, 1010))),
            Some("no cover")
        );
        assert_eq!(
            patrol_risk(&pirate(1300., 37., 51000.), 0, None),
            Some("too strong for patrol")
        );
    }
    #[test]
    fn several_quick_hits_are_seen_before_the_static_withdrawal_threshold() {
        let mut watch = DamageWatch::default();
        assert!(!watch.falling_fast(10, 100, [1., 1., 1.]));
        assert!(!watch.falling_fast(10, 102, [0.84, 1., 1.]));
        assert!(watch.falling_fast(10, 104, [0.70, 1., 1.]));
        assert!(!withdraw([0.70, 1., 1.], true, None));
        assert!(!watch.falling_fast(11, 106, [0.10, 0.85, 1.]));
        assert!(watch.falling_fast(11, 109, [0., 0.70, 1.]));
        assert!(!watch.falling_fast(11, 200, [0., 0.50, 1.]));
        assert!(watch.falling_fast(11, 201, [0., 0.49, 0.96]));
    }
    #[test]
    fn workers_leave_under_attack_and_hunters_can_still_earn_ordinary_bounties() {
        assert!(fallback_needed(true, false, true, false, false).is_some());
        assert!(fallback_needed(false, false, true, false, false).is_some());
        assert!(fallback_needed(true, true, true, true, false).is_some());
        assert!(fallback_needed(true, true, true, false, true).is_some());
        assert!(fallback_needed(true, true, true, false, false).is_none());
        assert!(fallback_needed(true, false, false, false, false).is_none());
        assert!(safe_for_starter(155., 2.5, 4_000., 0));
        assert!(!safe_for_starter(180., 4.5, 4_000., 0));
        assert!(safe_for_starter(180., 4.5, 4_000., 1));
        assert!(withdraw([0.50, 1., 1.], true, None));
        assert!(withdraw([0., 0.73, 1.], true, Some(0.5)));
        assert!(withdraw([0.92, 1., 0.98], true, Some(0.3)));
    }
    #[test]
    fn rookie_protects_its_last_hull_and_only_extends_a_winning_fight() {
        assert!(withdraw([0.28, 1., 1.], true, None));
        assert!(withdraw([0.28, 1., 1.], true, Some(2.95)));
        assert!(!withdraw([0.28, 1., 1.], true, Some(2.2)));
        assert!(!withdraw([0.0, 0.98, 1.], true, Some(0.5)));
        assert!(!withdraw([0.0, 0.84, 1.], true, Some(0.5)));
        assert!(withdraw([0.0, 0.46, 1.], true, Some(0.5)));
        assert!(withdraw([0.0, 0.68, 1.], true, Some(1.9)));
        assert!(withdraw([0.0, 0.84, 1.], true, None));
        assert!(withdraw([0.02, 0.7, 1.], false, None));
    }
    #[test]
    fn distance_to_the_path_includes_both_endpoints() {
        let a = [0., 0., 0.];
        let b = [100., 0., 0.];
        assert!(!path_clear(a, b, [40., 2., 0.], 3.));
        assert!(!path_clear(a, b, [101., 2., 0.], 3.));
        assert!(path_clear(a, b, [40., -5., 0.], 3.));
        assert!(path_clear(a, b, [107., 0., 0.], 3.));
        assert!(!path_clear(a, a, a, 2.));
        assert!(!safe_for_starter(280., 10., 7000., 0));
        assert!(!safe_for_starter(225., 8.3, 6000., 1));
        assert!(safe_for_starter(160., 2.5, 4000., 1));
        assert!(safe_for_starter(280., 10., 7000., 5));
        assert!(!safe_for_starter(1300., 37., 51000., 12));
    }
}

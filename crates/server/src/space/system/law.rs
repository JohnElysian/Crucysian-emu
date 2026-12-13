//! Crucible aggression and its owner-side response. Timers are on the same
//! ordered heap as locks and weapon cycles.
use super::{Action, Owner, SystemTask, Timer, SelectedEvent, id, wire};
use super::super::npc::{CAPTAIN, COMMANDER, CONCORD, NpcType, OFFICER};
use super::entities::{CONCORD_LANDING_M, Kind};
use crate::{faction_war_service::enemy_militias, wars::Side};
use crucysian_domain::{ids::is_player_corporation, security::displayed_tenths};
use crucysian_simulation::{destiny::{AU, Vector}, recharge::SimTime100ns};
use crucysian_storage::{
    aggression::{Aggression, AGGRESSION_WINDOW}, character_histories::SecurityLoss, docked_capsule::CAPSULE_TYPE,
    killrights::{KillRight, KillRightChange},
};
use std::{collections::{BTreeMap, BTreeSet}, sync::Arc};

pub(super) const SECOND: i64 = 10_000_000;
/// One CONCORD squad: a frigate and a cruiser that hold the criminal, and a
/// battleship (the three ships of CCP's "Serious Security", 2008).
pub(super) const CONCORD_SQUAD: [u32; 3] = [OFFICER, CAPTAIN, COMMANDER];
/// Squads one criminal can draw, each landing this long after the last while the
/// criminal's ship still flies.
const CONCORD_SQUADS: usize = 3;
const CONCORD_REINFORCE_SECONDS: u64 = 6;
/// A squad that cannot land yet (its criminal is in warp or jumping) tries again.
const CONCORD_RETRY_SECONDS: u64 = 1;
pub(super) const NPC_WARP_FACTOR: i64 = 30;
const STAGING_M: f64 = 1_000_000.0;

/// A crime's security loss at 1.0 true security, and its entry in the client's
/// security log (00481:116-125). CCP's numbers from 2007, scaled by the system's
/// true security since 2008 ("Serious Security"), except a pod kill's.
struct Crime { loss: f64, scaled: bool, event: u32 }
const AGGRESSION: Crime = Crime { loss: 0.005, scaled: true, event: 76 };
const SHIP_KILL: Crime = Crime { loss: 0.02, scaled: true, event: 77 };
const POD_KILL: Crime = Crime { loss: 0.125, scaled: false, event: 78 };

#[derive(Default)]
pub(super) struct Law {
    entries: BTreeMap<u64, BTreeMap<Option<u64>, i64>>,
    expiry: BTreeMap<u64, i64>,
    changed: BTreeSet<u64>,
    responses: BTreeMap<u64, Response>,
    /// Holder, target and original issue time. These expire on wall time, even in flight.
    kill_rights: BTreeMap<u64, BTreeMap<u64, KillRight>>,
    /// The last unlawful attack of each pilot on each victim here.
    crimes: BTreeMap<(u64, u64), i64>,
}

struct Response {
    target: Option<i64>,
    members: Vec<i64>,
    squads: usize,
    seq: u64,
    phase: Phase,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase { Pending, Engaging, Holding, Leaving }

/// `fair_game` may be shot in anything; `flagged` by its aggression, only in a ship
/// (the client's `CanAttackFreely`, 00493:193-230).
fn legal_player_target(victim_is_pod: bool, fair_game: bool, flagged: bool) -> bool {
    fair_game || (!victim_is_pod && flagged)
}

pub(super) fn outlaw(rating: f64) -> bool { (rating * 10.0).round() <= -50.0 }

impl SystemTask {
    pub(super) fn high_security(&self) -> bool { displayed_tenths(self.statics.rows.security) >= 5 }

    pub(super) fn aggression_for(&self, character: u64) -> Vec<Aggression> {
        let cutoff = self.now.0.saturating_sub(AGGRESSION_WINDOW);
        self.law.entries.get(&character).into_iter().flatten()
            .filter(|(_, at)| **at > cutoff).map(|(victim, at)| Aggression { victim: *victim, at: *at }).collect()
    }
    pub(super) fn live_aggression(&self) -> Vec<(u64, Vec<Aggression>)> {
        self.law.entries.keys().filter_map(|&character| {
            let entries = self.aggression_for(character);
            (!entries.is_empty()).then_some((character, entries))
        }).collect()
    }
    pub(super) fn flag(&self, actor: u64, victim: Option<u64>) -> Option<i64> {
        self.law.entries.get(&actor)?.get(&victim).copied()
            .filter(|at| at.saturating_add(AGGRESSION_WINDOW) > self.now.0)
    }
    pub(super) fn criminal_seconds(&self, ship: u64) -> Option<i64> {
        let slim = &self.ships.get(&ship)?.slim;
        if !self.high_security() || u64::from(slim.type_id) == CAPSULE_TYPE { return None; }
        let left = self.flag(slim.character_id, None)?.saturating_add(AGGRESSION_WINDOW).saturating_sub(self.now.0);
        Some(left.saturating_add(SECOND - 1) / SECOND)
    }
    pub(super) fn sentry_target(&self, corporation: u64, ship: i64) -> bool {
        let Ok(ship) = u64::try_from(ship) else { return false };
        let Some(pilot) = self.ships.get(&ship) else { return false };
        let slim = &pilot.slim;
        outlaw(slim.security) || self.flag(slim.character_id, Some(corporation)).is_some()
            || u64::from(slim.type_id) != CAPSULE_TYPE && self.flag(slim.character_id, None).is_some()
    }
    /// Whom a patrol of this owner's attacks: criminals, whoever attacked one of its
    /// ships, and those the local faction's ships hunt.
    pub(super) fn patrol_target(&self, owner: u64, ship: i64) -> bool {
        let Ok(hull) = u64::try_from(ship) else { return false };
        let Some(pilot) = self.ships.get(&hull) else { return false };
        u64::from(pilot.slim.type_id) != CAPSULE_TYPE
            && (self.criminal_seconds(hull).is_some() || self.flag(pilot.slim.character_id, Some(owner)).is_some()
                || self.being_hunted(ship) || self.smuggling(hull, owner))
    }
    pub(super) fn restore_aggression(&mut self, character: u64, entries: Vec<Aggression>) {
        if entries.is_empty() { return; }
        let cutoff = self.now.0.saturating_sub(AGGRESSION_WINDOW);
        let live = self.law.entries.entry(character).or_default();
        for Aggression { victim, at } in entries.into_iter().filter(|row| row.at > cutoff) {
            let remembered = live.entry(victim).or_insert(at);
            *remembered = (*remembered).max(at);
        }
        self.queue_expiry(character);
        self.law.changed.insert(character);
    }
    pub(super) fn restore_kill_rights(&mut self, character: u64, rights: Vec<KillRight>) {
        if rights.is_empty() {
            return;
        }
        self.law.kill_rights.insert(
            character,
            rights
                .into_iter()
                .map(|r| (r.counterpart_character_id, r))
                .collect(),
        );
    }
    pub(super) fn kill_rights_of(&self, character: u64) -> Vec<KillRight> {
        let Some(rights) = self.law.kill_rights.get(&character) else {
            return Vec::new();
        };
        let now = crucysian_domain::clock::filetime_now().ok();
        rights
            .values()
            .copied()
            .filter(|r| now.is_none_or(|at| r.is_live_at(at)))
            .collect()
    }
    /// A right given or used up while its holder flies here.
    pub(super) fn kill_right_changed(&mut self, change: KillRightChange) {
        if !self.ships.values().any(|ship| ship.slim.character_id == change.holder) { return; }
        let held = self.law.kill_rights.entry(change.holder).or_default();
        if change.set {
            held.insert(
                change.target,
                KillRight {
                    counterpart_character_id: change.target,
                    issued_filetime: change.at,
                },
            );
        } else if held
            .get(&change.target)
            .is_some_and(|right| right.issued_filetime == change.at)
        {
            held.remove(&change.target);
        }
    }
    pub(super) fn criminal(&self, character: u64) -> bool { self.flag(character, None).is_some() }
    pub(super) fn unlawful_attack(&self, pilot: u64, victim: u64) -> bool {
        self.law.crimes.get(&(pilot, victim)).is_some_and(|at| at.saturating_add(AGGRESSION_WINDOW) > self.now.0)
    }
    pub(super) fn remove_aggression(&mut self, character: u64) {
        self.forget_standings(character);
        self.law.kill_rights.remove(&character);
        if self.law.entries.remove(&character).is_some() {
            self.law.changed.insert(character);
        }
        self.law.expiry.remove(&character);
        self.law.crimes.retain(|(criminal, _), _| *criminal != character);
    }
    /// Whether anyone here may be a criminal.
    pub(super) fn any_criminal(&self) -> bool {
        self.law.entries.values().any(|flags| flags.contains_key(&None))
    }
    fn queue_expiry(&mut self, character: u64) {
        let Some(at) = self.law.entries.get(&character).and_then(|row| row.values().min().copied()) else {
            self.law.entries.remove(&character);
            self.law.expiry.remove(&character);
            return;
        };
        let at = at.saturating_add(AGGRESSION_WINDOW);
        // A refresh only moves the earliest expiry forward. Let the existing
        // timer recompute it instead of inserting stale timers on every shot.
        if self.law.expiry.get(&character).is_some_and(|old| *old <= at) { return; }
        self.law.expiry.insert(character, at);
        let seq = self.combat.next_seq();
        self.combat.schedule(SimTime100ns(at), seq, Timer::Aggression { character, at });
    }
    pub(super) fn expire_aggression(&mut self, character: u64, at: i64) {
        if self.law.expiry.get(&character) != Some(&at) { return; }
        self.law.expiry.remove(&character);
        if let Some(flags) = self.law.entries.get_mut(&character) {
            let count = flags.len();
            let cutoff = self.now.0.saturating_sub(AGGRESSION_WINDOW);
            flags.retain(|_, at| *at > cutoff);
            if flags.len() != count { self.law.changed.insert(character); }
        }
        self.queue_expiry(character);
        if self.flag(character, None).is_none() {
            self.hold_concord(character);
        }
    }
    pub(super) fn flush_aggression(&mut self) {
        let changed = std::mem::take(&mut self.law.changed);
        if changed.is_empty() { return; }
        let pilots: Vec<_> = self.observers.iter().filter_map(|(character, observer)| observer.synced.then_some(*character)).collect();
        if pilots.is_empty() { return; }
        let rows = changed.into_iter().map(|id| (id, self.aggression_for(id))).collect::<Vec<_>>();
        self.notify_observed(&pilots, &Arc::new(SelectedEvent { name: "OnAggressionChange", arguments: Arc::new(wire::aggression_change(self.statics.system_id(), &rows)) }));
    }
    /// An offense against each of `victims` (directed entries; none: only `global`).
    fn record_offense(&mut self, ship: u64, character: u64, victims: &[u64], global: bool) {
        let entries = self.law.entries.entry(character).or_default();
        for &victim in victims {
            entries.insert(Some(victim), self.now.0);
        }
        if global { entries.insert(None, self.now.0); }
        self.queue_expiry(character);
        self.law.changed.insert(character);
        self.checkpoints.mark(ship, true);
        if global {
            // Guards act on global flags and outlaws, never on a
            // directed entry such as a theft.
            self.wake_guards(id(ship));
            if self.criminal_seconds(ship).is_some() { self.interrupt_warp_alignment(id(ship)); }
            self.enforce(ship, character);
        }
    }
    pub(super) fn offensive_activation(&mut self, ship: u64, target: i64) {
        let Some(attacker) = self.ships.get(&ship).map(|ship| &ship.slim) else { return };
        let character = attacker.character_id;
        let Some(owner) = self.combat.seats.get(&target).map(|seat| seat.owner) else { return };
        let (victim, free) = match owner {
            Owner::Pilot { character: victim, .. } if victim != character => {
                let Some(other) = self.ships.get(&(target as u64)).map(|ship| &ship.slim) else { return };
                let same_corp = attacker.corporation_id == other.corporation_id && is_player_corporation(other.corporation_id);
                let flagged = self.flag(victim, None).is_some() || self.flag(victim, Some(character)).is_some()
                    || self.flag(victim, Some(attacker.corporation_id)).is_some();
                let fair_game = outlaw(other.security)
                    || same_corp
                    || self.at_war(attacker, other)
                    || self
                        .law
                        .kill_rights
                        .get(&character)
                        .and_then(|rights| rights.get(&victim))
                        .is_some_and(|right| {
                            crucysian_domain::clock::filetime_now()
                                .is_ok_and(|now| right.is_live_at(now))
                        });
                (
                    victim,
                    legal_player_target(
                        u64::from(other.type_id) == CAPSULE_TYPE,
                        fair_game,
                        flagged,
                    ),
                )
            }
            Owner::Entity { corporation } => (corporation, corporation != CONCORD || self.entities.by_ball.get(&target).is_some_and(|entity| entity.kind == Kind::Sentry)),
            _ => return,
        };
        let unlawful = displayed_tenths(self.statics.rows.security) > 0 && !free;
        if unlawful { self.commit_crime(character, victim, target); }
        self.record_offense(ship, character, &[victim], unlawful);
    }
    /// A declared war, or the two sides of faction warfare.
    fn at_war(&self, shooter: &wire::ShipSlim, target: &wire::ShipSlim) -> bool {
        let side = |slim: &wire::ShipSlim| Side { corporation: slim.corporation_id, alliance: slim.alliance_id };
        shooter.war_faction_id.zip(target.war_faction_id).is_some_and(|(a, b)| enemy_militias(a as i64, b as i64))
            || crucysian_domain::clock::filetime_now().is_ok_and(|now| self.wars.hostile(side(shooter), side(target), now))
    }
    /// An unlawful attack costs security status when it starts a fight, not at every
    /// shot of it.
    fn commit_crime(&mut self, character: u64, victim: u64, target: i64) {
        let last = self.law.crimes.insert((character, victim), self.now.0);
        if last.is_none_or(|at| at.saturating_add(AGGRESSION_WINDOW) <= self.now.0) {
            self.lose_security(character, AGGRESSION, victim, target);
        }
    }
    /// The final blow on a pilot's ship costs its attacker security status, if the
    /// attack was unlawful.
    pub(super) fn punish_kill(&mut self, target: i64, attacker: i64) {
        let Some((criminal, victim)) = self.pilot_character(attacker).zip(self.pilot_character(target)) else { return };
        if !self.unlawful_attack(criminal, victim) { return; }
        let crime = if u64::from(self.ball_type(target)) == CAPSULE_TYPE { POD_KILL } else { SHIP_KILL };
        self.lose_security(criminal, crime, victim, target);
    }
    fn lose_security(&mut self, character_id: u64, crime: Crime, victim: u64, target: i64) {
        let scale = if crime.scaled { self.statics.rows.security.clamp(0.0, 1.0) } else { 1.0 };
        let Ok(occurred) = crucysian_domain::clock::filetime_now() else { return };
        self.record_loss(SecurityLoss {
            character_id, faction: None, occurred, event_type: crime.event, modification: -crime.loss * scale,
            victim, solar_system_id: self.statics.system_id(), type_id: self.ball_type(target),
        });
    }
    /// A faction thinks less of a pilot who destroyed one of its ships.
    pub(super) fn lose_faction_standing(&mut self, character_id: u64, faction: u64, loss: f64, victim: u64, target: i64) {
        let Ok(occurred) = crucysian_domain::clock::filetime_now() else { return };
        self.record_loss(SecurityLoss {
            character_id, faction: Some(faction), occurred, event_type: SHIP_KILL.event, modification: -loss,
            victim, solar_system_id: self.statics.system_id(), type_id: self.ball_type(target),
        });
    }
    fn record_loss(&mut self, loss: SecurityLoss) {
        if !self.profiles.record_security_loss(loss) { self.pending_losses_of_security.push(loss); }
    }
    pub(super) fn retry_security_losses(&mut self) {
        let work = &self.profiles;
        self.pending_losses_of_security.retain(|loss| !work.record_security_loss(*loss));
    }
    /// A pilot's new security status: the guards judge by it, and the grid's
    /// overviews show it.
    pub(super) fn security_changed(&mut self, character: u64, rating: f64) {
        let Some((&ship, info)) = self.ships.iter_mut().find(|(_, info)| info.slim.character_id == character) else { return };
        info.slim.security = rating;
        let actions = [Action::ShipSlimChange { slim: info.slim.clone() }];
        self.broadcast(&self.pilots_seeing(id(ship)), &actions);
        self.police_check(ship);
    }
    /// A take from someone else's container without rights:
    /// the owner and its player corporation may shoot the thief, nobody else; no
    /// CONCORD. Zero-sec has no theft (the client asks nothing there, 00493:316-317).
    pub(super) fn record_theft(&mut self, ship: u64, character: u64, owner: u64, corporation: Option<u64>) {
        if displayed_tenths(self.statics.rows.security) <= 0 || owner == character {
            return;
        }
        let victims: Vec<u64> = std::iter::once(owner).chain(corporation).collect();
        self.record_offense(ship, character, &victims, false);
    }
    pub(super) fn test_concord(&mut self, ship: u64) -> Result<(), &'static str> {
        let pilot = self.ships.get(&ship).ok_or("Use this in space.")?;
        if !self.high_security() { return Err("CONCORD does not respond below 0.5 security."); }
        if u64::from(pilot.slim.type_id) == CAPSULE_TYPE { return Err("CONCORD spares capsules."); }
        self.record_offense(ship, pilot.slim.character_id, &[], true);
        Ok(())
    }
    pub(super) fn law_arrival(&mut self, ship: u64) {
        if let Some(pilot) = self.ships.get(&ship) {
            let character = pilot.slim.character_id;
            if self.flag(character, None).is_some() {
                self.wake_guards(id(ship));
                self.enforce(ship, character);
            }
            self.police_check(ship);
        }
    }
    pub(super) fn law_departure(&mut self, character: u64, ship: i64) {
        self.police_departure(character, ship);
        if self.law.responses.get(&character).is_some_and(|r| r.target == Some(ship)) {
            self.hold_concord(character);
        }
    }
    pub(super) fn concord_target(&self, character: u64) -> Option<i64> {
        self.law.responses.get(&character)?.target
    }
    fn enforce(&mut self, ship: u64, character: u64) {
        if self.criminal_seconds(ship).is_none() { return; }
        let target = id(ship);
        if let Some(response) = self.law.responses.get_mut(&character) {
            if response.target == Some(target) { return; }
            if matches!(response.phase, Phase::Holding | Phase::Engaging) && !response.members.is_empty() {
                let seq = self.combat.next_seq();
                response.target = Some(target);
                response.phase = Phase::Engaging;
                response.seq = seq;
                let members = response.members.clone();
                for member in members { self.wake_entity(member); }
                self.combat.schedule(self.after_seconds(CONCORD_REINFORCE_SECONDS), seq, Timer::Concord { character, seq });
                return;
            }
            if response.phase == Phase::Leaving {
                response.target = Some(target);
                return;
            }
        }
        let band = displayed_tenths(self.statics.rows.security).clamp(5, 10) as usize - 5;
        let delay = self.npc_settings.concord_delays[band];
        // Compute the longest leg with Destiny's own warp curve, including the
        // evidence-backed backdated stamp, instead of giving the timer a second clock.
        let transit = CONCORD_SQUAD.into_iter().filter_map(|ty| self.npc_catalog.get(ty))
            .map(|ty| crucysian_simulation::destiny::Ballpark::entity_warp_steps(STAGING_M, ty.speed, NPC_WARP_FACTOR)).max().unwrap_or(1);
        let seq = self.combat.next_seq();
        self.law.responses.insert(character, Response { target: Some(target), members: Vec::new(), squads: 0, seq, phase: Phase::Pending });
        self.combat.schedule(self.after_seconds(delay.saturating_sub(transit)), seq, Timer::Concord { character, seq });
    }
    fn hold_concord(&mut self, character: u64) {
        let Some(response) = self.law.responses.get_mut(&character) else { return };
        match response.phase {
            Phase::Pending => { self.law.responses.remove(&character); }
            Phase::Engaging => {
                let members = response.members.clone();
                let seq = self.combat.next_seq();
                response.phase = Phase::Holding;
                response.target = None;
                response.seq = seq;
                self.combat.schedule(self.after_seconds(self.npc_settings.concord_hold), seq, Timer::Concord { character, seq });
                for member in members { self.quiet_entity(member); }
            }
            Phase::Leaving => { response.target = None; }
            _ => {}
        }
    }
    pub(super) fn concord_due(&mut self, character: u64, seq: u64) {
        let Some(response) = self.law.responses.get(&character).filter(|r| r.seq == seq) else { return };
        match response.phase {
            Phase::Pending | Phase::Engaging => {
                if response.squads >= CONCORD_SQUADS { return; }
                let pending = response.phase == Phase::Pending;
                let target = response.target.filter(|target| self.criminal_seconds(*target as u64).is_some());
                let Some((target, position)) = target.and_then(|target| Some((target, self.park.ball(target)?.position))) else {
                    if pending { self.law.responses.remove(&character); }
                    return;
                };
                let moving = self.park.in_warp(target) || self.ships.get(&(target as u64)).is_some_and(|ship| ship.jumping);
                let squad = CONCORD_SQUAD.into_iter().filter_map(|ty| self.npc_catalog.get(ty)).collect();
                let squad = if moving { None } else { self.land_squad(squad, Kind::Concord { character }, position) };
                let Some(response) = self.law.responses.get_mut(&character) else { return };
                let wait = match squad {
                    None => CONCORD_RETRY_SECONDS,
                    Some(squad) => {
                        response.phase = Phase::Engaging;
                        response.members.extend(squad);
                        response.squads += 1;
                        CONCORD_REINFORCE_SECONDS
                    }
                };
                if response.squads < CONCORD_SQUADS {
                    self.combat.schedule(self.after_seconds(wait), seq, Timer::Concord { character, seq });
                }
            }
            Phase::Holding => {
                let members = response.members.clone();
                self.law.responses.get_mut(&character).expect("holding response").phase = Phase::Leaving;
                for ball in members {
                    if let Some(position) = self.park.ball(ball).map(|b| b.position) {
                        let destination = self.random_point(position, AU);
                        self.entity_warp_out(ball, destination);
                    }
                }
            }
            _ => {}
        }
    }
    /// A squad warps in around `position`. None when the system has no room for it.
    pub(super) fn land_squad(&mut self, squad: Vec<Arc<NpcType>>, kind: Kind, position: Vector) -> Option<Vec<i64>> {
        let size = squad.len();
        let mut members = Vec::with_capacity(size);
        for ty in squad {
            let landing = self.random_point(position, CONCORD_LANDING_M);
            let staging = self.random_point(landing, STAGING_M);
            if let Ok(ball) = self.add_entity(ty, kind, staging, Some(landing), None) { members.push(ball); }
        }
        let whole = size > 0 && members.len() == size;
        if !whole { for ball in std::mem::take(&mut members) { self.remove_entity(ball, false); } }
        self.route_bubbles(Vec::new());
        whole.then_some(members)
    }
    pub(super) fn concord_removed(&mut self, character: u64, ball: i64) {
        let Some(response) = self.law.responses.get_mut(&character) else { return };
        response.members.retain(|id| *id != ball);
        if response.members.is_empty() && response.phase != Phase::Pending {
            let target = response.target;
            self.law.responses.remove(&character);
            if let Some(target) = target { self.enforce(target as u64, character); }
        }
    }
    pub(super) fn after_seconds(&self, seconds: u64) -> SimTime100ns {
        SimTime100ns(self.now.0.saturating_add(i64::try_from(seconds).unwrap_or(i64::MAX).saturating_mul(SECOND)))
    }
}

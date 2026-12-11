//! The empires' own law in high security: their police hunt pilots CONCORD thinks badly
//! of, their navies hunt their enemies, and their customs search ships at the gates.
//! Unlike CONCORD's fleet these can be fought and outrun. The client knows their words
//! (the `chat*Warning` and `chatDefaultCustoms*` messages) and that they jam cloaks
//! (`CantCloakPolicePursuit`); whom they hunt is a reconstruction from period guides
//! (docs/SECURITY_AND_BELT_NPCS.md), and so are the delays. Customs follow Tranquility
//! as Elysian EVE captured it: the fine and the lost standing come first, then a
//! question, and only the pilot who refuses is attacked.
use super::{SystemTask, Timer, entities::Kind, id};
use crate::faction_war_service::enemy_militias;
use crucysian_domain::{ids::gate_patrol_id, security::displayed_tenths};
use crucysian_protocol::exceptions::MessageParam;
use crucysian_simulation::destiny::AU;
use crucysian_storage::{customs::{CustomsSearch, Smuggled}, docked_capsule::CAPSULE_TYPE, standings::EmpireStandings};
use std::{collections::{BTreeMap, BTreeSet}, sync::Arc};

/// The worst security status welcome at 1.0, and how much worse is at each tenth below.
const WELCOME_AT_BEST: f64 = -2.0;
const WELCOME_PER_TENTH: f64 = 0.5;
/// A pilot a faction thinks less of than this is its enemy.
const ENEMY_STANDING: f64 = -5.0;
/// The clients of pilots who have just arrived are still loading.
const WARNING_SECONDS: u64 = 4;
/// Hunters whose quarry cannot be reached look again after this long.
const HUNT_RETRY_SECONDS: u64 = 2;
/// How long after coming through a gate a ship is searched.
const SEARCH_SECONDS: u64 = 15;
/// The customs ship at a gate that does the searching: its place among the patrols.
pub(super) const CUSTOMS_POST: usize = 3;
/// `factionID` and the start of the client's names for its warnings.
const VOICES: [(u64, &str); 4] =
    [(500_001, "chatCaldariState"), (500_002, "chatMinmatarRepublic"), (500_003, "chatAmarrEmpire"), (500_004, "chatGallenteFederation")];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Force { Police, Navy }

#[derive(Default)]
pub(super) struct Police {
    /// What the factions hold against each pilot here.
    standings: BTreeMap<u64, EmpireStandings>,
    hunts: BTreeMap<u64, Hunt>,
    searches: BTreeMap<u64, Search>,
    /// The ships that would not hand over what customs found.
    smugglers: BTreeMap<u64, (CustomsSearch, Vec<Smuggled>)>,
}
struct Hunt {
    ship: u64,
    force: Force,
    warned: bool,
    members: BTreeSet<i64>,
    seq: u64,
}
struct Search {
    officer: i64,
    seq: u64,
}

impl SystemTask {
    fn police_faction(&self) -> Option<u64> {
        self.statics.rows.faction_id.filter(|faction| self.high_security() && self.npc_catalog.forces.contains_key(faction))
    }
    /// Which of the local faction's forces hunts the ship.
    fn wanted_by(&self, ship: u64) -> Option<Force> {
        let faction = self.police_faction()?;
        let slim = &self.ships.get(&ship)?.slim;
        if u64::from(slim.type_id) == CAPSULE_TYPE { return None; }
        let standing = self.police.standings.get(&slim.character_id).map_or(0.0, |standings| standings.toward(faction));
        if standing < ENEMY_STANDING || slim.war_faction_id.is_some_and(|mine| enemy_militias(id(mine), id(faction))) {
            return Some(Force::Navy);
        }
        let tenths_below = 10 - displayed_tenths(self.statics.rows.security);
        (slim.security < WELCOME_AT_BEST - WELCOME_PER_TENTH * f64::from(tenths_below)).then_some(Force::Police)
    }
    pub(super) fn restore_standings(&mut self, character: u64, standings: EmpireStandings) {
        if standings.grudges.is_empty() { self.police.standings.remove(&character); } else { self.police.standings.insert(character, standings); }
    }
    pub(super) fn standings_of(&self, character: u64) -> EmpireStandings {
        self.police.standings.get(&character).cloned().unwrap_or_default()
    }
    /// A faction's opinion of a pilot here has changed.
    pub(super) fn standing_changed(&mut self, character: u64, faction: u64, rating: f64) {
        let Some(ship) = self.ship_of(character) else { return };
        let standings = self.police.standings.entry(character).or_default();
        if rating < 0.0 { standings.grudges.insert(faction, rating); } else { standings.grudges.remove(&faction); }
        self.police_check(ship);
    }
    fn ship_of(&self, character: u64) -> Option<u64> {
        self.ships.iter().find(|(_, info)| info.slim.character_id == character).map(|(ship, _)| *ship)
    }

    /// Hunt the ship, or stop hunting it, as the law now stands.
    pub(super) fn police_check(&mut self, ship: u64) {
        let Some(character) = self.ships.get(&ship).map(|info| info.slim.character_id) else { return };
        let force = self.wanted_by(ship);
        if self.police.hunts.get(&character).is_some_and(|hunt| Some(hunt.force) == force && hunt.ship == ship) { return; }
        self.end_hunt(character);
        let Some(force) = force else { return };
        let seq = self.combat.next_seq();
        self.police.hunts.insert(character, Hunt { ship, force, warned: false, members: BTreeSet::new(), seq });
        self.combat.schedule(self.after_seconds(WARNING_SECONDS), seq, Timer::Hunt { character, seq });
    }
    /// The pilot has left the system, or this ship.
    pub(super) fn police_departure(&mut self, character: u64, ship: i64) {
        let Ok(ship) = u64::try_from(ship) else { return };
        self.police.searches.remove(&ship);
        self.police.smugglers.remove(&ship);
        if self.police.hunts.get(&character).is_some_and(|hunt| hunt.ship == ship) { self.end_hunt(character); }
    }
    pub(super) fn forget_standings(&mut self, character: u64) { self.police.standings.remove(&character); }
    fn end_hunt(&mut self, character: u64) {
        let Some(hunt) = self.police.hunts.remove(&character) else { return };
        for ball in hunt.members {
            let Some(position) = self.park.ball(ball).map(|body| body.position) else { continue };
            let away = self.random_point(position, AU);
            self.entity_warp_out(ball, away);
        }
    }
    /// The ship a pilot's hunters are after.
    pub(super) fn hunted_ship(&self, character: u64) -> Option<i64> {
        self.police.hunts.get(&character).map(|hunt| id(hunt.ship))
    }
    /// Whether the empire's ships have this one in their sights.
    pub(super) fn hunted(&self, ship: i64) -> bool {
        self.police.hunts.values().any(|hunt| id(hunt.ship) == ship && !hunt.members.is_empty())
    }
    pub(super) fn being_hunted(&self, ship: i64) -> bool { self.police.hunts.values().any(|hunt| id(hunt.ship) == ship) }
    /// Whether the empire's ships want anyone here.
    pub(super) fn any_hunt(&self) -> bool { !self.police.hunts.is_empty() || !self.police.smugglers.is_empty() }

    pub(super) fn hunt_due(&mut self, character: u64, seq: u64) {
        let Some(hunt) = self.police.hunts.get_mut(&character).filter(|hunt| hunt.seq == seq && hunt.members.is_empty()) else { return };
        let (ship, force) = (hunt.ship, hunt.force);
        let ball = id(ship);
        let wait = if !std::mem::replace(&mut hunt.warned, true) {
            self.police_warning(character, force);
            self.wake_guards(ball);
            let band = displayed_tenths(self.statics.rows.security).clamp(5, 10) as usize - 5;
            self.npc_settings.concord_delays[band]
        } else {
            let out_of_reach = self.hidden(ball) || self.park.in_warp(ball) || self.departure_in_progress(ball)
                || self.ships.get(&ship).is_none_or(|info| info.jumping);
            let position = self.park.ball(ball).map(|body| body.position).filter(|_| !out_of_reach);
            let squad = self.police_faction().and_then(|faction| self.npc_catalog.forces.get(&faction)).map(|forces| match force {
                Force::Police => forces.police.clone(),
                Force::Navy => forces.navy.clone(),
            });
            let landed = position.zip(squad).and_then(|(position, squad)| self.land_squad(squad, Kind::Hunter { character }, position));
            if let Some(hunt) = self.police.hunts.get_mut(&character) && let Some(landed) = landed {
                hunt.members.extend(landed);
                return;
            }
            HUNT_RETRY_SECONDS
        };
        self.combat.schedule(self.after_seconds(wait), seq, Timer::Hunt { character, seq });
    }
    pub(super) fn hunter_removed(&mut self, character: u64, ball: i64) {
        let Some(hunt) = self.police.hunts.get_mut(&character) else { return };
        if !hunt.members.remove(&ball) || !hunt.members.is_empty() { return; }
        // More are on their way.
        let seq = hunt.seq;
        let band = displayed_tenths(self.statics.rows.security).clamp(5, 10) as usize - 5;
        self.combat.schedule(self.after_seconds(self.npc_settings.concord_delays[band]), seq, Timer::Hunt { character, seq });
    }
    fn police_warning(&self, character: u64, force: Force) {
        let faction = self.statics.rows.faction_id;
        let voice = VOICES.iter().find(|(id, _)| Some(*id) == faction).map_or("chatDefault", |(_, voice)| voice);
        let message = match force {
            Force::Police => format!("{voice}PoliceWarning"),
            Force::Navy => format!("{voice}MilitaryWarning"),
        };
        self.notice(character, &message, &[("owner", MessageParam::Int(id(character)))]);
    }

    /// A ship has come through a gate: the customs there may want a look at it.
    pub(super) fn customs_arrival(&mut self, ship: u64, gate: u64) {
        let Some(officer) = gate_patrol_id(id(gate), CUSTOMS_POST) else { return };
        let Some(chance) = self.entities.by_ball.get(&officer).map(|entity| entity.scan_chance()) else { return };
        let pod = self.ships.get(&ship).is_none_or(|info| u64::from(info.slim.type_id) == CAPSULE_TYPE);
        if pod || self.combat.rng.next_f64() >= chance { return; }
        let seq = self.combat.next_seq();
        self.police.searches.insert(ship, Search { officer, seq });
        self.combat.schedule(self.after_seconds(SEARCH_SECONDS), seq, Timer::Customs { ship, seq });
    }
    pub(super) fn search_due(&mut self, ship: u64, seq: u64) {
        if self.police.searches.get(&ship).is_none_or(|search| search.seq != seq) { return; }
        let Some(Search { officer, .. }) = self.police.searches.remove(&ship) else { return };
        let ball = id(ship);
        let there = self.park.bubble_of(ball).is_some() && self.park.bubble_of(ball) == self.park.bubble_of(officer)
            && !self.hidden(ball) && !self.park.in_warp(ball) && !self.departure_in_progress(ball);
        let Some(info) = self.ships.get(&ship).filter(|info| there && !info.jumping) else { return };
        let Some((faction, entity)) = self.police_faction().zip(self.entities.by_ball.get(&officer)) else { return };
        let Some(forbidden) = self.npc_catalog.forbidden(faction) else { return };
        let Ok(now_filetime) = crucysian_domain::clock::filetime_now() else { return };
        let search = CustomsSearch {
            character: info.slim.character_id, ship, system: self.statics.system_id(),
            security: f64::from(displayed_tenths(self.statics.rows.security)) / 10.0,
            context: info.context_revision, faction, officer: entity.slim.owner_id, detection: entity.detection(),
            seed: self.combat.rng.next_u64(), now_filetime, forbidden: Arc::clone(forbidden),
        };
        self.profiles.search_ship(search);
    }
    fn customs_notice(&self, search: &CustomsSearch, message: &str) {
        let fields = [("owner", MessageParam::Int(id(search.character))), ("faction", MessageParam::Owner(search.faction))];
        self.notice(search.character, message, &fields);
    }
    /// The pilot will not hand it over: customs open fire.
    pub(super) fn refuse_customs(&mut self, search: CustomsSearch, found: Vec<Smuggled>) {
        if self.ships.get(&search.ship).is_none_or(|info| info.slim.character_id != search.character) { return; }
        self.customs_notice(&search, "chatDefaultCustomsThreat");
        let ship = search.ship;
        self.police.smugglers.insert(ship, (search, found));
        self.wake_guards(id(ship));
    }
    /// Whether these customs fire on the ship.
    pub(super) fn smuggling(&self, ship: u64, officer: u64) -> bool {
        self.police.smugglers.get(&ship).is_some_and(|(search, _)| search.officer == officer)
    }
    /// A ship that customs fire on has jettisoned something.
    pub(super) fn goods_thrown_out(&self, ship: u64) {
        if let Some((search, found)) = self.police.smugglers.get(&ship) { self.profiles.search_again(search.clone(), found.clone()); }
    }
    /// It has nothing left that they want.
    pub(super) fn goods_gone(&mut self, ship: u64) {
        if let Some((search, _)) = self.police.smugglers.remove(&ship) { self.customs_notice(&search, "chatDefaultCustomsDiscard"); }
    }
    /// Destroying one of a faction's ships costs its destroyer the faction's standing
    /// (`entityFactionLoss`).
    pub(super) fn offend_faction(&mut self, target: i64, attacker: i64) {
        let Some(entity) = self.entities.by_ball.get(&target) else { return };
        let (loss, victim) = (entity.faction_loss(), entity.slim.owner_id);
        let (Some(faction), Some(character)) = (self.statics.rows.faction_id, self.pilot_character(attacker)) else { return };
        if loss > 0.0 && self.npc_catalog.faction_owners.get(&faction) == Some(&victim) {
            self.lose_faction_standing(character, faction, loss, victim, target);
        }
    }
}

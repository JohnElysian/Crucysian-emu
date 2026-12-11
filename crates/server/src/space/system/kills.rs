//! Who shot each pilot's ship, for its kill report, insurance and kill rights when
//! it is lost (`crucysian_storage::kills`).
use super::{Owner, SystemTask};
use crucysian_storage::{
    aggression::AGGRESSION_WINDOW,
    kills::{Attacker, Combatant, Kill, LossReport},
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

/// A hit's shooter and the type of what hit.
#[derive(Clone, Copy)]
pub(super) struct Shot {
    pub by: i64,
    pub weapon: u32,
}

/// A pilot, or an NPC type of a corporation.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Shooter {
    Pilot(u64),
    Npc(u64, u32),
}
struct Blows {
    who: Combatant,
    weapon: u32,
    damage: f64,
    at: i64,
}
#[derive(Default)]
struct Wounds {
    by: BTreeMap<Shooter, Blows>,
    last: Option<Shooter>,
}
/// By the ship shot. A ship that leaves the system takes its record with it.
#[derive(Default)]
pub(super) struct KillLog(HashMap<i64, Wounds>);

impl SystemTask {
    /// Remember a hit on a pilot's ship.
    pub(super) fn note_wound(&mut self, target: i64, shot: Shot, damage: f64) {
        if damage <= 0.0 || self.pilot_character(target).is_none() { return; }
        let Some((shooter, who)) = self.combatant(shot.by) else { return };
        let wounds = self.kill_log.0.entry(target).or_default();
        wounds.last = Some(shooter);
        let blows = wounds.by.entry(shooter)
            .or_insert_with(|| Blows { who: who.clone(), weapon: shot.weapon, damage: 0.0, at: 0 });
        blows.who = who;
        blows.weapon = shot.weapon;
        blows.damage += damage;
        blows.at = self.now.0;
    }
    pub(super) fn forget_wounds(&mut self, ship: i64) { self.kill_log.0.remove(&ship); }

    fn combatant(&self, ball: i64) -> Option<(Shooter, Combatant)> {
        if let Some(ship) = u64::try_from(ball).ok().and_then(|ship| self.ships.get(&ship)) {
            let slim = &ship.slim;
            return Some((Shooter::Pilot(slim.character_id), Combatant {
                character: Some(slim.character_id),
                corporation: Some(slim.corporation_id),
                alliance: slim.alliance_id,
                faction: slim.war_faction_id,
                ship_type: slim.type_id,
                security: Some(slim.security),
            }));
        }
        let Owner::Entity { corporation } = self.combat.seats.get(&ball)?.owner else { return None };
        let ship_type = self.ball_type(ball);
        Some((Shooter::Npc(corporation, ship_type), Combatant { corporation: Some(corporation), ship_type, ..Combatant::default() }))
    }

    /// How `ship` came to be lost. `shot`: its shooters killed it.
    /// What the hull is worth is the space service's to add.
    pub(super) fn loss_report(&mut self, ship: i64, character: u64, shot: bool) -> Arc<LossReport> {
        let wounds = self.kill_log.0.remove(&ship).unwrap_or_default();
        let criminal = self.criminal(character);
        let kill = shot.then(|| self.kill(ship, character, wounds)).flatten();
        Arc::new(LossReport { hull_value: None, criminal, kill })
    }
    fn kill(&self, ship: i64, victim: u64, wounds: Wounds) -> Option<Kill> {
        let (_, victim_ship) = self.combatant(ship)?;
        let cutoff = self.now.0.saturating_sub(AGGRESSION_WINDOW);
        let last = wounds.last?;
        let (mut final_blow, mut others, mut damage_taken) = (None, Vec::new(), 0.0);
        for (shooter, Blows { who, weapon, damage, at }) in wounds.by {
            if at <= cutoff { continue; }
            damage_taken += damage;
            let unlawful = who.character.is_some_and(|pilot| self.unlawful_attack(pilot, victim));
            let attacker = Attacker { who, weapon_type: weapon, damage, unlawful };
            if shooter == last { final_blow = Some(attacker); } else { others.push(attacker); }
        }
        // The largest shares first: a report keeps only as many as fit.
        others.sort_by(|a, b| b.damage.total_cmp(&a.damage));
        Some(Kill { victim: victim_ship, damage_taken, final_blow: final_blow?, others })
    }
}

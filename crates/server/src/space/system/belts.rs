//! Ambient pirate groups at stock asteroid and ice belt markers. Selection
//! uses the installed ordinary belt NPC types. The timers and weights are local
//! defaults where the 360229 spawn table is unavailable.
use super::{SystemTask, entities::Kind};
use super::super::{npc::NpcType, statics::{GROUP_ASTEROID_BELT, SystemStatics}};
use crucysian_domain::security;
use crucysian_simulation::destiny::{Mode, Vector};
use crucysian_storage::docked_capsule::CAPSULE_TYPE;
use std::{collections::BTreeMap, sync::Arc};

const SECOND: i64 = 10_000_000;
const BELT_RANGE: f64 = 85_000.0;
const CHECK_INTERVAL: i64 = 5 * SECOND;
const REFILL_DELAY: i64 = 15 * 60 * SECOND;
const NEW_GROUP_DELAY: i64 = 8 * 60 * SECOND;

struct Member {
    ty: Arc<NpcType>,
    home: Vector,
    live: Option<i64>,
    refill: i64,
}

struct Belt {
    position: Vector,
    members: Vec<Member>,
    available_at: i64,
}

pub(super) struct BeltRats {
    belts: BTreeMap<u64, Belt>,
    faction: &'static str,
    max_tier: usize,
    members: usize,
    next_check: i64,
}

impl BeltRats {
    pub(super) fn new(statics: &SystemStatics) -> Self {
        let rows = &statics.rows;
        let security = security::displayed_tenths(rows.security);
        let (max_tier, members) = match security {
            9.. => (0, 0),
            5..=8 => (1, 2),
            1..=4 => (2, 3),
            _ => (4, 3),
        };
        let faction = match rows.faction_id {
            Some(500_010 | 500_001) => "Guristas",
            Some(500_011 | 500_002) => "Angel Cartel",
            Some(500_012) => "Blood Raider",
            Some(500_019) => "Sansha",
            Some(500_020 | 500_004 | 500_009) => "Serpentis",
            Some(500_003) if matches!(rows.region_id, 10_000_020 | 10_000_043) => "Sansha",
            Some(500_003) => "Blood Raider",
            _ => match rows.region_id {
                10_000_058 => "Serpentis",
                10_000_060 | 10_000_063 => "Blood Raider",
                10_000_035 => "Guristas",
                10_000_047 => "Sansha",
                _ => "Angel Cartel",
            },
        };
        let belts = rows.celestials.iter().filter(|belt| members != 0 && belt.group_id == GROUP_ASTEROID_BELT)
            .map(|belt| (belt.id, Belt {
                position: belt.position,
                members: Vec::new(),
                available_at: 0,
            })).collect();
        Self { belts, faction, max_tier, members, next_check: 0 }
    }
}

impl SystemTask {
    pub(super) fn belt_rats_tick(&mut self) {
        if self.belt_rats.belts.is_empty() || self.now.0 < self.belt_rats.next_check {
            return;
        }
        self.belt_rats.next_check = self.now.0.saturating_add(CHECK_INTERVAL);
        let positions: Vec<_> = self.ships.iter()
            .filter(|(_, ship)| !ship.jumping && u64::from(ship.slim.type_id) != CAPSULE_TYPE)
            .filter_map(|(&id, _)| self.park.ball(id as i64))
            .filter(|ball| !matches!(ball.mode, Mode::Warp { .. }))
            .map(|ball| ball.position)
            .collect();
        let visited: Vec<_> = self.belt_rats.belts.iter()
            .filter(|(_, belt)| {
                positions.iter().any(|pilot| {
                    pilot.iter().zip(belt.position).map(|(&pilot, belt)| (pilot - belt).powi(2)).sum::<f64>()
                        <= BELT_RANGE.powi(2)
                })
            })
            .map(|(&id, _)| id)
            .collect();
        let live = self.entities.by_ball.values()
            .filter(|entity| matches!(entity.kind, Kind::Belt { .. })).count();
        let mut budget = self.npc_settings.system_max.saturating_sub(live);
        for id in visited {
            if budget == 0 {
                break;
            }
            self.populate_belt(id, &mut budget);
        }
    }

    fn populate_belt(&mut self, belt_id: u64, budget: &mut usize) {
        let belt = &self.belt_rats.belts[&belt_id];
        if belt.available_at > self.now.0 {
            return;
        }
        if belt.members.is_empty() {
            let Some(types) = self.npc_catalog.belt_rats.get(self.belt_rats.faction) else { return };
            let pool: Vec<_> = types.iter().filter(|ty| ty.tier <= self.belt_rats.max_tier).cloned().collect();
            if pool.is_empty() {
                return;
            }
            let center = belt.position;
            let mut members = Vec::with_capacity(self.belt_rats.members);
            for _ in 0..self.belt_rats.members {
                let index = (self.combat.rng.next_f64() * pool.len() as f64) as usize;
                let distance = 7_500.0 + self.combat.rng.next_f64() * 4_500.0;
                members.push(Member {
                    ty: Arc::clone(&pool[index]),
                    home: self.random_point(center, distance),
                    live: None,
                    refill: self.now.0,
                });
            }
            self.belt_rats.belts.get_mut(&belt_id).unwrap().members = members;
        }
        let missing: Vec<_> = self.belt_rats.belts[&belt_id].members.iter().enumerate()
            .filter(|(_, member)| member.live.is_none() && member.refill <= self.now.0)
            .take(*budget)
            .map(|(slot, member)| (slot, Arc::clone(&member.ty), member.home))
            .collect();
        for (slot, ty, home) in missing {
            match self.add_entity(ty, Kind::Belt { belt: belt_id, slot }, home, None, None) {
                Ok(ball) => {
                    self.belt_rats.belts.get_mut(&belt_id).unwrap().members[slot].live = Some(ball);
                    *budget -= 1;
                }
                Err(error) => eprintln!("space: belt {belt_id} could not spawn a pirate: {error:#}"),
            }
        }
    }

    pub(super) fn belt_rat_removed(&mut self, belt: u64, slot: usize, ball: i64) {
        let Some(belt) = self.belt_rats.belts.get_mut(&belt) else { return };
        let Some(member) = belt.members.get_mut(slot).filter(|member| member.live == Some(ball)) else { return };
        member.live = None;
        member.refill = self.now.0.saturating_add(REFILL_DELAY);
        if belt.members.iter().all(|member| member.live.is_none()) {
            belt.members.clear();
            belt.available_at = self.now.0.saturating_add(NEW_GROUP_DELAY);
        }
    }
}

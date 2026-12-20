//! Encounter rooms live in the system which owns their ships, deadlines,
//! gates and visibility. The only durable progression input is a kill from
//! the normal destruction path, acknowledged by the existing outbox.
use super::{
    MoveRefusal, OWNER_SYSTEM, Order, Place, SystemTask, entities::Kind, id, law::SECOND,
    losses::Cause, within_interaction_range,
};
use crate::space::keeper::{Arrival, resume_room};
use crate::{
    missions::{
        self,
        catalog::{DEFENCE_GROUP, Encounter, Enemy, landing, mix},
    },
    space::{
        npc::NpcType,
        statics::FixedSlim,
        wire::{Action, EncounterSlim},
    },
};
use crucysian_domain::ids::next_transient_id;
use crucysian_simulation::destiny::{Ball, FLAG_MASSIVE, Vector, normalize};
use crucysian_storage::{
    missions::{Installations, Kill, KillTarget, Mission},
    npc_bounties::BountyKill,
    space_events::SpaceEvent,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

type Visit = Result<(), &'static str>;
const REINFORCEMENT_DELAY: i64 = 6 * SECOND;
const RETRY: i64 = 5 * SECOND;
const NO_GATE: &str = "That acceleration gate is not part of your active assignment.";
const TOO_BUSY: &str =
    "The system cannot accept another encounter right now. Please try again shortly.";
const NOT_READY: &str = "Your ship must be in space, alive and out of warp.";
const LOCKED: &str =
    "This gate is locked. Destroy the remaining hostile ships in this pocket first.";

#[derive(Default)]
pub(super) struct Encounters {
    flights: BTreeMap<i64, Flight>,
    pub(super) scenery: HashMap<i64, EncounterSlim>,
    gates: HashMap<i64, (i64, usize)>,
    next: BTreeSet<(i64, i64, usize)>,
    pub(super) reserved: usize,
}
#[derive(Default)]
struct Grid {
    scenery: Vec<i64>,
    live: BTreeSet<i64>,
    awaiting: u64,
    triggered: bool,
    reserved: usize,
}
struct Flight {
    mission: Mission,
    plan: Arc<Encounter>,
    grids: BTreeMap<usize, Grid>,
}

fn plus(point: Vector, offset: Vector) -> Vector {
    std::array::from_fn(|i| point[i] + offset[i])
}
fn flight_error(reason: MoveRefusal) -> &'static str {
    match reason {
        MoveRefusal::Scrambled(_) => "You cannot warp while scrambled.",
        MoveRefusal::Criminal(_) => "You cannot warp while flagged as a criminal.",
        MoveRefusal::Cloaked => "You cannot warp while cloaked.",
        MoveRefusal::Disrupted { .. } => "A warp disruption field is preventing departure.",
        MoveRefusal::Physics(_) => "Your ship cannot follow that course right now.",
    }
}

fn hull(level: u8, index: u8, seed: u64) -> usize {
    let roll = seed % 100;
    match level {
        1 => 0,
        2 => {
            if index % 4 == 0 {
                2
            } else if roll < 60 {
                1
            } else {
                0
            }
        }
        3 => {
            if index % 3 == 0 {
                3
            } else if roll < 70 {
                2
            } else {
                1
            }
        }
        4 => {
            if index % 4 == 0 || roll < 15 {
                4
            } else if roll < 65 {
                3
            } else {
                2
            }
        }
        _ => {
            if index % 3 == 0 || roll < 65 {
                4
            } else {
                3
            }
        }
    }
}

impl SystemTask {
    fn pilot_present(&self, ship: u64, pilot: u64) -> bool {
        self.ships
            .get(&ship)
            .is_some_and(|s| s.slim.character_id == pilot && !s.jumping)
            && !self.departure_in_progress(id(ship))
            && !self.park.in_warp(id(ship))
            && self.combat.seats.get(&id(ship)).is_some_and(|s| !s.dying)
    }
    pub(super) fn visit_encounter(
        &mut self,
        ship: u64,
        mission: Mission,
        plan: Arc<Encounter>,
        arrival: Arrival,
    ) -> Visit {
        if !mission.accepted
            || u64::from(mission.agent.system) != self.statics.system_id()
            || mission.terms.mission != plan.terms.mission
            || mission.terms.targets != plan.terms.targets
            || !self.pilot_present(ship, mission.pilot)
        {
            return Err(NOT_READY);
        }
        let room = match arrival {
            Arrival::Reconnect => {
                let ball = self.park.ball(id(ship)).ok_or(NOT_READY)?;
                resume_room(mission, &plan, ball.position).ok_or(NO_GATE)?
            }
            Arrival::Warp(range) if !(0.0..=100000.).contains(&range) => {
                return Err("Invalid landing range.");
            }
            _ => 0,
        };
        let ticket = mission.id;
        let is_new = !self.encounters.flights.contains_key(&ticket);
        let flight = self
            .encounters
            .flights
            .entry(ticket)
            .or_insert_with(|| Flight {
                mission,
                plan,
                grids: BTreeMap::new(),
            });
        if flight.mission.pilot != mission.pilot || flight.mission.agent.id != mission.agent.id {
            return Err(NO_GATE);
        }
        // Never let an older worker snapshot roll back progress in this park.
        flight.mission.cleared |= mission.cleared;
        flight.mission.destroyed.merge(mission.destroyed);
        let result = self.visit_pocket(ship, ticket, room, arrival);
        if result.is_err() && is_new {
            self.close_encounter(ticket)
        }
        result
    }

    pub(super) fn use_acceleration_gate(&mut self, ship: u64, gate: i64) -> Visit {
        let &(ticket, room) = self.encounters.gates.get(&gate).ok_or(NO_GATE)?;
        let f = self.encounters.flights.get(&ticket).ok_or(NO_GATE)?;
        if !self.pilot_present(ship, f.mission.pilot) || !self.sees(id(ship), gate) {
            return Err(NO_GATE);
        }
        let body = self.park.ball(gate).ok_or(NO_GATE)?;
        let pilot = self.park.ball(id(ship)).ok_or(NOT_READY)?;
        if !within_interaction_range(pilot, body.position, body.radius.into()) {
            return Err("Approach within 2,500 m of the acceleration gate.");
        }
        if f.plan.pockets[room].mask() & !f.mission.cleared != 0 {
            return Err(LOCKED);
        }
        self.visit_pocket(ship, ticket, room + 1, Arrival::Warp(0.))?;
        // 00477 uses the gate as effect source and the activating ship as target.
        self.broadcast(
            &self.pilots_seeing(gate),
            &[Action::SpecialFx {
                ship: gate,
                target: Some(id(ship)),
                guid: b"effects.WarpGateEffect",
                start: true,
                active: false,
            }],
        );
        Ok(())
    }

    fn visit_pocket(&mut self, ship: u64, ticket: i64, room: usize, arrival: Arrival) -> Visit {
        let f = self.encounters.flights.get(&ticket).ok_or(NO_GATE)?;
        let mission = f.mission;
        if crucysian_domain::clock::filetime_now().map_or(true, |t| t >= mission.expires as u64) {
            return Err("This assignment has expired.");
        }
        let p = f.plan.pockets.get(room).ok_or(NO_GATE)?;
        let new = !f.grids.contains_key(&room);
        let spot = Place::Spot(landing(mission, room));
        if new {
            // Only guns run AI. Static industrial structures use the existing prop
            // bound. Keep enough room for the largest ship wave plus every
            // surviving defence, including towers that will appear on a trigger.
            let defences = p
                .props
                .iter()
                .filter(|p| {
                    p.group == DEFENCE_GROUP
                        && p.installation
                            .is_some_and(|slot| !mission.destroyed.contains(slot))
                })
                .count();
            let reserve = defences
                + p.enemies
                    .iter()
                    .filter(|e| mission.cleared & (1 << e.index) == 0)
                    .fold(BTreeMap::<u8, usize>::new(), |mut counts, e| {
                        *counts.entry(e.wave).or_default() += 1;
                        counts
                    })
                    .into_values()
                    .max()
                    .unwrap_or(0);
            if reserve > 0 {
                self.check_spawn_capacity(reserve)?
            }
            let mut grid = Grid {
                reserved: reserve,
                ..Default::default()
            };
            self.encounters.reserved += reserve;
            self.encounters
                .flights
                .get_mut(&ticket)
                .unwrap()
                .grids
                .insert(room, std::mem::take(&mut grid));
            if let Err(e) = self
                .add_scenery(ticket, room, false)
                .and_then(|_| self.launch_wave(ticket, room))
            {
                self.drop_pocket(ticket, room);
                return Err(e);
            }
        }
        let order = match arrival {
            Arrival::Warp(range) => Order::WarpTo { to: spot, range },
            Arrival::Approach => Order::GotoPlace { to: spot },
            Arrival::Reconnect => {
                self.route_bubbles(Vec::new());
                return Ok(());
            }
        };
        if let Err(reason) = self.apply(ship, order) {
            if new {
                self.drop_pocket(ticket, room)
            }
            return Err(flight_error(reason));
        }
        self.route_bubbles(Vec::new());
        Ok(())
    }

    fn add_scenery(&mut self, ticket: i64, room: usize, triggered: bool) -> Visit {
        let f = self.encounters.flights.get(&ticket).ok_or(NO_GATE)?;
        if triggered && f.grids.get(&room).ok_or(NO_GATE)?.triggered {
            return Ok(());
        }
        let mission = f.mission;
        let point = landing(mission, room);
        let plan = Arc::clone(&f.plan);
        let mut additions = Vec::new();
        let result = (|| {
            for prop in plan.pockets[room]
                .props
                .iter()
                .filter(|p| p.triggered == triggered)
            {
                if prop
                    .installation
                    .is_some_and(|slot| mission.destroyed.contains(slot))
                {
                    continue;
                }
                let ball = next_transient_id().ok_or(TOO_BUSY)?;
                let flags = if prop.massive { FLAG_MASSIVE } else { 0 };
                let position = plus(point, prop.at);
                self.park
                    .add(Ball::rigid(ball, prop.radius, position, flags))
                    .map_err(|_| TOO_BUSY)?;
                additions.push((ball, *prop));
                if let Some(slot) = prop.installation {
                    let ty = self
                        .npc_catalog
                        .get(prop.ty)
                        .filter(|ty| ty.stationary && ty.group == prop.group)
                        .ok_or("This site's installation profile is unavailable.")?;
                    let owner = *self
                        .npc_catalog
                        .faction_owners
                        .get(&u64::from(plan.pirate_faction))
                        .ok_or("This site's owning faction is unavailable.")?;
                    self.install_entity(
                        ball,
                        owner,
                        ty,
                        Kind::Installation { ticket, slot },
                        position,
                        None,
                    )
                    .map_err(|_| TOO_BUSY)?;
                    self.wake_entity(ball);
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            for (ball, _) in additions {
                self.remove_site_object(ball);
            }
            return Err(e);
        }
        let grid = self
            .encounters
            .flights
            .get_mut(&ticket)
            .unwrap()
            .grids
            .get_mut(&room)
            .unwrap();
        for (ball, prop) in additions {
            grid.scenery.push(ball);
            let gate_direction = prop.exit.then(|| {
                // AlignToDirection (00745:277) puts -dunDirection on the
                // model's +Z launch axis. Send the vector back to the gate,
                // so the rails point from its placed position to the warp exit.
                let from = plus(point, prop.at);
                let to = landing(mission, room + 1);
                normalize(std::array::from_fn(|axis| from[axis] - to[axis]))
            });
            let fixed = if let Some(entity) = self.entities.by_ball.get(&ball) {
                entity.slim.clone()
            } else {
                FixedSlim {
                    item_id: ball as u64,
                    type_id: prop.ty,
                    group_id: prop.group,
                    owner_id: OWNER_SYSTEM,
                    corporation_id: None,
                    jumps: None,
                }
            };
            self.encounters.scenery.insert(
                ball,
                EncounterSlim {
                    gate_direction,
                    rotation: prop.rotation,
                    fixed,
                },
            );
            if prop.exit {
                self.encounters.gates.insert(ball, (ticket, room));
            }
        }
        grid.triggered |= triggered;
        Ok(())
    }

    fn remove_site_object(&mut self, ball: i64) {
        self.encounters.gates.remove(&ball);
        self.encounters.scenery.remove(&ball);
        if self.entities.by_ball.contains_key(&ball) {
            self.remove_entity(ball, None);
        } else if self.park.ball(ball).is_some() {
            self.forget_targeting(ball);
            self.park.remove(ball);
        }
    }

    fn choose_hostile(&self, pirates: &'static str, m: Mission, e: Enemy) -> Option<Arc<NpcType>> {
        let seed = mix(m.id as u64 ^ e.seed ^ u64::from(e.index));
        let tier = hull(m.agent.level, e.index, seed);
        self.npc_catalog
            .encounter_type(pirates, tier, m.agent.level, mix(seed))
    }

    fn launch_wave(&mut self, ticket: i64, room: usize) -> Visit {
        let f = self.encounters.flights.get(&ticket).ok_or(NO_GATE)?;
        let grid = f.grids.get(&room).ok_or(NO_GATE)?;
        if !grid.live.is_empty() || grid.awaiting != 0 {
            return Ok(());
        }
        let m = f.mission;
        let plan = Arc::clone(&f.plan);
        let pocket = &plan.pockets[room];
        let mut left = pocket
            .enemies
            .iter()
            .filter(|e| (1u64 << e.index) & m.cleared == 0);
        let Some(wave) = left.clone().next().map(|e| e.wave) else {
            // On reconnect the trigger may already have fired and all ships
            // may be dead. Surviving installations must still be present.
            return self.add_scenery(ticket, room, true);
        };
        let center = landing(m, room);
        let mut batch = Vec::new();
        for e in left.by_ref().take_while(|e| e.wave == wave) {
            let ty = self
                .choose_hostile(plan.pirates, m, *e)
                .ok_or("The mission fleet is unavailable.")?;
            let kind = Kind::Mission {
                ticket,
                room,
                slot: e.index,
                acquire: e.acquire.map(|v| v as u32),
                orbit: e.orbit.map(|v| v as u32),
            };
            // Separate ships at a shared anchor, outside the anchor's hull.
            let radius = pocket
                .props
                .iter()
                .filter(|p| p.at == e.at && p.massive)
                .map(|p| p.radius)
                .fold(0f32, f32::max);
            let angle = 2.399963229728653 * f64::from(e.index);
            let r = f64::from(radius + ty.radius) + 800.;
            let offset = [
                r * angle.cos(),
                (f64::from(e.index % 3) - 1.) * 350.,
                r * angle.sin(),
            ];
            batch.push((ty, kind, plus(plus(center, e.at), offset)));
        }
        if wave > 0 || pocket.enemies.iter().all(|e| e.wave == 0) {
            self.add_scenery(ticket, room, true)?
        }
        let mut placed = Vec::new();
        for (ty, kind, pos) in batch {
            match self.add_entity(ty, kind, pos, None, None) {
                Ok(ball) => placed.push(ball),
                Err(err) => {
                    for ball in placed {
                        self.remove_entity(ball, None)
                    }
                    eprintln!("encounter {ticket} room {room} could not place ship: {err:#}");
                    return Err(TOO_BUSY);
                }
            }
        }
        self.encounters
            .flights
            .get_mut(&ticket)
            .unwrap()
            .grids
            .get_mut(&room)
            .unwrap()
            .live
            .extend(placed);
        Ok(())
    }

    pub(super) fn mission_destruction(
        &mut self,
        ball: i64,
        kind: Kind,
        cause: Cause,
        ty: &NpcType,
    ) {
        if let Kind::Installation { ticket, slot } = kind {
            // /nuke submits a single mask for every affected assignment.
            if !matches!(cause, Cause::Nuke { .. }) {
                let mut hits = Installations::default();
                hits.insert(slot);
                self.destroy_installations(ticket, hits, cause.shooter().map(|ball| (ball, ty)));
            }
            return;
        }
        let Kind::Mission {
            ticket, room, slot, ..
        } = kind
        else {
            return;
        };
        let now = crucysian_domain::clock::filetime_now()
            .ok()
            .and_then(|v| i64::try_from(v).ok());
        let shooter = cause.shooter().and_then(|a| self.pilot_character(a));
        let Some(f) = self.encounters.flights.get_mut(&ticket) else {
            return;
        };
        let Some(grid) = f.grids.get_mut(&room) else {
            return;
        };
        if !grid.live.remove(&ball) {
            return;
        }
        // /nuke reaches the same destruction path without a shooter. Record
        // the objective but issue no bounty or loot to the GM. Ordinary
        // despawn (including disconnect) never calls mission_destruction.
        let Some(now) = now else {
            self.encounters
                .next
                .insert((self.now.0 + RETRY, ticket, room));
            return;
        };
        grid.awaiting |= 1 << slot;
        let m = f.mission;
        self.record_mission_kill(m, KillTarget::Ship(slot), now, shooter.map(|id| (id, ty)));
    }

    pub(super) fn destroy_installations(
        &mut self,
        ticket: i64,
        hits: Installations,
        attacker: Option<(i64, &NpcType)>,
    ) {
        let shooter = attacker.and_then(|(ball, ty)| self.pilot_character(ball).map(|id| (id, ty)));
        let Some(f) = self.encounters.flights.get_mut(&ticket) else {
            return;
        };
        f.mission.destroyed.merge(hits);
        let m = f.mission;
        let Some(now) = crucysian_domain::clock::filetime_now()
            .ok()
            .and_then(|v| i64::try_from(v).ok())
        else {
            return;
        };
        self.record_mission_kill(m, KillTarget::Installations(hits), now, shooter);
    }

    fn record_mission_kill(
        &mut self,
        m: Mission,
        target: KillTarget,
        now: i64,
        shooter: Option<(u64, &NpcType)>,
    ) {
        let bounty = shooter
            .filter(|(_, ty)| ty.bounty_minor > 0)
            .map(|(character_id, ty)| BountyKill {
                character_id,
                solar_system_id: u64::from(m.agent.system),
                type_id: ty.id,
                amount_minor: ty.bounty_minor,
                now_filetime: now,
            });
        self.record_event(SpaceEvent::MissionKill(Kill {
            pilot: m.pilot,
            assignment: m.id,
            system: m.agent.system,
            target,
            now,
            bounty,
        }));
    }

    pub(super) fn confirmed_hostile(&mut self, ticket: i64, slot: u8) {
        let Some(f) = self.encounters.flights.get_mut(&ticket) else {
            return;
        };
        let flag = 1u64 << slot;
        f.mission.cleared |= flag;
        let m = f.mission;
        let Some((&room, grid)) = f.grids.iter_mut().find(|(_, g)| g.awaiting & flag != 0) else {
            return;
        };
        grid.awaiting &= !flag;
        if !grid.live.is_empty() || grid.awaiting != 0 {
            return;
        }
        let msg = if m.complete() {
            "Mission objective complete. Return to your agent for payment."
        } else if f.plan.pockets[room].mask() & !m.cleared == 0 {
            "Pocket clear. The acceleration gate is unlocked."
        } else {
            self.encounters
                .next
                .insert((self.now.0 + REINFORCEMENT_DELAY, ticket, room));
            "Hostile reinforcements are inbound."
        };
        if let Ok(event) = missions::changed(m.agent.id, "modified", self.limits) {
            self.hub.notify(&[m.pilot], &event)
        }
        if let Ok(event) = missions::notice(msg, self.limits) {
            self.hub.notify(&[m.pilot], &event)
        }
    }

    pub(super) fn encounter_tick(&mut self) {
        let mut changed = false;
        for _ in 0..16 {
            let Some(&(due, ticket, room)) = self.encounters.next.first() else {
                break;
            };
            if due > self.now.0 {
                break;
            }
            self.encounters.next.pop_first();
            if !self.encounters.flights.contains_key(&ticket) {
                continue;
            }
            if self.launch_wave(ticket, room).is_err() {
                self.encounters
                    .next
                    .insert((self.now.0 + RETRY, ticket, room));
            } else {
                changed = true
            }
        }
        if changed {
            self.route_bubbles(Vec::new())
        }
    }

    fn drop_pocket(&mut self, ticket: i64, room: usize) {
        let Some(grid) = self
            .encounters
            .flights
            .get_mut(&ticket)
            .and_then(|f| f.grids.remove(&room))
        else {
            return;
        };
        self.encounters.reserved -= grid.reserved;
        for ball in grid.live {
            self.remove_entity(ball, None)
        }
        for ball in grid.scenery {
            self.remove_site_object(ball);
        }
    }
    pub(super) fn close_encounter(&mut self, ticket: i64) {
        let Some(f) = self.encounters.flights.get(&ticket) else {
            return;
        };
        for room in f.grids.keys().copied().collect::<Vec<_>>() {
            self.drop_pocket(ticket, room)
        }
        self.encounters.flights.remove(&ticket);
        self.encounters.next.retain(|&(_, id, _)| id != ticket);
    }

    pub(super) fn release_encounters(&mut self, pilot: u64) {
        if self.encounters.flights.is_empty() {
            return;
        }
        let closed = self
            .encounters
            .flights
            .iter()
            .filter_map(|(&k, f)| (f.mission.pilot == pilot).then_some(k))
            .collect::<Vec<_>>();
        for ticket in closed {
            self.close_encounter(ticket)
        }
    }
}

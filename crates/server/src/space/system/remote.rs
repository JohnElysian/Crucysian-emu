//! Effects on another ship (incoming effects): a cycle whose
//! effect modifies its target lands those modifiers in the target's profile, through
//! the target seat's `incoming` and a profile job; its events on the target (remote
//! repairs, transfers, neutralizers) are the cycle's own (`run_events`).
//!
//! A chanced effect (`rangeChance`, `electronicChance` or `propulsionChance`: ECM,
//! damps, disruptors, painters) is judged at every cycle start as godma's
//! `EffectRepeater` judges it on the activating pilot's client (00109:1282-1477): the
//! same `WichmannHill` from the seed godma is sent (`OnGodmaShipEffect`'s
//! `randomSeed`), three draws per cycle (`CheckApplyModifiers`), the range chance
//! from the surface distance (`DistanceBetween`, 00318:832-838) and the module's
//! range and falloff, the electronic chance from its strength bonuses against the
//! target's sensor strengths. So the jam the server applies is the one the client
//! shows. A cycle that lands applies the modifiers for that cycle; one that does not
//! removes them. An ECM that lands jams the target: its locks end (`clear`) and new
//! ones are refused with `TargetingSystemsBeingJammed`.
//!
//! The repeater runs only on the activating pilot's client: on any other client
//! godma has no entry for the module (`effectsByItemEffect[itemID]`, 00109:1291), so
//! `OnGodmaShipEffect` goes to the activating pilot alone. The client measures from
//! its own interpolated ballpark, the server from the park after the last Evolve.
//! A dummy has no world for modifiers to land in: it is never webbed or painted
//! (its events and a jam still apply).
use super::{SystemTask, surface_distance};
use crate::space::combat::{Incoming, Owner, activation::Cycle, godma_wire::ewar_event, profile::ELECTRONIC_ATTRIBUTES, targeting::TargetEvent};
use crate::space::{combat::profile::IncomingSource, npc};
use crucysian_simulation::combat::{EwCycle, EwRange, ew_cycle_lands};

/// Targeted player ECM (`ewTestEffectJam`, cache 800005). The electronic-chance
/// flag also occurs on burst and NPC effects with different activation rules.
const PLAYER_ECM_JAM: u32 = 1358;
/// `warpScrambleStatus` in the verified attribute table (800004).
const WARP_SCRAMBLE_STATUS: u32 = 104;

/// The client's name for an effect as electronic warfare on its own ship
/// (`ewarStates`, 00006:89-110), and for a scramble or a jam its HUD timer
/// (00300:117-119). Players' modules and NPCs' effects by their IDs (cache 800005).
fn ewar(effect: u32) -> Option<(&'static [u8], Option<&'static [u8]>)> {
    Some(match effect {
        39 | 563 | 2481 | 3604 | 3725 | npc::SCRAM => (b"warpScrambler", Some(b"propulsion")),
        575 | 586 | 2480 | npc::WEB => (b"webify", None),
        PLAYER_ECM_JAM | 1752 | npc::ENTITY_JAM | npc::JAM => (b"electronic", Some(b"electronic")),
        837 | 1878 | 3584 => (b"ewRemoteSensorDamp", None),
        1877 | 3555 | 3690 | 3697 => (b"ewTrackingDisrupt", None),
        1549 | 1879 => (b"ewTargetPaint", None),
        3250 | npc::DRAIN => (b"ewEnergyVampire", None),
        2303 | 3003 => (b"ewEnergyNeut", None),
        _ => return None,
    })
}

impl SystemTask {
    /// Tell the target's pilot what electronic warfare `cycle` puts on their ship:
    /// its icon from the first cycle that lands until one does not or the module
    /// stops, and a jam's timer at each cycle.
    pub(super) fn show_ewar(&mut self, ship: i64, cycle: &mut Cycle, lands: bool) {
        let Some((icon, timer)) = ewar(cycle.program.effect) else { return };
        if !lands && !cycle.shown { return; }
        let Some((target, pilot)) = cycle.target.and_then(|target| Some((target, self.pilot_character(target)?))) else { return };
        let duration_ms = cycle.duration as f64 / crate::space::combat::activation::TICKS_PER_MS;
        for &module in &cycle.members {
            let of = (ship, module, target);
            let icon = match (lands, cycle.shown) {
                (true, true) => None,
                (true, false) => Some(("OnEwarStart", icon, None)),
                (false, _) => Some(("OnEwarEnd", icon, None)),
            };
            let timer = timer.map(|timer| if lands {
                ("OnJamStart", timer, Some((cycle.started, duration_ms)))
            } else {
                ("OnJamEnd", timer, None)
            });
            for (name, kind, time) in icon.into_iter().chain(timer) {
                match ewar_event(name, of, kind, time, self.limits) {
                    Ok(event) => self.hub.notify(&[pilot], &event),
                    Err(error) => eprintln!("space: {name} for {pilot} not built: {error:#}"),
                }
            }
        }
        cycle.shown = lands;
    }
    /// At a cycle's start: a chanced cycle is judged, then the effect's modifiers
    /// land on the target or leave it, and a landing ECM jams it. Whether it landed.
    pub(super) fn reach_target(&mut self, ship: i64, cycle: &mut Cycle) -> bool {
        let program = std::sync::Arc::clone(&cycle.program);
        let Some(target) = cycle.target else { return false };
        if !(program.modifies_target() || program.chanced()) {
            return true;
        }
        let master = cycle.members.first().copied().unwrap_or(0);
        let lands = match cycle.rng.as_mut() {
            None => true,
            // godma draws nothing while either ball is missing (`VerifyBalls`).
            Some(rng) => self.ew_inputs(ship, target, master).is_some_and(|(range, electronic)| {
                let judged = EwCycle {
                    range_chance: program.policy.range_chance,
                    electronic_chance: program.policy.electronic_chance,
                    propulsion_chance: program.policy.propulsion_chance,
                    range,
                    electronic: &electronic,
                    propulsion: &[],
                };
                ew_cycle_lands(rng, &judged)
            }),
        };
        let Some(seat) = self.combat.seats.get(&ship) else { return false };
        let source = match seat.owner {
            Owner::Pilot { .. } => seat.world.clone().map(IncomingSource::World),
            Owner::Entity { .. } => Some(IncomingSource::Entity(std::sync::Arc::clone(&seat.profile))),
            Owner::Dummy => None,
        };
        let landing: Vec<(u64, Option<Incoming>, bool)> = cycle
            .members
            .iter()
            .map(|member| {
                let module = seat.profile.modules.get(member);
                let incoming = source.as_ref().zip(module).map(|(source, module)| Incoming {
                    item: *member,
                    type_id: module.type_id,
                    effect: program.effect,
                    source: source.clone(),
                });
                let scrambles = program.modifiers.iter().any(|plan| plan.target_attribute == WARP_SCRAMBLE_STATUS);
                (*member, incoming.filter(|_| program.modifies_target()), scrambles)
            })
            .collect();
        let Some(goal) = self.combat.seats.get_mut(&target) else { return false };
        let before = goal.incoming_modules();
        let was_jammed = !goal.jammers.is_empty();
        let was_scrambled = !goal.scramblers.is_empty();
        for (member, incoming, scrambles) in landing {
            match incoming.filter(|_| lands) {
                Some(incoming) => {
                    goal.incoming.insert(member, incoming);
                }
                None => {
                    goal.incoming.remove(&member);
                }
            }
            if lands && matches!(program.effect, PLAYER_ECM_JAM | npc::JAM | npc::ENTITY_JAM) {
                goal.jammers.insert(member);
            } else {
                goal.jammers.remove(&member);
            }
            if lands && scrambles {
                goal.scramblers.insert(member, ship);
            } else {
                goal.scramblers.remove(&member);
            }
        }
        let changed = before != goal.incoming_modules();
        let cancel = !was_scrambled && !goal.scramblers.is_empty();
        if !was_jammed && !goal.jammers.is_empty() {
            self.clear_locks(target);
            self.tell(target, TargetEvent::Clear, None);
        }
        if changed {
            self.request_profile(target);
        }
        if cancel { self.interrupt_warp_alignment(target); }
        lands
    }
    /// A cycle's stop: its modifiers and jam leave the target.
    pub(super) fn release_target(&mut self, cycle: &Cycle) {
        let Some(target) = cycle.target else { return };
        let Some(goal) = self.combat.seats.get_mut(&target) else { return };
        let before = goal.incoming.len();
        for member in &cycle.members {
            goal.incoming.remove(member);
            goal.jammers.remove(member);
            goal.scramblers.remove(member);
        }
        if goal.incoming.len() != before {
            self.request_profile(target);
        }
    }
    /// What godma's repeater reads for one cycle (00109:1398-1470): the range test
    /// when the effect has range and falloff attributes, and the module's strength
    /// bonuses paired with the target's sensor strengths. None while either ball or
    /// seat is missing.
    fn ew_inputs(&self, ship: i64, target: i64, module: u64) -> Option<(Option<EwRange>, Vec<(f64, f64)>)> {
        let effect = self.combat.seats.get(&ship)?.profile.modules.get(&module)?.effect.as_ref()?;
        let goal = self.combat.seats.get(&target)?;
        let (source, other) = (self.park.ball(ship)?, self.park.ball(target)?);
        let policy = &effect.program.as_ref()?.policy;
        let distance = surface_distance(source, other.position, f64::from(other.radius)).max(0.0);
        let range = (policy.range.is_some() && policy.falloff.is_some()).then_some(EwRange {
            distance,
            max_range: effect.range,
            falloff: effect.falloff,
        });
        let electronic = ELECTRONIC_ATTRIBUTES
            .iter()
            .zip(goal.profile.hull.sensor_strength)
            .map(|((attack, _), defence)| (effect.value(*attack), defence))
            .collect();
        Some((range, electronic))
    }
}

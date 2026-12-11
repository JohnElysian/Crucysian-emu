//! Online and offline: `SetModuleOnline`/`TakeModuleOffline` and godma's
//! `Activate`/`Deactivate` of the `online` effect. The rules are effect 16's
//! pre-expression 633 and the shared dogma prechecks (00260:377-381, 480-484),
//! checked against the evaluated world; the commit is one state-row update.
use super::{FittingService, Planner, plan, rules::FitContext};
use crate::{
    dogma_service::{DogmaWorld, EffectEnvironment, PreparedDockedDogma},
    login::LoginSession,
    outbound::{SelectedEvent, SelectedIdentity},
    service_registry::ServiceReply,
};
use anyhow::{Context, Result};
use crucysian_protocol::{
    exceptions::{MessageParam as P, MessageParams, PublicError, UserError, UserErrorArgs, UserErrorCode},
};
use crucysian_storage::{CharacterStateSnapshot, Error as StorageError, dogma::DogmaAttributeDelta};
use crate::space::combat::godma_wire::{ShipEffect, ship_effect_event};
use std::sync::Arc;

/// Target `const.onlineCapacitorChargeRatio` and `onlineCapacitorRemainderRatio`
/// (01750:2933-2934): in space a module comes online only from 95 % capacitor, and
/// leaves it at 33 % (that reading of the remainder is Continuum's,
/// `fitting_actions.rs:18-36` at f0dfb4de: a reconstruction).
const ONLINE_CAPACITOR_CHARGE_RATIO: f64 = 95.0;
const ONLINE_CAPACITOR_REMAINDER_RATIO: f64 = 33.0;
/// `capacitorCharge` 18 (01750:1183) and its maximum `capacitorCapacity` 482.
const CAPACITOR_CHARGE: u32 = 18;
/// dgmAttributeTypes `hp` 9 and `maxGroupOnline` 978.
const HP: u32 = 9;
const MAX_GROUP_ONLINE: u32 = 978;
/// Fixed server text for `maxGroupOnline`, which has no message of its own (root
/// review C-Q1). The only types carrying it (four Super Weapons) all allow one.
const MAX_GROUP_ONLINE_TEXT: &str = "Only one module of this group can be online at a time.";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum OnlineRefusal {
    AlreadyOnline { type_id: u32 },
    TooDamaged,
    Skills { type_id: u32, skills: [u32; 3], count: u8 },
    Cpu { type_id: u32, require: f64, remaining: f64, total: f64 },
    Power { type_id: u32, require: f64, remaining: f64, total: f64 },
    GroupOnline,
    Capacitor { type_id: u32, have: f64 },
}
impl OnlineRefusal {
    pub(crate) fn user_error(self) -> Result<UserError> {
        let named = |key: &'static str, fields: &[(&'static str, P)]| -> Result<UserError> {
            let args = if fields.is_empty() { UserErrorArgs::None } else { UserErrorArgs::Params(MessageParams::new(fields)?) };
            Ok(UserError::new(UserErrorCode::Named(key), args)?)
        };
        match self {
            // The client's own parameter form (00260:378).
            Self::AlreadyOnline { type_id } => named("EffectAlreadyActive2", &[("modulename", P::Type(type_id))]),
            Self::TooDamaged => named("ModuleTooDamagedToBeOnlined", &[]),
            Self::Skills { type_id, skills, count } => Ok(UserError::new(
                UserErrorCode::Named("OnlineHasSkillPrerequisites"),
                UserErrorArgs::SkillPrerequisites { item: type_id, skills, count },
            )?),
            Self::Cpu { type_id, require, remaining, total } | Self::Power { type_id, require, remaining, total } => named(
                if matches!(self, Self::Cpu { .. }) { "NotEnoughCpu" } else { "NotEnoughPower" },
                &[
                    ("moduleType", P::Int(i64::from(type_id))),
                    ("require", P::float(require)),
                    ("remaining", P::float(remaining)),
                    ("total", P::float(total)),
                ],
            ),
            Self::GroupOnline => Ok(UserError::new(UserErrorCode::CustomInfo, UserErrorArgs::Info(MAX_GROUP_ONLINE_TEXT))?),
            Self::Capacitor { type_id, have } => named(
                "NotEnoughCapacitorForOnline",
                &[
                    ("module", P::Int(i64::from(type_id))),
                    ("need", P::float(ONLINE_CAPACITOR_CHARGE_RATIO)),
                    ("have", P::float(have)),
                ],
            ),
        }
    }
}

/// A planned online change.
pub(crate) struct OnlinePlan {
    after: DogmaWorld,
    deltas: Vec<DogmaAttributeDelta>,
    specs: Vec<crucysian_storage::dogma::charges::ChargeSpec>,
    capacitor: Option<(u32, f64)>,
    /// (effect, started) for `OnGodmaShipEffect`.
    effects: Vec<u32>,
    online_since: i64,
    at: i64,
    base: u64,
}
pub(crate) enum Planned {
    Change(Box<OnlinePlan>),
    Refused(OnlineRefusal),
    /// Offlining an offline module: nothing to do (C.3 rule 10).
    Nothing,
    Invalid,
}

pub(super) fn resource_refusal(world: &DogmaWorld, ship: u64, module: u64, type_id: u32) -> Result<Option<OnlineRefusal>> {
    for (output, load, need, power) in [
        (plan::CPU_OUTPUT, plan::CPU_LOAD, plan::CPU, false),
        (plan::POWER_OUTPUT, plan::POWER_LOAD, plan::POWER, true),
    ] {
        let (total, used, require) = (world.attribute(ship, output)?, world.attribute(ship, load)?, world.attribute(module, need)?);
        if total < used + require {
            let remaining = total - used;
            return Ok(Some(if power {
                OnlineRefusal::Power { type_id, require, remaining, total }
            } else {
                OnlineRefusal::Cpu { type_id, require, remaining, total }
            }));
        }
    }
    Ok(None)
}

/// Shared by the player's online action and the staged fit of a new kit.
pub(super) fn fitting_refusal(
    ctx: &FitContext<'_>, world: &DogmaWorld, module: u64, type_id: u32,
    online_in_group: impl FnOnce(u32) -> Result<usize>,
) -> Result<Option<OnlineRefusal>> {
    if world.attribute(module, HP)? <= world.attribute(module, plan::DAMAGE)? {
        return Ok(Some(OnlineRefusal::TooDamaged));
    }
    if let Some((skills, count)) = ctx.missing_skills(type_id)? {
        return Ok(Some(OnlineRefusal::Skills { type_id, skills, count }));
    }
    if let Some(refusal) = resource_refusal(world, ctx.snapshot.profile.ship_item_id, module, type_id)? {
        return Ok(Some(refusal));
    }
    let catalogs = ctx.catalogs;
    if let Some(limit) = catalogs.dogma.type_override(type_id, MAX_GROUP_ONLINE)?.filter(|v| *v > 0.0) {
        let group = catalogs.types.classify(u64::from(type_id))?.group_id;
        if online_in_group(group)? as f64 >= limit {
            return Ok(Some(OnlineRefusal::GroupOnline));
        }
    }
    Ok(None)
}

pub(crate) fn plan_online(
    planner: &Planner<'_>,
    prepared: &PreparedDockedDogma,
    ship_id: u64,
    module: u64,
    online: bool,
) -> Result<Planned> {
    let catalogs = planner.catalogs;
    let snapshot = &prepared.snapshot;
    let profile = &snapshot.profile;
    let (character, ship) = (profile.character_id, profile.ship_item_id);
    // C.3 rule 1: fitted to the pilot's active ship, which the call names.
    let Some(state) = crate::dogma_service::module_state(snapshot, module).copied() else {
        return Ok(Planned::Invalid);
    };
    let item = snapshot.ship_items.iter().find(|i| i.item.id == module).context("fitted module")?;
    let type_id = u32::try_from(item.item.type_id)?;
    // Rule 2: only a type with the online effect (00612:346).
    let compiled = catalogs.compile_type(type_id)?;
    if ship_id != ship || !compiled.iter().any(|e| e.effect_id == crate::dogma_service::EFFECT_ONLINE) {
        return Ok(Planned::Invalid);
    }
    let world = &prepared.world;
    let at = planner.at;
    if !online && !state.online {
        return Ok(Planned::Nothing);
    }
    let mut capacitor = None;
    if online {
        // Rule 3.
        if state.online {
            return Ok(Planned::Refused(OnlineRefusal::AlreadyOnline { type_id }));
        }
        // Rules 4–8 (00260:480-484, expressions 632-634, 174 and 161).
        let ctx = planner.rules(snapshot);
        if let Some(refusal) = fitting_refusal(&ctx, world, module, type_id, |group| {
            let mut count = 0;
            for other in snapshot.module_states.iter().filter(|s| s.online) {
                let other_item = snapshot.ship_items.iter().find(|i| i.item.id == other.module_id).context("online module")?;
                if catalogs.types.classify(other_item.item.type_id)?.group_id == group {
                    count += 1;
                }
            }
            Ok(count)
        })? {
            return Ok(Planned::Refused(refusal));
        }
        // Rule 9: in space, from the capacitor.
        if profile.is_in_space() {
            let sample = prepared
                .charges
                .samples
                .iter()
                .find(|s| s.spec.charge_attribute == CAPACITOR_CHARGE)
                .context("capacitor sample")?;
            let have = if sample.spec.capacity > 0.0 { sample.value_at(at)? / sample.spec.capacity * 100.0 } else { 0.0 };
            if have < ONLINE_CAPACITOR_CHARGE_RATIO {
                return Ok(Planned::Refused(OnlineRefusal::Capacitor { type_id, have: have.floor() }));
            }
            capacitor = Some(CAPACITOR_CHARGE);
        }
    }
    let environment = EffectEnvironment {
        item: module,
        character,
        ship: Some(ship),
        target: None,
        other: crate::dogma_service::slot_other(snapshot, item),
    };
    let change = plan::online_change(catalogs, world, environment, type_id, online, state.damage)?;
    let effects: Vec<u32> = if online {
        change.add_effects.iter().map(|e| e.1).collect()
    } else {
        change.remove_effects.iter().map(|e| e.1).collect()
    };
    let after = world.with_fitting(&change)?;
    let specs = crate::dogma_service::prepare_rookie_charge_specs(snapshot, &catalogs.dogma, &catalogs.metadata, &after)?;
    let capacitor = match capacitor {
        Some(attribute) => {
            let capacity = specs.iter().find(|s| s.charge_attribute == attribute).context("capacitor")?.capacity;
            Some((attribute, capacity * ONLINE_CAPACITOR_REMAINDER_RATIO / 100.0))
        }
        None => None,
    };
    let persistent = [character, ship].into_iter().chain(snapshot.module_states.iter().map(|s| s.module_id));
    let deltas = plan::attribute_deltas(world, &after, persistent)?;
    Ok(Planned::Change(Box::new(OnlinePlan {
        after,
        deltas,
        specs,
        capacitor,
        effects,
        online_since: if online { at } else { state.online_since.unwrap_or(at) },
        at,
        base: profile.data_revision,
    })))
}

/// Publishes an online change, once it is stored.
type Publish = Box<dyn FnOnce() + Send>;

impl FittingService {
    /// Blocking: take a module offline that its pilot did not.
    pub(crate) fn take_offline(&self, profile: &CharacterStateSnapshot, module: u64) -> Result<()> {
        let (hub, character) = (Arc::clone(&self.hub), profile.character_id);
        let done = self.commit_online(profile, profile.ship_item_id, module, false, move |events| {
            Ok(Box::new(move || events.iter().for_each(|event| hub.notify_online(&[character], event))))
        })?;
        match done {
            Ok(()) | Err(super::Failure::Invalid) => Ok(()),
            Err(super::Failure::Storage(error)) => Err(error.into()),
            Err(_) => anyhow::bail!("module {module} cannot go offline"),
        }
    }
    /// Blocking: plan an online change, store it and publish its events.
    fn commit_online(
        &self,
        profile: &CharacterStateSnapshot,
        ship: u64,
        module: u64,
        online: bool,
        reserve: impl FnOnce(Vec<Arc<SelectedEvent>>) -> std::result::Result<Publish, StorageError> + Send + 'static,
    ) -> Result<std::result::Result<(), super::Failure>> {
        let mut combat = if profile.is_in_space() {
            Some(self.dogma.space().context("space fitting unavailable")?.pause_fitting(profile)?)
        } else {
            None
        };
        let prepared = self.dogma.fitting_state(profile)?;
        let deps = self.dogma.dependencies();
        let planner = Planner {
            catalogs: &deps.catalogs,
            requirements: self.dogma.requirements(),
            store: &self.storage,
            at: deps.clock.now()?,
            limits: self.limits,
        };
        let plan = match plan_online(&planner, &prepared, ship, module, online)? {
            Planned::Change(plan) => *plan,
            Planned::Refused(refusal) => return Ok(Err(super::Failure::Online(refusal))),
            Planned::Nothing => return Ok(Ok(())),
            Planned::Invalid => return Ok(Err(super::Failure::Invalid)),
        };
        let (character, ship) = (profile.character_id, profile.ship_item_id);
        let mut events: Vec<Arc<SelectedEvent>> =
            crate::dogma_service::attribute_changes_event(character, plan.at, &plan.deltas, self.limits)?.into_iter().collect();
        for effect in &plan.effects {
            // Its order after the attribute changes follows the Continuum
            // TQ-modern capture (`fitting_actions.rs:1-7`); Crucible
            // evidence of the order is absent (C-Q2).
            let notice = ShipEffect {
                module,
                effect: *effect,
                character,
                ship,
                target: None,
                at: plan.at,
                start_time: plan.online_since,
                start: online,
                active: online,
                cycle: None,
                seed: None,
                error: None,
            };
            events.push(ship_effect_event(&notice, self.limits)?);
        }
        let committed = self.storage.set_module_online(
            crate::item_move_service::move_request(profile, &self.dogma.dependencies().clock)?,
            plan.base,
            module,
            online,
            plan.at,
            plan.specs,
            plan.capacitor,
            Vec::new(),
            move |_| reserve(events),
        );
        let (committed, publish) = match committed {
            Ok(done) => done,
            Err(error) => return Ok(Err(super::Failure::Storage(error))),
        };
        publish();
        if let Some(combat) = &mut combat { combat.refit(plan.capacitor.map(|(_, value)| value)); }
        self.dogma.adopt_fitted(&committed, Arc::new(plan.after))?;
        Ok(Ok(()))
    }
    /// Bring a module online or take it offline; the reply is None.
    pub(crate) async fn set_online(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        ship: u64,
        module: u64,
        online: bool,
    ) -> Result<ServiceReply> {
        let identity = session.outbound_identity();
        let selected = SelectedIdentity { character_id: expected.character_id, context_revision: expected.context_revision };
        let deadline = tokio::time::Instant::now() + super::CHUNK_DEADLINE;
        let this = Arc::new(self.clone());
        loop {
            if !session.selected_character()?.is_some_and(|current| Arc::ptr_eq(&current, expected)) {
                return Ok(ServiceReply::public_error(PublicError::Busy));
            }
            let capacity_revision = self.hub.capacity_revision();
            let (service, profile) = (Arc::clone(&this), Arc::clone(expected));
            let outcome = self
                .work
                .submit(move || {
                    let hub = Arc::clone(&service.hub);
                    service.commit_online(&profile, ship, module, online, move |events| {
                        let reservation = hub.try_reserve_selected_at(identity, selected, &events).map_err(|_| StorageError::PublicationBusy)?;
                        Ok(Box::new(move || reservation.commit()))
                    })
                })?
                .await??;
            match outcome {
                Ok(()) => return Ok(ServiceReply::graph(Arc::new(crucysian_protocol::Graph { root: 0, nodes: vec![crucysian_protocol::Value::None] }))),
                Err(failure) => {
                    if let Some(reply) = self.failure_reply(failure, identity, selected, deadline, capacity_revision).await? {
                        return Ok(reply);
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(ServiceReply::public_error(PublicError::Busy));
            }
        }
    }
}

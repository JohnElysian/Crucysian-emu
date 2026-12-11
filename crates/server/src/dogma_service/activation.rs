//! The activation compiler: each activatable effect a module or
//! charge runs, compiled once per (effect, type) into an `EffectProgram` the system
//! task executes with arithmetic only. Modifier statements go through the one
//! modifier compiler (`plans.rs`); the operands that act instead of modify are
//! compiled here:
//! * 42 `INC` and 18 `DEC`: `ATT(env, attribute) += / -= Self.attribute`, e.g.
//!   effect 4 `CurrentShip->shieldCharge+=self.shieldBonus` (expression 183) and
//!   effect 27 `CurrentShip->armorDamage-=self.armorDamageAmount` (236);
//! * 13 `Attack(damageMultiplier)` (expression 115, turrets), 44 `LaunchMissile()`
//!   (114, a missile charge) and 53 `PowerBoost` (404, capacitor boosters);
//! * 50 `Mine` (184, belt mining at the end of the effect's cycle);
//! * 52 `If`, the one form the data has: an energy drain (expression 270);
//! * the area, scanning and unaimed missile operands, each with no argument
//!   (`PLAIN_OPERANDS`);
//! * 23 `Bool` and 27 `Int` literals, which do nothing (89, 131). An effect that is
//!   nothing else is ruled by the server alone (`unwritten`).
//!
//! An effect's statements in `preExpression` run when a cycle starts and those in
//! `postExpression` when it ends. Its modifiers are applied once, from the first
//! cycle's start to the last cycle's end: CCP's data adds them in the pre and
//! removes the same ones in the post, which per cycle would remove and add the
//! same modifier at every boundary (value-identical). Anything else
//! reachable (gang links, Python effects with no expression) is not runnable and
//! says why.
pub(crate) use super::effects::ActivationPolicy;
use super::{
    CatalogBundle, EnvironmentItem, ModifierPlan, ModifierTarget, compile_modifier_plan_for_type,
    compile_removal_plan_for_type,
};
use anyhow::{Context, Result, ensure};
use std::sync::{Arc, PoisonError};

/// `const.dgmEffActivation` (1) and `const.dgmEffTarget` (2) (01750:38-43): the
/// categories a module button activates (00877:808-826).
pub(crate) const DGM_EFF_ACTIVATION: i16 = 1;
pub(crate) const DGM_EFF_TARGET: i16 = 2;
pub(crate) const DGM_EFF_OVERLOAD: i16 = 5;
/// `useMissiles` (101): a launcher's own effect does nothing; the loaded charge's
/// default effect decides what the cycle does (00877:1204-1214).
pub(crate) const EFFECT_USE_MISSILES: u32 = 101;
pub(crate) const MINING_AMOUNT_ATTRIBUTE: u32 = 77;
/// `mining` (17), `miningLaser` (67) and `miningClouds` (2726): the ore lasers and
/// gas harvesters, whose data is `VerifyTargetGroup(); CheckToolTargetSkills` then
/// `Mine` (static_cache_800005).
const MINING_EFFECTS: [u32; 3] = [17, 67, 2726];
/// `CheckToolTargetSkills` (72) and `VerifyTargetGroup()` (74) expression operands.
const CHECK_TOOL_TARGET_SKILLS: u32 = 72;
const VERIFY_TARGET_GROUP: u32 = 74;
pub(crate) const SPECIALTY_MINING_AMOUNT_ATTRIBUTE: u32 = 789;
/// `cloaking` and `cloakingWarpSafe`: their data only slows the ship.
const CLOAKING_EFFECTS: [u32; 2] = [607, 980];
const TRACTOR_BEAM_EFFECT: u32 = 2255;
const SALVAGING_EFFECT: u32 = 2757;
const REMOTE_HULL_REPAIR_EFFECT: u32 = 3041;
const ENERGY_VAMPIRE_EFFECT: u32 = 3250;
/// `warpDisruptSphere`: a warp disruption field generator with no script loaded.
pub(crate) const WARP_FIELD_EFFECT: u32 = 3380;
/// Module attributes the events read (dgmAttributeTypes): `energyTransferAmount`,
/// `structureDamageAmount`, the radii a pulse, a burst and a field reach, the
/// survey scanner's, and what tractor beams and salvagers go by.
const ENERGY_TRANSFER_AMOUNT: u32 = 90;
const STRUCTURE_DAMAGE_AMOUNT: u32 = 83;
pub(crate) const PULSE_DAMAGE_ATTRIBUTES: [u32; 4] = [114, 116, 117, 118];
pub(crate) const ECM_BURST_RANGE: u32 = 142;
pub(crate) const FALLOFF: u32 = 158;
pub(crate) const WARP_FIELD_RANGE: u32 = 103;
pub(crate) const SURVEY_SCAN_RANGE: u32 = 197;
pub(crate) const MAX_TRACTOR_VELOCITY: u32 = 1045;
pub(crate) const ACCESS_DIFFICULTY_BONUS: u32 = 902;
/// What a running warp disruption field costs its ship: `massBonusPercentage` on
/// its mass, `signatureRadiusBonus` on its signature radius, and the two bonuses on
/// its propulsion modules' `speedFactor` and `speedBoostFactor`.
const PROPULSION_MODULES: u32 = 46;
const POST_PERCENT: i8 = 6;

/// What a statement does besides modifying.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// Operand 42: `env.attribute += Self.by`.
    Increment { env: EnvironmentItem, attribute: u32, by: u32 },
    /// Operand 18: `env.attribute -= Self.by`.
    Decrement { env: EnvironmentItem, attribute: u32, by: u32 },
    /// Operand 13: a turret shot with this damage multiplier attribute.
    Attack { multiplier: u32 },
    /// Operand 44: the charge flies as a missile.
    LaunchMissile,
    /// Operand 53: the loaded charge's capacitor bonus goes into the capacitor.
    PowerBoost,
    Mine,
    /// Operand 52: the target's capacitor loses `Self.by`, or what it has left, and
    /// the ship's gains it.
    Drain { by: u32 },
    /// Nosferatu: as a drain, while the target's capacitor is the fuller of the two.
    Leech { by: u32 },
    /// Operand 32: a smartbomb's blast.
    Pulse,
    /// Operand 30: an ECM burst, around the ship or its target.
    AreaJam,
    /// Operand 47: the charge flies as a missile that picks its own target.
    LaunchFof,
    Tractor,
    Salvage,
    /// Operands 66, 14 and 69.
    ScanShip,
    ScanCargo,
    ScanRocks,
    /// No ship near can enter warp.
    WarpField,
    Cloak,
}
/// The operands that take no argument and do one thing.
const PLAIN_OPERANDS: [(u32, Event); 6] = [
    (32, Event::Pulse),
    (30, Event::AreaJam),
    (47, Event::LaunchFof),
    (66, Event::ScanShip),
    (14, Event::ScanCargo),
    (69, Event::ScanRocks),
];
/// One runnable effect of one type.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EffectProgram {
    pub effect: u32,
    /// `effectName`, as godma names the effect in Activate and Deactivate
    /// (00109:2031-2086).
    pub name: Box<[u8]>,
    pub policy: ActivationPolicy,
    /// Applied from the first cycle's start to the last cycle's end.
    pub modifiers: Arc<[ModifierPlan]>,
    pub at_start: Vec<Event>,
    pub at_end: Vec<Event>,
}
impl EffectProgram {
    /// Whether the effect takes a target (`dgmEffTarget`, 00877:1204-1214).
    pub(crate) fn targeted(&self) -> bool {
        self.policy.category == DGM_EFF_TARGET
    }
    /// Whether any of its modifiers lands on another ship.
    pub(crate) fn modifies_target(&self) -> bool {
        self.modifiers.iter().any(on_target)
    }
    /// Its modifiers that land on its own ship and pilot (`!target`), or on the
    /// ship it targets (`target`): the two halves go into different worlds.
    /// Whether any of its modifiers lands on its own ship or pilot.
    pub(crate) fn modifies_self(&self) -> bool {
        self.modifiers.iter().any(|plan| !on_target(plan))
    }
    pub(crate) fn modifiers_on(&self, target: bool) -> Arc<[ModifierPlan]> {
        self.modifiers.iter().filter(|plan| on_target(plan) == target).copied().collect()
    }
    /// Whether a cycle is judged as godma's repeater judges it (00109:1398-1420):
    /// the effect has a range, electronic or propulsion chance.
    pub(crate) fn chanced(&self) -> bool {
        self.policy.range_chance || self.policy.electronic_chance || self.policy.propulsion_chance
    }
    pub(crate) fn events(&self) -> impl Iterator<Item = &Event> {
        self.at_start.iter().chain(&self.at_end)
    }
    pub(crate) fn does(&self, event: Event) -> bool { self.events().any(|e| *e == event) }
    /// Whether it runs until it is stopped, with no cycle of its own.
    pub(crate) fn endless(&self) -> bool { self.does(Event::Cloak) }
    /// Every attribute of the activating item its events read.
    pub(crate) fn read_attributes(&self) -> impl Iterator<Item = u32> + '_ {
        self.events().flat_map(|event| match event {
            Event::Increment { by, .. } | Event::Decrement { by, .. } | Event::Drain { by } | Event::Leech { by } => vec![*by],
            Event::Attack { multiplier } => vec![*multiplier],
            Event::Mine => vec![MINING_AMOUNT_ATTRIBUTE],
            Event::Pulse => PULSE_DAMAGE_ATTRIBUTES.to_vec(),
            Event::AreaJam => vec![ECM_BURST_RANGE, FALLOFF],
            Event::Tractor => vec![MAX_TRACTOR_VELOCITY],
            Event::Salvage => vec![ACCESS_DIFFICULTY_BONUS],
            Event::ScanRocks => vec![SURVEY_SCAN_RANGE],
            Event::WarpField => vec![WARP_FIELD_RANGE],
            Event::LaunchMissile | Event::LaunchFof | Event::PowerBoost | Event::ScanShip | Event::ScanCargo | Event::Cloak => Vec::new(),
        })
    }
}
/// A compiled (effect, type): runnable, or why not.
#[derive(Clone, Debug)]
pub(crate) enum Compiled {
    Program(Arc<EffectProgram>),
    /// Not runnable: not activatable, no expression, an operand that is not run,
    /// gang modifiers, or nothing in the data (each commented where decided).
    Unsupported,
}

/// The program of `effect` as `type_id` runs it, compiled once and kept.
/// Whether a modifier plan lands on the effect's target.
fn on_target(plan: &ModifierPlan) -> bool {
    match &plan.target {
        ModifierTarget::Item(env)
        | ModifierTarget::Location(env)
        | ModifierTarget::LocationGroup(env, _)
        | ModifierTarget::LocationRequiredSkill(env, _)
        | ModifierTarget::OwnerRequiredSkill(env, _) => *env == EnvironmentItem::Target,
        ModifierTarget::GangShip | ModifierTarget::GangRequiredSkill(_) => false,
    }
}
pub(crate) fn compile_activation(catalogs: &CatalogBundle, effect: u32, type_id: u32) -> Result<Compiled> {
    let cache = &catalogs.effects.activations;
    if let Some(found) = cache.read().unwrap_or_else(PoisonError::into_inner).get(&(effect, type_id)) {
        return Ok(found.clone());
    }
    let compiled = compile_uncached(catalogs, effect, type_id)?;
    cache
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .entry((effect, type_id))
        .or_insert_with(|| compiled.clone());
    Ok(compiled)
}
/// The type's activatable default effect: its `isDefault` effect of category 1 or
/// 2 (00877:808-826).
pub(crate) fn default_activation(catalogs: &CatalogBundle, type_id: u32) -> Result<Option<u32>> {
    for link in catalogs.dogma.effects_for_type(type_id)? {
        if !link.is_default {
            continue;
        }
        let effect = catalogs.dogma.effect(link.effect_id).context("unknown type effect")?;
        if matches!(effect.category, Some(DGM_EFF_ACTIVATION | DGM_EFF_TARGET)) {
            return Ok(Some(link.effect_id));
        }
    }
    Ok(None)
}

/// What overloading a module of this type runs, if it can be overloaded.
pub(crate) fn overload_effect(catalogs: &CatalogBundle, type_id: u32) -> Result<Option<u32>> {
    for link in catalogs.dogma.effects_for_type(type_id)? {
        let effect = catalogs.dogma.effect(link.effect_id).context("unknown type effect")?;
        if effect.category == Some(DGM_EFF_OVERLOAD) {
            return Ok(Some(link.effect_id));
        }
    }
    Ok(None)
}

fn compile_uncached(catalogs: &CatalogBundle, effect_id: u32, type_id: u32) -> Result<Compiled> {
    let effect = catalogs.dogma.effect(effect_id).context("unknown dogma effect")?;
    let policy = catalogs.effects.activation_policy(effect_id).context("effect policy missing")?.clone();
    if !matches!(policy.category, DGM_EFF_ACTIVATION | DGM_EFF_TARGET | DGM_EFF_OVERLOAD) {
        // Not an activatable effect.
        return Ok(Compiled::Unsupported);
    }
    let root = |expression: Option<i32>| expression.and_then(|v| u32::try_from(v).ok()).filter(|v| *v > 0);
    let (Some(pre), Some(post)) = (root(effect.pre_expression), root(effect.post_expression)) else {
        // The effect has no expression.
        return Ok(Compiled::Unsupported);
    };
    let lookup = |id: u32| catalogs.expressions.get(id);
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    let (mut at_start, mut at_end) = (Vec::new(), Vec::new());
    for (root, start) in [(pre, true), (post, false)] {
        let mut leaves = Vec::new();
        statements(root, &lookup, &mut leaves, 0)?;
        for leaf in leaves {
            let row = lookup(leaf).context("expression disappeared")?;
            match (row.operand_id, start) {
                (3 | 5..=9 | 11, true) => added.extend(compile_modifier_plan_for_type(&catalogs.expressions, leaf, type_id)?),
                (55 | 57..=62, false) => removed.extend(compile_removal_plan_for_type(&catalogs.expressions, leaf, type_id)?),
                (42 | 18, _) => {
                    let target = lookup(row.arg1.context("INC/DEC target missing")?).context("INC/DEC target missing")?;
                    ensure!(target.operand_id == 12, "expected ATT expression");
                    let scope = lookup(target.arg1.context("ATT scope missing")?).context("ATT scope missing")?;
                    let env = super::plans::environment(scope)?;
                    let changed = attribute(lookup(target.arg2.context("ATT attribute missing")?))?;
                    let by = attribute(lookup(row.arg2.context("INC/DEC amount missing")?))?;
                    let event = if row.operand_id == 42 {
                        Event::Increment { env, attribute: changed, by }
                    } else {
                        Event::Decrement { env, attribute: changed, by }
                    };
                    if start { at_start.push(event) } else { at_end.push(event) }
                }
                (13, _) => {
                    let multiplier = attribute(lookup(row.arg1.context("Attack multiplier missing")?))?;
                    ensure!(row.arg2.is_none(), "unexpected Attack argument");
                    if start { at_start.push(Event::Attack { multiplier }) } else { at_end.push(Event::Attack { multiplier }) }
                }
                (44, _) => {
                    // `LaunchMissile(Bool(1))`: the argument is a literal.
                    let argument = row.arg1.and_then(lookup).context("LaunchMissile argument missing")?;
                    ensure!(argument.operand_id == 23 && row.arg2.is_none(), "unexpected LaunchMissile argument");
                    if start { at_start.push(Event::LaunchMissile) } else { at_end.push(Event::LaunchMissile) }
                }
                (53, _) => {
                    ensure!(row.arg1.is_none() && row.arg2.is_none(), "unexpected PowerBoost argument");
                    if start { at_start.push(Event::PowerBoost) } else { at_end.push(Event::PowerBoost) }
                }
                (52, _) => {
                    let Some(by) = drained(row, &lookup)? else { return Ok(Compiled::Unsupported) };
                    if start { at_start.push(Event::Drain { by }) } else { at_end.push(Event::Drain { by }) }
                }
                (50, false) if MINING_EFFECTS.contains(&effect_id) => {
                    ensure!(row.arg1.is_none() && row.arg2.is_none(), "unexpected Mine argument");
                    at_end.push(Event::Mine);
                }
                // An ore laser's checks, run on every cycle's target: a belt rock
                // whose required skill is among the laser's own (`MiningKind::accepts`;
                // Veldspar needs Mining, Mercoxit Deep Core Mining, ice Ice Harvesting).
                // `targetGroup` (189) still names the retired Asteroid OLD group 11.
                (CHECK_TOOL_TARGET_SKILLS | VERIFY_TARGET_GROUP, true) if MINING_EFFECTS.contains(&effect_id) => {
                    ensure!(row.arg1.is_none() && row.arg2.is_none(), "unexpected target check argument");
                }
                (23 | 27, _) => {}
                (operand, _) => {
                    let Some((_, event)) = PLAIN_OPERANDS.iter().find(|(plain, _)| *plain == operand) else {
                        // An operand that is not run.
                        return Ok(Compiled::Unsupported);
                    };
                    ensure!(row.arg1.is_none() && row.arg2.is_none(), "unexpected operand argument");
                    if start { at_start.push(*event) } else { at_end.push(*event) }
                }
            }
        }
    }
    added.sort_unstable();
    removed.sort_unstable();
    ensure!(added == removed, "activated add/remove modifiers disagree");
    if added.iter().any(|plan| matches!(plan.target, ModifierTarget::GangShip | ModifierTarget::GangRequiredSkill(_))) {
        // Gang modifiers are not run.
        return Ok(Compiled::Unsupported);
    }
    unwritten(effect_id, &mut at_start, &mut at_end, &mut added);
    if added.is_empty() && at_start.is_empty() && at_end.is_empty() && effect_id != EFFECT_USE_MISSILES {
        // Nothing in the data says what it does.
        return Ok(Compiled::Unsupported);
    }
    let name = catalogs.dogma.effect_name(effect_id)?.context("effect name missing")?.as_bytes().into();
    Ok(Compiled::Program(Arc::new(EffectProgram {
        effect: effect_id,
        name,
        policy,
        modifiers: added.into(),
        at_start,
        at_end,
    })))
}
/// The rules of effects whose data says nothing of what they do: server code the
/// client never had, reconstructed from their attributes.
fn unwritten(effect: u32, at_start: &mut Vec<Event>, at_end: &mut Vec<Event>, modifiers: &mut Vec<ModifierPlan>) {
    match effect {
        ENERGY_VAMPIRE_EFFECT => at_start.push(Event::Leech { by: ENERGY_TRANSFER_AMOUNT }),
        REMOTE_HULL_REPAIR_EFFECT => at_end.push(Event::Decrement {
            env: EnvironmentItem::Target, attribute: super::DAMAGE_ATTRIBUTE, by: STRUCTURE_DAMAGE_AMOUNT,
        }),
        TRACTOR_BEAM_EFFECT => at_start.push(Event::Tractor),
        SALVAGING_EFFECT => at_end.push(Event::Salvage),
        WARP_FIELD_EFFECT => {
            at_start.push(Event::WarpField);
            let ship = EnvironmentItem::Ship;
            modifiers.extend([
                (ModifierTarget::Item(ship), super::MASS_ATTRIBUTE, 1131),
                (ModifierTarget::Item(ship), super::SIGNATURE_RADIUS_ATTRIBUTE, 554),
                (ModifierTarget::LocationGroup(ship, PROPULSION_MODULES), 20, 1164),
                (ModifierTarget::LocationGroup(ship, PROPULSION_MODULES), 567, 1270),
            ].map(|(target, target_attribute, source_attribute)| ModifierPlan {
                association: POST_PERCENT, target, target_attribute, source_attribute,
            }));
        }
        effect if CLOAKING_EFFECTS.contains(&effect) => at_start.push(Event::Cloak),
        _ => {}
    }
}
/// The attribute an energy drain takes: `If(Target.charge > Self.by) Then(Target.charge
/// -= Self.by; Ship.charge += Self.by) Else(all of it)`, the whole shape of expression
/// 270. None for any other condition.
fn drained<'a>(row: &super::DogmaExpression, lookup: &impl Fn(u32) -> Option<&'a super::DogmaExpression>) -> Result<Option<u32>> {
    let Some(branch) = row.arg1.and_then(lookup).filter(|branch| branch.operand_id == 41) else { return Ok(None) };
    let mut steps = Vec::new();
    statements(branch.arg2.context("If body missing")?, lookup, &mut steps, 0)?;
    let [take, give] = steps[..] else { return Ok(None) };
    let step = |id: u32, operand: u32, env: EnvironmentItem| -> Result<Option<u32>> {
        let row = lookup(id).context("If step missing")?;
        let (Some(target), Some(by)) = (row.arg1.and_then(lookup), row.arg2.and_then(lookup)) else { return Ok(None) };
        if row.operand_id != operand || target.operand_id != 12 || by.operand_id != 22 { return Ok(None); }
        let scope = target.arg1.and_then(lookup).context("If scope missing")?;
        let changed = attribute(target.arg2.and_then(lookup))?;
        Ok((super::plans::environment(scope)? == env && changed == super::CHARGE_ATTRIBUTE).then_some(attribute(Some(by))?))
    };
    let taken = step(take, 18, EnvironmentItem::Target)?;
    Ok(taken.filter(|by| matches!(step(give, 42, EnvironmentItem::Ship), Ok(Some(given)) if given == *by)))
}
/// The statements under `id`: COMBINE (17) splits, anything else is one statement.
fn statements<'a>(
    id: u32,
    lookup: &impl Fn(u32) -> Option<&'a super::DogmaExpression>,
    out: &mut Vec<u32>,
    depth: usize,
) -> Result<()> {
    ensure!(depth < 64 && out.len() < 1024, "effect statement budget");
    let row = lookup(id).context("effect statement missing")?;
    if row.operand_id == 17 {
        statements(row.arg1.context("COMBINE argument missing")?, lookup, out, depth + 1)?;
        statements(row.arg2.context("COMBINE argument missing")?, lookup, out, depth + 1)
    } else {
        out.push(id);
        Ok(())
    }
}
fn attribute(row: Option<&super::DogmaExpression>) -> Result<u32> {
    super::plans::attribute(row.context("attribute literal missing")?)
}

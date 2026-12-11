//! Build a provisional post-embark modifier world from one owned snapshot.
//! This is not a wire response, a charge-state initializer or a ship activation.
use super::{
    DogmaAttributeMetadata, DogmaEffectPolicyCatalog, DogmaExpressions, DogmaItemFacts, DogmaWorld,
    EffectEnvironment,
};
use crate::{
    bulk_service::BulkBaseline, character_type_catalog::CharacterTypeCatalog,
    dogma_static::DogmaStaticCatalog, static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, ensure};
use crucysian_storage::{
    dogma::{DockedDogmaSnapshot, DogmaFleetState},
    inventory::InventoryItem,
};
use std::{collections::BTreeSet, sync::Arc};

/// What `prepare_world` reads from a snapshot to build an embarked world,
/// except two things that cannot change an evaluated value. The station only
/// becomes the hull's location, and no effect environment resolves to a
/// station. Skill points are kept apart (`skill_points`) and matter only to a
/// world that evaluates against them (`DogmaWorld::reads_attribute`); replies
/// take every skill's points from the fresh snapshot. Floats compare by bits.
#[derive(PartialEq)]
struct WorldInputs {
    policy: u32,
    generation: u64,
    manifest: [u8; 32],
    character: u64,
    bloodline: u64,
    ship: u64,
    ship_type: u64,
    attributes: [u64; 5],
    /// (item, type, level) in snapshot order.
    skills: Vec<(u64, u32, u8)>,
    /// Installed implants: (item, type, quantity, singleton) in snapshot order.
    implants: Vec<(u64, u64, u64, u64)>,
    /// Active boosters: (item, type, slot, rolled side effects). Their expiry is no
    /// input: nothing in a world reads it, and replies send it from the snapshot.
    boosters: Vec<(u64, u32, u32, Vec<u32>)>,
    /// Fitted items: (item, type, flag, online) in snapshot order. Their instance
    /// values (a module's damage, a charge's quantity) are `fitted_values`.
    fitted: Vec<(u64, u64, u32, bool)>,
    fitted_values: Vec<u64>,
    condition: (u64, u64, bool, bool),
    fleet: DogmaFleetState,
}
fn skill_points(snapshot: &DockedDogmaSnapshot) -> Vec<u64> {
    snapshot
        .skills
        .skills
        .iter()
        .map(|s| s.skill_points.to_bits())
        .collect()
}
impl WorldInputs {
    /// Whether a world built from `other` has the same items, effects and modifiers
    /// as one built from these inputs, differing at most in instance values: the
    /// remap attributes, skill levels (and points) and the hull's condition.
    fn same_shape(&self, other: &Self) -> bool {
        let Self {
            policy,
            generation,
            manifest,
            character,
            bloodline,
            ship,
            ship_type,
            attributes: _,
            skills,
            implants,
            boosters,
            fitted,
            fitted_values: _,
            condition: _,
            fleet,
        } = self;
        *policy == other.policy
            && *generation == other.generation
            && *manifest == other.manifest
            && *character == other.character
            && *bloodline == other.bloodline
            && *ship == other.ship
            && *ship_type == other.ship_type
            && skills.len() == other.skills.len()
            && skills
                .iter()
                .zip(&other.skills)
                .all(|(a, b)| a.0 == b.0 && a.1 == b.1)
            && *implants == other.implants
            && *boosters == other.boosters
            && *fitted == other.fitted
            && *fleet == other.fleet
    }
    fn of(snapshot: &DockedDogmaSnapshot) -> Self {
        let bits = |values: &[f64; 5]| values.map(f64::to_bits);
        let profile = &snapshot.profile;
        let condition = snapshot.ship_condition;
        Self {
            policy: snapshot.rookie_policy_version,
            generation: profile.catalog_generation,
            manifest: profile.catalog_manifest_sha256,
            character: profile.character_id,
            bloodline: profile.bloodline_id,
            ship: profile.ship_item_id,
            ship_type: snapshot.ship.item.type_id,
            attributes: bits(snapshot.skills.attributes.values()),
            skills: snapshot
                .skills
                .skills
                .iter()
                .map(|s| (s.item_id, s.type_id, s.level))
                .collect(),
            implants: snapshot
                .character_items
                .iter()
                .filter(|item| item.flag_id == 89)
                .map(|i| (i.item.id, i.item.type_id, i.item.quantity, i.encoded_singleton))
                .collect(),
            boosters: snapshot
                .boosters
                .iter()
                .map(|b| (b.item_id, b.type_id, b.slot, b.side_effects.clone()))
                .collect(),
            fitted: snapshot
                .ship_items
                .iter()
                .map(|i| (i.item.id, i.item.type_id, i.flag_id, module_state(snapshot, i.item.id).is_some_and(|s| s.online)))
                .collect(),
            fitted_values: snapshot
                .ship_items
                .iter()
                .flat_map(|i| fitted_instance(snapshot, i))
                .map(|(_, v)| v.to_bits())
                .collect(),
            condition: (
                condition.hull_damage.to_bits(),
                condition.armor_damage.to_bits(),
                condition.online,
                condition.incapacitated,
            ),
            fleet: snapshot.fleet,
        }
    }
}

/// Each pilot's latest embarked world, reused while its inputs are unchanged,
/// so repeated calls (selection, dogma bind, ship prime, cargo capacity,
/// relocation) do not rebuild every skill's modifiers. Immutable once built.
pub struct DogmaWorldCache {
    worlds: super::pilot_cache::PilotCache<Arc<PilotWorlds>>,
    /// Each pilot's latest provisional world: a booster about to be consumed, worn
    /// before its side effects are rolled. Kept apart from the two worlds above, which
    /// the consumption needs too (before, and after with its side effects).
    provisional: super::pilot_cache::PilotCache<Arc<CachedWorld>>,
}
/// A pilot's two most recent worlds. A transition evaluates the world before and
/// the world after a change; with one world kept, each evicted the other and both
/// were rebuilt (2.7 ms of a booster consumption, on the writer).
struct PilotWorlds {
    latest: Arc<CachedWorld>,
    previous: Option<Arc<CachedWorld>>,
}
impl PilotWorlds {
    fn kept(&self) -> impl Iterator<Item = &Arc<CachedWorld>> {
        std::iter::once(&self.latest).chain(self.previous.as_ref())
    }
    fn find(&self, inputs: &WorldInputs, snapshot: &DockedDogmaSnapshot) -> Option<Arc<DogmaWorld>> {
        self.kept()
            .find(|cached| cached.serves(inputs, snapshot))
            .map(|cached| Arc::clone(&cached.world))
    }
}
struct CachedWorld {
    inputs: WorldInputs,
    skill_points: Vec<u64>,
    /// The world evaluates against skill points, so they are inputs too.
    reads_skill_points: bool,
    world: Arc<DogmaWorld>,
}
impl CachedWorld {
    fn serves(&self, inputs: &WorldInputs, snapshot: &DockedDogmaSnapshot) -> bool {
        self.inputs == *inputs
            && (!self.reads_skill_points || self.skill_points == skill_points(snapshot))
    }
}
impl Default for DogmaWorldCache {
    fn default() -> Self {
        Self {
            worlds: super::pilot_cache::PilotCache::default(),
            provisional: super::pilot_cache::PilotCache::default(),
        }
    }
}
impl DogmaWorldCache {
    /// The embarked world for this snapshot: the cached one when every input
    /// matches, otherwise a freshly built one that replaces it.
    pub fn embarked(
        &self,
        snapshot: &DockedDogmaSnapshot,
        catalogs: DogmaCatalogs<'_>,
    ) -> Result<Arc<DogmaWorld>> {
        let world = self.built(snapshot, catalogs)?;
        check_effective_training(&world, snapshot)?;
        Ok(world)
    }
    /// The same world without insisting the snapshot already carries its effective
    /// training attributes: where those attributes come from. A pilot wearing an
    /// implant or booster reads them on every skill snapshot, so they share the cache
    /// (the effective attributes are checked against a world, never built into it).
    pub(super) fn training(
        &self,
        snapshot: &DockedDogmaSnapshot,
        catalogs: DogmaCatalogs<'_>,
    ) -> Result<Arc<DogmaWorld>> {
        self.built(snapshot, catalogs)
    }
    /// The world of a booster about to be consumed, from the provisional snapshot that
    /// wears it without side effects. A rehearsal builds it and the writer's own
    /// evaluation finds it; when no side effect starts it is also the world after.
    pub(super) fn provisional(
        &self,
        snapshot: &DockedDogmaSnapshot,
        catalogs: DogmaCatalogs<'_>,
    ) -> Result<Arc<DogmaWorld>> {
        let inputs = WorldInputs::of(snapshot);
        let character = inputs.character;
        if let Some(cached) = self
            .provisional
            .get_if(character, |cached| cached.serves(&inputs, snapshot))
        {
            return Ok(Arc::clone(&cached.world));
        }
        let world = Arc::new(prepare_world(snapshot, catalogs, true, false)?);
        self.provisional.insert(
            character,
            Arc::new(CachedWorld {
                inputs,
                skill_points: skill_points(snapshot),
                reads_skill_points: world.reads_attribute(super::SKILL_POINTS_ATTRIBUTE),
                world: Arc::clone(&world),
            }),
        );
        Ok(world)
    }
    /// Keep a world derived for a committed fitting change (`DogmaWorld::with_fitting`)
    /// as the pilot's latest, for the snapshot read after that commit, so the next
    /// call finds it instead of building every skill's modifiers again. The caller
    /// derived it from the world of the snapshot before the change; every use still
    /// checks it against the stored passive effects and charges.
    pub(crate) fn adopt(&self, snapshot: &DockedDogmaSnapshot, world: Arc<DogmaWorld>) {
        let inputs = WorldInputs::of(snapshot);
        let character = inputs.character;
        let previous = self.worlds.get(character).map(|worlds| Arc::clone(&worlds.latest));
        let reads_skill_points = world.reads_attribute(super::SKILL_POINTS_ATTRIBUTE);
        self.worlds.insert(
            character,
            Arc::new(PilotWorlds {
                latest: Arc::new(CachedWorld {
                    inputs,
                    skill_points: skill_points(snapshot),
                    reads_skill_points,
                    world,
                }),
                previous,
            }),
        );
    }
    fn built(
        &self,
        snapshot: &DockedDogmaSnapshot,
        catalogs: DogmaCatalogs<'_>,
    ) -> Result<Arc<DogmaWorld>> {
        let inputs = WorldInputs::of(snapshot);
        let character = inputs.character;
        let kept = self.worlds.get(character);
        if let Some(world) = kept.as_ref().and_then(|worlds| worlds.find(&inputs, snapshot)) {
            return Ok(world);
        }
        let points = skill_points(snapshot);
        // A consumed booster that started no side effect: its provisional world.
        let provisional = self
            .provisional
            .get_if(character, |cached| cached.serves(&inputs, snapshot));
        // A change of values only (a skill trained, a remap, hull damage) keeps every
        // item, effect and modifier of a kept world: derive it instead of building
        // all of them again. Anything the derivation refuses is built afresh.
        let derived = provisional
            .is_none()
            .then_some(kept.as_ref())
            .flatten()
            .and_then(|worlds| worlds.kept().find(|cached| cached.inputs.same_shape(&inputs)))
            .and_then(|cached| {
                let changes = instance_changes(cached, &inputs, &points, snapshot, catalogs.types).ok()?;
                let world = cached.world.with_instance_values(&changes).ok()?;
                // The same modifiers read the same attributes.
                Some((world, cached.reads_skill_points))
            });
        let (world, reads_skill_points) = match (provisional, derived) {
            (Some(cached), _) => (Arc::clone(&cached.world), cached.reads_skill_points),
            (None, Some((world, reads))) => (Arc::new(world), reads),
            (None, None) => {
                let world = prepare_world(snapshot, catalogs, true, false)?;
                let reads = world.reads_attribute(super::SKILL_POINTS_ATTRIBUTE);
                (Arc::new(world), reads)
            }
        };
        let cached = CachedWorld {
            inputs,
            skill_points: points,
            reads_skill_points,
            world: Arc::clone(&world),
        };
        let previous = kept.map(|worlds| Arc::clone(&worlds.latest));
        self.worlds.insert(
            character,
            Arc::new(PilotWorlds {
                latest: Arc::new(cached),
                previous,
            }),
        );
        Ok(world)
    }
}

/// The instance values `prepare_world` gives the pilot: the remap attributes.
fn character_instance(snapshot: &DockedDogmaSnapshot) -> Vec<(u32, f64)> {
    snapshot
        .skills
        .attributes
        .values()
        .iter()
        .enumerate()
        .map(|(offset, value)| (164 + offset as u32, *value))
        .collect()
}
/// A skill's instance values: its points and level.
fn skill_instance(points: f64, level: u8) -> Vec<(u32, f64)> {
    vec![(super::SKILL_POINTS_ATTRIBUTE, points), (280, f64::from(level))]
}
/// The hull's instance values, sorted by attribute. Mass, capacity and radius
/// come from the type row, so without these bases a skill's cargo bonus would
/// multiply nothing and the ship's Destiny ball would have no mass or size.
fn ship_instance(
    snapshot: &DockedDogmaSnapshot,
    types: &InventoryTypeCatalog,
) -> Result<Vec<(u32, f64)>> {
    let condition = snapshot.ship_condition;
    let columns = types.columns(snapshot.ship.item.type_id)?;
    Ok(vec![
        (2, if condition.online { 1.0 } else { 0.0 }),
        (3, condition.hull_damage),
        (super::MASS_ATTRIBUTE, columns.mass),
        (super::CAPACITY_ATTRIBUTE, columns.capacity),
        (super::RADIUS_ATTRIBUTE, columns.radius),
        (266, condition.armor_damage),
        (1168, if condition.incapacitated { 1.0 } else { 0.0 }),
    ])
}
/// The instance values that differ between a kept world of the same shape and the
/// world these inputs describe.
fn instance_changes(
    kept: &CachedWorld,
    inputs: &WorldInputs,
    points: &[u64],
    snapshot: &DockedDogmaSnapshot,
    types: &InventoryTypeCatalog,
) -> Result<Vec<(u64, Vec<(u32, f64)>)>> {
    let mut changes = Vec::new();
    if kept.inputs.attributes != inputs.attributes {
        changes.push((inputs.character, character_instance(snapshot)));
    }
    ensure!(
        kept.inputs.skills.len() == snapshot.skills.skills.len()
            && kept.skill_points.len() == points.len()
            && points.len() == snapshot.skills.skills.len(),
        "kept world shape changed"
    );
    for (index, skill) in snapshot.skills.skills.iter().enumerate() {
        if kept.inputs.skills[index].2 != skill.level || kept.skill_points[index] != points[index] {
            changes.push((skill.item_id, skill_instance(skill.skill_points, skill.level)));
        }
    }
    if kept.inputs.condition != inputs.condition {
        changes.push((inputs.ship, ship_instance(snapshot, types)?));
    }
    if kept.inputs.fitted_values != inputs.fitted_values {
        for item in &snapshot.ship_items {
            changes.push((item.item.id, fitted_instance(snapshot, item)));
        }
    }
    Ok(changes)
}

/// A fitted module's state row, if this item is one.
pub(crate) fn module_state(
    snapshot: &DockedDogmaSnapshot,
    item: u64,
) -> Option<&crucysian_storage::fitting::ModuleState> {
    snapshot
        .module_states
        .binary_search_by_key(&item, |s| s.module_id)
        .ok()
        .map(|i| &snapshot.module_states[i])
}
/// Target `isOnline` (2), `damage` (3) and `quantity` (805), dgmAttributeTypes.
pub(crate) const IS_ONLINE_ATTRIBUTE: u32 = 2;
pub(crate) const DAMAGE_ATTRIBUTE: u32 = 3;
pub(crate) const QUANTITY_ATTRIBUTE: u32 = 805;
/// A fitted item's instance values: a module's `isOnline` and `damage` from its
/// state row (00260:59-78 instance row), a loaded charge's `quantity` from its
/// stack (00260:124-134).
pub(crate) fn fitted_instance(snapshot: &DockedDogmaSnapshot, item: &InventoryItem) -> Vec<(u32, f64)> {
    match module_state(snapshot, item.item.id) {
        Some(state) => vec![
            (IS_ONLINE_ATTRIBUTE, if state.online { 1.0 } else { 0.0 }),
            (DAMAGE_ATTRIBUTE, state.damage),
        ],
        None if item.encoded_singleton != 0 => vec![
            (DAMAGE_ATTRIBUTE, snapshot.crystal_damage.get(&item.item.id).copied().unwrap_or(0.0)),
            (QUANTITY_ATTRIBUTE, item.item.quantity as f64),
        ],
        None => vec![(QUANTITY_ATTRIBUTE, item.item.quantity as f64)],
    }
}
/// The other item of a fitted item's slot: a module's loaded charge, a charge's
/// module (00678:7-16; `GetSlotOther`, 00081:7-11).
pub(crate) fn slot_other(snapshot: &DockedDogmaSnapshot, item: &InventoryItem) -> Option<u64> {
    snapshot
        .ship_items
        .iter()
        .find(|other| other.flag_id == item.flag_id && other.item.id != item.item.id)
        .map(|other| other.item.id)
}

pub struct DogmaCatalogs<'a> {
    pub baseline: &'a Arc<BulkBaseline>,
    pub types: &'a Arc<InventoryTypeCatalog>,
    pub character_types: &'a CharacterTypeCatalog,
    pub dogma: &'a Arc<DogmaStaticCatalog>,
    pub metadata: &'a DogmaAttributeMetadata,
    pub effects: &'a DogmaEffectPolicyCatalog,
    pub expressions: &'a DogmaExpressions,
}
/// An unpiloted hull keeps only its passive modifiers on itself and its own items;
/// those acting through a pilot are left out while nobody sits in it.
pub fn prepare_rookie_parked_world(
    snapshot: &DockedDogmaSnapshot,
    catalogs: DogmaCatalogs<'_>,
) -> Result<DogmaWorld> {
    prepare_world(snapshot, catalogs, false, true)
}
/// The world a pilot would have aboard another hull (a GM's fitted hull being
/// built), never cached: no pilot sits in it yet.
pub(crate) fn prepare_embarked_world(
    snapshot: &DockedDogmaSnapshot,
    catalogs: DogmaCatalogs<'_>,
) -> Result<DogmaWorld> {
    prepare_world(snapshot, catalogs, true, false)
}
fn prepare_world(
    snapshot: &DockedDogmaSnapshot,
    catalogs: DogmaCatalogs<'_>,
    embarked: bool,
    enforce_base_training: bool,
) -> Result<DogmaWorld> {
    let DogmaCatalogs {
        baseline,
        types,
        character_types,
        dogma,
        metadata,
        effects,
        expressions,
    } = catalogs;
    ensure!(
        types.matches_baseline(baseline)
            && character_types.matches_baseline(baseline)
            && dogma.matches_catalogs(baseline, types)
            && metadata.matches_baseline(baseline)
            && effects.matches_baseline(baseline)
            && expressions.matches_baseline(baseline),
        "dogma publication mismatch"
    );
    ensure!(
        snapshot.rookie_policy_version == 1
            && snapshot.profile.catalog_generation == baseline.generation()
            && snapshot
                .profile
                .catalog_manifest_sha256
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
                == baseline.manifest_sha256(),
        "dogma snapshot publication mismatch"
    );
    let character = snapshot.profile.character_id;
    let ship = snapshot.profile.ship_item_id;
    let character_type =
        character_types.type_for_bloodline(u32::try_from(snapshot.profile.bloodline_id)?)?;
    // (item, type, location, skill (points, level))
    let mut specs = vec![
        (character, character_type, embarked.then_some(ship), None),
        (
            ship,
            u32::try_from(snapshot.ship.item.type_id)?,
            Some(snapshot.profile.ship_location_id),
            None,
        ),
    ];
    for skill in &snapshot.skills.skills {
        specs.push((
            skill.item_id,
            skill.type_id,
            Some(character),
            Some((skill.skill_points, skill.level)),
        ));
    }
    let mut implant_slots = BTreeSet::new();
    for item in snapshot
        .character_items
        .iter()
        .filter(|item| item.flag_id == 89)
    {
        let type_id = u32::try_from(item.item.type_id)?;
        let kind = types.classify(u64::from(type_id))?;
        ensure!(
            kind.category_id == super::IMPLANT_CATEGORY
                && kind.group_id != super::BOOSTER_GROUP
                && item.item.quantity == 1
                && item.encoded_singleton == 1,
            "invalid installed implant"
        );
        let slot = dogma
            .type_override(type_id, super::IMPLANTNESS_ATTRIBUTE)?
            .context("implant slot missing")?;
        ensure!(
            slot.is_finite()
                && slot.fract() == 0.0
                && (1.0..=10.0).contains(&slot)
                && implant_slots.insert(slot as u32),
            "invalid or duplicate implant slot"
        );
        specs.push((item.item.id, type_id, Some(character), None));
    }
    let mut booster_slots = BTreeSet::new();
    for booster in &snapshot.boosters {
        let kind = types.classify(u64::from(booster.type_id))?;
        ensure!(
            kind.category_id == super::IMPLANT_CATEGORY
                && kind.group_id == super::BOOSTER_GROUP
                && booster_slots.insert(booster.slot),
            "invalid or duplicate active booster"
        );
        specs.push((booster.item_id, booster.type_id, Some(character), None));
    }
    // Fitted modules and loaded charges sit in the hull. A module is the item with a
    // state row and must be a module or subsystem; anything else in a slot is its
    // charge (category 8).
    for item in &snapshot.ship_items {
        let type_id = u32::try_from(item.item.type_id)?;
        let category = types.classify(u64::from(type_id))?.category_id;
        let module = module_state(snapshot, item.item.id).is_some();
        ensure!(
            if module {
                category == super::CATEGORY_MODULE || category == super::CATEGORY_SUBSYSTEM
            } else {
                category == super::CATEGORY_CHARGE
            },
            "invalid fitted item category"
        );
        specs.push((item.item.id, type_id, Some(ship), None));
    }
    let table = metadata.world_table(dogma)?;
    ensure!(
        specs
            .len()
            .checked_mul(table.policies.len())
            .is_some_and(|n| n <= 1_000_000),
        "dogma initial attribute budget"
    );
    let mut items = Vec::new();
    let mut all_effects = Vec::new();
    let mut plan_count = 0usize;
    for (item, type_id, location, skill) in specs {
        let facts = metadata.world_type(types, dogma, type_id)?;
        let kind = facts.kind;
        if item == character {
            ensure!(kind.group_id == 1, "invalid character dogma type");
        }
        let mut instance_attributes = Vec::with_capacity(if item == character {
            5
        } else if skill.is_some() {
            2
        } else if item == ship {
            5
        } else {
            0
        });
        if item == character {
            instance_attributes.extend(character_instance(snapshot));
        }
        if let Some((points, level)) = skill {
            instance_attributes.extend(skill_instance(points, level));
        }
        let booster = snapshot.boosters.iter().find(|b| b.item_id == item);
        if item == ship {
            instance_attributes.extend(ship_instance(snapshot, types)?);
        }
        let fitted = snapshot.ship_items.iter().find(|i| i.item.id == item);
        if let Some(fitted) = fitted {
            instance_attributes.extend(fitted_instance(snapshot, fitted));
        }
        let compiled = match booster {
            Some(booster) => {
                effects.compile_booster(types, dogma, expressions, type_id, &booster.side_effects)?
            }
            None => effects.compile_type(types, dogma, expressions, type_id)?,
        };
        for effect in compiled.iter() {
            plan_count = plan_count
                .checked_add(effect.plans.len())
                .ok_or_else(|| anyhow::anyhow!("dogma effect plan budget"))?;
            ensure!(plan_count <= 65_536, "dogma effect plan budget");
        }
        items.push(DogmaItemFacts {
            item_id: item,
            type_id,
            owner_id: character,
            fitted_location: location,
            group_id: kind.group_id,
            category_id: kind.category_id,
            required_skills: facts.required_skills.clone(),
            instance_attributes,
        });
        let online = module_state(snapshot, item).is_some_and(|s| s.online);
        let other = fitted.and_then(|fitted| slot_other(snapshot, fitted));
        all_effects.push((item, compiled, online, other));
    }
    let mut world = DogmaWorld::new(
        items,
        Arc::clone(&table.policies),
        snapshot.fleet,
        Arc::clone(dogma),
    )?;
    for (item, compiled, online, other) in all_effects {
        if !embarked && item != ship {
            continue;
        }
        for effect in compiled.iter() {
            // Online effects run only while their module is online (00260:437-447).
            if effect.kind == super::EffectKind::Online && !online {
                continue;
            }
            // An unpiloted hull keeps what acts on itself and its own items. Hull
            // bonuses that act through a pilot (the owner's skilled items, the
            // character) have nobody to act through while it stands empty, so they
            // are left out rather than refusing the hull (Leave Ship from a Drake
            // failed on them, 10 Nov 2026).
            let parked;
            let plans = if embarked {
                &effect.plans
            } else {
                use super::{EnvironmentItem, ModifierTarget};
                parked = effect
                    .plans
                    .iter()
                    .filter(|plan| {
                        matches!(
                            plan.target,
                            ModifierTarget::Item(EnvironmentItem::SelfItem | EnvironmentItem::Ship)
                                | ModifierTarget::Location(
                                    EnvironmentItem::SelfItem | EnvironmentItem::Ship,
                                )
                                | ModifierTarget::LocationGroup(
                                    EnvironmentItem::SelfItem | EnvironmentItem::Ship,
                                    _,
                                )
                                | ModifierTarget::LocationRequiredSkill(
                                    EnvironmentItem::SelfItem | EnvironmentItem::Ship,
                                    _,
                                )
                                | ModifierTarget::GangShip
                                | ModifierTarget::GangRequiredSkill(_)
                        )
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if parked.is_empty() {
                    continue;
                }
                &parked
            };
            world.add_effect_of_kind(
                EffectEnvironment {
                    item,
                    character,
                    ship: Some(ship),
                    target: None,
                    other,
                },
                effect.effect_id,
                effect.kind,
                plans.as_slice().into(),
            )?;
        }
    }
    world.validate_effects()?;
    if enforce_base_training {
        check_effective_training(&world, snapshot)?;
    }
    Ok(world)
}
/// The snapshot's effective training attributes must be the world's: training
/// settles under the old values before an implant or booster changes them.
fn check_effective_training(world: &DogmaWorld, snapshot: &DockedDogmaSnapshot) -> Result<()> {
    let character = snapshot.profile.character_id;
    for (offset, expected) in snapshot
        .skills
        .effective_attributes
        .values()
        .iter()
        .enumerate()
    {
        let actual = world.attribute(character, 164 + offset as u32)?;
        ensure!(
            (actual - expected).abs() < 1e-9,
            "effective training attributes require coordinated skill settlement"
        );
    }
    Ok(())
}

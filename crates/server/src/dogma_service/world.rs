//! Pure bounded evaluation from explicit item/base facts and compiled effects.
use super::{
    AttributePolicy, EffectKind, EnvironmentItem, ModifierPlan, ModifierTarget, ResolvedModifier,
    evaluate_resolved_attribute,
};
use crate::dogma_static::DogmaStaticCatalog;
use anyhow::{Context, Result, bail, ensure};
use crucysian_storage::dogma::{DogmaFleetState, charges::PassiveEffectKey};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::{Deref, Range},
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

#[derive(Clone, Debug)]
pub struct DogmaItemFacts {
    pub item_id: u64,
    pub type_id: u32,
    pub owner_id: u64,
    /// Fitted dogma location, which may differ from the serialized inventory row.
    pub fitted_location: Option<u64>,
    pub group_id: u32,
    pub category_id: u32,
    /// Direct type-level requirements, matching `GetRequiredSkills`; do not
    /// supply the recursively expanded training prerequisite closure.
    pub required_skills: BTreeSet<u32>,
    /// Small mutable-instance facts, sorted and distinct by attribute ID.
    pub instance_attributes: Vec<(u32, f64)>,
}
#[derive(Clone, Copy, Debug)]
pub struct DogmaAttributeFacts {
    pub stackable: bool,
    pub high_is_good: bool,
    pub category: Option<i16>,
    pub max_attribute: Option<u32>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectEnvironment {
    pub item: u64,
    pub character: u64,
    pub ship: Option<u64>,
    pub target: Option<u64>,
    pub other: Option<u64>,
}
impl EffectEnvironment {
    fn resolve(self, value: EnvironmentItem) -> Result<u64> {
        let result = match value {
            EnvironmentItem::SelfItem => Some(self.item),
            EnvironmentItem::Character => Some(self.character),
            EnvironmentItem::Ship => self.ship,
            EnvironmentItem::Target => self.target,
            EnvironmentItem::Other => self.other,
        };
        result
            .filter(|v| *v > 0)
            .context("dogma effect environment is unavailable")
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct AttributeKey {
    item: u64,
    attribute: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Modifier {
    association: i8,
    source: AttributeKey,
}
/// Every way one value reads another: a modifier reads its source, and an
/// attribute with a maximum reads that maximum on the same item. (A value also
/// reads its own item's base, which only its own instance value changes.)
#[derive(Clone)]
struct Dependents {
    /// Modifier source to the values it modifies.
    readers: HashMap<AttributeKey, Vec<AttributeKey>>,
    /// Attribute to the attributes it is the maximum of.
    bounding: Arc<HashMap<u32, Vec<u32>>>,
}
impl Dependents {
    fn of(
        modifiers: &BTreeMap<AttributeKey, BTreeSet<Modifier>>,
        attributes: &BTreeMap<u32, DogmaAttributeFacts>,
    ) -> Self {
        let mut readers = HashMap::<AttributeKey, Vec<AttributeKey>>::new();
        for (target, modifiers) in modifiers {
            for modifier in modifiers {
                readers.entry(modifier.source).or_default().push(*target);
            }
        }
        let mut bounding = HashMap::<u32, Vec<u32>>::new();
        for (attribute, facts) in attributes {
            if let Some(maximum) = facts.max_attribute {
                bounding.entry(maximum).or_default().push(*attribute);
            }
        }
        Self { readers, bounding: Arc::new(bounding) }
    }

    fn remove(&mut self, source: AttributeKey, target: AttributeKey) {
        let Some(readers) = self.readers.get_mut(&source) else { return };
        if let Some(index) = readers.iter().position(|reader| *reader == target) {
            readers.swap_remove(index);
        }
        if readers.is_empty() {
            self.readers.remove(&source);
        }
    }

    fn invalidated(&self, mut changed: Vec<AttributeKey>) -> HashSet<AttributeKey> {
        let mut stale = HashSet::new();
        while let Some(key) = changed.pop() {
            if !stale.insert(key) {
                continue;
            }
            if let Some(readers) = self.readers.get(&key) {
                changed.extend(readers.iter().copied());
            }
            if let Some(bounded) = self.bounding.get(&key.attribute) {
                changed.extend(bounded.iter().map(|&attribute| AttributeKey { item: key.item, attribute }));
            }
        }
        stale
    }
}

#[cfg(test)]
trait SyntheticBaseSource: Send + Sync {
    fn partition(&self, type_id: u32) -> Result<Range<usize>>;
    fn type_value(&self, partition: Range<usize>, attribute: u32) -> Result<Option<f64>>;
    fn default_value(&self, attribute: u32) -> Option<f64>;
}
/// Production has exactly one variant, so verified lookups use static dispatch.
#[derive(Clone)]
enum BaseSource {
    Verified(Arc<DogmaStaticCatalog>),
    #[cfg(test)]
    Synthetic(Arc<dyn SyntheticBaseSource>),
}
impl BaseSource {
    #[inline]
    fn partition(&self, type_id: u32) -> Result<Range<usize>> {
        match self {
            Self::Verified(catalog) => catalog.type_attribute_partition(type_id),
            #[cfg(test)]
            Self::Synthetic(catalog) => catalog.partition(type_id),
        }
    }
    #[inline]
    fn type_value(&self, partition: Range<usize>, attribute: u32) -> Result<Option<f64>> {
        match self {
            Self::Verified(catalog) => catalog.partition_override(partition, attribute),
            #[cfg(test)]
            Self::Synthetic(catalog) => catalog.type_value(partition, attribute),
        }
    }
    #[inline]
    fn default_value(&self, attribute: u32) -> Option<f64> {
        match self {
            Self::Verified(catalog) => catalog
                .attribute(attribute)
                .and_then(|def| def.default_value),
            #[cfg(test)]
            Self::Synthetic(catalog) => catalog.default_value(attribute),
        }
    }
}
/// One started effect: where it acts from and the plans it expanded, kept so a
/// derived world can expand it onto items added later and drop it exactly.
#[derive(Clone)]
struct Installed {
    environment: EffectEnvironment,
    kind: EffectKind,
    plans: Arc<[ModifierPlan]>,
}
/// (item, effect): an effect is started at most once per item.
type EffectKey = (u64, u32);
/// The item sets a location or skill plan selects, resolved when it starts. An item
/// added later is matched against its own location, group, owner and direct
/// required skills (00260:1862-1883), so only the plans that select it expand.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Selector {
    Location(u64),
    LocationGroup(u64, u32),
    LocationSkill(u64, u32),
    OwnerSkill(u64, u32),
}
impl Selector {
    /// Every selector that picks this item.
    fn of(item: &DogmaItemFacts) -> Vec<Selector> {
        let mut all = Vec::with_capacity(2 + 2 * item.required_skills.len());
        if let Some(location) = item.fitted_location {
            all.push(Selector::Location(location));
            all.push(Selector::LocationGroup(location, item.group_id));
            all.extend(item.required_skills.iter().map(|s| Selector::LocationSkill(location, *s)));
        }
        all.extend(item.required_skills.iter().map(|s| Selector::OwnerSkill(item.owner_id, *s)));
        all
    }
}
/// What a fitting, online or charge change does to a world (`with_fitting`).
/// Applied in this order: effects stop, items leave, items arrive with their
/// instance values, effects start, other instance values change.
#[derive(Clone, Default)]
pub struct FittingChange {
    pub remove_effects: Vec<(u64, u32)>,
    /// Items that leave the world; every effect they started stops with them.
    pub remove_items: Vec<u64>,
    pub add_items: Vec<DogmaItemFacts>,
    pub add_effects: Vec<(EffectEnvironment, u32, EffectKind, Arc<[ModifierPlan]>)>,
    /// Replaced instance values (as `with_instance_values`) of items that stay.
    pub instance_values: Vec<(u64, Vec<(u32, f64)>)>,
}
#[derive(Clone)]
struct WorldItem {
    /// Shared with every world derived from this one that keeps the item's values.
    facts: Arc<DogmaItemFacts>,
    type_partition: Range<usize>,
}
impl Deref for WorldItem {
    type Target = DogmaItemFacts;
    fn deref(&self) -> &Self::Target {
        &self.facts
    }
}

/// Immutable source-bound inputs must be checked by the caller before building
/// this world. Missing base values/definitions/effect operators always fail.
pub struct DogmaWorld {
    items: Arc<BTreeMap<u64, WorldItem>>,
    /// Item IDs (rising) by fitted location and by direct required skill, so a
    /// location or skill modifier finds its targets without scanning every item.
    /// Items never change after construction.
    located: Arc<BTreeMap<u64, Vec<u64>>>,
    requiring: Arc<BTreeMap<u32, Vec<u64>>>,
    bases: BaseSource,
    attributes: Arc<BTreeMap<u32, DogmaAttributeFacts>>,
    /// Shared with the worlds derived from this one (`with_instance_values`), which
    /// keep every item, effect and modifier.
    modifiers: Arc<BTreeMap<AttributeKey, BTreeSet<Modifier>>>,
    expanded: usize,
    /// Every started effect, passive and online, by (item, effect).
    installed: Arc<BTreeMap<EffectKey, Installed>>,
    /// The started plans that select items by location or skill.
    selectors: Arc<BTreeMap<Selector, Vec<(EffectKey, u16)>>>,
    fleet: DogmaFleetState,
    /// Which values read which, found on the first derivation and shared with the
    /// worlds derived after it; `add_effect` starts it over.
    dependents: Arc<OnceLock<Dependents>>,
    /// Values evaluated since the last effect change. Every input is fixed
    /// until `add_effect`, which clears it, so a value is evaluated once.
    evaluated: Mutex<HashMap<AttributeKey, f64>>,
}
/// A reply evaluates many values from the same immutable world. Keep its memo
/// lock and dependency stack once for that batch instead of allocating a tree
/// node and taking the lock for every attribute.
pub(crate) struct AttributeValues<'a> {
    world: &'a DogmaWorld,
    values: std::sync::MutexGuard<'a, HashMap<AttributeKey, f64>>,
    active: Vec<AttributeKey>,
}
impl AttributeValues<'_> {
    pub(crate) fn attribute(&mut self, item: u64, attribute: u32) -> Result<f64> {
        self.active.clear(); // A caller may reuse the reader after a refused value.
        let mut count = 0;
        self.world.evaluate(AttributeKey { item, attribute }, &mut self.values,
            &mut self.active, &mut count, 0)
    }
}
impl DogmaWorld {
    pub fn new(
        items: Vec<DogmaItemFacts>,
        attributes: impl Into<Arc<BTreeMap<u32, DogmaAttributeFacts>>>,
        fleet: DogmaFleetState,
        bases: Arc<DogmaStaticCatalog>,
    ) -> Result<Self> {
        Self::with_source(items, attributes, fleet, BaseSource::Verified(bases))
    }
    fn with_source(
        items: Vec<DogmaItemFacts>,
        attributes: impl Into<Arc<BTreeMap<u32, DogmaAttributeFacts>>>,
        fleet: DogmaFleetState,
        bases: BaseSource,
    ) -> Result<Self> {
        let attributes = attributes.into();
        ensure!(
            !items.is_empty()
                && items.len() <= 10_000
                && attributes.len() <= 50_000
                && items
                    .len()
                    .checked_mul(attributes.len())
                    .is_some_and(|n| n <= 1_000_000),
            "dogma world budget"
        );
        let mut by_id = BTreeMap::new();
        let mut value_count = 0usize;
        for item in items {
            ensure!(
                item.item_id > 0
                    && item.owner_id > 0
                    && item.type_id > 0
                    && item.group_id > 0
                    && item.category_id > 0
                    && item.fitted_location != Some(0),
                "invalid dogma item"
            );
            ensure!(
                item.required_skills.len() <= 64 && item.required_skills.iter().all(|v| *v > 0),
                "invalid dogma skill requirements"
            );
            value_count = value_count
                .checked_add(item.instance_attributes.len())
                .context("dogma attribute budget")?;
            ensure!(
                value_count <= 1_000_000
                    && item
                        .instance_attributes
                        .iter()
                        .all(|(k, v)| *k > 0 && v.is_finite())
                    && item.instance_attributes.windows(2).all(|w| w[0].0 < w[1].0),
                "invalid dogma instance attributes"
            );
            let partition = bases.partition(item.type_id)?;
            ensure!(
                by_id
                    .insert(
                        item.item_id,
                        WorldItem {
                            facts: Arc::new(item),
                            type_partition: partition
                        }
                    )
                    .is_none(),
                "duplicate dogma item"
            );
        }
        ensure!(
            attributes.keys().all(|v| *v > 0),
            "invalid dogma attribute definition"
        );
        let mut located = BTreeMap::<u64, Vec<u64>>::new();
        let mut requiring = BTreeMap::<u32, Vec<u64>>::new();
        for item in by_id.values() {
            if let Some(location) = item.fitted_location {
                located.entry(location).or_default().push(item.item_id);
            }
            for skill in &item.required_skills {
                requiring.entry(*skill).or_default().push(item.item_id);
            }
        }
        Ok(Self {
            items: Arc::new(by_id),
            located: Arc::new(located),
            requiring: Arc::new(requiring),
            bases,
            attributes,
            modifiers: Arc::default(),
            expanded: 0,
            installed: Arc::default(),
            selectors: Arc::default(),
            fleet,
            dependents: Arc::default(),
            evaluated: Mutex::new(HashMap::new()),
        })
    }
    /// This world with some items' instance values replaced and nothing else
    /// changed: the same items, effects and modifiers (a skill's level or points, the
    /// pilot's remap, the hull's condition). Only the values that read a changed one,
    /// through a modifier or as a maximum, are evaluated again; every other value is
    /// the one this world evaluated from the same inputs. Validated like a built
    /// world (the same values are evaluated), so it equals the world built afresh.
    pub fn with_instance_values(&self, changes: &[(u64, Vec<(u32, f64)>)]) -> Result<Self> {
        let mut items = (*self.items).clone();
        let mut changed = Vec::new();
        for (item_id, values) in changes {
            ensure!(
                values.iter().all(|(k, v)| *k > 0 && v.is_finite())
                    && values.windows(2).all(|w| w[0].0 < w[1].0),
                "invalid dogma instance attributes"
            );
            let item = items
                .get_mut(item_id)
                .context("changed dogma item unavailable")?;
            let old = &item.facts.instance_attributes;
            // An attribute whose instance value appears, changes or disappears.
            let differs = |to: &[(u32, f64)], attribute: u32, value: f64| {
                to.binary_search_by_key(&attribute, |v| v.0)
                    .map(|i| to[i].1.to_bits())
                    != Ok(value.to_bits())
            };
            let before = changed.len();
            for &(attribute, value) in old {
                if differs(values, attribute, value) {
                    changed.push(AttributeKey { item: *item_id, attribute });
                }
            }
            for &(attribute, value) in values {
                if differs(old, attribute, value) {
                    changed.push(AttributeKey { item: *item_id, attribute });
                }
            }
            if changed.len() > before {
                let mut facts = (*item.facts).clone();
                facts.instance_attributes = values.clone();
                item.facts = Arc::new(facts);
            }
        }
        ensure!(
            items
                .values()
                .map(|item| item.instance_attributes.len())
                .sum::<usize>()
                <= 1_000_000,
            "dogma attribute budget"
        );
        let dependents = self
            .dependents
            .get_or_init(|| Dependents::of(&self.modifiers, &self.attributes));
        let stale = dependents.invalidated(changed);
        let evaluated: HashMap<_, _> = self
            .evaluated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(key, _)| !stale.contains(*key))
            .map(|(key, value)| (*key, *value))
            .collect();
        let world = Self {
            items: Arc::new(items),
            located: Arc::clone(&self.located),
            requiring: Arc::clone(&self.requiring),
            bases: self.bases.clone(),
            attributes: Arc::clone(&self.attributes),
            modifiers: Arc::clone(&self.modifiers),
            expanded: self.expanded,
            installed: Arc::clone(&self.installed),
            selectors: Arc::clone(&self.selectors),
            fleet: self.fleet,
            dependents: Arc::clone(&self.dependents),
            evaluated: Mutex::new(evaluated),
        };
        world.validate_effects()?;
        Ok(world)
    }
    fn located(&self, location: u64) -> &[u64] {
        self.located.get(&location).map_or(&[], Vec::as_slice)
    }
    fn requiring(&self, skill: u32) -> &[u64] {
        self.requiring.get(&skill).map_or(&[], Vec::as_slice)
    }
    fn item_modifiers(
        &self,
        item: u64,
    ) -> impl Iterator<Item = (&AttributeKey, &BTreeSet<Modifier>)> {
        self.modifiers.range(
            AttributeKey { item, attribute: 0 }..=AttributeKey {
                item,
                attribute: u32::MAX,
            },
        )
    }
    /// Install one completely compiled passive effect. Expansion either succeeds as
    /// a whole or leaves the world unchanged.
    pub fn add_effect(
        &mut self,
        environment: EffectEnvironment,
        effect_id: u32,
        plans: &[ModifierPlan],
    ) -> Result<()> {
        self.add_effect_of_kind(environment, effect_id, EffectKind::Passive, plans.into())
    }
    /// Install one compiled effect of either kind, as `add_effect`.
    pub fn add_effect_of_kind(
        &mut self,
        environment: EffectEnvironment,
        effect_id: u32,
        kind: EffectKind,
        plans: Arc<[ModifierPlan]>,
    ) -> Result<()> {
        let mut pending = BTreeMap::<AttributeKey, BTreeSet<Modifier>>::new();
        let expanded = self.expand_effect(environment, effect_id, &plans, &mut pending)?;
        let all = Arc::make_mut(&mut self.modifiers);
        for (key, modifiers) in pending {
            all.entry(key).or_default().extend(modifiers);
        }
        self.expanded += expanded;
        self.register(environment, effect_id, kind, plans)?;
        self.dependents = Arc::default();
        self.evaluated
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        Ok(())
    }
    /// Record a started effect and the selectors its plans resolve to.
    fn register(
        &mut self,
        environment: EffectEnvironment,
        effect_id: u32,
        kind: EffectKind,
        plans: Arc<[ModifierPlan]>,
    ) -> Result<()> {
        let key = (environment.item, effect_id);
        let selectors = Arc::make_mut(&mut self.selectors);
        for (index, plan) in plans.iter().enumerate() {
            if let Some(selector) = Self::selector(environment, plan)? {
                selectors.entry(selector).or_default().push((key, index as u16));
            }
        }
        ensure!(
            Arc::make_mut(&mut self.installed)
                .insert(key, Installed { environment, kind, plans })
                .is_none(),
            "invalid or duplicate passive effect"
        );
        Ok(())
    }
    /// The selector a location or skill plan resolves to; None for an item plan.
    fn selector(environment: EffectEnvironment, plan: &ModifierPlan) -> Result<Option<Selector>> {
        if environment.other.is_none()
            && matches!(
                plan.target,
                ModifierTarget::Location(EnvironmentItem::Other)
                    | ModifierTarget::LocationGroup(EnvironmentItem::Other, _)
                    | ModifierTarget::LocationRequiredSkill(EnvironmentItem::Other, _)
                    | ModifierTarget::OwnerRequiredSkill(EnvironmentItem::Other, _)
            )
        {
            return Ok(None);
        }
        Ok(match plan.target {
            ModifierTarget::Location(env) => Some(Selector::Location(environment.resolve(env)?)),
            ModifierTarget::LocationGroup(env, group) => {
                Some(Selector::LocationGroup(environment.resolve(env)?, group))
            }
            ModifierTarget::LocationRequiredSkill(env, skill) => {
                Some(Selector::LocationSkill(environment.resolve(env)?, skill))
            }
            ModifierTarget::OwnerRequiredSkill(env, skill) => {
                Some(Selector::OwnerSkill(environment.resolve(env)?, skill))
            }
            ModifierTarget::Item(_) | ModifierTarget::GangShip | ModifierTarget::GangRequiredSkill(_) => None,
        })
    }
    /// The items one plan of a started effect modifies in this world.
    fn plan_targets(&self, environment: EffectEnvironment, plan: &ModifierPlan) -> Result<Vec<u64>> {
        // A module's plan on its charge (or a charge's on its module) has nothing to
        // modify while the slot holds no other item (00678:7-16).
        if environment.other.is_none()
            && matches!(
                plan.target,
                ModifierTarget::Item(EnvironmentItem::Other)
                    | ModifierTarget::Location(EnvironmentItem::Other)
                    | ModifierTarget::LocationGroup(EnvironmentItem::Other, _)
                    | ModifierTarget::LocationRequiredSkill(EnvironmentItem::Other, _)
                    | ModifierTarget::OwnerRequiredSkill(EnvironmentItem::Other, _)
            )
        {
            return Ok(Vec::new());
        }
        Ok(match plan.target {
            ModifierTarget::GangShip => {
                ensure!(
                    self.fleet == DogmaFleetState::Unfleeted && environment.ship.is_some(),
                    "gang state unavailable"
                );
                Vec::new()
            }
            ModifierTarget::GangRequiredSkill(skill) => {
                ensure!(
                    self.fleet == DogmaFleetState::Unfleeted
                        && environment.ship.is_some()
                        && skill > 0,
                    "gang state unavailable"
                );
                Vec::new()
            }
            ModifierTarget::Item(env) => vec![environment.resolve(env)?],
            ModifierTarget::Location(env) => self.located(environment.resolve(env)?).to_vec(),
            ModifierTarget::LocationGroup(env, group) => {
                ensure!(group > 0, "invalid required group");
                let location = environment.resolve(env)?;
                self.located(location)
                    .iter()
                    .copied()
                    .filter(|i| self.items[i].group_id == group)
                    .collect()
            }
            ModifierTarget::OwnerRequiredSkill(env, skill) => {
                ensure!(skill > 0, "invalid required skill");
                let owner = environment.resolve(env)?;
                self.requiring(skill)
                    .iter()
                    .copied()
                    .filter(|i| self.items[i].owner_id == owner)
                    .collect()
            }
            ModifierTarget::LocationRequiredSkill(env, skill) => {
                ensure!(skill > 0, "invalid required skill");
                let location = environment.resolve(env)?;
                self.requiring(skill)
                    .iter()
                    .copied()
                    .filter(|i| self.items[i].fitted_location == Some(location))
                    .collect()
            }
        })
    }
    /// Check one effect may start here and expand its plans into `pending`; the
    /// world itself is unchanged. Returns how many modifiers it expanded.
    fn expand_effect(
        &self,
        environment: EffectEnvironment,
        effect_id: u32,
        plans: &[ModifierPlan],
        pending: &mut BTreeMap<AttributeKey, BTreeSet<Modifier>>,
    ) -> Result<usize> {
        ensure!(plans.len() <= 1024, "dogma effect plan budget");
        ensure!(
            effect_id > 0 && !self.installed.contains_key(&(environment.item, effect_id)),
            "invalid or duplicate passive effect"
        );
        ensure!(
            self.items.contains_key(&environment.item)
                && self.items.contains_key(&environment.character),
            "effect owner/item missing"
        );
        ensure!(
            self.items[&environment.item].owner_id == environment.character
                && self.items[&environment.character].owner_id == environment.character
                && environment.ship.is_none_or(|id| self
                    .items
                    .get(&id)
                    .is_some_and(|i| i.owner_id == environment.character)),
            "dogma effect ownership mismatch"
        );
        let mut expanded = 0usize;
        for plan in plans {
            let source = AttributeKey {
                item: environment.item,
                attribute: plan.source_attribute,
            };
            ensure!(
                (-1..=7).contains(&plan.association)
                    && source.attribute > 0
                    && plan.target_attribute > 0,
                "invalid dogma plan"
            );
            for item in self.plan_targets(environment, plan)? {
                ensure!(self.items.contains_key(&item), "effect target unavailable");
                let target = AttributeKey {
                    item,
                    attribute: plan.target_attribute,
                };
                let modifier = Modifier {
                    association: plan.association,
                    source,
                };
                ensure!(
                    !self
                        .modifiers
                        .get(&target)
                        .is_some_and(|v| v.contains(&modifier))
                        && pending.entry(target).or_default().insert(modifier),
                    "duplicate dogma modifier"
                );
                expanded += 1;
                ensure!(
                    self.expanded
                        .checked_add(expanded)
                        .is_some_and(|n| n <= 100_000),
                    "dogma expanded modifier budget"
                );
            }
        }
        Ok(expanded)
    }
    /// The started passive effects, in key order (the stored set).
    pub fn passive_effects(&self) -> Vec<PassiveEffectKey> {
        self.effects_of(EffectKind::Passive)
    }
    /// The started online effects (effect 16 and the category-4 effects of each
    /// online module), in key order.
    pub fn online_effects(&self) -> Vec<PassiveEffectKey> {
        self.effects_of(EffectKind::Online)
    }
    fn effects_of(&self, kind: EffectKind) -> Vec<PassiveEffectKey> {
        self.installed
            .iter()
            .filter(|(_, installed)| installed.kind == kind)
            .map(|(&(item_id, effect_id), _)| PassiveEffectKey { item_id, effect_id })
            .collect()
    }
    /// Whether this item is in the world.
    pub fn contains(&self, item: u64) -> bool {
        self.items.contains_key(&item)
    }
    /// This world after a fitting, online or charge change, derived instead of
    /// built again: only the plans that select an arriving item expand onto it, a
    /// leaving item's modifiers and an effect's own modifiers are dropped exactly,
    /// and only the values that read a changed one are evaluated again. Validated
    /// like a built world, so it equals the world built from the changed snapshot.
    pub fn with_fitting(&self, change: &FittingChange) -> Result<Self> {
        let world = Self {
            items: Arc::clone(&self.items),
            located: Arc::clone(&self.located),
            requiring: Arc::clone(&self.requiring),
            bases: self.bases.clone(),
            attributes: Arc::clone(&self.attributes),
            modifiers: Arc::clone(&self.modifiers),
            expanded: self.expanded,
            installed: Arc::clone(&self.installed),
            selectors: Arc::clone(&self.selectors),
            fleet: self.fleet,
            dependents: Arc::clone(&self.dependents),
            evaluated: Mutex::new(self.evaluated.lock().unwrap_or_else(PoisonError::into_inner).clone()),
        };
        world.into_fitted(change)
    }

    /// Apply the same fitting change to a private planning world, reusing its
    /// allocations between successive steps. On failure the draft is discarded.
    pub(crate) fn into_fitted(mut self, change: &FittingChange) -> Result<Self> {
        let world = &mut self;
        world.dependents.get_or_init(|| Dependents::of(&world.modifiers, &world.attributes));
        // Every changed modifier set invalidates its target. Track the edge
        // changes as well so later steps can reuse the same reverse index.
        let mut touched: Vec<AttributeKey> = Vec::new();
        let mut new_edges: Vec<(AttributeKey, AttributeKey)> = Vec::new();
        let mut removed_edges: Vec<(AttributeKey, AttributeKey)> = Vec::new();
        let removed_items: BTreeSet<u64> = change.remove_items.iter().copied().collect();
        ensure!(
            removed_items.len() == change.remove_items.len()
                && removed_items.iter().all(|item| world.items.contains_key(item)),
            "removed dogma item unavailable"
        );
        // 1. Effects stop: the named ones and every one a leaving item started.
        let mut stopping: BTreeSet<EffectKey> = change.remove_effects.iter().copied().collect();
        ensure!(
            stopping.len() == change.remove_effects.len()
                && stopping.iter().all(|key| world.installed.contains_key(key)),
            "stopped dogma effect is not started"
        );
        for &item in &removed_items {
            stopping.extend(
                world
                    .installed
                    .range((item, 0)..=(item, u32::MAX))
                    .map(|(key, _)| *key),
            );
        }
        for key in &stopping {
            let installed = world.installed[key].clone();
            for (index, plan) in installed.plans.iter().enumerate() {
                let source = AttributeKey { item: key.0, attribute: plan.source_attribute };
                let modifier = Modifier { association: plan.association, source };
                for target in world.plan_targets(installed.environment, plan)? {
                    let target = AttributeKey { item: target, attribute: plan.target_attribute };
                    let modifiers = Arc::make_mut(&mut world.modifiers);
                    let set = modifiers.get_mut(&target).context("started modifier missing")?;
                    ensure!(set.remove(&modifier), "started modifier missing");
                    if set.is_empty() {
                        modifiers.remove(&target);
                    }
                    world.expanded -= 1;
                    removed_edges.push((source, target));
                    touched.push(target);
                }
                if let Some(selector) = Self::selector(installed.environment, plan)? {
                    let selectors = Arc::make_mut(&mut world.selectors);
                    let entries = selectors.get_mut(&selector).context("selector missing")?;
                    entries.retain(|entry| *entry != (*key, index as u16));
                    if entries.is_empty() {
                        selectors.remove(&selector);
                    }
                }
            }
            Arc::make_mut(&mut world.installed).remove(key);
        }
        // 2. Items leave, with every value modified on them.
        for &item in &removed_items {
            let facts = Arc::make_mut(&mut world.items)
                .remove(&item)
                .context("removed dogma item unavailable")?;
            let modifiers = Arc::make_mut(&mut world.modifiers);
            let keys: Vec<AttributeKey> = modifiers
                .range(AttributeKey { item, attribute: 0 }..=AttributeKey { item, attribute: u32::MAX })
                .map(|(key, _)| *key)
                .collect();
            for key in keys {
                let set = modifiers.remove(&key).unwrap_or_default();
                world.expanded -= set.len();
                removed_edges.extend(set.into_iter().map(|modifier| (modifier.source, key)));
                touched.push(key);
            }
            if let Some(location) = facts.fitted_location {
                let located = Arc::make_mut(&mut world.located);
                if let Some(ids) = located.get_mut(&location) {
                    ids.retain(|id| *id != item);
                    if ids.is_empty() {
                        located.remove(&location);
                    }
                }
            }
            let requiring = Arc::make_mut(&mut world.requiring);
            for skill in &facts.required_skills {
                if let Some(ids) = requiring.get_mut(skill) {
                    ids.retain(|id| *id != item);
                    if ids.is_empty() {
                        requiring.remove(skill);
                    }
                }
            }
        }
        // 3. Items arrive, and the started plans that select them expand onto them.
        for facts in &change.add_items {
            ensure!(
                facts.item_id > 0
                    && facts.owner_id > 0
                    && facts.type_id > 0
                    && facts.group_id > 0
                    && facts.category_id > 0
                    && facts.fitted_location != Some(0)
                    && facts.required_skills.len() <= 64
                    && facts.instance_attributes.iter().all(|(k, v)| *k > 0 && v.is_finite())
                    && facts.instance_attributes.windows(2).all(|w| w[0].0 < w[1].0),
                "invalid dogma item"
            );
            let partition = world.bases.partition(facts.type_id)?;
            let item = facts.item_id;
            ensure!(
                Arc::make_mut(&mut world.items)
                    .insert(item, WorldItem { facts: Arc::new(facts.clone()), type_partition: partition })
                    .is_none(),
                "duplicate dogma item"
            );
            if let Some(location) = facts.fitted_location {
                let ids = Arc::make_mut(&mut world.located).entry(location).or_default();
                let at = ids.partition_point(|id| *id < item);
                ids.insert(at, item);
            }
            for skill in &facts.required_skills {
                let ids = Arc::make_mut(&mut world.requiring).entry(*skill).or_default();
                let at = ids.partition_point(|id| *id < item);
                ids.insert(at, item);
            }
        }
        for facts in &change.add_items {
            let mut reached = Vec::new();
            for selector in Selector::of(facts) {
                if let Some(entries) = world.selectors.get(&selector) {
                    reached.extend(entries.iter().copied());
                }
            }
            reached.sort_unstable();
            reached.dedup();
            for (key, index) in reached {
                let installed = &world.installed[&key];
                let plan = installed.plans[usize::from(index)];
                // The selector matched; the plan's own filter decides (an owner plan
                // also checks the owner, a group plan the group).
                if !world.plan_targets(installed.environment, &plan)?.contains(&facts.item_id) {
                    continue;
                }
                let target = AttributeKey { item: facts.item_id, attribute: plan.target_attribute };
                let source = AttributeKey { item: key.0, attribute: plan.source_attribute };
                ensure!(
                    Arc::make_mut(&mut world.modifiers)
                        .entry(target)
                        .or_default()
                        .insert(Modifier { association: plan.association, source }),
                    "duplicate dogma modifier"
                );
                world.expanded += 1;
                new_edges.push((source, target));
                touched.push(target);
            }
        }
        // 4. Effects start.
        for (environment, effect_id, kind, plans) in &change.add_effects {
            let mut pending = BTreeMap::new();
            let expanded = world.expand_effect(*environment, *effect_id, plans, &mut pending)?;
            for (target, modifiers) in pending {
                for modifier in &modifiers {
                    new_edges.push((modifier.source, target));
                }
                touched.push(target);
                Arc::make_mut(&mut world.modifiers).entry(target).or_default().extend(modifiers);
            }
            world.expanded += expanded;
            world.register(*environment, *effect_id, *kind, Arc::clone(plans))?;
        }
        ensure!(world.expanded <= 100_000, "dogma expanded modifier budget");
        // 5. Instance values change.
        for (item_id, values) in &change.instance_values {
            ensure!(
                values.iter().all(|(k, v)| *k > 0 && v.is_finite())
                    && values.windows(2).all(|w| w[0].0 < w[1].0),
                "invalid dogma instance attributes"
            );
            let item = Arc::make_mut(&mut world.items)
                .get_mut(item_id)
                .context("changed dogma item unavailable")?;
            for &(attribute, _) in item.facts.instance_attributes.iter().chain(values) {
                touched.push(AttributeKey { item: *item_id, attribute });
            }
            let mut facts = (*item.facts).clone();
            facts.instance_attributes = values.clone();
            item.facts = Arc::new(facts);
        }
        if !new_edges.is_empty() || !removed_edges.is_empty() {
            let dependents = Arc::make_mut(&mut world.dependents).get_mut().expect("reverse index initialized");
            for (source, target) in removed_edges {
                dependents.remove(source, target);
            }
            for (source, target) in new_edges {
                dependents.readers.entry(source).or_default().push(target);
            }
        }
        // Traversing current edges is sufficient because each removed edge's
        // target was also a starting point for invalidation.
        let stale = world.dependents.get().expect("reverse index initialized").invalidated(touched);
        world
            .evaluated
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|key, _| !stale.contains(key) && !removed_items.contains(&key.item));
        world.validate_effects()?;
        Ok(self)
    }
    /// Whether any evaluated value can depend on `attribute`: a modifier reads
    /// or changes it, or it bounds another attribute. When it cannot, the
    /// attribute's instance values are reported but never evaluated against.
    pub fn reads_attribute(&self, attribute: u32) -> bool {
        self.modifiers.iter().any(|(key, modifiers)| {
            key.attribute == attribute || modifiers.iter().any(|m| m.source.attribute == attribute)
        }) || self
            .attributes
            .values()
            .any(|facts| facts.max_attribute == Some(attribute))
    }
    pub fn affected_attributes(&self, item: u64) -> Vec<u32> {
        self.affected_attribute_ids(item).collect()
    }
    pub(crate) fn affected_attribute_ids(&self, item: u64) -> impl Iterator<Item = u32> + '_ {
        self.item_modifiers(item).map(|(k, _)| k.attribute)
    }
    pub fn attributes_affected_by(&self, item: u64, source_item: u64) -> Vec<u32> {
        self.item_modifiers(item)
            .filter(|(_, modifiers)| modifiers.iter().any(|m| m.source.item == source_item))
            .map(|(k, _)| k.attribute)
            .collect()
    }
    pub fn attribute(&self, item: u64, attribute: u32) -> Result<f64> {
        // The cache holds only finished values, so it stays sound even if an
        // evaluation once panicked while holding it.
        self.values().attribute(item, attribute)
    }
    pub(crate) fn values(&self) -> AttributeValues<'_> {
        AttributeValues {
            world: self,
            values: self.evaluated.lock().unwrap_or_else(PoisonError::into_inner),
            active: Vec::new(),
        }
    }
    /// Evaluate every currently affected target with one shared bounded cache.
    pub fn validate_effects(&self) -> Result<()> {
        let mut values = self.evaluated.lock().unwrap_or_else(PoisonError::into_inner);
        let mut active = Vec::new();
        let mut count = 0;
        for key in self.modifiers.keys().copied() {
            self.evaluate(key, &mut values, &mut active, &mut count, 0)?;
        }
        Ok(())
    }
    fn evaluate(
        &self,
        key: AttributeKey,
        values: &mut HashMap<AttributeKey, f64>,
        active: &mut Vec<AttributeKey>,
        count: &mut usize,
        depth: usize,
    ) -> Result<f64> {
        if let Some(value) = values.get(&key) {
            return Ok(*value);
        }
        ensure!(depth <= 128 && *count < 100_000, "dogma evaluation budget");
        ensure!(!active.contains(&key), "cyclic dogma attribute dependencies");
        active.push(key);
        *count += 1;
        let item = self
            .items
            .get(&key.item)
            .context("dogma item unavailable")?;
        let def = self
            .attributes
            .get(&key.attribute)
            .context("dogma attribute definition unavailable")?;
        let instance = item
            .instance_attributes
            .binary_search_by_key(&key.attribute, |v| v.0)
            .ok()
            .map(|i| item.instance_attributes[i].1);
        let base = match instance {
            Some(value) => value,
            None => self
                .bases
                .type_value(item.type_partition.clone(), key.attribute)?
                .or_else(|| self.bases.default_value(key.attribute))
                .context("dogma base attribute unavailable")?,
        };
        ensure!(base.is_finite(), "non-finite dogma base attribute");
        let mut resolved = Vec::new();
        if let Some(modifiers) = self.modifiers.get(&key) {
            for modifier in modifiers {
                let source = self
                    .items
                    .get(&modifier.source.item)
                    .context("modifier source unavailable")?;
                let value = self.evaluate(modifier.source, values, active, count, depth + 1)?;
                resolved.push(ResolvedModifier {
                    association: modifier.association,
                    source_item: modifier.source.item,
                    source_attribute: modifier.source.attribute,
                    source_category: source.category_id,
                    value,
                });
            }
        }
        let maximum = if let Some(attribute) = def.max_attribute {
            Some(self.evaluate(
                AttributeKey {
                    item: key.item,
                    attribute,
                },
                values,
                active,
                count,
                depth + 1,
            )?)
        } else {
            None
        };
        let value = evaluate_resolved_attribute(
            key.attribute,
            base,
            AttributePolicy {
                stackable: def.stackable,
                high_is_good: def.high_is_good,
                category: def.category,
                maximum,
            },
            &resolved,
        )?;
        if active.pop() != Some(key) {
            bail!("dogma evaluation internal state invalid")
        }
        values.insert(key, value);
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Default)]
    struct SyntheticSource {
        defaults: BTreeMap<u32, Option<f64>>,
        rows: Vec<(u32, u32, f64)>,
        types: BTreeSet<u32>,
    }
    impl SyntheticBaseSource for SyntheticSource {
        fn partition(&self, type_id: u32) -> Result<Range<usize>> {
            ensure!(self.types.contains(&type_id), "synthetic type missing");
            Ok(self.rows.partition_point(|r| r.0 < type_id)
                ..self.rows.partition_point(|r| r.0 <= type_id))
        }
        fn type_value(&self, range: Range<usize>, attribute: u32) -> Result<Option<f64>> {
            let rows = self
                .rows
                .get(range)
                .context("invalid synthetic type partition")?;
            Ok(rows
                .binary_search_by_key(&attribute, |v| v.1)
                .ok()
                .map(|i| rows[i].2))
        }
        fn default_value(&self, attribute: u32) -> Option<f64> {
            self.defaults.get(&attribute).copied().flatten()
        }
    }
    fn test_world(
        items: Vec<DogmaItemFacts>,
        attrs: BTreeMap<u32, DogmaAttributeFacts>,
        fleet: DogmaFleetState,
    ) -> Result<DogmaWorld> {
        let types = items.iter().map(|i| i.type_id).collect();
        DogmaWorld::with_source(
            items,
            attrs,
            fleet,
            BaseSource::Synthetic(Arc::new(SyntheticSource {
                types,
                ..Default::default()
            })),
        )
    }
    fn item(
        id: u64,
        location: Option<u64>,
        skills: &[u32],
        attrs: &[(u32, f64)],
    ) -> DogmaItemFacts {
        DogmaItemFacts {
            item_id: id,
            type_id: 1,
            owner_id: 1,
            fitted_location: location,
            group_id: 1,
            category_id: 16,
            required_skills: skills.iter().copied().collect(),
            instance_attributes: attrs.to_vec(),
        }
    }
    #[test]
    fn skill_modifier_selects_only_real_required_skill_targets_and_rejects_cycles() -> Result<()> {
        let defs = [
            (
                1,
                DogmaAttributeFacts {
                    stackable: true,
                    high_is_good: true,
                    category: None,
                    max_attribute: None,
                },
            ),
            (
                2,
                DogmaAttributeFacts {
                    stackable: true,
                    high_is_good: true,
                    category: None,
                    max_attribute: None,
                },
            ),
        ]
        .into();
        let mut world = test_world(
            vec![
                item(1, None, &[], &[(1, 5.0)]),
                item(2, Some(3), &[7], &[(2, 100.0)]),
                item(3, None, &[], &[(2, 100.0)]),
                item(4, Some(3), &[8], &[(2, 100.0)]),
            ],
            defs,
            DogmaFleetState::Unfleeted,
        )?;
        world.add_effect(
            EffectEnvironment {
                item: 1,
                character: 1,
                ship: Some(3),
                target: None,
                other: None,
            },
            10,
            &[ModifierPlan {
                association: 6,
                target: ModifierTarget::LocationRequiredSkill(EnvironmentItem::Ship, 7),
                target_attribute: 2,
                source_attribute: 1,
            }],
        )?;
        assert_eq!(world.attribute(2, 2)?, 105.0);
        assert_eq!(world.attribute(4, 2)?, 100.0);
        world.add_effect(
            EffectEnvironment {
                item: 2,
                character: 1,
                ship: Some(3),
                target: None,
                other: None,
            },
            11,
            &[ModifierPlan {
                association: 6,
                target: ModifierTarget::Item(EnvironmentItem::Character),
                target_attribute: 1,
                source_attribute: 2,
            }],
        )?;
        assert!(world.attribute(2, 2).is_err());
        Ok(())
    }
    #[test]
    fn owner_skill_scope_does_not_include_other_owners_or_unmatched_items() -> Result<()> {
        let attrs = [
            (
                1,
                DogmaAttributeFacts {
                    stackable: true,
                    high_is_good: true,
                    category: None,
                    max_attribute: None,
                },
            ),
            (
                2,
                DogmaAttributeFacts {
                    stackable: true,
                    high_is_good: true,
                    category: None,
                    max_attribute: None,
                },
            ),
        ]
        .into();
        let mut foreign = item(4, None, &[7], &[(2, 100.0)]);
        foreign.owner_id = 9;
        let mut world = test_world(
            vec![
                item(1, None, &[], &[(1, 5.0)]),
                item(2, None, &[7], &[(2, 100.0)]),
                item(3, None, &[8], &[(2, 100.0)]),
                foreign,
            ],
            attrs,
            DogmaFleetState::Unfleeted,
        )?;
        world.add_effect(
            EffectEnvironment {
                item: 1,
                character: 1,
                ship: None,
                target: None,
                other: None,
            },
            10,
            &[ModifierPlan {
                association: 6,
                target: ModifierTarget::OwnerRequiredSkill(EnvironmentItem::Character, 7),
                target_attribute: 2,
                source_attribute: 1,
            }],
        )?;
        assert_eq!(world.attribute(2, 2)?, 105.0);
        assert_eq!(world.attribute(3, 2)?, 100.0);
        assert_eq!(world.attribute(4, 2)?, 100.0);
        Ok(())
    }
    #[test]
    fn explicitly_unfleeted_gang_effect_stays_active_without_targets() -> Result<()> {
        let attrs = [
            (
                1,
                DogmaAttributeFacts {
                    stackable: true,
                    high_is_good: true,
                    category: None,
                    max_attribute: None,
                },
            ),
            (
                2,
                DogmaAttributeFacts {
                    stackable: true,
                    high_is_good: true,
                    category: None,
                    max_attribute: None,
                },
            ),
        ]
        .into();
        let mut world = test_world(
            vec![
                item(1, None, &[], &[(1, 5.0)]),
                item(2, None, &[7], &[(2, 100.0)]),
            ],
            attrs,
            DogmaFleetState::Unfleeted,
        )?;
        let env = EffectEnvironment {
            item: 1,
            character: 1,
            ship: Some(2),
            target: None,
            other: None,
        };
        let plan = ModifierPlan {
            association: 6,
            target: ModifierTarget::GangRequiredSkill(7),
            target_attribute: 2,
            source_attribute: 1,
        };
        world.add_effect(env, 10, &[plan])?;
        assert_eq!(world.attribute(2, 2)?, 100.0);
        assert_eq!(
            world.passive_effects(),
            vec![PassiveEffectKey {
                item_id: 1,
                effect_id: 10
            }]
        );
        assert!(
            world
                .add_effect(EffectEnvironment { ship: None, ..env }, 11, &[plan])
                .is_err()
        );
        Ok(())
    }
    #[test]
    fn shared_layers_match_materialized_world_and_effects() -> Result<()> {
        let definitions: BTreeMap<_, _> = (1..=8)
            .map(|id| {
                (
                    id,
                    DogmaAttributeFacts {
                        stackable: true,
                        high_is_good: true,
                        category: None,
                        max_attribute: None,
                    },
                )
            })
            .collect();
        let defaults: BTreeMap<_, _> = (1..=8)
            .map(|id| {
                (
                    id,
                    if id == 8 {
                        None
                    } else {
                        Some(id as f64 * 1.25)
                    },
                )
            })
            .collect();
        let type_rows = vec![
            (1, 2, 25.0),
            (1, 3, -0.0),
            (2, 3, 31.0),
            (2, 8, 80.0),
            (3, 5, 55.0),
        ];
        let source = Arc::new(SyntheticSource {
            defaults: defaults.clone(),
            rows: type_rows.clone(),
            types: [1, 2, 3].into_iter().collect(),
        });
        let mut layered_items = Vec::new();
        let mut owned_items = Vec::new();
        for index in 0..424u64 {
            let type_id = (index % 3 + 1) as u32;
            let instance = vec![(2, 1000.0 + index as f64), (4, index as f64 + 0.25)];
            let facts = DogmaItemFacts {
                item_id: index + 1,
                type_id,
                owner_id: 1,
                fitted_location: None,
                group_id: 1,
                category_id: 16,
                required_skills: BTreeSet::new(),
                instance_attributes: instance.clone(),
            };
            let mut materialized: BTreeMap<u32, f64> = defaults
                .iter()
                .filter_map(|(id, value)| value.map(|v| (*id, v)))
                .collect();
            for &(t, id, value) in &type_rows {
                if t == type_id {
                    materialized.insert(id, value);
                }
            }
            for &(id, value) in &instance {
                materialized.insert(id, value);
            }
            let mut owned = facts.clone();
            owned.instance_attributes = materialized.into_iter().collect();
            layered_items.push(facts);
            owned_items.push(owned);
        }
        let mut layered = DogmaWorld::with_source(
            layered_items,
            definitions.clone(),
            DogmaFleetState::Unfleeted,
            BaseSource::Synthetic(source.clone()),
        )?;
        let mut owned = test_world(owned_items, definitions, DogmaFleetState::Unfleeted)?;
        assert_eq!(
            Arc::strong_count(&source),
            2,
            "world must retain the shared catalog"
        );
        let instance_bytes: usize = layered
            .items
            .values()
            .map(|item| item.instance_attributes.capacity() * std::mem::size_of::<(u32, f64)>())
            .sum();
        assert_eq!(instance_bytes, 424 * 2 * std::mem::size_of::<(u32, f64)>());
        for id in 1..=424u64 {
            for attribute in 1..=9u32 {
                match (
                    layered.attribute(id, attribute),
                    owned.attribute(id, attribute),
                ) {
                    (Ok(a), Ok(b)) => {
                        assert_eq!(a.to_bits(), b.to_bits(), "item {id} attribute {attribute}")
                    }
                    (Err(_), Err(_)) => {}
                    pair => panic!("layered/materialized availability differs: {pair:?}"),
                }
            }
        }
        let env = EffectEnvironment {
            item: 1,
            character: 1,
            ship: None,
            target: Some(2),
            other: None,
        };
        let plan = ModifierPlan {
            association: 6,
            target: ModifierTarget::Item(EnvironmentItem::Target),
            target_attribute: 3,
            source_attribute: 2,
        };
        layered.add_effect(env, 77, &[plan])?;
        owned.add_effect(env, 77, &[plan])?;
        assert_eq!(
            layered.attribute(2, 3)?.to_bits(),
            owned.attribute(2, 3)?.to_bits()
        );
        assert_eq!(layered.passive_effects(), owned.passive_effects());
        for overrides in [
            vec![(2, f64::NAN)],
            vec![(2, 1.0), (2, 2.0)],
            vec![(4, 1.0), (2, 2.0)],
        ] {
            let mut invalid = item(425, None, &[], &[]);
            invalid.instance_attributes = overrides;
            assert!(
                DogmaWorld::with_source(
                    vec![invalid],
                    BTreeMap::new(),
                    DogmaFleetState::Unfleeted,
                    BaseSource::Synthetic(source.clone())
                )
                .is_err()
            );
        }
        let bad = DogmaItemFacts {
            item_id: 425,
            type_id: 99,
            owner_id: 1,
            fitted_location: None,
            group_id: 1,
            category_id: 16,
            required_skills: BTreeSet::new(),
            instance_attributes: vec![],
        };
        assert!(
            DogmaWorld::with_source(
                vec![bad],
                BTreeMap::new(),
                DogmaFleetState::Unfleeted,
                BaseSource::Synthetic(source)
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn a_world_derived_for_changed_values_equals_one_built_afresh() -> Result<()> {
        let facts = |max_attribute| DogmaAttributeFacts {
            stackable: true,
            high_is_good: true,
            category: None,
            max_attribute,
        };
        let defs: BTreeMap<u32, DogmaAttributeFacts> = [
            (10, facts(None)),
            (11, facts(None)),
            (12, facts(None)),
            (13, facts(Some(11))),
            (276, facts(None)),
            (280, facts(None)),
        ]
        .into();
        let source = Arc::new(SyntheticSource {
            defaults: [
                (10, Some(100.0)),
                (11, Some(50.0)),
                (12, Some(20.0)),
                (13, Some(1000.0)),
                (276, Some(0.0)),
                (280, Some(0.0)),
            ]
            .into(),
            rows: vec![],
            types: [1].into(),
        });
        // A pilot (1) with two skills (2, 3) in a hull (4); skill 3 trains.
        let build = |points: f64, level: f64| -> Result<DogmaWorld> {
            let mut world = DogmaWorld::with_source(
                vec![
                    item(1, None, &[], &[]),
                    item(2, Some(1), &[], &[(276, 250.0), (280, 1.0)]),
                    item(3, Some(1), &[], &[(276, points), (280, level)]),
                    item(4, None, &[], &[]),
                ],
                defs.clone(),
                DogmaFleetState::Unfleeted,
                BaseSource::Synthetic(source.clone()),
            )?;
            let env = |item| EffectEnvironment {
                item,
                character: 1,
                ship: Some(4),
                target: None,
                other: None,
            };
            let plan = |target, target_attribute, source_attribute| ModifierPlan {
                association: 6,
                target,
                target_attribute,
                source_attribute,
            };
            let pilot = ModifierTarget::Item(EnvironmentItem::Character);
            let hull = ModifierTarget::Item(EnvironmentItem::Ship);
            world.add_effect(env(2), 20, &[plan(pilot, 10, 280)])?;
            world.add_effect(env(3), 21, &[plan(hull, 11, 280)])?;
            // A chain: the hull's modified value modifies the pilot in turn.
            world.add_effect(env(4), 22, &[plan(pilot, 12, 11)])?;
            world.validate_effects()?;
            Ok(world)
        };
        // Every value read, including one no modifier targets (13, bounded by the
        // hull's 11), so the kept world remembers it.
        let keys = [(1, 10), (4, 11), (1, 12), (4, 13), (2, 276), (2, 280), (3, 276), (3, 280)];
        let kept = build(1000.0, 2.0)?;
        let before = keys
            .iter()
            .map(|&(item, attribute)| kept.attribute(item, attribute))
            .collect::<Result<Vec<_>>>()?;
        let derived = kept.with_instance_values(&[(3, vec![(276, 4000.0), (280, 4.0)])])?;
        let fresh = build(4000.0, 4.0)?;
        for &(item, attribute) in &keys {
            assert_eq!(
                derived.attribute(item, attribute)?.to_bits(),
                fresh.attribute(item, attribute)?.to_bits(),
                "item {item} attribute {attribute}"
            );
        }
        assert_eq!(derived.passive_effects(), fresh.passive_effects());
        // The trained skill's readers changed, along the chain and the bound; the
        // other skill's reader kept its value.
        for index in [1, 2, 3] {
            assert_ne!(derived.attribute(keys[index].0, keys[index].1)?, before[index]);
        }
        assert_eq!(derived.attribute(1, 10)?.to_bits(), before[0].to_bits());
        // The kept world is untouched, and an unchanged derivation equals it.
        let same = kept.with_instance_values(&[(3, vec![(276, 1000.0), (280, 2.0)])])?;
        for (&(item, attribute), value) in keys.iter().zip(&before) {
            assert_eq!(kept.attribute(item, attribute)?.to_bits(), value.to_bits());
            assert_eq!(same.attribute(item, attribute)?.to_bits(), value.to_bits());
        }
        // An unknown item and invalid values are refused.
        assert!(kept.with_instance_values(&[(9, vec![])]).is_err());
        assert!(kept.with_instance_values(&[(3, vec![(280, f64::NAN)])]).is_err());
        assert!(kept.with_instance_values(&[(3, vec![(280, 1.0), (276, 1.0)])]).is_err());
        Ok(())
    }
    /// Real catalog rows (static_cache_800006/800004) and real compiled plans
    /// (static_cache_800003, decoded as `plans.rs` does) for the B.7 fixtures:
    /// Apocalypse 642, Raven 638, Mega Pulse Laser I 462 (group 53), Heat Sink I
    /// 2363 (group 205), Co-Processor I 3887, Large Shield Extender I 3839, Cruise
    /// Missile Launcher I 13320, and the skills Gunnery 3300, Large Energy Turret
    /// 3309 and Weapon Upgrades 3318.
    mod fitted {
        use super::*;
        pub const PILOT: u64 = 1;
        pub const SHIP: u64 = 2;
        const ATTRIBUTES: &[(u32, bool, bool)] = &[
            // (id, stackable, highIsGood)
            (11, true, true), (14, true, true), (15, true, true), (30, true, true),
            (47, true, true), (48, true, true), (49, true, true), (50, true, true),
            (51, false, false), (64, false, true), (72, true, true), (101, true, true),
            (102, true, true), (202, true, true), (204, true, true), (263, true, true),
            (280, true, true), (292, true, true), (310, true, true), (441, true, true),
        ];
        pub const COMPARED: &[u32] = &[11, 15, 30, 47, 48, 49, 50, 51, 64, 72, 101, 102, 263, 280, 292, 310, 441];
        fn rows() -> Vec<(u32, u32, f64)> {
            let mut rows = vec![
                (462, 30, 2500.0), (462, 47, 1.0), (462, 50, 50.0), (462, 51, 7875.0), (462, 64, 3.0),
                (638, 11, 9500.0), (638, 14, 8.0), (638, 48, 700.0), (638, 101, 6.0), (638, 102, 4.0), (638, 263, 7500.0),
                (642, 11, 20500.0), (642, 14, 8.0), (642, 48, 505.0), (642, 101, 2.0), (642, 102, 8.0),
                (2363, 30, 1.0), (2363, 50, 30.0), (2363, 64, 1.07), (2363, 204, 0.925),
                (3300, 441, -2.0), (3309, 292, 5.0), (3318, 310, -5.0),
                (3839, 30, 150.0), (3839, 50, 40.0), (3839, 72, 1875.0),
                (3887, 30, 1.0), (3887, 50, 0.0), (3887, 202, 1.07),
                (13320, 30, 1250.0), (13320, 47, 1.0), (13320, 50, 60.0),
            ];
            rows.sort_by_key(|r| (r.0, r.1));
            rows
        }
        pub fn source() -> Arc<SyntheticSource> {
            Arc::new(SyntheticSource {
                defaults: [(47, Some(1.0)), (64, Some(1.0)), (202, Some(1.0)), (204, Some(1.0))]
                    .into_iter()
                    .chain(ATTRIBUTES.iter().map(|a| (a.0, Some(0.0))).filter(|a| ![47, 64, 202, 204].contains(&a.0)))
                    .collect(),
                rows: rows(),
                types: [1, 462, 638, 642, 2363, 3300, 3309, 3318, 3839, 3887, 13320].into(),
            })
        }
        pub fn definitions() -> BTreeMap<u32, DogmaAttributeFacts> {
            ATTRIBUTES
                .iter()
                .map(|&(id, stackable, high_is_good)| {
                    (id, DogmaAttributeFacts { stackable, high_is_good, category: None, max_attribute: None })
                })
                .collect()
        }
        fn plan(association: i8, target: ModifierTarget, target_attribute: u32, source_attribute: u32) -> ModifierPlan {
            ModifierPlan { association, target, target_attribute, source_attribute }
        }
        const SELF: ModifierTarget = ModifierTarget::Item(EnvironmentItem::SelfItem);
        const HULL: ModifierTarget = ModifierTarget::Item(EnvironmentItem::Ship);
        fn skill_on_ship(skill: u32) -> ModifierTarget {
            ModifierTarget::LocationRequiredSkill(EnvironmentItem::Ship, skill)
        }
        /// Each type's compiled effects: (effect, kind, plans).
        pub fn effects(type_id: u32) -> Vec<(u32, EffectKind, Vec<ModifierPlan>)> {
            use EffectKind::{Online, Passive};
            let online = (16, Online, vec![plan(2, HULL, 49, 50), plan(2, HULL, 15, 30)]);
            let weapons = ModifierTarget::LocationGroup(EnvironmentItem::Ship, 53);
            match type_id {
                3300 => vec![
                    (413, Passive, vec![plan(0, SELF, 441, 280)]),
                    (414, Passive, vec![plan(6, skill_on_ship(3300), 51, 441)]),
                ],
                3309 => vec![
                    (152, Passive, vec![plan(0, SELF, 292, 280)]),
                    (162, Passive, vec![plan(6, skill_on_ship(3309), 64, 292)]),
                ],
                3318 => vec![
                    (211, Passive, vec![plan(0, SELF, 310, 280)]),
                    (581, Passive, vec![plan(6, skill_on_ship(3300), 50, 310)]),
                    (675, Passive, vec![plan(6, skill_on_ship(3421), 50, 310)]),
                ],
                462 => vec![(42, Passive, crate::dogma_service::python_effects::plans(42).unwrap().to_vec()), online],
                13320 => vec![(40, Passive, crate::dogma_service::python_effects::plans(40).unwrap().to_vec()), online],
                2363 => vec![
                    online,
                    (91, Online, vec![plan(4, weapons, 64, 64)]),
                    (95, Online, vec![plan(4, weapons, 51, 204)]),
                ],
                3887 => vec![online, (536, Online, vec![plan(4, HULL, 48, 202)])],
                3839 => vec![online, (21, Online, vec![plan(2, HULL, 263, 72)])],
                _ => vec![],
            }
        }
        /// (item, type, group, category, location, required skills, instance values)
        pub type Spec = (u64, u32, u32, u32, Option<u64>, Vec<u32>, Vec<(u32, f64)>);
        pub fn facts(spec: &Spec) -> DogmaItemFacts {
            DogmaItemFacts {
                item_id: spec.0,
                type_id: spec.1,
                owner_id: PILOT,
                fitted_location: spec.4,
                group_id: spec.2,
                category_id: spec.3,
                required_skills: spec.5.iter().copied().collect(),
                instance_attributes: spec.6.clone(),
            }
        }
        pub fn base(hull: u32, skills: &[(u32, u8)]) -> Vec<Spec> {
            let mut specs = vec![
                (PILOT, 1, 1, 3, Some(SHIP), vec![], vec![]),
                (SHIP, hull, 27, 6, Some(60_000_004), vec![], vec![]),
            ];
            for (index, &(skill, level)) in skills.iter().enumerate() {
                specs.push((10 + index as u64, skill, 255, 16, Some(PILOT), vec![], vec![(280, f64::from(level))]));
            }
            specs
        }
        /// A fitted module: (item, type, group, required skills, online).
        pub fn module(item: u64, type_id: u32, group: u32, skills: &[u32], online: bool) -> Spec {
            (item, type_id, group, 7, Some(SHIP), skills.to_vec(), vec![(2, if online { 1.0 } else { 0.0 })])
        }
        pub fn environment(item: u64) -> EffectEnvironment {
            EffectEnvironment { item, character: PILOT, ship: Some(SHIP), target: None, other: None }
        }
        /// A world built from scratch: every item, then every started effect.
        pub fn build(specs: &[Spec]) -> Result<DogmaWorld> {
            let mut world = DogmaWorld::with_source(
                specs.iter().map(facts).collect(),
                definitions(),
                DogmaFleetState::Unfleeted,
                BaseSource::Synthetic(source()),
            )?;
            for spec in specs {
                let online = spec.6.iter().any(|v| *v == (2, 1.0));
                for (effect, kind, plans) in effects(spec.1) {
                    if kind == EffectKind::Online && !online {
                        continue;
                    }
                    world.add_effect_of_kind(environment(spec.0), effect, kind, plans.into())?;
                }
            }
            world.validate_effects()?;
            Ok(world)
        }
        /// The change that fits these modules (with their started effects).
        pub fn fit(specs: &[Spec]) -> FittingChange {
            let mut change = FittingChange::default();
            for spec in specs {
                change.add_items.push(facts(spec));
                let online = spec.6.iter().any(|v| *v == (2, 1.0));
                for (effect, kind, plans) in effects(spec.1) {
                    if kind == EffectKind::Passive || online {
                        change.add_effects.push((environment(spec.0), effect, kind, plans.into()));
                    }
                }
            }
            change
        }
        pub fn assert_same(a: &DogmaWorld, b: &DogmaWorld) -> Result<()> {
            assert_eq!(a.items.keys().collect::<Vec<_>>(), b.items.keys().collect::<Vec<_>>());
            assert_eq!(a.passive_effects(), b.passive_effects());
            assert_eq!(a.online_effects(), b.online_effects());
            assert_eq!(*a.modifiers, *b.modifiers);
            assert_eq!(a.expanded, b.expanded);
            for item in a.items.keys() {
                for &attribute in COMPARED {
                    assert_eq!(
                        a.attribute(*item, attribute)?.to_bits(),
                        b.attribute(*item, attribute)?.to_bits(),
                        "item {item} attribute {attribute}"
                    );
                }
            }
            Ok(())
        }
    }
    #[test]
    fn hand_computed_apocalypse_fit_matches_the_shared_dogma_rules() -> Result<()> {
        use fitted::*;
        let skills = [(3300, 5), (3309, 1), (3318, 1)];
        let mut specs = base(642, &skills);
        let laser = module(100, 462, 53, &[3309, 3300], true);
        let sinks: Vec<_> = (0..3).map(|i| module(101 + i, 2363, 205, &[3318], true)).collect();
        specs.push(laser);
        specs.extend(sinks);
        let world = build(&specs)?;
        // Three penalised Heat Sink PostMul 1.07, then Large Energy Turret I +5 %.
        let damage = world.attribute(100, 64)?;
        assert!((damage - 3.718_366).abs() < 1e-5, "{damage}");
        // Three penalised 0.925, then Gunnery V's -10 %.
        let speed = world.attribute(100, 51)?;
        assert!((speed - 5866.330).abs() < 1e-3, "{speed}");
        // Weapon Upgrades I -5 % on modules requiring Gunnery; not on Heat Sinks.
        assert_eq!(world.attribute(100, 50)?, 47.5);
        assert_eq!(world.attribute(101, 50)?, 30.0);
        assert_eq!(world.attribute(SHIP, 49)?, 137.5);
        assert_eq!(world.attribute(SHIP, 15)?, 2503.0);
        assert_eq!(world.attribute(SHIP, 102)?, 7.0);
        Ok(())
    }
    #[test]
    fn hand_computed_hull_values_for_online_modules_and_python_effects() -> Result<()> {
        use fitted::*;
        // Two Co-Processor I on an Apocalypse, no CPU skill: stackable, rounded.
        let mut specs = base(642, &[]);
        specs.push(module(100, 3887, 285, &[], true));
        specs.push(module(101, 3887, 285, &[], true));
        assert_eq!(build(&specs)?.attribute(SHIP, 48)?, 578.17);
        // An offline Co-Processor changes nothing.
        specs[3] = module(101, 3887, 285, &[], false);
        assert_eq!(build(&specs)?.attribute(SHIP, 48)?, 540.35);
        // Raven + Large Shield Extender I.
        let mut raven = base(638, &[]);
        raven.push(module(100, 3839, 38, &[], true));
        assert_eq!(build(&raven)?.attribute(SHIP, 263)?, 9375.0);
        // Six Cruise Missile Launchers use every launcher hardpoint, fitted or not online.
        let mut launchers = base(638, &[]);
        for i in 0..6 {
            launchers.push(module(100 + i, 13320, 506, &[], i % 2 == 0));
        }
        let world = build(&launchers)?;
        assert_eq!(world.attribute(SHIP, 101)?, 0.0);
        assert_eq!(world.attribute(SHIP, 49)?, 180.0);
        Ok(())
    }
    #[test]
    fn a_world_derived_for_a_fitting_change_equals_one_built_afresh() -> Result<()> {
        use fitted::*;
        let skills = [(3300, 5), (3309, 1), (3318, 1)];
        let empty = base(642, &skills);
        let modules = vec![
            module(100, 462, 53, &[3309, 3300], true),
            module(101, 2363, 205, &[3318], true),
            module(102, 2363, 205, &[3318], false),
            module(103, 3887, 285, &[], true),
        ];
        let unfitted = build(&empty)?;
        // Read every value first, so the derivation must invalidate what it changes.
        for item in [PILOT, SHIP, 10, 11, 12] {
            for &attribute in COMPARED {
                unfitted.attribute(item, attribute)?;
            }
        }
        let all: Vec<_> = empty.iter().cloned().chain(modules.iter().cloned()).collect();
        let fitted = unfitted.with_fitting(&fit(&modules))?;
        assert_same(&fitted, &build(&all)?)?;
        // Online the second Heat Sink: its online effects start, its isOnline changes.
        let online = FittingChange {
            add_effects: effects(2363)
                .into_iter()
                .filter(|e| e.1 == EffectKind::Online)
                .map(|(effect, kind, plans)| (environment(102), effect, kind, plans.into()))
                .collect(),
            instance_values: vec![(102, vec![(2, 1.0)])],
            ..FittingChange::default()
        };
        let onlined = fitted.with_fitting(&online)?;
        let mut all_online = all.clone();
        all_online[7] = module(102, 2363, 205, &[3318], true);
        assert_same(&onlined, &build(&all_online)?)?;
        // Offline it again, and unfit the laser: back to the first fit without it.
        let back = onlined.with_fitting(&FittingChange {
            remove_effects: vec![(102, 16), (102, 91), (102, 95)],
            remove_items: vec![100],
            instance_values: vec![(102, vec![(2, 0.0)])],
            ..FittingChange::default()
        })?;
        let without_laser: Vec<_> = all.iter().filter(|s| s.0 != 100).cloned().collect();
        assert_same(&back, &build(&without_laser)?)?;
        // Everything out again equals the empty hull, and the kept worlds are unchanged.
        let emptied = back.with_fitting(&FittingChange {
            remove_items: vec![101, 102, 103],
            ..FittingChange::default()
        })?;
        assert_same(&emptied, &unfitted)?;
        assert_same(&fitted, &build(&all)?)?;
        // Refusals: an unknown item or effect, a duplicate item or effect.
        assert!(fitted.with_fitting(&FittingChange { remove_items: vec![999], ..FittingChange::default() }).is_err());
        assert!(fitted.with_fitting(&FittingChange { remove_effects: vec![(102, 16)], ..FittingChange::default() }).is_err());
        assert!(fitted.with_fitting(&fit(&modules[..1])).is_err());
        Ok(())
    }
    /// Explicit opt-in synthetic benchmark; neither client data nor SQL is used.
    #[test]
    #[ignore = "opt-in synthetic 424-item production-world scale and equality probe"]
    fn shared_world_scale_and_equality_probe() -> Result<()> {
        use std::{hint::black_box, time::Instant};
        const ATTRS: u32 = 1625;
        const ITEMS: u64 = 424;
        let defaults: BTreeMap<_, _> = (1..=ATTRS).map(|id| (id, Some(id as f64 / 16.0))).collect();
        let rows = (1..=4u32)
            .flat_map(|ty| (0..10u32).map(move |n| (ty, 20 + n * 73, ty as f64 + n as f64 / 8.0)))
            .collect::<Vec<_>>();
        let source = Arc::new(SyntheticSource {
            defaults: defaults.clone(),
            rows: rows.clone(),
            types: [1, 2, 3, 4].into_iter().collect(),
        });
        let definitions: BTreeMap<_, _> = (1..=ATTRS)
            .map(|id| {
                (
                    id,
                    DogmaAttributeFacts {
                        stackable: true,
                        high_is_good: true,
                        category: None,
                        max_attribute: None,
                    },
                )
            })
            .collect();
        let items = (0..ITEMS)
            .map(|i| DogmaItemFacts {
                item_id: i + 1,
                type_id: (i % 4 + 1) as u32,
                owner_id: 1,
                fitted_location: None,
                group_id: 1,
                category_id: 16,
                required_skills: BTreeSet::new(),
                instance_attributes: vec![(276, i as f64 + 0.25), (280, (i % 6) as f64)],
            })
            .collect::<Vec<_>>();
        let start = Instant::now();
        let mut old = Vec::with_capacity(items.len());
        let full_defaults: BTreeMap<_, _> = defaults
            .iter()
            .filter_map(|(id, value)| value.map(|v| (*id, v)))
            .collect();
        for item in &items {
            let mut values = full_defaults.clone();
            for &(ty, id, value) in &rows {
                if ty == item.type_id {
                    values.insert(id, value);
                }
            }
            for &(id, value) in &item.instance_attributes {
                values.insert(id, value);
            }
            old.push(values);
        }
        let old_time = start.elapsed();
        let start = Instant::now();
        let world = DogmaWorld::with_source(
            items,
            definitions,
            DogmaFleetState::Unfleeted,
            BaseSource::Synthetic(source.clone()),
        )?;
        let new_time = start.elapsed();
        let bytes: usize = world
            .items
            .values()
            .map(|item| item.instance_attributes.capacity() * std::mem::size_of::<(u32, f64)>())
            .sum();
        assert_eq!(
            bytes,
            ITEMS as usize * 2 * std::mem::size_of::<(u32, f64)>()
        );
        assert_eq!(Arc::strong_count(&source), 2);
        let start = Instant::now();
        for id in 1..=ITEMS {
            for attribute in 1..=ATTRS {
                let previous = evaluate_resolved_attribute(
                    attribute,
                    old[(id - 1) as usize][&attribute],
                    AttributePolicy {
                        stackable: true,
                        high_is_good: true,
                        category: None,
                        maximum: None,
                    },
                    &[],
                )?;
                assert_eq!(
                    world.attribute(id, attribute)?.to_bits(),
                    previous.to_bits(),
                    "item {id} attribute {attribute}"
                );
            }
        }
        let compare_time = start.elapsed();
        black_box(&old);
        println!(
            "shared_world_scale items={ITEMS} attributes={ATTRS} compared={} old_materialized_entries={} instance_override_bytes={bytes} old_map_build_us={} shared_world_build_us={} compare_ms={}",
            ITEMS * u64::from(ATTRS),
            old.iter().map(BTreeMap::len).sum::<usize>(),
            old_time.as_micros(),
            new_time.as_micros(),
            compare_time.as_millis()
        );
        Ok(())
    }
    impl DogmaWorld {
        /// A small evaluated world (a pilot in an Apocalypse) for tests that need
        /// one to hold, not to read.
        pub(crate) fn empty_for_tests() -> Self {
            fitted::build(&fitted::base(642, &[])).expect("synthetic world")
        }
    }
}

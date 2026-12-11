//! Checked preparation of the passive effects that the target starts locally.
use super::{
    DogmaExpressions, ModifierPlan, compile_modifier_plan, compile_modifier_plan_for_type,
    compile_removal_plan, compile_removal_plan_for_type,
};
use crate::{
    bulk_service::BulkBaseline, dogma_static::DogmaStaticCatalog,
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, PoisonError, RwLock},
};
const EFFECTS: u64 = 800_005;
#[derive(Clone)]
struct Row {
    id: u32,
    chance: Option<u32>,
    duration: Option<u32>,
    activation: ActivationPolicy,
}
/// The columns of an effect row (dgmEffects, cache 800005) that say how a pilot
/// runs it: its category, FX guid, whether it is offensive or assistance, the
/// attributes holding its cycle time, capacitor need, range, falloff and tracking,
/// and its repeat, warp and chance flags. Every effect row has them; only
/// activatable effects (categories 1 and 2) use them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ActivationPolicy {
    pub category: i16,
    pub guid: Option<Box<[u8]>>,
    pub offensive: bool,
    pub assistance: bool,
    pub duration: Option<u32>,
    pub tracking: Option<u32>,
    pub discharge: Option<u32>,
    pub range: Option<u32>,
    pub falloff: Option<u32>,
    pub disallow_auto_repeat: bool,
    pub warp_safe: bool,
    pub range_chance: bool,
    pub electronic_chance: bool,
    pub propulsion_chance: bool,
}
pub struct DogmaEffectPolicyCatalog {
    baseline: Arc<BulkBaseline>,
    rows: Box<[Row]>,
    /// Each type's passive effects once compiled. They depend only on the
    /// immutable catalogs bound to this baseline, so a type compiles once per
    /// process instead of on every dogma world build. Failures are not kept.
    compiled: RwLock<HashMap<u32, Arc<[CompiledEffect]>>>,
    /// Each (effect, type) activation program once compiled, or why it cannot be
    /// run (`activation.rs`); both are static facts of the catalogs.
    pub(super) activations: RwLock<HashMap<(u32, u32), super::activation::Compiled>>,
}
/// Whether an effect runs while its item is fitted (passive, category 0, and the
/// Python-overridden fitted effects) or only while its module is online (effect 16
/// and every category-4 effect of the type, 00260:437-447).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EffectKind {
    Passive,
    Online,
    /// An activated module's modifiers while it cycles: only in a
    /// combat profile's world, never stored.
    Active,
}
#[derive(Clone, Debug)]
pub struct CompiledEffect {
    pub effect_id: u32,
    pub kind: EffectKind,
    pub plans: Vec<ModifierPlan>,
    /// A chance-based effect (its `fittingUsageChanceAttributeID`, which the type
    /// carries): it runs only where the item's own rules started it. Target
    /// clientDogma starts a booster's only when the server reports it active
    /// (00260.py:584-587, 00612.py:905-917).
    pub chance_attribute: Option<u32>,
}
/// An integer or boolean column (I1, I2, I4, BOOL or UI1: dbtypes 16, 2, 3, 11, 17).
const INTEGER_COLUMNS: [i64; 5] = [16, 2, 3, 11, 17];
/// A string column (STR 129 or WSTR 130).
const TEXT_COLUMNS: [i64; 2] = [129, 130];
fn flag(value: NormalizedCell<'_>) -> Result<bool> {
    match value {
        NormalizedCell::Null | NormalizedCell::Integer(0) => Ok(false),
        NormalizedCell::Integer(1) => Ok(true),
        _ => bail!("invalid dogma effect flag"),
    }
}
fn optional_text(value: NormalizedCell<'_>) -> Result<Option<Box<[u8]>>> {
    match value {
        NormalizedCell::Null => Ok(None),
        NormalizedCell::Text(v) if v.is_empty() => Ok(None),
        NormalizedCell::Text(v) if v.len() <= 128 && v.iter().all(|b| b.is_ascii_graphic()) => Ok(Some(v.into())),
        _ => bail!("invalid dogma effect text"),
    }
}
fn optional_id(value: NormalizedCell<'_>) -> Result<Option<u32>> {
    match value {
        NormalizedCell::Null | NormalizedCell::Integer(0) => Ok(None),
        NormalizedCell::Integer(v) if (1..=i64::from(i32::MAX)).contains(&v) => Ok(Some(v as u32)),
        _ => bail!("invalid dogma effect policy identity"),
    }
}
impl DogmaEffectPolicyCatalog {
    pub fn prepare(baseline: Arc<BulkBaseline>) -> Result<Self> {
        let proof = baseline.proof()?;
        let receipt = proof
            .source_receipts()
            .find(|r| r.id == EFFECTS)
            .context("verified effect source missing")?;
        ensure!(
            receipt.rows > 0 && receipt.rows <= 100_000,
            "effect policy row budget"
        );
        let source = proof.load_verified_source(EFFECTS, 128 * 1024 * 1024)?;
        ensure!(
            source.source().bulk_id == EFFECTS && source.source().rows as u64 == receipt.rows,
            "effect policy receipt mismatch"
        );
        let wanted: [(&str, &[i64]); 16] = [
            ("effectID", &[3]),
            ("fittingUsageChanceAttributeID", &[3]),
            ("durationAttributeID", &[2]),
            ("effectCategory", &[2]),
            ("guid", &TEXT_COLUMNS),
            ("isOffensive", &INTEGER_COLUMNS),
            ("isAssistance", &INTEGER_COLUMNS),
            ("trackingSpeedAttributeID", &INTEGER_COLUMNS),
            ("dischargeAttributeID", &INTEGER_COLUMNS),
            ("rangeAttributeID", &INTEGER_COLUMNS),
            ("falloffAttributeID", &INTEGER_COLUMNS),
            ("disallowAutoRepeat", &INTEGER_COLUMNS),
            ("isWarpSafe", &INTEGER_COLUMNS),
            ("rangeChance", &INTEGER_COLUMNS),
            ("electronicChance", &INTEGER_COLUMNS),
            ("propulsionChance", &INTEGER_COLUMNS),
        ];
        let indices = wanted
            .map(|(name, kinds)| {
                let mut cols = source
                    .columns()
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.name == name);
                let (index, column) = cols.next().context("effect policy column missing")?;
                ensure!(
                    cols.next().is_none() && kinds.contains(&column.db_type),
                    "effect policy descriptor mismatch"
                );
                Ok(index)
            })
            .into_iter()
            .collect::<Result<Vec<usize>>>()?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(source.source().rows)?;
        for row in source.normalized_rows()? {
            let row = row?;
            let cell = |i: usize| row.cells[indices[i]];
            let duration = optional_id(cell(2))?;
            let category = match cell(3) {
                NormalizedCell::Integer(v) => i16::try_from(v).context("effect category out of range")?,
                _ => bail!("effect category missing"),
            };
            rows.push(Row {
                id: optional_id(cell(0))?.context("effect ID missing")?,
                chance: optional_id(cell(1))?,
                duration,
                activation: ActivationPolicy {
                    category,
                    guid: optional_text(cell(4))?,
                    offensive: flag(cell(5))?,
                    assistance: flag(cell(6))?,
                    duration,
                    tracking: optional_id(cell(7))?,
                    discharge: optional_id(cell(8))?,
                    range: optional_id(cell(9))?,
                    falloff: optional_id(cell(10))?,
                    disallow_auto_repeat: flag(cell(11))?,
                    warp_safe: flag(cell(12))?,
                    range_chance: flag(cell(13))?,
                    electronic_chance: flag(cell(14))?,
                    propulsion_chance: flag(cell(15))?,
                },
            });
        }
        rows.sort_unstable_by_key(|r| r.id);
        ensure!(
            rows.windows(2).all(|w| w[0].id < w[1].id),
            "duplicate effect policy"
        );
        Ok(Self {
            baseline,
            rows: rows.into_boxed_slice(),
            compiled: RwLock::new(HashMap::new()),
            activations: RwLock::new(HashMap::new()),
        })
    }
    pub fn matches_baseline(&self, baseline: &Arc<BulkBaseline>) -> bool {
        Arc::ptr_eq(&self.baseline, baseline)
    }
    /// How a pilot runs `effect` (its dgmEffects row), if the effect exists.
    pub(crate) fn activation_policy(&self, effect: u32) -> Option<&ActivationPolicy> {
        let i = self.rows.binary_search_by_key(&effect, |r| r.id).ok()?;
        Some(&self.rows[i].activation)
    }
    /// Compile all target passive effects of one real item type. Unsupported
    /// system/Python/chance effects fail; type association alone does not start
    /// any effect or establish an activation time.
    pub fn compile_type(
        &self,
        types: &Arc<InventoryTypeCatalog>,
        dogma: &DogmaStaticCatalog,
        expressions: &DogmaExpressions,
        type_id: u32,
    ) -> Result<Arc<[CompiledEffect]>> {
        let compiled = self.compiled(types, dogma, expressions, type_id)?;
        ensure!(
            compiled.iter().all(|effect| effect.chance_attribute.is_none()),
            "chance-based effect unsupported"
        );
        Ok(compiled)
    }
    /// A consumed booster's effects: every effect without a chance, and of the
    /// chance-based ones exactly those its consumption rolled (`rolled`).
    pub fn compile_booster(
        &self,
        types: &Arc<InventoryTypeCatalog>,
        dogma: &DogmaStaticCatalog,
        expressions: &DogmaExpressions,
        type_id: u32,
        rolled: &[u32],
    ) -> Result<Arc<[CompiledEffect]>> {
        let compiled = self.compiled(types, dogma, expressions, type_id)?;
        ensure!(
            rolled.iter().all(|effect| compiled
                .iter()
                .any(|e| e.effect_id == *effect && e.chance_attribute.is_some())),
            "rolled booster effect is not one of its side effects"
        );
        Ok(compiled
            .iter()
            .filter(|e| e.chance_attribute.is_none() || rolled.contains(&e.effect_id))
            .cloned()
            .collect())
    }
    /// The type's chance-based effects with the attribute holding each chance.
    pub fn chance_effects(
        &self,
        types: &Arc<InventoryTypeCatalog>,
        dogma: &DogmaStaticCatalog,
        expressions: &DogmaExpressions,
        type_id: u32,
    ) -> Result<Vec<(u32, u32)>> {
        Ok(self
            .compiled(types, dogma, expressions, type_id)?
            .iter()
            .filter_map(|e| e.chance_attribute.map(|attribute| (e.effect_id, attribute)))
            .collect())
    }
    fn compiled(
        &self,
        types: &Arc<InventoryTypeCatalog>,
        dogma: &DogmaStaticCatalog,
        expressions: &DogmaExpressions,
        type_id: u32,
    ) -> Result<Arc<[CompiledEffect]>> {
        ensure!(
            dogma.matches_catalogs(&self.baseline, types)
                && expressions.matches_baseline(&self.baseline),
            "dogma publication mismatch"
        );
        if let Some(found) = self
            .compiled
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&type_id)
        {
            return Ok(Arc::clone(found));
        }
        let compiled: Arc<[CompiledEffect]> =
            self.compile_uncached(dogma, expressions, type_id)?.into();
        Ok(Arc::clone(
            self.compiled
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(type_id)
                .or_insert(compiled),
        ))
    }
    fn compile_uncached(
        &self,
        dogma: &DogmaStaticCatalog,
        expressions: &DogmaExpressions,
        type_id: u32,
    ) -> Result<Vec<CompiledEffect>> {
        let mut result = Vec::new();
        let mut seen = BTreeSet::new();
        for link in dogma.effects_for_type(type_id)? {
            let effect = dogma
                .effect(link.effect_id)
                .context("unknown type effect")?;
            let category = effect.category.context("effect category unknown")?;
            if effect.id == EFFECT_ONLINE {
                ensure!(seen.insert(effect.id), "duplicate online effect");
                result.push(CompiledEffect {
                    effect_id: effect.id,
                    kind: EffectKind::Online,
                    plans: online_plans(expressions, effect.pre_expression, effect.post_expression)?,
                    chance_attribute: None,
                });
                continue;
            }
            let kind = match category {
                DGM_EFF_PASSIVE | DGM_EFF_SYSTEM => EffectKind::Passive,
                DGM_EFF_ONLINE => EffectKind::Online,
                // Activated, targeted, area and overload effects run only when a
                // pilot starts them, which is not part of fitting.
                _ => continue,
            };
            // Exact target 00110 unwanted list, not a fallback for unknown effects.
            if [11, 12, 13, 132].contains(&effect.id) {
                continue;
            }
            ensure!(seen.insert(effect.id), "duplicate passive effect");
            ensure!(category != DGM_EFF_SYSTEM, "system effect evaluation unsupported");
            ensure!(result.len() < 1024, "passive effect count budget");
            if let Some(plans) = super::python_effects::plans(effect.id) {
                result.push(CompiledEffect {
                    effect_id: effect.id,
                    kind,
                    plans: plans.to_vec(),
                    chance_attribute: None,
                });
                continue;
            }
            let policy = self
                .rows
                .binary_search_by_key(&effect.id, |r| r.id)
                .ok()
                .map(|i| &self.rows[i])
                .context("effect policy missing")?;
            ensure!(
                policy.duration.is_none(),
                "duration-bearing passive effect unsupported"
            );
            // Chance-based only when the type carries the chance attribute
            // (00260.py:585: `TypeHasAttribute(typeID, chanceAttributeID)`).
            let chance_attribute = match policy.chance {
                Some(attribute) if dogma.type_override(type_id, attribute)?.is_some() => {
                    Some(attribute)
                }
                _ => None,
            };
            let expression = effect
                .pre_expression
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0)
                .context("passive effect expression missing")?;
            let plans = compile_modifier_plan_for_type(expressions, expression, type_id)?;
            let stop = effect
                .post_expression
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0)
                .context("passive removal expression missing")?;
            let removal = compile_removal_plan_for_type(expressions, stop, type_id)?;
            let mut expected = plans.clone();
            let mut actual = removal;
            expected.sort_unstable();
            actual.sort_unstable();
            ensure!(expected == actual, "passive add/remove effects disagree");
            result.push(CompiledEffect {
                effect_id: effect.id,
                kind,
                plans,
                chance_attribute,
            });
        }
        Ok(result)
    }
}

/// Target `const.dgmEffPassive`, `dgmEffOnline` and `dgmEffSystem` (dgmEffects
/// effectCategory 0, 4 and 7).
const DGM_EFF_PASSIVE: i16 = 0;
const DGM_EFF_ONLINE: i16 = 4;
const DGM_EFF_SYSTEM: i16 = 7;
/// Target `const.effectOnline` (01750:1817): its pre-expression 633 is `SkillCheck(...) AND
/// If(cpu fits) Then (If(power fits) Then (isOnline := 1; COMBINE 178) OR
/// UserError(NotEnoughPower)) OR UserError(NotEnoughCpu)` and its post-expression
/// 400 is `COMBINE 180; isOnline := 0` (expressions 633, 387, 386, 385, 399, 400).
/// The checks are the online rules (`fitting::rules`); the modifiers are the two
/// statements of 178, `ship.cpuLoad += self.cpu; ship.powerLoad += self.power`,
/// removed by 180. `isOnline` is the module's instance value.
pub(crate) const EFFECT_ONLINE: u32 = 16;
const ONLINE_PRE_EXPRESSION: i32 = 633;
const ONLINE_POST_EXPRESSION: i32 = 400;
const ONLINE_ADD_STATEMENTS: u32 = 178;
const ONLINE_REMOVE_STATEMENTS: u32 = 180;
fn online_plans(
    expressions: &DogmaExpressions,
    pre: Option<i32>,
    post: Option<i32>,
) -> Result<Vec<ModifierPlan>> {
    ensure!(
        pre == Some(ONLINE_PRE_EXPRESSION) && post == Some(ONLINE_POST_EXPRESSION),
        "online effect expressions changed"
    );
    let plans = compile_modifier_plan(expressions, ONLINE_ADD_STATEMENTS)?;
    let mut removal = compile_removal_plan(expressions, ONLINE_REMOVE_STATEMENTS)?;
    let mut expected = plans.clone();
    expected.sort_unstable();
    removal.sort_unstable();
    ensure!(expected == removal, "online add/remove modifiers disagree");
    Ok(plans)
}

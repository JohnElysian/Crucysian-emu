//! Pure reconciliation against the same verified catalogs used for cold entry.
use super::{
    DogmaCatalogs, DogmaDependencies, prepare_rookie_charge_specs, prepare_rookie_parked_world,
};
use anyhow::Context as _;
use crucysian_storage::{
    Error,
    dogma::{
        DockedDogmaSnapshot, DogmaAttributeDelta, DogmaBoardingPlan, DogmaItemChange,
        DogmaTransitionEvaluator, DogmaTransitionPlan,
    },
};
use std::{collections::BTreeSet, sync::Arc};

pub struct CatalogEvaluator(
    pub Arc<DogmaDependencies>,
    pub Arc<crate::type_requirements::TypeRequirements>,
);
impl DogmaTransitionEvaluator for CatalogEvaluator {
    fn validate_implant_install(
        &self,
        snapshot: &DockedDogmaSnapshot,
        type_id: u32,
    ) -> crucysian_storage::Result<()> {
        let kind = self
            .0
            .catalogs.types
            .classify(u64::from(type_id))
            .map_err(|_| Error::Invalid("unknown implant type"))?;
        if kind.category_id != super::IMPLANT_CATEGORY || kind.group_id == super::BOOSTER_GROUP {
            return Err(Error::Invalid("item is not an implant"));
        }
        let slot = self
            .0
            .catalogs.dogma
            .type_override(type_id, super::IMPLANTNESS_ATTRIBUTE)
            .map_err(|_| Error::Invalid("invalid implant slot"))?
            .ok_or(Error::Invalid("implant slot missing"))?;
        if !slot.is_finite() || slot.fract() != 0.0 || !(1.0..=10.0).contains(&slot) {
            return Err(Error::Invalid("invalid implant slot"));
        }
        for item in snapshot
            .character_items
            .iter()
            .filter(|item| item.flag_id == 89)
        {
            let existing = u32::try_from(item.item.type_id)
                .map_err(|_| Error::Invalid("invalid implant type"))?;
            if self
                .0
                .catalogs.dogma
                .type_override(existing, super::IMPLANTNESS_ATTRIBUTE)
                .map_err(|_| Error::Invalid("invalid installed implant"))?
                == Some(slot)
            {
                return Err(Error::Conflict("implant slot already occupied"));
            }
        }
        let requirements = self
            .1
            .direct(type_id)
            .map_err(|e| Error::Integrity(format!("invalid implant requirements: {e:#}")))?;
        let missing: Vec<u32> = requirements
            .iter()
            .filter(|(skill, level)| {
                !snapshot
                    .skills
                    .skills
                    .iter()
                    .any(|known| known.type_id == *skill && known.level >= *level)
            })
            .map(|(skill, _)| *skill)
            .collect();
        if !missing.is_empty() {
            // Types carry at most requiredSkill1..3.
            let mut skills = [0; 3];
            let count = missing.len().min(skills.len());
            skills[..count].copy_from_slice(&missing[..count]);
            return Err(Error::MissingSkills {
                item: type_id,
                skills,
                count: count as u8,
            });
        }
        Ok(())
    }
    fn effective_training_attributes(
        &self,
        snapshot: &DockedDogmaSnapshot,
    ) -> crucysian_storage::Result<crucysian_domain::skills::TrainingAttributes> {
        let d = &self.0;
        let catalogs = DogmaCatalogs {
            baseline: &d.baseline,
            types: &d.catalogs.types,
            character_types: &d.character_types,
            dogma: &d.catalogs.dogma,
            metadata: &d.catalogs.metadata,
            effects: &d.catalogs.effects,
            expressions: &d.catalogs.expressions,
        };
        let world = d
            .worlds
            .training(snapshot, catalogs)
            .map_err(|e| Error::Integrity(format!("training world evaluation failed: {e:#}")))?;
        let mut values = [0.0; 5];
        for (offset, value) in values.iter_mut().enumerate() {
            *value = world
                .attribute(snapshot.profile.character_id, 164 + offset as u32)
                .map_err(|e| {
                    Error::Integrity(format!("training attribute evaluation failed: {e:#}"))
                })?;
        }
        crucysian_domain::skills::TrainingAttributes::new(values)
            .map_err(|_| Error::Invalid("invalid effective training attributes"))
    }
    fn prepare_booster(
        &self,
        snapshot: &DockedDogmaSnapshot,
        item_id: u64,
        type_id: u32,
    ) -> crucysian_storage::Result<crucysian_storage::skills::BoosterPlan> {
        self.prepare_booster_checked(snapshot, item_id, type_id)
            .map_err(|e| Error::Integrity(format!("booster evaluation failed: {e:#}")))
    }
    fn evaluate(
        &self,
        before: &DockedDogmaSnapshot,
        after: &DockedDogmaSnapshot,
    ) -> crucysian_storage::Result<DogmaTransitionPlan> {
        self.evaluate_checked(before, after)
            .map_err(|e| Error::Integrity(format!("dogma transition evaluation failed: {e:#}")))
    }
    fn evaluate_boarding(
        &self,
        before: &DockedDogmaSnapshot,
        after: &DockedDogmaSnapshot,
    ) -> crucysian_storage::Result<DogmaBoardingPlan> {
        self.evaluate_boarding_checked(before, after, true)
            .map(|(plan, _)| plan)
            .map_err(|e| Error::Integrity(format!("dogma boarding evaluation failed: {e:#}")))
    }
    fn evaluate_ship_loss(&self, before: &DockedDogmaSnapshot, after: &DockedDogmaSnapshot) -> crucysian_storage::Result<DogmaBoardingPlan> {
        self.evaluate_boarding_checked(before, after, false)
            .map(|(plan, _)| plan)
            .map_err(|e| Error::Integrity(format!("dogma loss evaluation failed: {e:#}")))
    }
}
impl CatalogEvaluator {
    /// Evaluate the candidate booster inside the pilot's current world (no side
    /// effect started), so skills that lengthen its duration or lower its side
    /// effect chances apply exactly as they will once it is active.
    fn prepare_booster_checked(
        &self,
        snapshot: &DockedDogmaSnapshot,
        item_id: u64,
        type_id: u32,
    ) -> anyhow::Result<crucysian_storage::skills::BoosterPlan> {
        let d = &self.0;
        let kind = d.catalogs.types.classify(u64::from(type_id))?;
        anyhow::ensure!(
            kind.category_id == super::IMPLANT_CATEGORY && kind.group_id == super::BOOSTER_GROUP,
            "item is not a booster"
        );
        let slot = d
            .catalogs.dogma
            .type_override(type_id, super::BOOSTERNESS_ATTRIBUTE)?
            .context("booster slot missing")?;
        anyhow::ensure!(
            slot.is_finite() && slot.fract() == 0.0 && (1.0..=255.0).contains(&slot),
            "invalid booster slot"
        );
        let requirements_met = self.1.direct(type_id)?.iter().all(|(skill, level)| {
            snapshot
                .skills
                .skills
                .iter()
                .any(|known| known.type_id == *skill && known.level >= *level)
        });
        let max_age_hours = d
            .catalogs.dogma
            .type_override(type_id, super::BOOSTER_MAX_AGE_ATTRIBUTE)?
            .filter(|hours| *hours > 0.0);
        // A taken slot refuses the consumption (OnlyOneBoosterActive) before its
        // duration or side effects matter, and a world cannot hold two boosters in
        // one slot: nothing more is evaluated.
        if snapshot.boosters.iter().any(|b| b.slot == slot as u32) {
            return Ok(crucysian_storage::skills::BoosterPlan {
                slot: slot as u32,
                duration_millis: 0.0,
                max_age_hours,
                side_effects: Vec::new(),
                requirements_met,
            });
        }
        let character = snapshot.profile.character_id;
        let mut provisional = snapshot.clone();
        let at = provisional
            .character_items
            .binary_search_by_key(&item_id, |row| row.item.id)
            .err()
            .context("booster already worn")?;
        provisional.character_items.insert(
            at,
            crucysian_storage::inventory::InventoryItem {
                item: crucysian_storage::Item {
                    id: item_id,
                    type_id: u64::from(type_id),
                    owner_id: character,
                    location_id: character,
                    quantity: 1,
                },
                flag_id: crucysian_storage::skills::FLAG_BOOSTER,
                encoded_singleton: 1,
            },
        );
        let at = provisional
            .boosters
            .binary_search_by_key(&item_id, |b| b.item_id)
            .err()
            .context("booster already active")?;
        provisional.boosters.insert(
            at,
            crucysian_storage::skills::ActiveBooster {
                item_id,
                type_id,
                slot: slot as u32,
                expiry_filetime: 1,
                side_effects: Vec::new(),
            },
        );
        let catalogs = DogmaCatalogs {
            baseline: &d.baseline,
            types: &d.catalogs.types,
            character_types: &d.character_types,
            dogma: &d.catalogs.dogma,
            metadata: &d.catalogs.metadata,
            effects: &d.catalogs.effects,
            expressions: &d.catalogs.expressions,
        };
        // The training world: it does not insist the pilot's training attributes
        // are already the ones this booster would give. A rehearsal of this
        // consumption has usually built it already.
        let world = d.worlds.provisional(&provisional, catalogs)?;
        let duration_millis = world.attribute(item_id, super::BOOSTER_DURATION_ATTRIBUTE)?;
        let side_effects = d
            .catalogs.effects
            .chance_effects(&d.catalogs.types, &d.catalogs.dogma, &d.catalogs.expressions, type_id)?
            .into_iter()
            .map(|(effect, attribute)| {
                // A chance outside 0 to 1 means certain or never (our reading).
                Ok((effect, world.attribute(item_id, attribute)?.clamp(0.0, 1.0)))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(crucysian_storage::skills::BoosterPlan {
            slot: slot as u32,
            duration_millis,
            max_age_hours,
            side_effects,
            requirements_met,
        })
    }
    pub(super) fn evaluate_boarding_checked(
        &self,
        before: &DockedDogmaSnapshot,
        after: &DockedDogmaSnapshot,
        park_old_hull: bool,
    ) -> anyhow::Result<(DogmaBoardingPlan, Arc<super::DogmaWorld>)> {
        anyhow::ensure!(
            before.profile.account_id == after.profile.account_id
                && before.profile.character_id == after.profile.character_id
                && (!park_old_hull || before.profile.station_id == after.profile.station_id)
                && before.profile.ship_item_id != after.profile.ship_item_id
                && before.profile.catalog_generation == after.profile.catalog_generation
                && before.profile.catalog_manifest_sha256 == after.profile.catalog_manifest_sha256
                && before.skills.skills == after.skills.skills,
            "boarding facts changed"
        );
        let d = &self.0;
        let catalogs = || DogmaCatalogs {
            baseline: &d.baseline,
            types: &d.catalogs.types,
            character_types: &d.character_types,
            dogma: &d.catalogs.dogma,
            metadata: &d.catalogs.metadata,
            effects: &d.catalogs.effects,
            expressions: &d.catalogs.expressions,
        };
        // The pilot's world cache serves the current hull's world and keeps the new one.
        let current = d.worlds.embarked(before, catalogs())?;
        let parked_charges = if park_old_hull {
            let parked = prepare_rookie_parked_world(before, catalogs())?;
            prepare_rookie_charge_specs(before, &d.catalogs.dogma, &d.catalogs.metadata, &parked)?
        } else {
            Vec::new()
        };
        let embarked = d.worlds.embarked(after, catalogs())?;
        let embarked_passive_effects = embarked.passive_effects();
        let (offline_modules, embarked) = match crate::fitting::plan::reonline_in_flag_order(&d.catalogs, &embarked, after)? {
            Some((offline, world)) => (offline, Arc::new(world)),
            None => (Vec::new(), embarked),
        };
        let embarked_charges = prepare_rookie_charge_specs(after, &d.catalogs.dogma, &d.catalogs.metadata, &embarked)?;
        Ok((DogmaBoardingPlan {
            before_charges: prepare_rookie_charge_specs(before, &d.catalogs.dogma, &d.catalogs.metadata, &current)?,
            before_passive_effects: current.passive_effects(),
            parked_charges,
            embarked_charges,
            embarked_passive_effects,
            offline_modules,
        }, embarked))
    }
    fn evaluate_checked(
        &self,
        before: &DockedDogmaSnapshot,
        after: &DockedDogmaSnapshot,
    ) -> anyhow::Result<DogmaTransitionPlan> {
        anyhow::ensure!(
            before.profile.character_id == after.profile.character_id
                && before.profile.ship_item_id == after.profile.ship_item_id
                && before.profile.context_revision == after.profile.context_revision,
            "dogma transition context changed"
        );
        let d = &self.0;
        let catalogs = || DogmaCatalogs {
            baseline: &d.baseline,
            types: &d.catalogs.types,
            character_types: &d.character_types,
            dogma: &d.catalogs.dogma,
            metadata: &d.catalogs.metadata,
            effects: &d.catalogs.effects,
            expressions: &d.catalogs.expressions,
        };
        // The world before is usually the pilot's cached one; the world after
        // becomes the cached one, ready for the publication that follows.
        let old = d.worlds.embarked(before, catalogs())?;
        let mut new = d.worlds.embarked(after, catalogs())?;
        // A skill or booster change that lowers output offlines what no longer fits
        // (00260:812-895), in the same commit; the deltas carry isOnline 1 -> 0,
        // which stops the client's local effect (00612:134-142).
        let ship = after.profile.ship_item_id;
        let mut offline_modules = Vec::new();
        if crate::fitting::plan::overloaded(&new, ship)? {
            let online = crate::fitting::plan::online_modules(after)?;
            let start = new.with_fitting(&super::FittingChange::default())?;
            let (offline, world) = crate::fitting::plan::offline_overloaded(
                &d.catalogs, start, ship, after.profile.character_id, &online,
            )?;
            offline_modules = offline;
            new = std::sync::Arc::new(world);
        }
        let old_items: BTreeSet<_> = before.character_items.iter().map(|i| i.item.id).collect();
        let new_items: BTreeSet<_> = after.character_items.iter().map(|i| i.item.id).collect();
        // Only worn items leave: a removed implant (89) or an expired booster (88).
        let worn_flag = |item_id: &u64| {
            before
                .character_items
                .iter()
                .find(|item| item.item.id == *item_id && matches!(item.flag_id, 88 | 89))
                .map(|item| item.flag_id)
        };
        for item_id in old_items.difference(&new_items) {
            anyhow::ensure!(worn_flag(item_id).is_some(), "unsupported dogma item removal");
        }
        let mut item_changes: Vec<_> = new_items
            .difference(&old_items)
            .map(|item_id| DogmaItemChange {
                item_id: *item_id,
                previous_flag: None,
            })
            .collect();
        item_changes.extend(
            old_items
                .difference(&new_items)
                .map(|item_id| DogmaItemChange {
                    item_id: *item_id,
                    previous_flag: worn_flag(item_id),
                }),
        );
        for item_id in old_items.intersection(&new_items) {
            let old_flag = before
                .character_items
                .iter()
                .find(|i| i.item.id == *item_id)
                .ok_or_else(|| anyhow::anyhow!("old skill item missing"))?
                .flag_id;
            let new_flag = after
                .character_items
                .iter()
                .find(|i| i.item.id == *item_id)
                .ok_or_else(|| anyhow::anyhow!("new skill item missing"))?
                .flag_id;
            if old_flag != new_flag {
                item_changes.push(DogmaItemChange {
                    item_id: *item_id,
                    previous_flag: Some(old_flag),
                });
            }
        }
        let mut deltas = Vec::new();
        let character = after.profile.character_id;
        for item in std::iter::once(character)
            .chain(std::iter::once(after.profile.ship_item_id))
            .chain(old_items.intersection(&new_items).copied())
            .chain(after.module_states.iter().map(|state| state.module_id))
        {
            let mut attrs: BTreeSet<_> = old
                .affected_attributes(item)
                .into_iter()
                .chain(new.affected_attributes(item))
                .collect();
            if item == character {
                attrs.extend([164, 165, 166, 167, 168]);
            }
            if after.module_states.iter().any(|state| state.module_id == item) {
                attrs.insert(crate::fitting::plan::IS_ONLINE);
            }
            if before
                .skills
                .skills
                .iter()
                .any(|skill| skill.item_id == item)
            {
                attrs.extend([276, 280]);
            }
            for attribute in attrs {
                let old_value = old.attribute(item, attribute)?;
                let new_value = new.attribute(item, attribute)?;
                anyhow::ensure!(
                    old_value.is_finite() && new_value.is_finite(),
                    "non-finite transition attribute"
                );
                if old_value != new_value {
                    deltas.push(DogmaAttributeDelta {
                        item_id: item,
                        attribute_id: attribute,
                        old_value,
                        new_value,
                    });
                }
            }
        }
        Ok(DogmaTransitionPlan {
            charges: prepare_rookie_charge_specs(after, &d.catalogs.dogma, &d.catalogs.metadata, &new)?,
            passive_effects: new.passive_effects(),
            attribute_deltas: deltas,
            item_changes,
            offline_modules,
        })
    }
}

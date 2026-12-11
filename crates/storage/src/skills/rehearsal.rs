//! Rehearse a change to the pilot's dogma world before the writer makes it.
//!
//! Plugging in or removing an implant, consuming a booster and a neural remap each
//! change the pilot's dogma world. Building that world (1-2.5 ms) inside the writer's
//! transaction held every other pilot's write behind it. A rehearsal builds it on
//! the caller's thread, from what a reader sees now, and evaluates the same
//! transition the writer will: the evaluator keeps the worlds and values, the
//! effective training attributes are kept by their inputs. Nothing is written and
//! nothing is decided here. The writer still reads, checks, rolls and evaluates
//! everything in its own transaction, in the same order; a rehearsal that guessed
//! wrong (the pilot changed in between) only leaves it the build it always did.
use super::*;
use crate::{dogma::DockedDogmaSnapshot, inventory::InventoryItem};

/// What the pilot is about to change.
#[derive(Debug, Clone, Copy)]
pub enum RehearsedChange {
    /// Plug in one unit of this implant stack.
    Install(u64),
    /// Remove this installed implant.
    Remove(u64),
    /// Consume one unit of this booster stack, rolling its side effects with these draws.
    Consume(u64, BoosterDraws),
    /// Remap to these base attributes.
    Remap(TrainingAttributes),
    /// Settle the boosters that have expired by the request's time (a pilot coming
    /// back after one ran out offline).
    Expiry,
}

impl Storage {
    /// A settled skill read (`read_settled`) that rehearses a booster expiry before
    /// the writer settles it. A booster that ran out, with the pilot away or in
    /// game, is retired by whichever settled read comes first (selection, a dogma
    /// or skill bind, the wake timer); without the rehearsal the writer built the
    /// world after it itself (1.84 ms of a 3.68 ms job). Costs one indexed EXISTS
    /// when the read goes to the writer for something else.
    #[track_caller]
    pub(crate) fn read_settled_skills<T: Send + 'static>(
        &self,
        request: SkillRequest,
        rules: Arc<SkillRules>,
        body: impl Fn(&Transaction<'_>, Settlement) -> Result<Option<T>> + Send + Sync + 'static,
    ) -> Result<T> {
        let storage = self.clone();
        self.read_settled_then(body, move || {
            // The rehearsal reads the pilot's context itself, as the writer's
            // transition does; any refusal is the writer's to report.
            let request = SkillRequest { expected_context_revision: None, ..request };
            let _ = storage.rehearse_dogma_change(request, rules, RehearsedChange::Expiry);
        })
    }
    /// Prepare the evaluator for `change` (see the module). Best effort: the caller
    /// ignores any refusal, which the writer reports itself.
    pub fn rehearse_dogma_change(
        &self,
        request: SkillRequest,
        rules: Arc<SkillRules>,
        change: RehearsedChange,
    ) -> Result<()> {
        let Some(evaluator) = self.dogma_transition_evaluator()? else {
            return Ok(());
        };
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let now = owned(&tx, request, &rules)?;
            let (account, character) = (id(request.account_id)?, id(request.character_id)?);
            if !crate::dogma::skill_dogma_ready(&tx, character, Some(&evaluator))? {
                return Ok(());
            }
            // Checked first: most settled reads find nothing due.
            if matches!(change, RehearsedChange::Expiry)
                && !boosters::any_due(&tx, character, request.now_filetime)?
            {
                return Ok(());
            }
            // Plugging in and consuming are refused while training; a removal or a
            // remap restarts training, which changes no world input but skill points.
            if active(&tx, character)?.is_some()
                && matches!(change, RehearsedChange::Install(_) | RehearsedChange::Consume(..))
            {
                return Ok(());
            }
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            let mut scoped = request;
            scoped.expected_context_revision = Some(profile.context_revision);
            // The writer's world before: its transition snapshot, taken before settling.
            let skills = snapshot(&tx, character, &rules, request.now_filetime, Some(&evaluator))?;
            let before = crate::dogma::snapshot_with_skills_in_transaction(
                &tx,
                scoped,
                profile.context_revision,
                crate::dogma::MAX_ITEMS,
                skills,
            )?;
            let worn = |item_id: u64, type_id: u64, flag_id: u32| InventoryItem {
                item: crate::Item {
                    id: item_id,
                    type_id,
                    owner_id: request.character_id,
                    location_id: request.character_id,
                    quantity: 1,
                },
                flag_id,
                encoded_singleton: 1,
            };
            let mut after = before.clone();
            match change {
                RehearsedChange::Expiry => {
                    let due: Vec<u64> = boosters::due(&tx, character, request.now_filetime)?
                        .into_iter()
                        .map(|(item, _)| item)
                        .collect();
                    after.character_items.retain(|item| !due.contains(&item.item.id));
                    after.boosters.retain(|booster| !due.contains(&booster.item_id));
                }
                RehearsedChange::Remap(attributes) => {
                    if attributes == before.skills.attributes {
                        return Ok(());
                    }
                    after.skills.attributes = attributes;
                }
                RehearsedChange::Install(item_id) => {
                    let Some(type_id) = personal_stack(&tx, &profile, item_id)? else {
                        return Ok(());
                    };
                    if evaluator.validate_implant_install(&before, type_id).is_err() {
                        return Ok(());
                    }
                    wear(&mut after.character_items, worn(item_id, u64::from(type_id), 89))?;
                }
                RehearsedChange::Remove(item_id) => {
                    let before_len = after.character_items.len();
                    after
                        .character_items
                        .retain(|item| !(item.item.id == item_id && item.flag_id == 89));
                    if after.character_items.len() == before_len {
                        return Ok(());
                    }
                }
                RehearsedChange::Consume(item_id, draws) => {
                    let Some(type_id) = personal_stack(&tx, &profile, item_id)? else {
                        return Ok(());
                    };
                    let plan = evaluator.prepare_booster(&before, item_id, type_id)?;
                    if !plan.requirements_met
                        || before.boosters.iter().any(|b| b.slot == plan.slot)
                        || !(plan.duration_millis.is_finite() && plan.duration_millis > 0.0)
                    {
                        return Ok(());
                    }
                    wear(&mut after.character_items, worn(item_id, u64::from(type_id), FLAG_BOOSTER))?;
                    let at = after
                        .boosters
                        .binary_search_by_key(&item_id, |b| b.item_id)
                        .err()
                        .ok_or(Error::Conflict("booster already active"))?;
                    after.boosters.insert(
                        at,
                        ActiveBooster {
                            item_id,
                            type_id,
                            slot: plan.slot,
                            // No world reads the expiry.
                            expiry_filetime: u64::try_from(now).unwrap_or(1),
                            side_effects: draws.rolled(&plan.side_effects)?,
                        },
                    );
                }
            }
            // The writer's world after: the effective attributes its skill snapshot
            // will evaluate (kept under the same key), then the transition itself.
            let base = after.skills.attributes;
            let mut provisional = after.clone();
            provisional.skills.effective_attributes = base;
            let effective = evaluator.effective_training_attributes(&provisional)?;
            keep_effective(character, augmentation_key(&evaluator, base, &after), effective);
            after.skills.effective_attributes = effective;
            evaluator.evaluate(&before, &after)?;
            Ok(())
        })
    }
}

/// A packaged personal stack the writer would take one unit of: in the pilot's
/// station hangar (flag 4) or active ship's cargo (flag 5). Its type, or `None`.
fn personal_stack(
    tx: &Transaction<'_>,
    profile: &characters::CharacterStateSnapshot,
    item_id: u64,
) -> Result<Option<u32>> {
    let row: Option<(i64, i64, u32, i64)> = tx.prepare_cached("SELECT i.type_id,i.location_id,m.flag_id,m.encoded_singleton FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2")?
        .query_row(params![id(item_id)?, id(profile.character_id)?], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?;
    let Some((type_id, location, flag, singleton)) = row else {
        return Ok(None);
    };
    let personal = (profile.is_docked_hangar(location) && flag == 4)
        || (location == id(profile.ship_item_id)? && flag == 5);
    if !personal || singleton != 0 {
        return Ok(None);
    }
    Ok(u32::try_from(type_id).ok())
}
/// Insert a worn item in item order, as the snapshot reads them.
fn wear(items: &mut Vec<InventoryItem>, item: InventoryItem) -> Result<()> {
    let at = items
        .binary_search_by_key(&item.item.id, |row| row.item.id)
        .err()
        .ok_or(Error::Conflict("item already worn"))?;
    items.insert(at, item);
    Ok(())
}
/// The key `effective_attributes_with_base` computes from the database for this
/// pilot as the snapshot describes them.
fn augmentation_key(
    evaluator: &Arc<dyn crate::dogma::DogmaTransitionEvaluator>,
    base: TrainingAttributes,
    snapshot: &DockedDogmaSnapshot,
) -> AugmentationKey {
    let mut worn = Vec::new();
    for item in snapshot
        .character_items
        .iter()
        .filter(|item| matches!(item.flag_id, 88 | 89))
    {
        let row = |effect| (item.item.id as i64, item.item.type_id as i64, i64::from(item.flag_id), effect);
        let effects = snapshot
            .boosters
            .iter()
            .find(|b| b.item_id == item.item.id)
            .map_or(&[][..], |b| b.side_effects.as_slice());
        if effects.is_empty() {
            worn.push(row(None));
        } else {
            worn.extend(effects.iter().map(|effect| row(Some(i64::from(*effect)))));
        }
    }
    AugmentationKey {
        evaluator: Arc::as_ptr(evaluator) as *const () as usize,
        base: base.values().map(f64::to_bits),
        ship_type: snapshot.ship.item.type_id as i64,
        worn,
        skills: snapshot.skills.skills.iter().map(|s| (s.type_id, s.level)).collect(),
    }
}

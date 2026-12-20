//! Timed boosters: consumed from the pilot's station hangar or active ship's cargo,
//! active until their expiry, then retired into terminal custody.
//!
//! Client evidence: the item menu calls `CharUseBooster(itemID, locationID)` on the
//! skill handler (00803.py:429-430, 5340-5345); the character sheet counts down from
//! the booster's `expiryTime` (00607.py:1830-1835); the client's own dogma starts a
//! booster's side effect only when the server reports it active (00612.py:905-917).
//! The refusals are the client's own messages: FailedBoosterConsume ("You cannot
//! consume this booster while a skill is being trained"), OnlyOneBoosterActive (one
//! booster per booster slot) and BoosterPastMaxCharAge.
use super::*;
use crate::inventory::decode_item;
use crucysian_domain::clock::FILETIME_HOUR;

/// invFlags `flagBooster` (01750:57): where an active booster sits in its pilot.
pub const FLAG_BOOSTER: u32 = 88;
/// FILETIME units in a millisecond; `boosterDuration` is in milliseconds.
const FILETIME_MILLISECOND: f64 = 10_000.0;

pub(crate) fn migrate_boosters(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE character_boosters(
           item_id INTEGER PRIMARY KEY REFERENCES items(id),
           character_id INTEGER NOT NULL REFERENCES characters(id),
           type_id INTEGER NOT NULL CHECK(type_id>0),
           slot INTEGER NOT NULL CHECK(slot BETWEEN 1 AND 255),
           consumed_filetime INTEGER NOT NULL CHECK(consumed_filetime>0),
           expiry_filetime INTEGER NOT NULL CHECK(expiry_filetime>consumed_filetime),
           policy_version INTEGER NOT NULL CHECK(policy_version=1));
         CREATE INDEX character_boosters_by_expiry ON character_boosters(character_id,expiry_filetime);
         CREATE TABLE character_booster_side_effects(
           item_id INTEGER NOT NULL REFERENCES character_boosters(item_id),
           effect_id INTEGER NOT NULL CHECK(effect_id>0),
           PRIMARY KEY(item_id,effect_id)) WITHOUT ROWID;
         CREATE TRIGGER character_boosters_no_replace BEFORE INSERT ON character_boosters WHEN EXISTS(SELECT 1 FROM character_boosters WHERE item_id=NEW.item_id) BEGIN SELECT RAISE(ABORT,'booster consumption cannot be replaced'); END;
         CREATE TRIGGER character_boosters_no_update BEFORE UPDATE ON character_boosters BEGIN SELECT RAISE(ABORT,'booster consumption is immutable'); END;
         CREATE TRIGGER character_boosters_no_delete BEFORE DELETE ON character_boosters BEGIN SELECT RAISE(ABORT,'booster consumption is immutable'); END;
         CREATE TRIGGER character_boosters_revision AFTER INSERT ON character_boosters BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
         CREATE TRIGGER booster_side_effects_no_replace BEFORE INSERT ON character_booster_side_effects WHEN EXISTS(SELECT 1 FROM character_booster_side_effects WHERE item_id=NEW.item_id AND effect_id=NEW.effect_id) BEGIN SELECT RAISE(ABORT,'booster side effect cannot be replaced'); END;
         CREATE TRIGGER booster_side_effects_no_update BEFORE UPDATE ON character_booster_side_effects BEGIN SELECT RAISE(ABORT,'booster side effects are immutable'); END;
         CREATE TRIGGER booster_side_effects_no_delete BEFORE DELETE ON character_booster_side_effects BEGIN SELECT RAISE(ABORT,'booster side effects are immutable'); END;",
    )?;
    Ok(())
}

/// Why a booster was not consumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BoosterRefusal {
    /// FailedBoosterConsume: a skill is training.
    #[error("a skill is training")]
    SkillTraining,
    /// BoosterPastMaxCharAge: the pilot is older than the booster allows.
    #[error("pilot past the booster's maximum age")]
    PastMaxAge,
    /// OnlyOneBoosterActive: another booster already fills that slot.
    #[error("booster slot occupied")]
    SlotOccupied { booster: u32, active: u32 },
    /// The pilot lacks a skill the booster type requires.
    #[error("booster skill requirements not met")]
    MissingSkills,
    /// The booster type carries no duration this server can apply.
    #[error("booster duration unknown")]
    UnknownDuration,
}

/// One active booster: what its consumption fixed for its whole life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveBooster {
    pub item_id: u64,
    pub type_id: u32,
    pub slot: u32,
    pub expiry_filetime: u64,
    /// The side effects its consumption rolled, in effect order.
    pub side_effects: Vec<u32>,
}

/// What a booster's consumption fixes, evaluated from the verified catalogs and
/// the pilot's current skills (Biology lengthens the duration, Neurotoxin Recovery
/// lowers each side effect's chance).
#[derive(Debug, Clone, PartialEq)]
pub struct BoosterPlan {
    /// `boosterness` (attribute 1087): one active booster per slot.
    pub slot: u32,
    /// Skill-modified `boosterDuration` (attribute 330), in milliseconds.
    pub duration_millis: f64,
    /// `boosterMaxCharAgeHours` (attribute 1647), when the type limits it.
    pub max_age_hours: Option<f64>,
    /// Each chance-based effect with its skill-modified chance, 0 to 1.
    pub side_effects: Vec<(u32, f64)>,
    /// Whether the pilot has every skill the type directly requires.
    pub requirements_met: bool,
}

/// The pilot's active boosters in item order: consumed and not yet retired.
pub(crate) fn active_boosters(tx: &Transaction<'_>, character: i64) -> Result<Vec<ActiveBooster>> {
    let mut boosters = Vec::new();
    {
        let mut query = tx.prepare_cached(
            "SELECT b.item_id,b.type_id,b.slot,b.expiry_filetime FROM character_boosters b JOIN items i ON i.id=b.item_id JOIN item_metadata m ON m.item_id=i.id WHERE b.character_id=?1 AND i.owner_id=?1 AND i.location_id=?1 AND m.flag_id=88 ORDER BY b.item_id",
        )?;
        let mut rows = query.query([character])?;
        while let Some(row) = rows.next()? {
            boosters.push(ActiveBooster {
                item_id: sql_u64(row, 0)?,
                type_id: row.get(1)?,
                slot: row.get(2)?,
                expiry_filetime: sql_u64(row, 3)?,
                side_effects: Vec::new(),
            });
        }
    }
    for booster in &mut boosters {
        let mut query = tx.prepare_cached(
            "SELECT effect_id FROM character_booster_side_effects WHERE item_id=?1 ORDER BY effect_id",
        )?;
        booster.side_effects = query
            .query_map([id(booster.item_id)?], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
    }
    Ok(boosters)
}

/// The earliest expiry among the pilot's active boosters.
pub(super) fn next_expiry(tx: &Transaction<'_>, character: i64) -> Result<Option<u64>> {
    let next: Option<i64> = tx
        .prepare_cached("SELECT min(b.expiry_filetime) FROM character_boosters b JOIN items i ON i.id=b.item_id JOIN item_metadata m ON m.item_id=i.id WHERE b.character_id=?1 AND i.owner_id=?1 AND i.location_id=?1 AND m.flag_id=88")?
        .query_row([character], |r| r.get(0))?;
    next.map(|v| u64::try_from(v).map_err(|_| Error::Integrity("booster expiry".into())))
        .transpose()
}

/// Active boosters whose expiry has come by `now`, earliest first.
pub(super) fn due(tx: &Transaction<'_>, character: i64, now: u64) -> Result<Vec<(u64, u64)>> {
    let mut query = tx.prepare_cached(
        "SELECT b.item_id,b.expiry_filetime FROM character_boosters b JOIN items i ON i.id=b.item_id JOIN item_metadata m ON m.item_id=i.id WHERE b.character_id=?1 AND b.expiry_filetime<=?2 AND i.owner_id=?1 AND i.location_id=?1 AND m.flag_id=88 ORDER BY b.expiry_filetime,b.item_id",
    )?;
    let rows = query.query_map(params![character, id(now)?], |r| {
        Ok((sql_u64(r, 0)?, sql_u64(r, 1)?))
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Whether any active booster's expiry has come by `now`.
pub(super) fn any_due(tx: &Transaction<'_>, character: i64, now: u64) -> Result<bool> {
    Ok(tx
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM character_boosters b JOIN items i ON i.id=b.item_id JOIN item_metadata m ON m.item_id=i.id WHERE b.character_id=?1 AND b.expiry_filetime<=?2 AND i.owner_id=?1 AND i.location_id=?1 AND m.flag_id=88)",
        )?
        .query_row(params![character, id(now)?], |r| r.get(0))?)
}

/// Retire an expired booster at its expiry, in the same terminal custody as a
/// removed implant. The dogma transition that carries it is the caller's.
pub(super) fn retire(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    item: u64,
    expiry: u64,
) -> Result<()> {
    let profile = crate::character_termination::training_profile(tx, account, character)?;
    crate::inventory_trash::retire_character_augmentation(
        tx,
        &profile,
        item,
        FLAG_BOOSTER,
        expiry,
    )
}

/// A uniform draw in [0, 1) from the operating system's generator.
fn roll() -> Result<f64> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|_| Error::Conflict("booster randomness unavailable"))?;
    Ok((u64::from_le_bytes(bytes) >> 11) as f64 / (1u64 << 53) as f64)
}
/// Draws taken for each side effect a booster can roll, more than any booster has.
const BOOSTER_DRAWS: usize = 8;
/// The uniform draws a consumption rolls its side effects with, the n-th draw for
/// the n-th side effect in effect order. Drawn before the consumption reaches the
/// writer so a rehearsal can build the world those draws will give; the chances
/// they are compared with are still the writer's own. A side effect beyond the last
/// draw is rolled by the writer.
#[derive(Debug, Clone, Copy)]
pub struct BoosterDraws([f64; BOOSTER_DRAWS]);
impl BoosterDraws {
    pub fn draw() -> Result<Self> {
        let mut draws = [0.0; BOOSTER_DRAWS];
        for draw in &mut draws {
            *draw = roll()?;
        }
        Ok(Self(draws))
    }
    /// The side effects these draws start: each one whose draw falls below its chance.
    pub(super) fn rolled(&self, side_effects: &[(u32, f64)]) -> Result<Vec<u32>> {
        let mut started = Vec::new();
        for (index, &(effect, chance)) in side_effects.iter().enumerate() {
            if !(0.0..=1.0).contains(&chance) {
                return Err(Error::Integrity("invalid booster side effect chance".into()));
            }
            let draw = match self.0.get(index) {
                Some(draw) => *draw,
                None => roll()?,
            };
            if draw < chance {
                started.push(effect);
            }
        }
        started.sort_unstable();
        Ok(started)
    }
}

impl Storage {
    /// CharUseBooster: one unit of a booster stack in the pilot's station hangar or
    /// active ship's cargo becomes the pilot's active booster until its expiry. Its
    /// side effects are rolled once, here, and kept for its whole life.
    pub fn consume_booster(
        &self,
        request: SkillRequest,
        expected_revision: u64,
        item_id: u64,
        location_id: u64,
        rules: Arc<SkillRules>,
        draws: BoosterDraws,
    ) -> Result<SkillSnapshot> {
        let evaluator = self.dogma_transition_evaluator()?.ok_or(Error::Conflict(
            "booster consumption requires initialized dogma",
        ))?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = owned(&tx, request, &rules)?;
            mutable(&tx, request, &rules)?;
            let (account, character) = (id(request.account_id)?, id(request.character_id)?);
            revision(&tx, character, expected_revision)?;
            let ready: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_charge_initialization WHERE character_id=?1)")?.query_row([character], |r| r.get(0))?;
            if !ready {
                return Err(Error::Conflict("booster consumption requires initialized dogma"));
            }
            let seed = start_transition(&tx, request, &rules, Some(Arc::clone(&evaluator)))?;
            let changes = tx.total_changes();
            let at = settle(&tx, account, character, &rules, now, Some(&evaluator), request.at_sim_time)?;
            if active(&tx, character)?.is_some() {
                return Err(BoosterRefusal::SkillTraining.into());
            }
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            let dogma = settled_dogma(&tx, request, &rules, &seed, changes, at, &profile, &evaluator)?;
            let (location, flag): (i64, u32) = tx.prepare_cached("SELECT i.location_id,m.flag_id FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2")?.query_row(params![id(item_id)?, character], |r| Ok((r.get(0)?, r.get(1)?))).optional()?.ok_or(Error::NotFound)?;
            if location != id(location_id)? {
                return Err(Error::Conflict("booster moved"));
            }
            if !((profile.is_docked_hangar(location) && flag == 4) || (location == id(profile.ship_item_id)? && flag == 5)) {
                return Err(Error::Invalid("booster must be in personal hangar or active ship cargo"));
            }
            let current = { let mut q = tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id JOIN world_ids w ON w.id=i.id AND w.kind='item' WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3")?; let mut rows = q.query(params![id(item_id)?, character, location])?; decode_item(rows.next()?.ok_or(Error::NotFound)?, request.character_id, location as u64)? };
            if current.encoded_singleton != 0 {
                return Err(Error::Invalid("booster is not a packaged personal item"));
            }
            let type_id = u32::try_from(current.item.type_id).map_err(|_| Error::Invalid("booster type"))?;
            let plan = evaluator.prepare_booster(&dogma, item_id, type_id)?;
            if !plan.requirements_met {
                return Err(BoosterRefusal::MissingSkills.into());
            }
            if let Some(hours) = plan.max_age_hours {
                let age = at.saturating_sub(profile.created_filetime) as f64;
                if age >= hours * FILETIME_HOUR as f64 {
                    return Err(BoosterRefusal::PastMaxAge.into());
                }
            }
            if let Some(active) = dogma.boosters.iter().find(|b| b.slot == plan.slot) {
                return Err(BoosterRefusal::SlotOccupied { booster: type_id, active: active.type_id }.into());
            }
            if !(plan.duration_millis.is_finite() && plan.duration_millis > 0.0) {
                return Err(BoosterRefusal::UnknownDuration.into());
            }
            let ticks = (plan.duration_millis * FILETIME_MILLISECOND).round();
            if ticks >= i64::MAX as f64 {
                return Err(Error::Invalid("booster duration"));
            }
            let expiry = at.checked_add(ticks as u64).ok_or(Error::Invalid("booster expiry"))?;
            let side_effects = draws.rolled(&plan.side_effects)?;
            let quantity = id(current.item.quantity)?;
            let remainder = super::implants::take_one(&tx, item_id, type_id, character, location, flag, quantity)?;
            tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,88,1)")?.execute([id(item_id)?])?;
            tx.prepare_cached("INSERT INTO character_boosters VALUES(?1,?2,?3,?4,?5,?6,1)")?.execute(params![id(item_id)?, character, type_id, plan.slot, id(at)?, id(expiry)?])?;
            for effect in side_effects {
                tx.prepare_cached("INSERT INTO character_booster_side_effects VALUES(?1,?2)")?.execute(params![id(item_id)?, effect])?;
            }
            touch(&tx, character, at)?;
            let result = snapshot(&tx, character, &rules, at, Some(&evaluator))?;
            complete_transition(&tx, request, seed, result.clone())?;
            let event: i64 = tx.prepare_cached("SELECT event_id FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0")?.query_row([character], |r| r.get(0)).optional()?.ok_or(Error::Integrity("booster consumption did not produce a dogma transition".into()))?;
            tx.prepare_cached("INSERT INTO dogma_inventory_transfers VALUES(?1,?2,5,?3,?4,?5,?6)")?.execute(params![event, id(item_id)?, location, flag, quantity, remainder])?;
            tx.commit()?;
            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture, skill_manifest};
    use crate::dogma::{
        DockedDogmaSnapshot, DogmaItemChange, DogmaTransitionEvaluator, DogmaTransitionPlan,
        charges::{ChargeSpec, InitializeRookieCharges, PassiveEffectKey},
    };
    use std::collections::BTreeMap;

    const SLOT: u32 = 1;
    const DURATION_MILLIS: f64 = 60_000.0;
    /// One side effect that always happens and one that never does.
    const CERTAIN: u32 = 9001;
    const NEVER: u32 = 9002;

    fn charges() -> Vec<ChargeSpec> {
        vec![ChargeSpec {
            charge_attribute: 18,
            capacity_attribute: 482,
            recharge_attribute: 55,
            capacity: 100.0,
            recharge_millis: 1000.0,
        }]
    }
    /// Reports what entered, changed flag or left the pilot, as the real one does.
    struct Evaluator;
    impl DogmaTransitionEvaluator for Evaluator {
        fn effective_training_attributes(
            &self,
            snapshot: &DockedDogmaSnapshot,
        ) -> Result<TrainingAttributes> {
            Ok(snapshot.skills.attributes)
        }
        fn prepare_booster(&self, _: &DockedDogmaSnapshot, _: u64, _: u32) -> Result<BoosterPlan> {
            Ok(BoosterPlan {
                slot: SLOT,
                duration_millis: DURATION_MILLIS,
                max_age_hours: None,
                side_effects: vec![(CERTAIN, 1.0), (NEVER, 0.0)],
                requirements_met: true,
            })
        }
        fn evaluate(
            &self,
            before: &DockedDogmaSnapshot,
            after: &DockedDogmaSnapshot,
        ) -> Result<DogmaTransitionPlan> {
            let flags = |s: &DockedDogmaSnapshot| -> BTreeMap<u64, u32> {
                s.character_items.iter().map(|i| (i.item.id, i.flag_id)).collect()
            };
            let (old, new) = (flags(before), flags(after));
            let mut item_changes = Vec::new();
            for (item, flag) in &new {
                match old.get(item) {
                    None => item_changes.push(DogmaItemChange { item_id: *item, previous_flag: None }),
                    Some(was) if was != flag => {
                        item_changes.push(DogmaItemChange { item_id: *item, previous_flag: Some(*was) })
                    }
                    _ => {}
                }
            }
            for (item, flag) in &old {
                if !new.contains_key(item) {
                    item_changes.push(DogmaItemChange { item_id: *item, previous_flag: Some(*flag) });
                }
            }
            Ok(DogmaTransitionPlan {
                charges: charges(),
                passive_effects: vec![PassiveEffectKey { item_id: after.profile.character_id, effect_id: 7 }],
                attribute_deltas: Vec::new(),
                item_changes,
                offline_modules: vec![],
            })
        }
    }
    /// Deliver what is pending, as the session's ordered writer would.
    fn drain(db: &Storage, character: u64, context: u64) -> Result<()> {
        if let Some(last) = db.pending_skill_events(1, character, 256)?.last() {
            db.ack_skill_events(1, character, last.id)?;
        }
        if let Some(pending) = db.pending_dogma_transition(1, character, context)? {
            db.acknowledge_dogma_transition(1, character, context, pending.event_id, pending.data_revision)?;
        }
        Ok(())
    }

    #[test]
    fn a_suspended_pilot_can_finish_a_level_or_release_training_on_termination() -> Result<()> {
        use crucysian_domain::clock::{FILETIME_DAY, FILETIME_HOUR};
        for terminate in [false, true] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("pending-training.sqlite");
            let db = fixture(&path)?;
            db.call(|conn| {
                let tx = conn.transaction()?;
                crate::account_profile::initialize_new(&tx, 1)?;
                tx.commit()?;
                Ok(())
            })?;
            let rules = Arc::clone(skill_manifest().rules());
            let create = |name: &str, nonce| -> Result<_> {
                let mut input = command(1, name, nonce);
                input.appearance_v1 = b"CCA1owned".to_vec();
                input.portrait_v1 = b"CCP1owned".to_vec();
                Ok(db.create_character_transaction(input)?.character_id)
            };
            let a = create("First Pilot", 1)?;
            let b = create("Second Pilot", 2)?;
            db.begin_simulation_clock(1)?;
            let profile = db.character_state_snapshot(1, a)?;
            db.initialize_rookie_charges(InitializeRookieCharges {
                account_id: 1, character_id: a, expected_context_revision: profile.context_revision,
                expected_data_revision: profile.data_revision, at_sim_time: 1, charges: charges(),
                passive_effects: vec![PassiveEffectKey { item_id: a, effect_id: 7 }],
            })?;
            let evaluator: Arc<dyn DogmaTransitionEvaluator> = Arc::new(Evaluator);
            db.register_dogma_transition_evaluator(&evaluator)?;
            let at = |character_id, now_filetime| SkillRequest {
                account_id: 1, character_id, now_filetime, at_sim_time: now_filetime as i64,
                expected_context_revision: None,
            };
            let start = at(a, 2);
            let rev = db.current_skill_revision(start, rules.clone())?;
            let first = db.replace_skill_queue(QueueUpdate {
                request: start, expected_revision: rev,
                queue: (2..=4).map(|target_level| QueueEntry { type_id: 3300, target_level }).collect(),
            }, rules.clone())?;
            drain(&db, a, 1)?;
            let deadline = 2 + 8 * FILETIME_HOUR;
            let end = first.queue_end_filetime.unwrap();
            assert!(deadline < end);
            db.prepare_character_termination(1, a, deadline)?;
            let details = |t| db.character_detail_snapshot(1, a, t, t as i64, rules.clone());
            let pending = details(deadline)?;
            assert_eq!(pending.profile.delete_prepare_time, Some(deadline));
            assert_eq!(pending.skills.skills[0].level, 3);
            assert!(db.character_state_snapshot(1, a).is_err());
            if terminate {
                let now = deadline + 1;
                assert!(matches!(db.terminate_character(1, a, now, None), Err(Error::Conflict(_))));
                assert_eq!(db.characters_for_selection(1)?.len(), 2);
                db.terminate_character(1, a, now, Some((rules.clone(), now as i64)))?;
                assert_eq!(db.characters_for_selection(1)?.len(), 1);
            } else {
                let finished = details(end + 1)?;
                assert_eq!(finished.skills.skills[0].skill_points, 45_255.0);
                assert!(finished.skills.training.is_none());
                assert!(db.character_state_snapshot(1, a).is_err());
                db.cancel_character_termination(1, a)?;
                let restored = db.character_state_snapshot(1, a)?;
                assert!(restored.context_revision > profile.context_revision);
                assert!(db.pending_dogma_transition(1, a, restored.context_revision)?.is_none());
                drain(&db, a, restored.context_revision)?;
            }
            db.shutdown()?;
            drop(db);
            let db = Storage::open(&path, 4)?;
            db.register_dogma_transition_evaluator(&evaluator)?;
            let when = if terminate { deadline + 2 } else { end + 2 };
            let old = db.current_skills_snapshot(at(a, when), rules.clone())?;
            assert!(old.training.is_none() && !old.skills[0].training);
            assert!(old.skills[0].skill_points >= pending.skills.skills[0].skill_points);
            let rev = db.current_skill_revision(at(b, when), rules.clone())?;
            let next = db.start_skill_training(at(b, when), rev, 3300, rules.clone())?;
            assert_eq!(next.training.unwrap().started, when);
            let later = db.skills_snapshot(at(b, when + 30 * FILETIME_DAY), rules.clone())?;
            assert_eq!(later.skills[0].level, 2);
            db.shutdown()?;
        }
        Ok(())
    }

    #[test]
    fn a_consumed_booster_lasts_until_its_expiry_then_leaves_with_its_receipts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("boosters.sqlite"))?;
        let character = db.create_character_transaction(command(1, "Booster Pilot", 1))?.character_id;
        let profile = db.character_state_snapshot(1, character)?;
        let context = profile.context_revision;
        let rules = Arc::clone(skill_manifest().rules());
        let start = SkillRequest {
            account_id: 1,
            character_id: character,
            now_filetime: 1,
            at_sim_time: 1,
            expected_context_revision: Some(context),
        };
        // Two boosters in one hangar stack.
        use crate::development_commands::{CommandKind, DevelopmentCommand, ItemGrant};
        db.execute_development_command(
            DevelopmentCommand {
                server_nonce: [41; 16],
                account_id: 1,
                character_id: character,
                expected_context_revision: context,
                actor_roles: crucysian_domain::roles::development_game_master(),
                catalog_generation: profile.catalog_generation,
                catalog_manifest_sha256: profile.catalog_manifest_sha256,
                effective_filetime: 1,
                kind: CommandKind::GrantItems {
                    items: vec![ItemGrant { type_id: 601, quantity: 2, assembled: false }],
                },
            },
            |_| Ok(()),
        )
        .map_err(|_| Error::Conflict("grant failed"))?;
        let station = profile.docked_station()?;
        let stack: i64 = db.call(move |conn| {
            Ok(conn
                .prepare_cached("SELECT i.id FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.owner_id=?1 AND i.location_id=?2 AND i.type_id=601 AND m.flag_id=4 AND i.quantity=2")?
                .query_row(params![id(character)?, id(station)?], |r| r.get(0))?)
        })?;
        let stack = stack as u64;
        db.begin_simulation_clock(100)?;
        let data_revision = db.character_state_snapshot(1, character)?.data_revision;
        db.initialize_rookie_charges(InitializeRookieCharges {
            account_id: 1,
            character_id: character,
            expected_context_revision: context,
            expected_data_revision: data_revision,
            at_sim_time: 100,
            charges: charges(),
            passive_effects: vec![PassiveEffectKey { item_id: character, effect_id: 7 }],
        })?;
        let evaluator: Arc<dyn DogmaTransitionEvaluator> = Arc::new(Evaluator);
        db.register_dogma_transition_evaluator(&evaluator)?;
        drain(&db, character, context)?;

        // Every step after the clock starts runs at a later simulation time.
        let at = |sim: i64| SkillRequest { at_sim_time: sim, ..start };
        // FailedBoosterConsume: not while a skill trains.
        let before = db.current_skills_snapshot(at(110), Arc::clone(&rules))?;
        let training = db.replace_skill_queue(
            QueueUpdate {
                request: at(120),
                expected_revision: before.revision,
                queue: vec![QueueEntry { type_id: 3300, target_level: 2 }],
            },
            Arc::clone(&rules),
        )?;
        drain(&db, character, context)?;
        assert!(training.training.is_some());
        assert!(matches!(
            db.consume_booster(at(130), training.revision, stack, station, Arc::clone(&rules), BoosterDraws::draw()?),
            Err(Error::BoosterRefused(BoosterRefusal::SkillTraining))
        ));
        let paused = db.pause_skill_training(at(140), training.revision, Arc::clone(&rules))?;
        drain(&db, character, context)?;

        // One unit becomes the pilot's booster; the other stays in the hangar.
        let consumed = db.consume_booster(at(150), paused.revision, stack, station, Arc::clone(&rules), BoosterDraws::draw()?)?;
        let expiry = consumed.booster_expiry.expect("the booster's expiry");
        assert_eq!(consumed.next_wake(), Some(expiry));
        let pending = db.pending_dogma_transition(1, character, context)?.expect("consumption transition");
        let worn = &pending.inventory_changes[0];
        assert_eq!((worn.item_id, worn.previous_flag, worn.previous_quantity), (stack, 4, 2));
        assert_eq!((worn.current.item.location_id, worn.current.flag_id), (character, FLAG_BOOSTER));
        let remainder = worn.remainder.clone().expect("the rest of the stack").item.id;
        drain(&db, character, context)?;
        let snapshot = db.docked_dogma_snapshot(at(160), context, Arc::clone(&rules), 64)?;
        assert_eq!(snapshot.boosters.len(), 1);
        assert_eq!(snapshot.boosters[0].item_id, stack);
        assert_eq!(snapshot.boosters[0].side_effects, vec![CERTAIN]);
        assert_eq!(snapshot.boosters[0].expiry_filetime, expiry);
        assert_eq!(snapshot.skills.next_wake(), Some(expiry));

        // OnlyOneBoosterActive: the second one wants the same slot.
        assert!(matches!(
            db.consume_booster(at(170), consumed.revision, remainder, station, Arc::clone(&rules), BoosterDraws::draw()?),
            Err(Error::BoosterRefused(BoosterRefusal::SlotOccupied { .. }))
        ));

        // Acknowledging an active skill must still leave the earlier booster
        // expiry scheduled. Settlement then rebases training without pausing it.
        let resumed = db.start_skill_training(at(180), consumed.revision, 3300, Arc::clone(&rules))?;
        assert!(resumed.training.as_ref().unwrap().ends > expiry);
        drain(&db, character, context)?;
        let current = db.current_skills_snapshot(at(190), Arc::clone(&rules))?;
        assert_eq!(current.next_wake(), Some(expiry));

        // Past its expiry, settlement retires it and the transition carries it out.
        let later = SkillRequest { now_filetime: expiry + 1, at_sim_time: 200, ..start };
        let settled = db.skills_snapshot(later, Arc::clone(&rules))?;
        assert_eq!(settled.booster_expiry, None);
        assert_eq!(settled.next_wake(), Some(settled.training.as_ref().unwrap().ends));
        let pending = db.pending_dogma_transition(1, character, context)?.expect("expiry transition");
        assert!(pending.item_changes.iter().any(|c| c.item_id == stack && c.previous_flag == Some(FLAG_BOOSTER)));
        let gone = pending.inventory_changes.iter().find(|c| c.item_id == stack).expect("expiry receipt");
        assert_eq!((gone.previous_location, gone.previous_flag, gone.current.flag_id), (character, FLAG_BOOSTER, 147));
        drain(&db, character, context)?;
        assert!(db.docked_dogma_snapshot(later, context, Arc::clone(&rules), 64)?.boosters.is_empty());
        db.shutdown()?;
        Ok(())
    }
}

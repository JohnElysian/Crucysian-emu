//! Owned skill items, progress and a lazy, wall-clock training queue.
//! All operations run on the authority writer, never on a simulation tick.
mod player_mutations;
mod injection;
mod implants;
mod boosters;
mod rehearsal;
pub use boosters::{ActiveBooster, BoosterDraws, BoosterPlan, BoosterRefusal, FLAG_BOOSTER};
pub use rehearsal::RehearsedChange;
pub(super) use boosters::migrate_boosters;
pub(crate) use boosters::active_boosters;
use super::{Error, Result, Storage, characters, id};
use crucysian_domain::skills::SkillRejection;
use crucysian_domain::skills::{
    FILETIME_MINUTE, INITIAL_FREE_REMAPS, MAX_CHARACTER_SKILLS, MAX_QUEUE, QUEUE_WINDOW,
    REMAP_INTERVAL, SkillGrant, SkillRules, StarterSkillManifest, TrainingAttributes, training_end,
    training_ticks, validate_remap,
};
pub(super) use player_mutations::migrate_player_mutations;
use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const MAX_EVENTS: i64 = 4096;
const HISTORY_TAIL: i64 = 10_000;
const FLAG_SKILL: i64 = 7;
const FLAG_TRAINING: i64 = 61;

#[derive(Debug, Clone, Copy)]
pub struct SkillRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub now_filetime: u64,
    pub at_sim_time: i64,
    pub expected_context_revision: Option<u64>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueEntry {
    pub type_id: u32,
    pub target_level: u8,
}
pub struct QueueUpdate {
    pub request: SkillRequest,
    pub expected_revision: u64,
    pub queue: Vec<QueueEntry>,
}
enum QueueEdit {
    Replace(Vec<QueueEntry>),
    Append(QueueEntry),
}
pub struct GrantSkills {
    pub request: SkillRequest,
    pub expected_revision: u64,
    pub operation: String,
    pub manifest: Arc<StarterSkillManifest>,
}
#[derive(Debug, Clone, PartialEq)]
pub struct SkillProgress {
    pub item_id: u64,
    pub type_id: u32,
    pub skill_points: f64,
    pub level: u8,
    pub training: bool,
}
#[derive(Debug, Clone, PartialEq)]
pub struct TrainingState {
    pub item_id: u64,
    pub type_id: u32,
    pub target_level: u8,
    pub anchor_sp: f64,
    pub started: u64,
    pub ends: u64,
    pub sp_per_minute: f64,
}
#[derive(Debug, Clone)]
pub struct SkillSnapshot {
    pub character_id: u64,
    pub revision: u64,
    pub queue_revision: u64,
    pub as_of_filetime: u64,
    pub attributes: TrainingAttributes,
    /// Derived from the same selected, publication-pinned Dogma world.
    pub effective_attributes: TrainingAttributes,
    pub free_skill_points: u64,
    pub skills: Vec<SkillProgress>,
    pub queue: Vec<QueueEntry>,
    pub training: Option<TrainingState>,
    pub queue_end_filetime: Option<u64>,
    pub remap: RemapInfo,
    /// The earliest expiry among the pilot's active boosters.
    pub booster_expiry: Option<u64>,
}
impl SkillSnapshot {
    pub fn total_skill_points(&self) -> f64 {
        self.skills.iter().map(|s| s.skill_points).sum()
    }
    /// When settlement next has work: a training level ends or a booster expires.
    pub fn next_wake(&self) -> Option<u64> {
        let training = self.training.as_ref().map(|t| t.ends);
        match (training, self.booster_expiry) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum SkillEventKind {
    Started = 1,
    Completed = 2,
    Paused = 3,
    Granted = 4,
}
#[derive(Debug, Clone)]
pub struct SkillEvent {
    pub id: u64,
    pub item_id: u64,
    pub type_id: u32,
    pub level: u8,
    pub occurred: u64,
    pub kind: SkillEventKind,
    pub absolute_points: f64,
    pub simulation_time: Option<i64>,
    pub history_code: u32,
    pub training_end: Option<u64>,
    pub sp_per_minute: Option<f64>,
    pub silent: bool,
    pub free_points_remaining: Option<u64>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemapInfo {
    pub free_respecs: u32,
    pub next_timed_respec: Option<u64>,
}
#[derive(Debug, Clone)]
pub struct SkillHistoryEntry {
    pub log_date: u64,
    pub skill_type_id: u32,
    pub event_type_id: u32,
    pub absolute_points: f64,
}

// An observed training interval belongs to the account even after a pause,
// character switch or termination. This is not another copy of skill points.
pub(super) const TRAINING_CLOCK: &str = "
    CREATE TABLE account_training_clock(
        account_id INTEGER PRIMARY KEY REFERENCES accounts(id),
        credited_through INTEGER NOT NULL CHECK(credited_through>0)
    );";

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(TRAINING_CLOCK)?;
    tx.execute_batch(r#"
      CREATE TABLE character_skill_state(
        character_id INTEGER PRIMARY KEY REFERENCES characters(id),
        policy_version INTEGER NOT NULL CHECK(policy_version>0), starter_sha256 BLOB NOT NULL CHECK(length(starter_sha256)=32),
        rules_sha256 BLOB NOT NULL CHECK(length(rules_sha256)=32), catalog_generation INTEGER NOT NULL CHECK(catalog_generation>0),
        catalog_manifest_sha256 BLOB NOT NULL CHECK(length(catalog_manifest_sha256)=32),
        revision INTEGER NOT NULL CHECK(typeof(revision)='integer' AND revision>0),
        queue_revision INTEGER NOT NULL CHECK(typeof(queue_revision)='integer' AND queue_revision>0),
        last_settled INTEGER NOT NULL CHECK(typeof(last_settled)='integer' AND last_settled>0),
        free_sp INTEGER NOT NULL CHECK(typeof(free_sp)='integer' AND free_sp>=0),
        free_remaps INTEGER NOT NULL CHECK(typeof(free_remaps)='integer' AND free_remaps BETWEEN 0 AND 2147483647),
        next_timed_remap INTEGER CHECK(next_timed_remap IS NULL OR (typeof(next_timed_remap)='integer' AND next_timed_remap>0))
      );
      CREATE TABLE character_training_attributes(
        character_id INTEGER NOT NULL REFERENCES character_skill_state(character_id),
        attribute_id INTEGER NOT NULL CHECK(attribute_id BETWEEN 164 AND 168),
        value REAL NOT NULL CHECK(typeof(value)='real' AND value>0 AND value<=1000000),
        PRIMARY KEY(character_id,attribute_id)
      );
      CREATE TABLE skill_progress(
        item_id INTEGER PRIMARY KEY REFERENCES items(id), character_id INTEGER NOT NULL REFERENCES character_skill_state(character_id),
        type_id INTEGER NOT NULL CHECK(type_id>0), sp REAL NOT NULL CHECK(typeof(sp)='real' AND sp>=0 AND sp<=9007199254740991),
        granted_level INTEGER CHECK(granted_level IS NULL OR (granted_level BETWEEN 0 AND 5 AND sp=0)),
        UNIQUE(character_id,type_id)
      );
      CREATE TABLE skill_queue(
        character_id INTEGER NOT NULL REFERENCES character_skill_state(character_id),
        position INTEGER NOT NULL CHECK(position BETWEEN 0 AND 49), type_id INTEGER NOT NULL CHECK(type_id>0),
        target_level INTEGER NOT NULL CHECK(target_level BETWEEN 1 AND 5),
        PRIMARY KEY(character_id,position), UNIQUE(character_id,type_id,target_level)
      );
      CREATE TABLE active_skill_training(
        account_id INTEGER PRIMARY KEY REFERENCES accounts(id), character_id INTEGER NOT NULL UNIQUE REFERENCES character_skill_state(character_id),
        item_id INTEGER NOT NULL UNIQUE REFERENCES skill_progress(item_id), type_id INTEGER NOT NULL CHECK(type_id>0),
        target_level INTEGER NOT NULL CHECK(target_level BETWEEN 1 AND 5),
        anchor_sp REAL NOT NULL CHECK(typeof(anchor_sp)='real' AND anchor_sp>=0 AND anchor_sp<=9007199254740991),
        started INTEGER NOT NULL CHECK(typeof(started)='integer' AND started>0),
        ends INTEGER NOT NULL CHECK(typeof(ends)='integer' AND ends>started),
        spm REAL NOT NULL CHECK(typeof(spm)='real' AND spm>0 AND spm<=1500000)
      );
      CREATE TABLE skill_events(
        event_id INTEGER PRIMARY KEY AUTOINCREMENT, character_id INTEGER NOT NULL REFERENCES character_skill_state(character_id),
        item_id INTEGER NOT NULL REFERENCES skill_progress(item_id), type_id INTEGER NOT NULL,
        level INTEGER NOT NULL CHECK(level BETWEEN 0 AND 5), occurred INTEGER NOT NULL CHECK(typeof(occurred)='integer' AND occurred>0),
        kind INTEGER NOT NULL CHECK(kind BETWEEN 1 AND 4),
        absolute_points REAL NOT NULL CHECK(typeof(absolute_points)='real' AND absolute_points>=0 AND absolute_points<=9007199254740991),
        history_code INTEGER NOT NULL CHECK(history_code IN(33,36,37,38,39,53,56,307)),
        delivered INTEGER NOT NULL CHECK(delivered IN(0,1)),
        training_end INTEGER, spm REAL, silent INTEGER NOT NULL CHECK(silent IN(0,1)), simulation_time INTEGER CHECK(simulation_time IS NULL OR simulation_time>0),
        CHECK((kind=1 AND typeof(training_end)='integer' AND training_end>occurred AND typeof(spm)='real' AND spm>0 AND spm<=1500000)
          OR (kind<>1 AND training_end IS NULL AND spm IS NULL))
      );
      CREATE INDEX skill_events_character ON skill_events(character_id,event_id);
      CREATE TRIGGER skill_event_immutable BEFORE UPDATE ON skill_events
       WHEN NEW.event_id<>OLD.event_id OR NEW.character_id<>OLD.character_id OR NEW.item_id<>OLD.item_id
        OR NEW.type_id<>OLD.type_id OR NEW.level<>OLD.level OR NEW.occurred<>OLD.occurred OR NEW.kind<>OLD.kind
        OR NEW.absolute_points<>OLD.absolute_points OR NEW.history_code<>OLD.history_code OR NEW.delivered<OLD.delivered
        OR NEW.training_end IS NOT OLD.training_end OR NEW.spm IS NOT OLD.spm OR NEW.silent<>OLD.silent
        OR (OLD.simulation_time IS NOT NULL AND NEW.simulation_time IS NOT OLD.simulation_time)
       BEGIN SELECT RAISE(ABORT,'skill facts are immutable'); END;
      CREATE TRIGGER skill_event_unacknowledged BEFORE DELETE ON skill_events WHEN OLD.delivered=0
       BEGIN SELECT RAISE(ABORT,'unacknowledged skill facts cannot be deleted'); END;
      CREATE TABLE skill_grant_receipts(
        operation TEXT PRIMARY KEY, account_id INTEGER NOT NULL REFERENCES accounts(id),
        character_id INTEGER NOT NULL REFERENCES character_skill_state(character_id), manifest_sha256 BLOB NOT NULL CHECK(length(manifest_sha256)=32)
      );
      CREATE TRIGGER skill_state_no_replace BEFORE INSERT ON character_skill_state
       WHEN EXISTS(SELECT 1 FROM character_skill_state WHERE character_id=NEW.character_id)
       BEGIN SELECT RAISE(ABORT,'skill initialization cannot be replaced'); END;
      CREATE TRIGGER skill_state_no_delete BEFORE DELETE ON character_skill_state
       BEGIN SELECT RAISE(ABORT,'skill initialization cannot be deleted'); END;
      CREATE TRIGGER skill_state_identity BEFORE UPDATE ON character_skill_state
       WHEN NEW.character_id<>OLD.character_id OR NEW.policy_version<>OLD.policy_version OR NEW.starter_sha256<>OLD.starter_sha256
        OR NEW.rules_sha256<>OLD.rules_sha256 OR NEW.catalog_generation<>OLD.catalog_generation OR NEW.catalog_manifest_sha256<>OLD.catalog_manifest_sha256
        OR NEW.revision<OLD.revision OR NEW.queue_revision<OLD.queue_revision OR NEW.last_settled<OLD.last_settled
       BEGIN SELECT RAISE(ABORT,'invalid skill state transition'); END;
      CREATE TRIGGER skill_state_runtime AFTER UPDATE ON character_skill_state
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=OLD.character_id; END;
      CREATE TRIGGER skill_progress_insert BEFORE INSERT ON skill_progress
       WHEN NOT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id
        WHERE i.id=NEW.item_id AND i.owner_id=NEW.character_id AND i.location_id=NEW.character_id AND i.type_id=NEW.type_id
         AND i.quantity=1 AND m.encoded_singleton=1 AND m.flag_id IN (7,61))
        OR EXISTS(SELECT 1 FROM skill_progress WHERE item_id=NEW.item_id OR (character_id=NEW.character_id AND type_id=NEW.type_id))
       BEGIN SELECT RAISE(ABORT,'invalid skill item'); END;
      CREATE TRIGGER skill_progress_identity BEFORE UPDATE ON skill_progress
       WHEN NEW.item_id<>OLD.item_id OR NEW.character_id<>OLD.character_id OR NEW.type_id<>OLD.type_id OR NEW.sp<OLD.sp
        OR ((NEW.granted_level IS NULL)<>(OLD.granted_level IS NULL)) OR NEW.granted_level<OLD.granted_level
       BEGIN SELECT RAISE(ABORT,'invalid skill progress'); END;
      CREATE TRIGGER skill_progress_no_delete BEFORE DELETE ON skill_progress
       BEGIN SELECT RAISE(ABORT,'skill progress cannot be deleted'); END;
      CREATE TRIGGER injected_skill_item BEFORE UPDATE ON items
       WHEN EXISTS(SELECT 1 FROM skill_progress WHERE item_id=OLD.id)
        AND (NEW.id<>OLD.id OR NEW.type_id<>OLD.type_id OR NEW.owner_id<>OLD.owner_id
         OR NEW.location_id<>OLD.location_id OR NEW.quantity<>OLD.quantity)
       BEGIN SELECT RAISE(ABORT,'injected skill items cannot move or change identity'); END;
      CREATE TRIGGER injected_skill_metadata BEFORE UPDATE ON item_metadata
       WHEN EXISTS(SELECT 1 FROM skill_progress WHERE item_id=OLD.item_id)
        AND (NEW.item_id<>OLD.item_id OR NEW.encoded_singleton<>1 OR NEW.flag_id NOT IN(7,61)
         OR (NEW.flag_id=61)<>EXISTS(SELECT 1 FROM active_skill_training WHERE item_id=OLD.item_id))
       BEGIN SELECT RAISE(ABORT,'skill metadata must match training authority'); END;
      CREATE TRIGGER injected_skill_metadata_delete BEFORE DELETE ON item_metadata
       WHEN EXISTS(SELECT 1 FROM skill_progress WHERE item_id=OLD.item_id)
       BEGIN SELECT RAISE(ABORT,'injected skill metadata cannot be deleted'); END;
      CREATE TRIGGER skill_attributes_identity BEFORE UPDATE ON character_training_attributes
       WHEN NEW.character_id<>OLD.character_id OR NEW.attribute_id<>OLD.attribute_id
       BEGIN SELECT RAISE(ABORT,'training attribute identity cannot change'); END;
      CREATE TRIGGER skill_queue_identity BEFORE UPDATE ON skill_queue
       WHEN NEW.character_id<>OLD.character_id
       BEGIN SELECT RAISE(ABORT,'skill queue owner cannot change'); END;
      CREATE TRIGGER active_training_immutable BEFORE UPDATE ON active_skill_training
       BEGIN SELECT RAISE(ABORT,'training anchors must be replaced atomically'); END;
      CREATE TRIGGER active_training_valid BEFORE INSERT ON active_skill_training
       WHEN NOT EXISTS(SELECT 1 FROM characters c JOIN skill_progress p ON p.character_id=c.id
        JOIN items i ON i.id=p.item_id JOIN item_metadata m ON m.item_id=i.id
        JOIN skill_queue q ON q.character_id=c.id AND q.position=0
        WHERE c.id=NEW.character_id AND c.account_id=NEW.account_id AND p.item_id=NEW.item_id
         AND p.type_id=NEW.type_id AND p.sp=NEW.anchor_sp AND i.type_id=p.type_id AND i.owner_id=c.id
         AND i.location_id=c.id AND i.quantity=1 AND m.flag_id=7 AND m.encoded_singleton=1
         AND q.type_id=p.type_id AND q.target_level=NEW.target_level)
        OR EXISTS(SELECT 1 FROM active_skill_training WHERE account_id=NEW.account_id OR character_id=NEW.character_id OR item_id=NEW.item_id)
       BEGIN SELECT RAISE(ABORT,'invalid active training'); END;
    "#)?;
    for table in [
        "skill_progress",
        "character_training_attributes",
        "skill_queue",
        "active_skill_training",
    ] {
        for (action, owner) in [("INSERT", "NEW"), ("UPDATE", "OLD"), ("DELETE", "OLD")] {
            tx.execute_batch(&format!("CREATE TRIGGER skills_{table}_{action} AFTER {action} ON {table} BEGIN
              UPDATE character_skill_state SET revision=revision+1 WHERE character_id={owner}.character_id;
              END;"))?;
        }
    }
    for table in ["character_training_attributes", "skill_queue"] {
        for action in ["INSERT", "UPDATE", "DELETE"] {
            let row = if action == "INSERT" { "NEW" } else { "OLD" };
            tx.execute_batch(&format!(
                "CREATE TRIGGER active_{table}_{action} BEFORE {action} ON {table}
              WHEN EXISTS(SELECT 1 FROM active_skill_training WHERE character_id={row}.character_id)
              BEGIN SELECT RAISE(ABORT,'settle and stop training before changing inputs'); END;"
            ))?;
        }
    }
    Ok(())
}

fn invalid(_: impl std::fmt::Display) -> Error {
    Error::Invalid("invalid skill definition or progress")
}
fn sql_u64(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}
fn sql_optional_u64(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    row.get::<_, Option<i64>>(index)?
        .map(|n| {
            u64::try_from(n).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Integer,
                    Box::new(error),
                )
            })
        })
        .transpose()
}
fn check_source(tx: &Transaction<'_>, rules: &SkillRules) -> Result<()> {
    let actual: Option<(i64, String)> = tx
        .prepare_cached("SELECT generation,manifest_sha256 FROM static_publication WHERE singleton=1")?.query_row([],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if !actual.as_ref().is_some_and(|(generation, manifest)| {
        *generation == rules.generation() as i64 && manifest == rules.manifest_hex()
    }) {
        return Err(Error::Conflict("skill publication changed"));
    }
    Ok(())
}
fn owned(tx: &Transaction<'_>, request: SkillRequest, rules: &SkillRules) -> Result<i64> {
    let (account, character, now) = (
        id(request.account_id)?,
        id(request.character_id)?,
        id(request.now_filetime)?,
    );
    characters::owned_character(tx, account, character)?;
    if let Some(expected) = request.expected_context_revision {
        let current:Option<i64>=tx.prepare_cached("SELECT context_revision FROM character_runtime WHERE character_id=?1 AND context_valid=1")?.query_row([character],|row|row.get(0)).optional()?;
        if current != Some(id(expected)?) {
            return Err(Error::Conflict("skill binding context changed"));
        }
    }
    if !tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM world_ids WHERE id=?1 AND kind='character')")?.query_row([character],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(Error::Integrity(
            "character world reservation missing".into(),
        ));
    }
    check_source(tx, rules)?;
    let state: Option<(Vec<u8>,i64,Vec<u8>)> = tx.prepare_cached("SELECT rules_sha256,catalog_generation,catalog_manifest_sha256 FROM character_skill_state WHERE character_id=?1")?.query_row([character],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    if state
        != Some((
            rules.identity().to_vec(),
            id(rules.generation())?,
            rules.manifest_sha256().to_vec(),
        ))
    {
        return Err(Error::IncompleteCharacterProfile);
    }
    Ok(now)
}
fn mutable(tx: &Transaction<'_>, request: SkillRequest, rules: &SkillRules) -> Result<()> {
    if characters::owned_character(tx, id(request.account_id)?, id(request.character_id)?)?
        .delete_prepare_time
        .is_some_and(|time| time > 0)
    {
        return Err(Error::Conflict("character is pending deletion"));
    }
    if entitlement(tx, id(request.account_id)?, rules)?
        .is_some_and(|profile| profile.expired_at(request.now_filetime))
    {
        return Err(SkillRejection::SubscriptionExpired.into());
    }
    Ok(())
}
fn entitlement(
    tx: &Transaction<'_>,
    account: i64,
    rules: &SkillRules,
) -> Result<Option<super::account_profile::AccountProfile>> {
    if !rules.enforces_subscription() {
        return Ok(None);
    }
    let profile = super::account_profile::read(tx, account)?;
    if !matches!(
        profile.user_type,
        super::account_profile::USER_TYPE_PAID | super::account_profile::USER_TYPE_TRIAL
    ) {
        return Err(Error::Integrity(
            "unsupported account entitlement type".into(),
        ));
    }
    Ok(Some(profile))
}
fn check_training_entitlement(
    tx: &Transaction<'_>,
    account: i64,
    rules: &SkillRules,
    at: u64,
    entries: &[QueueEntry],
) -> Result<()> {
    if let Some(profile) = entitlement(tx, account, rules)? {
        if profile.expired_at(at) {
            return Err(SkillRejection::SubscriptionExpired.into());
        }
        if profile.user_type == super::account_profile::USER_TYPE_TRIAL
            && entries
                .iter()
                .any(|entry| rules.forbidden_on_trial(entry.type_id))
        {
            return Err(SkillRejection::TrialRestricted.into());
        }
    }
    Ok(())
}
fn revision(tx: &Transaction<'_>, character: i64, expected: u64) -> Result<()> {
    let actual: i64 = tx.prepare_cached("SELECT revision FROM character_skill_state WHERE character_id=?1")?.query_row([character],
        |r| r.get(0),
    )?;
    if actual != id(expected)? {
        return Err(SkillRejection::StaleSnapshot.into());
    }
    Ok(())
}
fn attributes(tx: &Transaction<'_>, character: i64) -> Result<TrainingAttributes> {
    let mut values = [0.0; 5];
    let mut count = 0;
    let mut q=tx.prepare_cached("SELECT attribute_id,value FROM character_training_attributes WHERE character_id=?1 ORDER BY attribute_id")?;
    for row in q.query_map([character], |r| {
        Ok((r.get::<_, u32>(0)?, r.get::<_, f64>(1)?))
    })? {
        let (id, value) = row?;
        if !(164..=168).contains(&id) {
            return Err(Error::Integrity("unknown training attribute".into()));
        }
        values[(id - 164) as usize] = value;
        count += 1;
    }
    if count != 5 {
        return Err(Error::IncompleteCharacterProfile);
    }
    TrainingAttributes::new(values).map_err(invalid)
}

/// Evaluate implant-modified training attributes from the same immutable
/// catalog-backed Dogma authority, never overwriting the remap base values.
/// The provisional snapshot deliberately does not calculate queue end, so this
/// cannot recurse into the training-rate calculation.
fn effective_attributes(
    tx: &Transaction<'_>,
    character: i64,
    rules: &SkillRules,
    at: u64,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
) -> Result<TrainingAttributes> {
    let base = attributes(tx, character)?;
    effective_attributes_with_base(tx, character, rules, at, evaluator, base, None)
}
/// `known` is the pilot's skill progress when the caller has just read it, so a
/// pilot wearing an implant or booster does not read every skill twice.
/// Everything a pilot's effective training attributes are evaluated from: the
/// catalogs (one evaluator per authority), the remap values, the hull they sit in,
/// the implants and boosters they wear (with each booster's rolled side effects)
/// and every skill's level. Equal keys evaluate to equal attributes.
#[derive(Clone, PartialEq)]
struct AugmentationKey {
    evaluator: usize,
    base: [u64; 5],
    ship_type: i64,
    worn: Vec<(i64, i64, i64, Option<i64>)>,
    skills: Vec<(u32, u8)>,
}
/// Most pilots whose effective attributes are kept before starting over (the
/// server's per-pilot caches hold as many).
const EFFECTIVE_CACHE_PILOTS: usize = 16_384;
/// A pilot wearing an implant or booster needs effective training attributes on
/// every skill snapshot; evaluating them read a whole provisional dogma snapshot
/// each time (0.3-0.6 ms, three times per transition). Keyed by every input, and
/// shared by every connection: a value a reader evaluated (or a rehearsal of the
/// writer's next change) serves the writer.
/// Each pilot's two latest: a transition evaluates the state before and after a
/// change, and with one kept each evicted the other (two misses per transition).
type KeptEffective = [Option<(AugmentationKey, TrainingAttributes)>; 2];
static EFFECTIVE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<i64, KeptEffective>>,
> = std::sync::LazyLock::new(Default::default);
fn kept_effective(character: i64, key: &AugmentationKey) -> Option<TrainingAttributes> {
    let cache = EFFECTIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    cache
        .get(&character)?
        .iter()
        .flatten()
        .find(|(kept, _)| kept == key)
        .map(|(_, attributes)| *attributes)
}
fn keep_effective(character: i64, key: AugmentationKey, attributes: TrainingAttributes) {
    let mut cache = EFFECTIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.len() >= EFFECTIVE_CACHE_PILOTS && !cache.contains_key(&character) {
        cache.clear();
    }
    let kept = cache.entry(character).or_default();
    if kept[0].as_ref().is_some_and(|(latest, _)| *latest == key) {
        return;
    }
    if kept[1].as_ref().is_some_and(|(previous, _)| *previous == key) {
        kept.swap(0, 1);
        return;
    }
    kept[1] = kept[0].take();
    kept[0] = Some((key, attributes));
}
fn effective_attributes_with_base(
    tx: &Transaction<'_>, character: i64, rules: &SkillRules, at: u64,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
    base: TrainingAttributes,
    known: Option<&[SkillProgress]>,
) -> Result<TrainingAttributes> {
    // Implants (89) and boosters (88) are the pilot's only attribute modifiers.
    let worn: Vec<(i64, i64, i64, Option<i64>)> = tx.prepare_cached("SELECT i.id,i.type_id,m.flag_id,s.effect_id FROM items i JOIN item_metadata m ON m.item_id=i.id LEFT JOIN character_booster_side_effects s ON s.item_id=i.id WHERE i.owner_id=?1 AND i.location_id=?1 AND m.flag_id IN (88,89) ORDER BY i.id,s.effect_id")?
        .query_map([character], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<std::result::Result<_, _>>()?;
    if worn.is_empty() {
        return Ok(base);
    }
    let evaluator = evaluator.ok_or(Error::Conflict(
        "effective implant training rate unavailable",
    ))?;
    let read;
    let skill_list = match known {
        Some(known) => known,
        None => {
            read = progress(tx, character, rules)?;
            &read
        }
    };
    let ship_type: i64 = tx.prepare_cached("SELECT i.type_id FROM character_runtime r JOIN items i ON i.id=r.active_ship_id WHERE r.character_id=?1")?
        .query_row([character], |r| r.get(0))?;
    let key = AugmentationKey {
        evaluator: Arc::as_ptr(evaluator) as *const () as usize,
        base: base.values().map(f64::to_bits),
        ship_type,
        worn,
        skills: skill_list.iter().map(|s| (s.type_id, s.level)).collect(),
    };
    if let Some(found) = kept_effective(character, &key) {
        return Ok(found);
    }
    let evaluated = evaluate_effective_attributes(tx, character, at, evaluator, base, skill_list.to_vec())?;
    keep_effective(character, key, evaluated);
    Ok(evaluated)
}
/// The full evaluation: a provisional dogma snapshot of the pilot as they stand.
fn evaluate_effective_attributes(
    tx: &Transaction<'_>, character: i64, at: u64,
    evaluator: &Arc<dyn crate::dogma::DogmaTransitionEvaluator>,
    base: TrainingAttributes,
    skill_list: Vec<SkillProgress>,
) -> Result<TrainingAttributes> {
    let (account, context_revision): (i64, i64) = tx.prepare_cached("SELECT c.account_id,r.context_revision FROM characters c JOIN character_runtime r ON r.character_id=c.id WHERE c.id=?1")?.query_row([character], |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if account <= 0 || context_revision <= 0 {
        return Err(Error::IncompleteCharacterProfile);
    }
    let (revision, queue_revision, free_skill_points): (u64, u64, u64) = tx.prepare_cached("SELECT revision,queue_revision,free_sp FROM character_skill_state WHERE character_id=?1")?.query_row([character],
        |r| Ok((sql_u64(r, 0)?, sql_u64(r, 1)?, sql_u64(r, 2)?)),
    )?;
    let skills = SkillSnapshot {
        character_id: character as u64,
        revision,
        queue_revision,
        as_of_filetime: at,
        attributes: base,
        effective_attributes: base,
        free_skill_points,
        skills: skill_list,
        queue: queue(tx, character)?,
        training: active(tx, character)?,
        queue_end_filetime: None,
        remap: remap_info(tx, character)?,
        booster_expiry: None,
    };
    let request = SkillRequest {
        account_id: account as u64,
        character_id: character as u64,
        now_filetime: at,
        at_sim_time: 1,
        expected_context_revision: None,
    };
    let snapshot = crate::dogma::training_snapshot(tx, request, skills)?;
    evaluator.effective_training_attributes(&snapshot)
}
fn remap_info(tx: &Transaction<'_>, character: i64) -> Result<RemapInfo> {
    Ok(tx.prepare_cached("SELECT free_remaps,next_timed_remap FROM character_skill_state WHERE character_id=?1")?.query_row([character],
        |r| {
            let next: Option<i64> = r.get(1)?;
            let next = next
                .map(|n| {
                    u64::try_from(n).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Integer,
                            Box::new(error),
                        )
                    })
                })
                .transpose()?;
            Ok(RemapInfo {
                free_respecs: r.get(0)?,
                next_timed_respec: next,
            })
        },
    )?)
}

fn progress(
    tx: &Transaction<'_>,
    character: i64,
    rules: &SkillRules,
) -> Result<Vec<SkillProgress>> {
    // Skill metadata without progress is incomplete, not an implicit level zero.
    let count:i64=tx.prepare_cached("SELECT count(*) FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.owner_id=?1 AND i.location_id=?1 AND m.flag_id IN(7,61)")?.query_row([character],|r|r.get(0))?;
    let rules_key = rules as *const SkillRules as usize;
    if let Some(kept) = crate::writer_memo::skills(tx, character, rules_key, count) {
        return Ok(kept);
    }
    let mut q=tx.prepare_cached("SELECT p.item_id,p.type_id,p.sp,i.owner_id,i.location_id,i.quantity,i.type_id,m.flag_id,m.encoded_singleton,w.kind,p.granted_level FROM skill_progress p LEFT JOIN items i ON i.id=p.item_id LEFT JOIN item_metadata m ON m.item_id=p.item_id LEFT JOIN world_ids w ON w.id=p.item_id WHERE p.character_id=?1 ORDER BY p.type_id LIMIT 4097")?;
    let mut rows = q.query([character])?;
    let mut skills = Vec::new();
    while let Some(r) = rows.next()? {
        let item: i64 = r.get(0)?;
        let kind: u32 = r.get(1)?;
        let sp: f64 = r.get(2)?;
        let flag: i64 = r.get(7)?;
        if item <= 0
            || r.get::<_, i64>(3)? != character
            || r.get::<_, i64>(4)? != character
            || r.get::<_, i64>(5)? != 1
            || r.get::<_, u32>(6)? != kind
            || ![FLAG_SKILL, FLAG_TRAINING].contains(&flag)
            || r.get::<_, i64>(8)? != 1
            || !matches!(r.get_ref(9)?, rusqlite::types::ValueRef::Text(b"item"))
        {
            return Err(Error::Integrity(
                "skill item does not match owned progress".into(),
            ));
        }
        let stored_level: Option<u8> = r.get(10)?;
        if stored_level.is_some() && flag == FLAG_TRAINING {
            return Err(Error::Integrity("grant-only skill cannot train".into()));
        }
        skills.push(SkillProgress {
            item_id: item as u64,
            type_id: kind,
            skill_points: sp,
            level: rules
                .granted_level(kind, sp, stored_level)
                .map_err(invalid)?,
            training: flag == FLAG_TRAINING,
        });
        if skills.len() > MAX_CHARACTER_SKILLS {
            return Err(Error::Integrity("too many skill items".into()));
        }
    }
    if count != skills.len() as i64 {
        return Err(Error::IncompleteCharacterProfile);
    }
    crate::writer_memo::keep_skills(tx, character, rules_key, count, &skills);
    Ok(skills)
}
fn queue(tx: &Transaction<'_>, character: i64) -> Result<Vec<QueueEntry>> {
    let mut q=tx.prepare_cached("SELECT position,type_id,target_level FROM skill_queue WHERE character_id=?1 ORDER BY position LIMIT 51")?;
    let mut result = Vec::new();
    for row in q.query_map([character], |r| {
        Ok((
            r.get::<_, u32>(0)? as usize,
            r.get::<_, u32>(1)?,
            r.get::<_, u8>(2)?,
        ))
    })? {
        let (position, type_id, target_level) = row?;
        if position != result.len() || result.len() >= MAX_QUEUE {
            return Err(Error::Integrity("invalid skill queue positions".into()));
        }
        result.push(QueueEntry {
            type_id,
            target_level,
        });
    }
    Ok(result)
}
/// When settlement next has work for the pilot: a training level ends or a
/// booster expires, whichever is first.
pub(crate) fn next_wake(tx: &Transaction<'_>, character: i64) -> Result<Option<u64>> {
    let training = active(tx, character)?.map(|t| t.ends);
    let booster = boosters::next_expiry(tx, character)?;
    Ok(match (training, booster) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    })
}
/// Whether one of the pilot's boosters has expired by `now` and awaits settlement.
pub(crate) fn booster_due(tx: &Transaction<'_>, character: i64, now: u64) -> Result<bool> {
    boosters::any_due(tx, character, now)
}
pub(super) fn active(tx: &Transaction<'_>, character: i64) -> Result<Option<TrainingState>> {
    tx.prepare_cached("SELECT item_id,type_id,target_level,anchor_sp,started,ends,spm FROM active_skill_training WHERE character_id=?1")?.query_row([character],|r|Ok(TrainingState{item_id:sql_u64(r,0)?,type_id:r.get(1)?,target_level:r.get(2)?,anchor_sp:r.get(3)?,started:sql_u64(r,4)?,ends:sql_u64(r,5)?,sp_per_minute:r.get(6)?})).optional().map_err(Error::from)
}
fn emit(
    tx: &Transaction<'_>,
    character: i64,
    item: u64,
    kind: u32,
    level: u8,
    at: u64,
    event: SkillEventKind,
) -> Result<()> {
    let history_code = match event {
        SkillEventKind::Started => 36,
        SkillEventKind::Completed => 53,
        SkillEventKind::Paused => 38,
        SkillEventKind::Granted => 39,
    };
    record(
        tx,
        character,
        EventRecord {
            item,
            type_id: kind,
            level,
            at,
            kind: event,
            history_code,
            delivered: false,
            silent: false,
        },
    )
}
struct EventRecord {
    item: u64,
    type_id: u32,
    level: u8,
    at: u64,
    kind: SkillEventKind,
    history_code: u32,
    delivered: bool,
    silent: bool,
}
fn record(tx: &Transaction<'_>, character: i64, event: EventRecord) -> Result<()> {
    let count: i64 = tx.prepare_cached("SELECT count(*) FROM skill_events WHERE character_id=?1 AND delivered=0")?.query_row([character],
        |r| r.get(0),
    )?;
    if !event.delivered && count >= MAX_EVENTS {
        return Err(SkillRejection::EventBackpressure.into());
    }
    let points: f64 = tx.prepare_cached("SELECT sp FROM skill_progress WHERE item_id=?1 AND character_id=?2 AND type_id=?3")?.query_row(params![id(event.item)?, character, event.type_id],
        |r| r.get(0),
    )?;
    let (end, rate) = if event.kind == SkillEventKind::Started {
        let (end, rate): (i64, f64) = tx.prepare_cached("SELECT ends,spm FROM active_skill_training WHERE character_id=?1 AND item_id=?2")?.query_row(params![character, id(event.item)?],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        (Some(end), Some(rate))
    } else {
        (None, None)
    };
    tx.prepare_cached("INSERT INTO skill_events(character_id,item_id,type_id,level,occurred,kind,absolute_points,history_code,delivered,training_end,spm,silent) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)")?.execute(params![character,id(event.item)?,event.type_id,event.level,id(event.at)?,event.kind as i64,points,event.history_code,event.delivered,end,rate,event.silent])?;
    Ok(())
}
fn prerequisites(rules: &SkillRules, type_id: u32, skills: &[SkillProgress]) -> Result<()> {
    for required in rules.prerequisites(type_id).map_err(invalid)? {
        if !skills
            .iter()
            .any(|s| s.type_id == required.type_id && s.level >= required.level)
        {
            return Err(SkillRejection::QueuePrerequisites {
                skill: required.type_id,
                level: required.level,
            }
            .into());
        }
    }
    Ok(())
}
fn begin(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    rules: &SkillRules,
    at: u64,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
    sim_time: i64,
) -> Result<()> {
    let entries = queue(tx, character)?;
    let Some(first) = entries.first() else {
        return Ok(());
    };
    if let Some(profile) = entitlement(tx, account, rules)?
        && (profile.expired_at(at)
            || (profile.user_type == super::account_profile::USER_TYPE_TRIAL
                && rules.forbidden_on_trial(first.type_id)))
    {
        return Ok(());
    }
    let other: Option<i64> = tx
        .prepare_cached("SELECT character_id FROM active_skill_training WHERE account_id=?1")?.query_row([account],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(other) = other {
        if other != character {
            owned(
                tx,
                SkillRequest {
                    account_id: account as u64,
                    character_id: other as u64,
                    now_filetime: at,
                    at_sim_time: sim_time,
                    expected_context_revision: None,
                },
                rules,
            )?;
            let request = SkillRequest {
                account_id: account as u64,
                character_id: other as u64,
                now_filetime: at,
                at_sim_time: sim_time,
                expected_context_revision: None,
            };
            let seed = start_transition(tx, request, rules, evaluator.cloned())?;
            let settled = settle(tx, account, other, rules, id(at)?, evaluator, sim_time)?;
            let current = snapshot(tx, other, rules, settled, evaluator)?;
            complete_transition(tx, request, seed, current)?;
        }
        if tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM active_skill_training WHERE account_id=?1)")?.query_row([account],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(SkillRejection::AccountAlreadyTraining.into());
        }
    }
    let skills = progress(tx, character, rules)?;
    prerequisites(rules, first.type_id, &skills)?;
    let item = skills
        .iter()
        .find(|s| s.type_id == first.type_id)
        .ok_or(SkillRejection::QueueSkillNotUploaded)?;
    if first.target_level != item.level + 1 {
        return Err(Error::Integrity(
            "persisted skill queue level is not next".into(),
        ));
    }
    let rate = effective_attributes(tx, character, rules, at, evaluator)?
        .rate(rules.get(item.type_id).map_err(invalid)?)
        .map_err(invalid)?;
    let end = training_end(
        at,
        item.skill_points,
        rules
            .threshold(item.type_id, first.target_level)
            .map_err(invalid)?,
        rate,
    )
    .map_err(invalid)?;
    tx.prepare_cached("INSERT INTO active_skill_training VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")?.execute(params![
            account,
            character,
            id(item.item_id)?,
            item.type_id,
            first.target_level,
            item.skill_points,
            id(at)?,
            id(end)?,
            rate
        ],
    )?;
    tx.prepare_cached("UPDATE item_metadata SET flag_id=61 WHERE item_id=?1")?.execute([id(item.item_id)?],
    )?;
    emit(
        tx,
        character,
        item.item_id,
        item.type_id,
        first.target_level,
        at,
        SkillEventKind::Started,
    )
}
fn settle(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    rules: &SkillRules,
    now: i64,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
    sim_time: i64,
) -> Result<u64> {
    let clock = settlement_clock(tx, account, character, rules, now)?;
    let had_training = active(tx, character)?.is_some();
    if had_training && !tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM active_skill_training WHERE character_id=?1 AND account_id=?2)")?.query_row(params![character,account],|r|r.get::<_,bool>(0))? {return Err(Error::Integrity("training account changed".into()));}
    // Boosters expire on the wall clock, subscription or not. Training is settled up
    // to each expiry under the attributes it had, then continues under the new ones
    // (our reading: the rate follows the attributes in effect at each moment).
    for (item, expiry) in boosters::due(tx, character, clock.wall_now)? {
        let at = expiry.min(clock.effective).max(clock.last as u64);
        advance(tx, account, character, rules, &clock, at, evaluator, sim_time)?;
        boosters::retire(tx, account, character, item, expiry)?;
        rebase(tx, account, character, rules, at, evaluator, sim_time)?;
    }
    advance(tx, account, character, rules, &clock, clock.effective, evaluator, sim_time)?;
    crate::mark("settle");
    if clock.expired() {
        stop(tx, character, clock.effective, false)?;
    }
    if had_training && clock.wall_now != clock.last as u64 {
        touch(tx, character, clock.wall_now)?;
    }
    Ok(clock.wall_now)
}
/// Accrue training up to `until`, completing every level that ends by then and
/// starting the next queued one at its end.
#[allow(clippy::too_many_arguments)]
fn advance(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    rules: &SkillRules,
    clock: &SettlementClock,
    until: u64,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
    sim_time: i64,
) -> Result<()> {
    for _ in 0..=MAX_QUEUE {
        let Some(training) = active(tx, character)? else {
            break;
        };
        if clock.trial_forbids(rules, training.type_id) {
            stop(tx, character, clock.last as u64, false)?;
            break;
        }
        let skills = progress(tx, character, rules)?;
        let item = skills
            .iter()
            .find(|s| s.item_id == training.item_id && s.type_id == training.type_id)
            .ok_or(Error::Integrity("training item missing".into()))?;
        let entries = queue(tx, character)?;
        if !item.training
            || entries.first()
                != Some(&QueueEntry {
                    type_id: training.type_id,
                    target_level: training.target_level,
                })
            || skills.iter().filter(|s| s.training).count() != 1
        {
            return Err(Error::Integrity(
                "active training does not match skill queue".into(),
            ));
        }
        let target = rules
            .threshold(item.type_id, training.target_level)
            .map_err(invalid)?;
        if training_end(
            training.started,
            training.anchor_sp,
            target,
            training.sp_per_minute,
        )
        .map_err(invalid)?
            != training.ends
        {
            return Err(Error::Integrity("training interval changed".into()));
        }
        let sp = accrued_sp(&training, target, until);
        if sp < item.skill_points {
            return Err(Error::Integrity("skill training would lose points".into()));
        }
        // Do not charge idle time after the last queued level to the account.
        let through = until.min(training.ends);
        if through > training.started && through > clock.credited_through {
            credit_through(tx, account, through)?;
        }
        if sp != item.skill_points {
            tx.prepare_cached("UPDATE skill_progress SET sp=?2 WHERE item_id=?1")?.execute(params![id(item.item_id)?, sp],
            )?;
        }
        if until < training.ends {
            break;
        }
        tx.prepare_cached("DELETE FROM active_skill_training WHERE character_id=?1")?.execute([character],
        )?;
        tx.prepare_cached("UPDATE item_metadata SET flag_id=7 WHERE item_id=?1")?.execute([id(item.item_id)?],
        )?;
        emit(
            tx,
            character,
            item.item_id,
            item.type_id,
            training.target_level,
            training.ends,
            SkillEventKind::Completed,
        )?;
        // Reinsert at final ordinals; intermediate UPDATE collisions cannot occur.
        store_queue(tx, character, &entries[1..])?;
        begin(
            tx,
            account,
            character,
            rules,
            training.ends,
            evaluator,
            sim_time,
        )?;
    }
    Ok(())
}
/// After the pilot's attributes changed at `at` (a booster expired), restart active
/// training there when its rate changed, so it accrues at the new rate from then on.
fn rebase(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    rules: &SkillRules,
    at: u64,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
    sim_time: i64,
) -> Result<()> {
    let Some(training) = active(tx, character)? else {
        return Ok(());
    };
    let rate = effective_attributes(tx, character, rules, at, evaluator)?
        .rate(rules.get(training.type_id).map_err(invalid)?)
        .map_err(invalid)?;
    if rate == training.sp_per_minute {
        return Ok(());
    }
    stop(tx, character, at, true)?;
    begin(tx, account, character, rules, at, evaluator, sim_time)
}

/// Accrue training under the old implants before the pod-loss transaction
/// removes them. Restart the rate only after the new capsule is active.
pub(super) fn settle_before_pod_loss(
    tx: &Transaction<'_>,
    request: SkillRequest,
    rules: &SkillRules,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
) -> Result<u64> {
    let now = owned(tx, request, rules)?;
    settle(tx, id(request.account_id)?, id(request.character_id)?, rules, now, evaluator, request.at_sim_time)
}

pub(super) fn rebase_after_pod_loss(
    tx: &Transaction<'_>,
    request: SkillRequest,
    rules: &SkillRules,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
    at: u64,
) -> Result<()> {
    rebase(tx, id(request.account_id)?, id(request.character_id)?, rules, at, evaluator, request.at_sim_time)
}
/// Settlement's clock: wall time never runs back past the last settlement, and training
/// accrues only while the account's entitlement lasts.
struct SettlementClock {
    last: i64,
    credited_through: u64,
    wall_now: u64,
    effective: u64,
    entitlement: Option<super::account_profile::AccountProfile>,
}
impl SettlementClock {
    fn trial_forbids(&self, rules: &SkillRules, type_id: u32) -> bool {
        self.entitlement.as_ref().is_some_and(|profile| {
            profile.user_type == super::account_profile::USER_TYPE_TRIAL
                && rules.forbidden_on_trial(type_id)
        })
    }
    fn expired(&self) -> bool {
        self.entitlement
            .as_ref()
            .is_some_and(|profile| profile.expired_at(self.wall_now))
    }
}
fn settlement_clock(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    rules: &SkillRules,
    now: i64,
) -> Result<SettlementClock> {
    let (last, credited): (i64, i64) = tx.prepare_cached(
        "SELECT last_settled,coalesce(credited_through,0) FROM character_skill_state
         LEFT JOIN account_training_clock ON account_id=?2 WHERE character_id=?1",
    )?.query_row(params![character, account], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let entitlement = entitlement(tx, account, rules)?;
    let wall_now = now.max(last).max(credited) as u64;
    let effective = entitlement
        .as_ref()
        .and_then(|p| p.expires_filetime)
        .map_or(wall_now, |expiry| wall_now.min(expiry).max(last as u64));
    Ok(SettlementClock {
        last,
        credited_through: credited as u64,
        wall_now,
        effective,
        entitlement,
    })
}
fn credit_through(tx: &Transaction<'_>, account: i64, through: u64) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO account_training_clock(account_id,credited_through) VALUES(?1,?2)
         ON CONFLICT(account_id) DO UPDATE SET credited_through=excluded.credited_through
         WHERE credited_through<excluded.credited_through",
    )?.execute(params![account, id(through)?])?;
    Ok(())
}
/// The points a training skill holds at `effective`: accrued from its fixed anchor, and
/// short of its target until training ends.
fn accrued_sp(training: &TrainingState, target: u64, effective: u64) -> f64 {
    if effective >= training.ends {
        target as f64
    } else {
        (training.anchor_sp
            + (effective.saturating_sub(training.started) as f64 / FILETIME_MINUTE as f64)
                * training.sp_per_minute)
            .min((target as f64).next_down())
    }
}
fn touch(tx: &Transaction<'_>, character: i64, at: u64) -> Result<()> {
    tx.prepare_cached("UPDATE character_skill_state SET last_settled=?2 WHERE character_id=?1 AND last_settled<?2")?.execute(params![character,id(at)?])?;
    Ok(())
}
fn store_queue(tx: &Transaction<'_>, character: i64, entries: &[QueueEntry]) -> Result<()> {
    tx.prepare_cached("DELETE FROM skill_queue WHERE character_id=?1")?.execute([character])?;
    for (position, entry) in entries.iter().enumerate() {
        tx.prepare_cached("INSERT INTO skill_queue VALUES(?1,?2,?3,?4)")?.execute(params![
                character,
                position as i64,
                entry.type_id,
                entry.target_level
            ],
        )?;
    }
    tx.prepare_cached("UPDATE character_skill_state SET queue_revision=queue_revision+1 WHERE character_id=?1")?.execute([character],
    )?;
    Ok(())
}
fn stop(tx: &Transaction<'_>, character: i64, at: u64, silent: bool) -> Result<()> {
    if let Some(training) = active(tx, character)? {
        tx.prepare_cached("DELETE FROM active_skill_training WHERE character_id=?1")?.execute([character],
        )?;
        tx.prepare_cached("UPDATE item_metadata SET flag_id=7 WHERE item_id=?1")?.execute([id(training.item_id)?],
        )?;
        record(
            tx,
            character,
            EventRecord {
                item: training.item_id,
                type_id: training.type_id,
                level: training.target_level,
                at,
                kind: SkillEventKind::Paused,
                history_code: 38,
                delivered: false,
                silent,
            },
        )?;
    }
    Ok(())
}
fn change_attributes(
    tx: &Transaction<'_>,
    request: SkillRequest,
    attributes: TrainingAttributes,
    rules: &SkillRules,
    at: u64,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
) -> Result<()> {
    let character = id(request.character_id)?;
    let restart = active(tx, character)?.is_some();
    stop(tx, character, at, true)?;
    for (offset, value) in attributes.values().iter().enumerate() {
        tx.prepare_cached("UPDATE character_training_attributes SET value=?3 WHERE character_id=?1 AND attribute_id=?2")?.execute(params![character,164+offset as i64,value])?;
    }
    if restart {
        begin(
            tx,
            id(request.account_id)?,
            character,
            rules,
            at,
            evaluator,
            request.at_sim_time,
        )?;
    }
    touch(tx, character, at)
}

/// The entries of a queue that are still valid after the pilot's skills changed
/// outside it (a GM grant): levels the change completed drop out, everything
/// else keeps its order, and an entry the rules would now refuse is left out.
fn still_valid_queue(
    tx: &Transaction<'_>,
    character: i64,
    rules: &SkillRules,
    queued: &[QueueEntry],
    at: u64,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
) -> Result<Vec<QueueEntry>> {
    if queued.is_empty() {
        return Ok(Vec::new());
    }
    let attrs = effective_attributes(tx, character, rules, at, evaluator)?;
    let skills = progress(tx, character, rules)?;
    let levels: BTreeMap<u32, u8> = skills
        .iter()
        .map(|s| (s.type_id, s.level))
        .collect();
    let mut kept: Vec<QueueEntry> = Vec::with_capacity(queued.len());
    for entry in queued {
        if levels.get(&entry.type_id).is_some_and(|level| *level >= entry.target_level) {
            continue;
        }
        kept.push(*entry);
        if validate_queue_from_skills(rules, &skills, &kept, true, attrs).is_err() {
            kept.pop();
        }
    }
    Ok(kept)
}
fn validate_queue(
    tx: &Transaction<'_>,
    character: i64,
    rules: &SkillRules,
    entries: &[QueueEntry],
    new_schedule: bool,
    attrs: TrainingAttributes,
) -> Result<()> {
    validate_queue_size(entries)?;
    let skills = progress(tx, character, rules)?;
    validate_queue_from_skills(rules, &skills, entries, new_schedule, attrs)
}
fn validate_queue_size(entries: &[QueueEntry]) -> Result<()> {
    if entries.len() > MAX_QUEUE {
        return Err(SkillRejection::QueueTooManySkills {
            max: MAX_QUEUE as u32,
        }
        .into());
    }
    Ok(())
}
fn validate_queue_from_skills(
    rules: &SkillRules, skills: &[SkillProgress], entries: &[QueueEntry],
    new_schedule: bool, attrs: TrainingAttributes,
) -> Result<()> {
    validate_queue_size(entries)?;
    if entries.is_empty() { return Ok(()); }
    let mut points: BTreeMap<_, _> = skills.iter().map(|s| (s.type_id, s.skill_points)).collect();
    let mut seen = BTreeSet::new();
    // Test the start of each level against the continuous training time.
    // Rounding every earlier level up separately can add a spurious tick.
    let mut elapsed = 0.0;
    let mut correction = 0.0;
    for entry in entries {
        if !seen.insert((entry.type_id, entry.target_level)) {
            return Err(SkillRejection::QueueSkillAlreadyPresent.into());
        }
        if new_schedule && elapsed > (QUEUE_WINDOW as f64).next_up() {
            return Err(SkillRejection::QueueTooLong.into());
        }
        let from = *points
            .get(&entry.type_id)
            .ok_or(SkillRejection::QueueSkillNotUploaded)?;
        prerequisites(rules, entry.type_id, skills)?;
        let current = rules.level(entry.type_id, from).map_err(invalid)?;
        if entry.target_level > 5 {
            return Err(SkillRejection::QueuePastMaximum {
                type_id: entry.type_id,
            }
            .into());
        }
        if entry.target_level <= current {
            return Err(SkillRejection::QueuePreviouslyTrained.into());
        }
        if entry.target_level != current + 1 {
            return Err(SkillRejection::QueueLevelsOutOfOrder.into());
        }
        let target = rules
            .threshold(entry.type_id, entry.target_level)
            .map_err(invalid)?;
        let ticks = training_ticks(
            from,
            target,
            attrs
                .rate(rules.get(entry.type_id).map_err(invalid)?)
                .map_err(invalid)?,
        )
        .map_err(invalid)?;
        let add = ticks - correction;
        let sum = elapsed + add;
        correction = (sum - elapsed) - add;
        elapsed = sum;
        if elapsed >= i64::MAX as f64 {
            return Err(Error::Invalid("skill queue duration overflow"));
        }
        points.insert(entry.type_id, target as f64);
    }
    Ok(())
}
pub(super) fn snapshot(
    tx: &Transaction<'_>,
    character: i64,
    rules: &SkillRules,
    at: u64,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
) -> Result<SkillSnapshot> {
    let (revision, queue_revision, free_skill_points): (u64, u64, u64) = tx.prepare_cached("SELECT revision,queue_revision,free_sp FROM character_skill_state WHERE character_id=?1")?.query_row([character],
        |r| Ok((sql_u64(r, 0)?, sql_u64(r, 1)?, sql_u64(r, 2)?)),
    )?;
    let skills = progress(tx, character, rules)?;
    let training = active(tx, character)?;
    if skills.iter().filter(|s| s.training).count() != usize::from(training.is_some()) {
        return Err(Error::Integrity("training flag has no authority".into()));
    }
    let attributes = attributes(tx, character)?;
    let effective = effective_attributes_with_base(tx, character, rules, at, evaluator, attributes, Some(&skills))?;
    let queue = queue(tx, character)?;
    validate_queue_from_skills(rules, &skills, &queue, false, effective)?;
    let queue_end_filetime = if let Some(active) = &training {
        let mut end = active.ends;
        let mut points: BTreeMap<_, _> =
            skills.iter().map(|s| (s.type_id, s.skill_points)).collect();
        points.insert(
            active.type_id,
            rules
                .threshold(active.type_id, active.target_level)
                .map_err(invalid)? as f64,
        );
        for entry in queue.iter().skip(1) {
            let from = *points
                .get(&entry.type_id)
                .ok_or(Error::Integrity("queued skill missing".into()))?;
            let target = rules
                .threshold(entry.type_id, entry.target_level)
                .map_err(invalid)?;
            end = training_end(
                end,
                from,
                target,
                effective
                    .rate(rules.get(entry.type_id).map_err(invalid)?)
                    .map_err(invalid)?,
            )
            .map_err(invalid)?;
            points.insert(entry.type_id, target as f64);
        }
        Some(end)
    } else {
        None
    };
    Ok(SkillSnapshot {
        character_id: character as u64,
        revision,
        queue_revision,
        as_of_filetime: at,
        attributes,
        effective_attributes: effective,
        free_skill_points,
        skills,
        queue,
        training,
        queue_end_filetime,
        remap: remap_info(tx, character)?,
        booster_expiry: boosters::next_expiry(tx, character)?,
    })
}

type TransitionSeed = (Option<crate::dogma::SkillTransitionSeed>, i64);
fn valid_sim_time(request: SkillRequest) -> Result<()> {
    if request.at_sim_time <= 0 {
        return Err(Error::Invalid("invalid skill simulation time"));
    }
    Ok(())
}
fn start_transition(
    tx: &Transaction<'_>,
    request: SkillRequest,
    rules: &SkillRules,
    evaluator: Option<Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
) -> Result<TransitionSeed> {
    valid_sim_time(request)?;
    let character = id(request.character_id)?;
    let event_high: i64 = tx.prepare_cached("SELECT COALESCE(MAX(event_id),0) FROM skill_events WHERE character_id=?1")?.query_row([character],
        |r| r.get(0),
    )?;
    let before = snapshot(
        tx,
        character,
        rules,
        request.now_filetime,
        evaluator.as_ref(),
    )?;
    crate::mark("transition snapshot");
    let seed = crate::dogma::begin_skill_transition(tx, request, before, evaluator)?;
    crate::mark("transition seed");
    Ok((seed, event_high))
}
/// The pilot's dogma snapshot after settling, for a change that is refused while
/// training (an implant plugged in, a booster consumed). When nothing has been
/// written since the transition began (`changes` is the connection's change count
/// then; settling writes nothing without training or a due booster), the rows are
/// the ones the transition's own snapshot was read from: that snapshot is the
/// answer, at the settled time. Otherwise, or if the request's context is not the
/// pilot's, it is read again, refusals included.
#[allow(clippy::too_many_arguments)]
fn settled_dogma(
    tx: &Transaction<'_>,
    request: SkillRequest,
    rules: &SkillRules,
    seed: &TransitionSeed,
    changes: u64,
    at: u64,
    profile: &characters::CharacterStateSnapshot,
    evaluator: &Arc<dyn crate::dogma::DogmaTransitionEvaluator>,
) -> Result<crate::dogma::DockedDogmaSnapshot> {
    if tx.total_changes() == changes
        && request.expected_context_revision == Some(profile.context_revision)
        && let Some(seed) = seed.0.as_ref()
    {
        let mut kept = seed.before().clone();
        kept.skills.as_of_filetime = at;
        return Ok(kept);
    }
    let prior = snapshot(tx, id(request.character_id)?, rules, at, Some(evaluator))?;
    crate::dogma::snapshot_with_skills_in_transaction(tx, request, profile.context_revision, crate::dogma::MAX_ITEMS, prior)
}
fn complete_transition(
    tx: &Transaction<'_>,
    request: SkillRequest,
    seed: TransitionSeed,
    current: SkillSnapshot,
) -> Result<()> {
    tx.prepare_cached("UPDATE skill_events SET simulation_time=?3 WHERE character_id=?1 AND event_id>?2 AND simulation_time IS NULL AND delivered=0")?.execute(params![id(request.character_id)?,seed.1,request.at_sim_time])?;
    crate::mark("before dogma transition");
    crate::dogma::finish_skill_transition(tx, request, seed.0, current, request.at_sim_time)?;
    crate::mark("dogma transition");
    Ok(())
}

/// Prepared under the old account entitlement and completed only after the
/// subscription profile update, before the same SQLite transaction commits.
pub(super) struct SubscriptionSkillTransition {
    request: SkillRequest,
    seed: TransitionSeed,
    snapshot: SkillSnapshot,
}
pub(super) fn prepare_subscription_transition(
    tx: &Transaction<'_>,
    account: u64,
    character: u64,
    now: u64,
    sim_time: i64,
    rules: &SkillRules,
    evaluator: Option<Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
) -> Result<SubscriptionSkillTransition> {
    let request = SkillRequest {
        account_id: account,
        character_id: character,
        now_filetime: now,
        at_sim_time: sim_time,
        expected_context_revision: None,
    };
    let at = owned(tx, request, rules)?;
    let seed = start_transition(tx, request, rules, evaluator.clone())?;
    let settled = settle(
        tx,
        id(account)?,
        id(character)?,
        rules,
        at,
        evaluator.as_ref(),
        sim_time,
    )?;
    stop(tx, id(character)?, settled, false)?;
    touch(tx, id(character)?, settled)?;
    let snapshot = snapshot(tx, id(character)?, rules, settled, evaluator.as_ref())?;
    Ok(SubscriptionSkillTransition {
        request,
        seed,
        snapshot,
    })
}
pub(super) fn finish_subscription_transition(
    tx: &Transaction<'_>,
    transition: SubscriptionSkillTransition,
) -> Result<()> {
    complete_transition(tx, transition.request, transition.seed, transition.snapshot)
}

/// Settle under the old entitlement before extending it, without pausing a
/// queue that remains valid under the new paid entitlement.
pub(super) fn prepare_entitlement_extension(
    tx: &Transaction<'_>, account: u64, character: u64, now: u64, sim_time: i64,
    rules: &SkillRules, evaluator: Option<Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
) -> Result<SubscriptionSkillTransition> {
    let request=SkillRequest {account_id:account,character_id:character,now_filetime:now,at_sim_time:sim_time,expected_context_revision:None};
    let at=owned(tx,request,rules)?;
    let seed=start_transition(tx,request,rules,evaluator.clone())?;
    let settled=settle(tx,id(account)?,id(character)?,rules,at,evaluator.as_ref(),sim_time)?;
    let snapshot=snapshot(tx,id(character)?,rules,settled,evaluator.as_ref())?;
    Ok(SubscriptionSkillTransition {request,seed,snapshot})
}
pub(super) fn current_snapshot_in_transaction(
    tx: &Transaction<'_>,
    request: SkillRequest,
    rules: &SkillRules,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
) -> Result<SkillSnapshot> {
    owned(tx, request, rules)?;
    let at: i64 = tx.prepare_cached("SELECT last_settled FROM character_skill_state WHERE character_id=?1")?.query_row([id(request.character_id)?],
        |r| r.get(0),
    )?;
    if at <= 0 {
        return Err(Error::IncompleteCharacterProfile);
    }
    snapshot(tx, id(request.character_id)?, rules, at as u64, evaluator)
}
/// Where a settled skill read runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Settlement {
    /// A reader: reports what settlement would, or nothing when settlement has work.
    Read,
    /// The writer: settles whatever is due.
    Write,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Observation {
    Read,
    Write,
    // The caller will only learn the next deadline. No points are
    // reported, so there is no new training credit to make durable.
    Deadline,
}

pub enum TrainingWake {
    Settle,
    Idle(Option<u64>),
}

/// Reuse every guard on a normal skill read, including the training
/// anchor, subscription, expiry, queue head, SP threshold and Dogma.
/// Never let the uncredited projection leave this function.
pub(super) fn training_wake(
    tx: &Transaction<'_>,
    request: SkillRequest,
    rules: &SkillRules,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
) -> Result<TrainingWake> {
    Ok(match unsettled_snapshot(tx, request, rules, evaluator, Observation::Deadline)? {
        Some(snapshot) => TrainingWake::Idle(snapshot.next_wake()),
        None => TrainingWake::Settle,
    })
}

impl Storage {
    /// The skill pump already drained any previous publication. A move
    /// retargets it without reading an exposed SP balance a second time.
    pub fn training_wake(&self, request: SkillRequest, rules: Arc<SkillRules>) -> Result<TrainingWake> {
        let evaluator = self.dogma_transition_evaluator()?;
        self.read(move |db| {
            let tx = db.transaction()?;
            let wake = training_wake(&tx, request, &rules, evaluator.as_ref())?;
            tx.commit()?;
            Ok(wake)
        })
    }
}
/// Project from the fixed anchor without rewriting skill items or starting a
/// Dogma transition. Before exposing new points, the writer records only the
/// account time they represent. Idle and repeated reads stay on readers.
fn unsettled_snapshot(
    tx: &Transaction<'_>,
    request: SkillRequest,
    rules: &SkillRules,
    evaluator: Option<&Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
    on: Observation,
) -> Result<Option<SkillSnapshot>> {
    let now = owned(tx, request, rules)?;
    valid_sim_time(request)?;
    let (account, character) = (id(request.account_id)?, id(request.character_id)?);
    // Keeps the settled read's refusal while an earlier transition is undelivered.
    crate::dogma::skill_dogma_ready(tx, character, evaluator)?;
    let clock = settlement_clock(tx, account, character, rules, now)?;
    // An expired booster is retired by the writer, with its dogma transition.
    if boosters::any_due(tx, character, clock.wall_now)? {
        return Ok(None);
    }
    let Some(training) = active(tx, character)? else {
        // Stops and completions act only on training: settlement would change nothing.
        return snapshot(tx, character, rules, clock.wall_now, evaluator).map(Some);
    };
    if clock.trial_forbids(rules, training.type_id)
        || clock.expired()
        || clock.effective >= training.ends
    {
        return Ok(None);
    }
    let advances = clock.effective > training.started && clock.effective > clock.credited_through;
    if advances && on == Observation::Read {
        return Ok(None);
    }
    // Any inconsistency below is left to settlement, which refuses it as integrity.
    let same_account: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM active_skill_training WHERE character_id=?1 AND account_id=?2)")?.query_row(params![character, account],
        |r| r.get(0),
    )?;
    let target = rules
        .threshold(training.type_id, training.target_level)
        .map_err(invalid)?;
    if !same_account
        || training_end(
            training.started,
            training.anchor_sp,
            target,
            training.sp_per_minute,
        )
        .map_err(invalid)?
            != training.ends
    {
        return Ok(None);
    }
    let mut result = snapshot(tx, character, rules, clock.wall_now, evaluator)?;
    if result.queue.first()
        != Some(&QueueEntry {
            type_id: training.type_id,
            target_level: training.target_level,
        })
    {
        return Ok(None);
    }
    let sp = accrued_sp(&training, target, clock.effective);
    let Some(skill) = result.skills.iter_mut().find(|s| {
        s.training && s.item_id == training.item_id && s.type_id == training.type_id
    }) else {
        return Ok(None);
    };
    if sp < skill.skill_points
        || rules
            .granted_level(skill.type_id, sp, None)
            .map_err(invalid)?
            != skill.level
    {
        return Ok(None);
    }
    skill.skill_points = sp;
    if advances && on == Observation::Write {
        credit_through(tx, account, clock.effective)?;
    }
    Ok(Some(result))
}
/// A settled snapshot where `on` allows: on a reader, `None` when settlement has work.
pub(super) fn settled_snapshot_on(
    tx: &Transaction<'_>,
    request: SkillRequest,
    rules: &SkillRules,
    evaluator: Option<Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
    on: Settlement,
) -> Result<Option<SkillSnapshot>> {
    match on {
        Settlement::Read => unsettled_snapshot(tx, request, rules, evaluator.as_ref(), Observation::Read),
        Settlement::Write => settled_snapshot(tx, request, rules, evaluator).map(Some),
    }
}
/// The writer advances the account clock for new observations. Completions
/// and other changes still settle with their Dogma transition.
pub(super) fn settled_snapshot(
    tx: &Transaction<'_>,
    request: SkillRequest,
    rules: &SkillRules,
    evaluator: Option<Arc<dyn crate::dogma::DogmaTransitionEvaluator>>,
) -> Result<SkillSnapshot> {
    if let Some(result) = unsettled_snapshot(tx, request, rules, evaluator.as_ref(), Observation::Write)? {
        return Ok(result);
    }
    let now = owned(tx, request, rules)?;
    let seed = start_transition(tx, request, rules, evaluator.clone())?;
    let at = settle(
        tx,
        id(request.account_id)?,
        id(request.character_id)?,
        rules,
        now,
        evaluator.as_ref(),
        request.at_sim_time,
    )?;
    let result = snapshot(tx, id(request.character_id)?, rules, at, evaluator.as_ref())?;
    complete_transition(tx, request, seed, result.clone())?;
    Ok(result)
}

pub(super) fn initialize_character_skills(
    tx: &Transaction<'_>,
    character: i64,
    manifest: &StarterSkillManifest,
    at: u64,
    static_ids: &characters::StaticIdCheck,
) -> Result<()> {
    let rules = manifest.rules();
    check_source(tx, rules)?;
    tx.prepare_cached("INSERT INTO character_skill_state VALUES(?1,?2,?3,?4,?5,?6,1,1,?7,0,?8,NULL)")?.execute(params![
            character,
            manifest.version(),
            manifest.identity().as_slice(),
            rules.identity().as_slice(),
            id(rules.generation())?,
            rules.manifest_sha256().as_slice(),
            id(at)?,
            INITIAL_FREE_REMAPS
        ],
    )?;
    for (offset, value) in manifest.attributes().values().iter().enumerate() {
        tx.prepare_cached("INSERT INTO character_training_attributes VALUES(?1,?2,?3)")?.execute(params![character, 164 + offset as i64, value],
        )?;
    }
    for grant in manifest.grants() {
        let item = inject(tx, character, *grant, rules, static_ids)?;
        record(
            tx,
            character,
            EventRecord {
                item,
                type_id: grant.type_id,
                level: grant.level,
                at,
                kind: SkillEventKind::Granted,
                history_code: 33,
                delivered: true,
                silent: false,
            },
        )?;
    }
    Ok(())
}
fn inject(
    tx: &Transaction<'_>,
    character: i64,
    grant: SkillGrant,
    rules: &SkillRules,
    static_ids: &characters::StaticIdCheck,
) -> Result<u64> {
    let item = characters::allocate_skill_item(tx, static_ids)?;
    tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?3,1)")?.execute(params![item, grant.type_id, character],
    )?;
    tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,7,1)")?.execute([item])?;
    let points = rules
        .grant_points(grant.type_id, grant.level)
        .map_err(invalid)? as f64;
    let explicit_level = rules
        .has_explicit_granted_level(grant.type_id)
        .then_some(grant.level);
    tx.prepare_cached("INSERT INTO skill_progress(item_id,character_id,type_id,sp,granted_level) VALUES(?1,?2,?3,?4,?5)")?.execute(params![item,character,grant.type_id,points,explicit_level])?;
    Ok(item as u64)
}

impl Storage {
    /// Revision-only baseline for an edit. The edit checks this again in its
    /// writing transaction and validates/settles every affected skill there.
    /// Ownership, selected context and source identity are checked here too;
    /// acquiring a revision does not rebuild a full Dogma world or settle time.
    pub fn current_skill_revision(&self, request: SkillRequest, rules: Arc<SkillRules>) -> Result<u64> {
        self.read(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            owned(&tx, request, &rules)?;
            let (revision, settled): (i64, i64) = tx.prepare_cached(
                "SELECT revision,last_settled FROM character_skill_state WHERE character_id=?1"
            )?.query_row([id(request.character_id)?], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if revision <= 0 || settled <= 0 { return Err(Error::IncompleteCharacterProfile); }
            tx.commit()?;
            Ok(revision as u64)
        })
    }
    /// Read the committed skill revision and facts without performing settlement.
    pub fn current_skills_snapshot(
        &self,
        request: SkillRequest,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        let evaluator = self.dogma_transition_evaluator()?;
        self.read(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let result = current_snapshot_in_transaction(&tx, request, &rules, evaluator.as_ref())?;
            tx.commit()?;
            Ok(result)
        })
    }
    pub fn skills_snapshot(
        &self,
        request: SkillRequest,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        let evaluator = self.dogma_transition_evaluator()?;
        self.read_settled_skills(request, Arc::clone(&rules), move |tx, on| {
            settled_snapshot_on(tx, request, &rules, evaluator.clone(), on)
        })
    }
    pub fn replace_skill_queue(
        &self,
        update: QueueUpdate,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        self.edit_skill_queue(update.request, update.expected_revision, QueueEdit::Replace(update.queue), rules)
    }
    pub fn append_skill_queue(
        &self,
        request: SkillRequest,
        expected_revision: u64,
        entry: QueueEntry,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        self.edit_skill_queue(request, expected_revision, QueueEdit::Append(entry), rules)
    }
    fn edit_skill_queue(
        &self,
        request: SkillRequest,
        expected_revision: u64,
        edit: QueueEdit,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = owned(&tx, request, &rules)?;
            let seed = start_transition(&tx, request, &rules, evaluator.clone())?;
            mutable(&tx, request, &rules)?;
            let character = id(request.character_id)?;
            let account = id(request.account_id)?;
            revision(&tx, character, expected_revision)?;
            let at = settle(
                &tx,
                account,
                character,
                &rules,
                now,
                evaluator.as_ref(),
                request.at_sim_time,
            )?;
            // A level can have finished since the service observed the revision.
            // Append to the remaining queue inside this same settlement.
            let entries = match edit {
                QueueEdit::Replace(entries) => entries,
                QueueEdit::Append(entry) => {
                    let mut entries = queue(&tx, character)?;
                    entries.push(entry);
                    entries
                }
            };
            check_training_entitlement(&tx, account, &rules, at, &entries)?;
            let effective = effective_attributes(&tx, character, &rules, at, evaluator.as_ref())?;
            validate_queue(&tx, character, &rules, &entries, true, effective)?;
            stop(&tx, character, at, true)?;
            store_queue(&tx, character, &entries)?;
            begin(
                &tx,
                account,
                character,
                &rules,
                at,
                evaluator.as_ref(),
                request.at_sim_time,
            )?;
            touch(&tx, character, at)?;
            let result = snapshot(&tx, character, &rules, at, evaluator.as_ref())?;
            complete_transition(&tx, request, seed, result.clone())?;
            tx.commit()?;
            Ok(result)
        })
    }
    pub fn start_skill_training(
        &self,
        request: SkillRequest,
        expected_revision: u64,
        type_id: u32,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = owned(&tx, request, &rules)?;
            let seed = start_transition(&tx, request, &rules, evaluator.clone())?;
            mutable(&tx, request, &rules)?;
            let character = id(request.character_id)?;
            let account = id(request.account_id)?;
            revision(&tx, character, expected_revision)?;
            check_training_entitlement(
                &tx,
                account,
                &rules,
                request.now_filetime,
                &[QueueEntry {
                    type_id,
                    target_level: 1,
                }],
            )?;
            let at = settle(
                &tx,
                account,
                character,
                &rules,
                now,
                evaluator.as_ref(),
                request.at_sim_time,
            )?;
            let skills = progress(&tx, character, &rules)?;
            let level = skills
                .iter()
                .find(|s| s.type_id == type_id)
                .ok_or(SkillRejection::QueueSkillNotUploaded)?
                .level;
            let first = QueueEntry {
                type_id,
                target_level: level
                    .checked_add(1)
                    .ok_or(Error::Invalid("invalid level"))?,
            };
            let existing = queue(&tx, character)?;
            let entries = if existing.first() == Some(&first) {
                existing
            } else {
                vec![first]
            };
            let effective = effective_attributes(&tx, character, &rules, at, evaluator.as_ref())?;
            validate_queue(&tx, character, &rules, &entries, true, effective)?;
            stop(&tx, character, at, true)?;
            store_queue(&tx, character, &entries)?;
            begin(
                &tx,
                account,
                character,
                &rules,
                at,
                evaluator.as_ref(),
                request.at_sim_time,
            )?;
            touch(&tx, character, at)?;
            let result = snapshot(&tx, character, &rules, at, evaluator.as_ref())?;
            complete_transition(&tx, request, seed, result.clone())?;
            tx.commit()?;
            Ok(result)
        })
    }
    pub fn pause_skill_training(
        &self,
        request: SkillRequest,
        expected_revision: u64,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = owned(&tx, request, &rules)?;
            let seed = start_transition(&tx, request, &rules, evaluator.clone())?;
            let character = id(request.character_id)?;
            revision(&tx, character, expected_revision)?;
            let at = settle(
                &tx,
                id(request.account_id)?,
                character,
                &rules,
                now,
                evaluator.as_ref(),
                request.at_sim_time,
            )?;
            stop(&tx, character, at, false)?;
            touch(&tx, character, at)?;
            let result = snapshot(&tx, character, &rules, at, evaluator.as_ref())?;
            complete_transition(&tx, request, seed, result.clone())?;
            tx.commit()?;
            Ok(result)
        })
    }
    pub fn set_training_attributes(
        &self,
        request: SkillRequest,
        expected_revision: u64,
        attributes: TrainingAttributes,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = owned(&tx, request, &rules)?;
            let seed = start_transition(&tx, request, &rules, evaluator.clone())?;
            mutable(&tx, request, &rules)?;
            let character = id(request.character_id)?;
            revision(&tx, character, expected_revision)?;
            let at = settle(
                &tx,
                id(request.account_id)?,
                character,
                &rules,
                now,
                evaluator.as_ref(),
                request.at_sim_time,
            )?;
            change_attributes(&tx, request, attributes, &rules, at, evaluator.as_ref())?;
            let result = snapshot(&tx, character, &rules, at, evaluator.as_ref())?;
            complete_transition(&tx, request, seed, result.clone())?;
            tx.commit()?;
            Ok(result)
        })
    }
    pub fn grant_skills(&self, command: GrantSkills) -> Result<SkillSnapshot> {
        if command.operation.is_empty()
            || command.operation.len() > 128
            || command.operation.as_bytes().contains(&0)
        {
            return Err(Error::Invalid("invalid skill grant operation"));
        }
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let request=command.request;
            let rules=command.manifest.rules();
            let now=owned(&tx,request,rules)?;
            let seed=start_transition(&tx,request,rules,evaluator.clone())?;
            let character=id(request.character_id)?;
            let account=id(request.account_id)?;
            let prior:Option<(i64,i64,Vec<u8>)>=tx.prepare_cached("SELECT account_id,character_id,manifest_sha256 FROM skill_grant_receipts WHERE operation=?1")?.query_row([&command.operation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            if let Some(prior)=prior {
                if prior!=(account,character,command.manifest.identity().to_vec()) {return Err(Error::Conflict("skill grant retry differs"));}
                let at=settle(&tx,account,character,rules,now,evaluator.as_ref(),request.at_sim_time)?;
                let result=snapshot(&tx,character,rules,at,evaluator.as_ref())?;
                complete_transition(&tx,request,seed,result.clone())?;
                tx.commit()?;
                return Ok(result);
            }
            mutable(&tx,request,rules)?;
            revision(&tx,character,command.expected_revision)?;
            let at=settle(&tx,account,character,rules,now,evaluator.as_ref(),request.at_sim_time)?;
            // The pilot's queue survives a grant: training pauses while the levels
            // change and resumes after with every entry the grant did not complete.
            let queued=queue(&tx,character)?;
            stop(&tx,character,at,true)?;
            store_queue(&tx,character,&[])?;
            let static_ids=characters::StaticIdCheck::load(&tx)?;
            let existing=progress(&tx,character,rules)?;
            let added=command.manifest.grants().iter().filter(|g|!existing.iter().any(|s|s.type_id==g.type_id)).count();
            if existing.len()+added>MAX_CHARACTER_SKILLS {return Err(Error::Conflict("too many injected skills"));}
            for grant in command.manifest.grants() {
                let target=rules.grant_points(grant.type_id,grant.level).map_err(invalid)? as f64;
                let item=if let Some(item)=existing.iter().find(|s|s.type_id==grant.type_id) {
                    if rules.has_explicit_granted_level(grant.type_id) {
                        if item.level>=grant.level {continue;}
                        tx.prepare_cached("UPDATE skill_progress SET granted_level=?2,sp=?3 WHERE item_id=?1")?.execute(params![id(item.item_id)?,grant.level,target])?;
                    } else {
                        if item.skill_points>=target {continue;}
                        tx.prepare_cached("UPDATE skill_progress SET sp=?2 WHERE item_id=?1")?.execute(params![id(item.item_id)?,target])?;
                    }
                    item.item_id
                } else {inject(&tx,character,*grant,rules,&static_ids)?};
                emit(&tx,character,item,grant.type_id,grant.level,at,SkillEventKind::Granted)?;
            }
            tx.prepare_cached("INSERT INTO skill_grant_receipts VALUES(?1,?2,?3,?4)")?.execute(params![command.operation,account,character,command.manifest.identity().as_slice()])?;
            let kept=still_valid_queue(&tx,character,rules,&queued,at,evaluator.as_ref())?;
            if !kept.is_empty() {
                store_queue(&tx,character,&kept)?;
                begin(&tx,account,character,rules,at,evaluator.as_ref(),request.at_sim_time)?;
            }
            touch(&tx,character,at)?;
            let result=snapshot(&tx,character,rules,at,evaluator.as_ref())?;
            complete_transition(&tx,request,seed,result.clone())?;
            tx.commit()?;
            Ok(result)
        })
    }
    pub fn respec_character(
        &self,
        request: SkillRequest,
        expected_revision: u64,
        new_attributes: TrainingAttributes,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        validate_remap(new_attributes)?;
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = owned(&tx, request, &rules)?;
            let seed=start_transition(&tx,request,&rules,evaluator.clone())?;
            mutable(&tx, request, &rules)?;
            let character = id(request.character_id)?;
            revision(&tx, character, expected_revision)?;
            let at = settle(&tx, id(request.account_id)?, character, &rules, now,evaluator.as_ref(),request.at_sim_time)?;
            if attributes(&tx, character)? != new_attributes {
                let info = remap_info(&tx, character)?;
                let (free, next) = if info.next_timed_respec.is_none_or(|next| next <= at) {
                    let next = at.checked_add(REMAP_INTERVAL).filter(|n| *n <= i64::MAX as u64).ok_or(Error::Invalid("remap time overflow"))?;
                    (info.free_respecs, Some(next))
                } else if info.free_respecs > 0 {
                    (info.free_respecs-1, info.next_timed_respec)
                } else {
                    return Err(SkillRejection::RespecTooSoon{next_time:info.next_timed_respec.expect("checked unavailable remap")}.into());
                };
                tx.prepare_cached("UPDATE character_skill_state SET free_remaps=?2,next_timed_remap=?3 WHERE character_id=?1")?.execute(params![character,free,next.map(id).transpose()?])?;
                change_attributes(&tx, request, new_attributes, &rules, at,evaluator.as_ref())?;
            }
            let result = snapshot(&tx, character, &rules, at, evaluator.as_ref())?;
            complete_transition(&tx,request,seed,result.clone())?;
            tx.commit()?;
            Ok(result)
        })
    }
    pub fn skill_history(
        &self,
        request: SkillRequest,
        rules: Arc<SkillRules>,
    ) -> Result<Vec<SkillHistoryEntry>> {
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now = owned(&tx, request, &rules)?;
            let seed=start_transition(&tx,request,&rules,evaluator.clone())?;
            let character = id(request.character_id)?;
            settle(&tx, id(request.account_id)?, character, &rules, now,evaluator.as_ref(),request.at_sim_time)?;
            let result = {
                // The stock client supplies its own fallback label for event
                // types without a dedicated display string, including 33/56.
                let mut query = tx.prepare_cached("SELECT occurred,type_id,history_code,absolute_points FROM skill_events WHERE character_id=?1 ORDER BY event_id DESC LIMIT ?2")?;
                let rows = query.query_map(params![character,HISTORY_TAIL], |row| Ok(SkillHistoryEntry {
                    log_date: sql_u64(row,0)?, skill_type_id: row.get(1)?, event_type_id: row.get(2)?, absolute_points: row.get(3)?,
                }))?;
                rows.collect::<std::result::Result<Vec<_>,_>>()?
            };
            let current=snapshot(&tx,character,&rules,request.now_filetime,evaluator.as_ref())?;
            complete_transition(&tx,request,seed,current)?;
            tx.commit()?;
            Ok(result)
        })
    }
    pub fn pending_skill_events(
        &self,
        account_id: u64,
        character_id: u64,
        limit: usize,
    ) -> Result<Vec<SkillEvent>> {
        if !(1..=256).contains(&limit) {
            return Err(Error::Invalid("invalid skill event limit"));
        }
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.read(move |conn| {
            let tx=conn.transaction()?;
            characters::owned_character(&tx,account,character)?;
            let result={
                let mut q=tx.prepare_cached("SELECT e.event_id,e.item_id,e.type_id,e.level,e.occurred,e.kind,e.absolute_points,e.history_code,e.training_end,e.spm,e.silent,e.simulation_time,f.remaining FROM skill_events e LEFT JOIN skill_free_point_events f ON f.event_id=e.event_id WHERE e.character_id=?1 AND e.delivered=0 ORDER BY e.event_id LIMIT ?2")?;
            let rows=q.query_map(params![character,limit as i64],|r|Ok((sql_u64(r,0)?,sql_u64(r,1)?,r.get(2)?,r.get(3)?,sql_u64(r,4)?,r.get::<_,i64>(5)?,r.get::<_,f64>(6)?,r.get::<_,u32>(7)?,sql_optional_u64(r,8)?,r.get::<_,Option<f64>>(9)?,r.get::<_,bool>(10)?,r.get::<_,Option<i64>>(11)?,sql_optional_u64(r,12)?)))?;
                let mut result=Vec::new();
                for row in rows {
                    let(id,item_id,type_id,level,occurred,kind,absolute_points,history_code,training_end,sp_per_minute,silent,simulation_time,free_points_remaining)=row?;
                    let kind=match kind {1=>SkillEventKind::Started,2=>SkillEventKind::Completed,3=>SkillEventKind::Paused,4=>SkillEventKind::Granted,_=>return Err(Error::Integrity("unknown skill event".into()))};
                    if (history_code==307)!=free_points_remaining.is_some() {return Err(Error::Integrity("free skill-point event missing its balance".into()));}
                    result.push(SkillEvent{id,item_id,type_id,level,occurred,kind,absolute_points,history_code,training_end,sp_per_minute,silent,simulation_time,free_points_remaining});
                }
                result
            };
            tx.commit()?;
            Ok(result)
        })
    }
    pub fn ack_skill_events(
        &self,
        account_id: u64,
        character_id: u64,
        through_id: u64,
    ) -> Result<()> {
        let (account, character, through) = (id(account_id)?, id(character_id)?, id(through_id)?);
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            characters::owned_character(&tx, account, character)?;
            tx.prepare_cached("UPDATE skill_events SET delivered=1 WHERE character_id=?1 AND event_id<=?2 AND delivered=0")?.execute(params![character, through],
            )?;
            tx.prepare_cached("DELETE FROM skill_events WHERE character_id=?1 AND delivered=1 AND event_id NOT IN(SELECT event_id FROM skill_events WHERE character_id=?1 ORDER BY event_id DESC LIMIT ?2)")?.execute(params![character,HISTORY_TAIL])?;
            tx.commit()?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture, skill_manifest};
    use tempfile::tempdir;

    fn request(character_id: u64, now: u64) -> SkillRequest {
        SkillRequest {
            account_id: 1,
            character_id,
            now_filetime: now,
            at_sim_time: i64::try_from(now).unwrap(),
            expected_context_revision: None,
        }
    }
    fn entries() -> Vec<QueueEntry> {
        vec![
            QueueEntry {
                type_id: 3300,
                target_level: 2,
            },
            QueueEntry {
                type_id: 3300,
                target_level: 3,
            },
            QueueEntry {
                type_id: 3301,
                target_level: 2,
            },
        ]
    }

    #[test]
    fn append_settles_finished_levels_before_extending_the_queue() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("append.sqlite"))?;
        let pilot = db.create_character_transaction(command(1, "Append Pilot", 1))?.character_id;
        let rules = Arc::clone(skill_manifest().rules());
        let start = request(pilot, 1);
        let revision = db.current_skill_revision(start, rules.clone())?;
        let first = db.start_skill_training(start, revision, 3300, rules.clone())?;
        let after = request(pilot, first.training.unwrap().ends + 1);
        let entry = QueueEntry { type_id: 3301, target_level: 2 };
        let next = db.append_skill_queue(after, first.revision, entry, rules.clone())?;
        assert_eq!(next.queue, [entry]);
        assert_eq!(next.training.unwrap().started, after.now_filetime);
        assert_eq!(next.skills[0].level, 2);
        assert!(matches!(
            db.append_skill_queue(after, first.revision, entry, rules),
            Err(Error::SkillRejected(SkillRejection::StaleSnapshot))
        ));
        assert_eq!(db.pending_skill_events(1, pilot, 16)?.iter()
            .filter(|event| event.kind == SkillEventKind::Completed).count(), 1);
        db.shutdown()
    }

    #[test]
    fn displayed_points_and_account_minutes_survive_clock_reversal_and_reopen() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("training-clock.sqlite");
        let db = fixture(&path)?;
        let a = db.create_character_transaction(command(1, "First Timer", 1))?.character_id;
        let b = db.create_character_transaction(command(1, "Second Timer", 2))?.character_id;
        let rules = Arc::clone(skill_manifest().rules());
        let at = |pilot, wall: u64, sim: u64| SkillRequest {
            at_sim_time: (1 + sim * FILETIME_MINUTE) as i64,
            ..request(pilot, 1 + wall * FILETIME_MINUTE)
        };
        let rev = db.current_skill_revision(at(a, 0, 0), rules.clone())?;
        let started = db.start_skill_training(at(a, 0, 0), rev, 3300, rules.clone())?;
        let ends = started.training.as_ref().unwrap().ends;
        db.start_ledger();
        // Moves should not durably charge an account for unpublished
        // fractions of a level. Completion still needs full settlement.
        assert!(matches!(
            db.training_wake(at(a, 10, 10), rules.clone())?,
            TrainingWake::Idle(Some(end)) if end == ends
        ));
        assert!(matches!(
            db.training_wake(SkillRequest { now_filetime: ends, ..at(a, 10, 10) }, rules.clone())?,
            TrainingWake::Settle
        ));
        assert!(db.take_ledger().iter().all(|cost| !cost.writer));
        let displayed = db.skills_snapshot(at(a, 10, 10), rules.clone())?;
        assert!(db.take_ledger().iter().any(|cost| cost.writer && cost.jobs > cost.unchanged));
        assert_eq!(displayed.skills[0].skill_points, 550.0);
        assert_eq!(displayed.revision, started.revision);
        db.shutdown()?;
        drop(db);
        let db = Storage::open(&path, 4)?;
        let earlier = db.skills_snapshot(at(a, 5, 11), rules.clone())?;
        assert_eq!(earlier.skills, displayed.skills);
        let paused = db.pause_skill_training(at(a, 5, 12), earlier.revision, rules.clone())?;
        assert_eq!(paused.skills[0].skill_points, 550.0);
        let rev = db.current_skill_revision(at(b, 5, 13), rules.clone())?;
        let started = db.start_skill_training(at(b, 5, 13), rev, 3300, rules.clone())?;
        assert_eq!(started.training.unwrap().started, at(b, 10, 13).now_filetime);
        let same = db.skills_snapshot(at(b, 10, 18), rules.clone())?;
        assert_eq!(same.skills[0].skill_points, 250.0);
        let done = db.pause_skill_training(at(b, 30, 38), same.revision, rules.clone())?;
        assert_eq!(done.skills[0].skill_points, 850.0);
        db.shutdown()?;
        drop(db);
        let db = Storage::open(&path, 4)?;
        let saved = |who| db.skills_snapshot(at(who, 60, 68), rules.clone());
        assert_eq!(saved(a)?.total_skill_points() + saved(b)?.total_skill_points(), 1000.0 + 900.0);
        db.shutdown()
    }

    #[test]
    fn queue_start_window_counts_fractional_ticks_only_once() -> Result<()> {
        let rules = skill_manifest();
        let attrs = TrainingAttributes::new([17.0, 17.0, 20.0, 27.0, 18.0]).unwrap();
        let mut skills = [
            SkillProgress { item_id: 1, type_id: 3300, skill_points: 1415.0, level: 2, training: false },
            SkillProgress { item_id: 2, type_id: 3301, skill_points: 0.0, level: 0, training: false },
        ];
        let queue = [(3300, 3), (3300, 4), (3301, 1), (3301, 2), (3301, 3), (3301, 4)]
            .map(|(type_id, target_level)| QueueEntry { type_id, target_level });
        // 51,840 points at 36 SP/min. The sixth level starts exactly one day later.
        validate_queue_from_skills(rules.rules(), &skills, &queue, true, attrs)?;
        skills[0].skill_points += 1.0;
        validate_queue_from_skills(rules.rules(), &skills, &queue, true, attrs)?;
        let slower = TrainingAttributes::new([17.0, 17.0, 21.0, 26.0, 18.0]).unwrap();
        assert!(matches!(
            validate_queue_from_skills(rules.rules(), &skills, &queue, true, slower),
            Err(Error::SkillRejected(SkillRejection::QueueTooLong))
        ));
        Ok(())
    }

    /// The writer keeps its last skill and location reads; none may outlive a change
    /// that reaches them: its own writes (including triggers), a rollback, or a commit
    /// by another connection.
    #[test]
    fn writer_reads_kept_between_changes_are_never_stale() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("memo.sqlite");
        let db = fixture(&path)?;
        let character = db
            .create_character_transaction(command(1, "Memo Pilot", 1))?
            .character_id as i64;
        let rules = Arc::clone(skill_manifest().rules());
        let points = |skills: &[SkillProgress]| skills.iter().map(|s| s.skill_points).sum::<f64>();
        let (first, first_item) = {
            let rules = Arc::clone(&rules);
            db.call(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let before = progress(&tx, character, &rules)?;
                let (items, _) = crate::inventory::read_location(&tx, character, character, 0, 10_000)?;
                // Kept: the same reads again, with a write in between that reaches neither.
                tx.execute("UPDATE character_skill_state SET last_settled=last_settled WHERE character_id=?1", [character])?;
                let hits = crate::writer_memo::hits();
                assert_eq!(progress(&tx, character, &rules)?, before);
                assert_eq!(crate::inventory::read_location(&tx, character, character, 0, 10_000)?.0, items);
                assert_eq!(crate::writer_memo::hits(), hits + 2, "both reads were kept");
                // Its own write reaches the kept skills and is seen.
                let item = before[0].item_id as i64;
                tx.execute("UPDATE skill_progress SET sp=sp+1 WHERE item_id=?1", [item])?;
                let hits = crate::writer_memo::hits();
                let after = progress(&tx, character, &rules)?;
                assert_eq!(points(&after), points(&before) + 1.0);
                assert_eq!(crate::writer_memo::hits(), hits, "a changed skill is read again");
                // A new item inside the pilot is seen by the kept location read.
                tx.execute("INSERT INTO items VALUES(1000000999999,3300,?1,?1,1)", [character])?;
                tx.execute("INSERT INTO item_metadata VALUES(1000000999999,89,1)", [])?;
                let (moved, _) = crate::inventory::read_location(&tx, character, character, 0, 10_000)?;
                assert_eq!(moved.len(), items.len() + 1);
                // Rolled back: the next transaction reads the stored rows again.
                drop(tx);
                let tx = conn.transaction()?;
                assert_eq!(progress(&tx, character, &rules)?, before);
                let (back, _) = crate::inventory::read_location(&tx, character, character, 0, 10_000)?;
                assert_eq!(back, items);
                tx.commit()?;
                Ok((points(&before), item))
            })?
        };
        // Another connection commits a change: the writer's kept read is not reused.
        {
            let other = rusqlite::Connection::open(&path)?;
            other.busy_timeout(std::time::Duration::from_secs(5))?;
            crate::character_publication::install_fence_function(
                &other,
                Arc::new(crate::character_publication::PublicationReleases::new(16)),
            )?;
            other.execute("UPDATE skill_progress SET sp=sp+2 WHERE item_id=?1", [first_item])?;
        }
        let rules = Arc::clone(&rules);
        let seen = db.call(move |conn| {
            let tx = conn.transaction()?;
            let skills = progress(&tx, character, &rules)?;
            tx.commit()?;
            Ok(points(&skills))
        })?;
        assert_eq!(seen, first + 2.0);
        db.shutdown()?;
        Ok(())
    }
    #[test]
    fn enforced_entitlement_caps_offline_progress_and_stops_trial_queue() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("entitlement.sqlite"))?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            super::super::account_profile::initialize_new(&tx, 1)?;
            tx.commit()?;
            Ok(())
        })?;
        let character = db
            .create_character_transaction(command(1, "Entitled Pilot", 1))?
            .character_id;
        let original = Arc::clone(skill_manifest().rules());
        let rules = Arc::new(
            SkillRules::new(
                original.generation(),
                *original.manifest_sha256(),
                original
                    .type_ids()
                    .map(|ty| original.get(ty).unwrap().clone())
                    .collect(),
            )
            .unwrap()
            .with_trial_policy([3301].into_iter().collect())
            .unwrap(),
        );
        let expiry = 1 + 10 * FILETIME_MINUTE;
        db.call(move |conn| {
            conn.prepare_cached("UPDATE account_profiles SET expires_filetime=?1 WHERE account_id=1")?.execute([expiry as i64],
            )?;
            Ok(())
        })?;
        let initial = db.skills_snapshot(request(character, 1), Arc::clone(&rules))?;
        db.replace_skill_queue(
            QueueUpdate {
                request: request(character, 1),
                expected_revision: initial.revision,
                queue: entries(),
            },
            Arc::clone(&rules),
        )?;
        let settled = db.skills_snapshot(
            request(character, expiry + 10 * FILETIME_MINUTE),
            Arc::clone(&rules),
        )?;
        assert_eq!(settled.skills[0].skill_points, 550.0);
        assert!(settled.training.is_none());
        assert!(matches!(
            db.start_skill_training(
                request(character, expiry + 1),
                settled.revision,
                3300,
                Arc::clone(&rules)
            ),
            Err(Error::SkillRejected(SkillRejection::SubscriptionExpired))
        ));

        db.call(|conn| {
            conn.prepare_cached("UPDATE account_profiles SET user_type=23,expires_filetime=NULL WHERE account_id=1")?.execute([],
            )?;
            Ok(())
        })?;
        let after = expiry + 10 * FILETIME_MINUTE + 1;
        let trial = db.skills_snapshot(request(character, after), Arc::clone(&rules))?;
        assert!(matches!(
            db.replace_skill_queue(
                QueueUpdate {
                    request: request(character, after),
                    expected_revision: trial.revision,
                    queue: entries()
                },
                Arc::clone(&rules)
            ),
            Err(Error::SkillRejected(SkillRejection::TrialRestricted))
        ));
        // A previously admitted queue may contain restricted entries: preserve it,
        // complete permitted work, then stop before the first forbidden skill.
        let scheduled = db.replace_skill_queue(
            QueueUpdate {
                request: request(character, after),
                expected_revision: trial.revision,
                queue: entries(),
            },
            Arc::clone(&original),
        )?;
        let done = db.skills_snapshot(
            request(character, scheduled.queue_end_filetime.unwrap() + 1),
            Arc::clone(&rules),
        )?;
        assert!(done.training.is_none());
        assert_eq!(done.queue.first().map(|v| v.type_id), Some(3301));
        assert_eq!(
            done.skills
                .iter()
                .find(|s| s.type_id == 3301)
                .unwrap()
                .level,
            1
        );
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn real_creation_items_offline_queue_and_durable_completion_replay() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("skills.sqlite");
        let db = fixture(&path)?;
        let created = db.create_character_transaction(command(1, "Training Pilot", 1))?;
        let rules = Arc::clone(skill_manifest().rules());
        let initial = db.skills_snapshot(request(created.character_id, 1), Arc::clone(&rules))?;
        assert_eq!(initial.skills.len(), 2);
        assert_eq!(initial.total_skill_points(), 500.0);
        assert!(initial.skills.iter().all(|s| s.level == 1 && !s.training));
        let queued = db.replace_skill_queue(
            QueueUpdate {
                request: request(created.character_id, 1),
                expected_revision: initial.revision,
                queue: entries(),
            },
            Arc::clone(&rules),
        )?;
        let active = queued.training.as_ref().unwrap();
        assert_eq!(active.sp_per_minute, 30.0);
        let queue_end = queued.queue_end_filetime.unwrap();
        assert!(queue_end > active.ends);
        let partial = db.skills_snapshot(
            request(created.character_id, 1 + 10 * FILETIME_MINUTE),
            Arc::clone(&rules),
        )?;
        assert_eq!(partial.skills[0].skill_points, 550.0);
        assert_eq!(partial.skills[0].level, 1);
        // Observing progress advances the account clock, not the stored skill.
        let stored = db.current_skills_snapshot(
            request(created.character_id, 1 + 10 * FILETIME_MINUTE),
            Arc::clone(&rules),
        )?;
        assert_eq!(stored.revision, queued.revision);
        assert_eq!(stored.skills[0].skill_points, 250.0);
        let probe = request(created.character_id, 1 + 10 * FILETIME_MINUTE);
        assert_eq!(db.current_skill_revision(probe, Arc::clone(&rules))?, stored.revision);
        assert!(db.current_skill_revision(SkillRequest { account_id: 999_999, ..probe }, Arc::clone(&rules)).is_err());
        db.shutdown()?;
        drop(db);
        let db = Storage::open(&path, 4)?;
        let completed = db.skills_snapshot(
            request(created.character_id, queue_end + 1),
            Arc::clone(&rules),
        )?;
        assert!(completed.queue.is_empty());
        assert!(completed.training.is_none());
        assert_eq!(completed.total_skill_points(), 9415.0);
        assert_eq!(
            completed.skills.iter().map(|s| s.level).collect::<Vec<_>>(),
            vec![3, 2]
        );
        let events = db.pending_skill_events(1, created.character_id, 256)?;
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind == SkillEventKind::Completed)
                .count(),
            3
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind == SkillEventKind::Started)
                .count(),
            3
        );
        let replay = db.skills_snapshot(
            request(created.character_id, queue_end + FILETIME_MINUTE),
            Arc::clone(&rules),
        )?;
        assert_eq!(replay.revision, completed.revision);
        assert_eq!(
            db.pending_skill_events(1, created.character_id, 256)?.len(),
            events.len()
        );
        assert!(
            db.pending_skill_events(2, created.character_id, 256)
                .is_err()
        );
        db.ack_skill_events(1, created.character_id, events.last().unwrap().id)?;
        let retained = db.skill_history(
            request(created.character_id, queue_end + FILETIME_MINUTE),
            Arc::clone(&rules),
        )?;
        assert_eq!(retained.len(), 8);
        assert!(
            retained
                .iter()
                .any(|row| row.event_type_id == 53 && row.absolute_points == 8000.0)
        );
        assert!(
            db.pending_skill_events(1, created.character_id, 256)?
                .is_empty()
        );
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn pause_resume_remap_account_exclusion_and_pending_deletion_reads() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("pause.sqlite");
        let db = fixture(&path)?;
        let a = db
            .create_character_transaction(command(1, "First Training", 1))?
            .character_id;
        let b = db
            .create_character_transaction(command(1, "Second Training", 2))?
            .character_id;
        let rules = Arc::clone(skill_manifest().rules());
        let initial = db.skills_snapshot(request(a, 1), Arc::clone(&rules))?;
        let first = db.replace_skill_queue(
            QueueUpdate {
                request: request(a, 1),
                expected_revision: initial.revision,
                queue: entries(),
            },
            Arc::clone(&rules),
        )?;
        let second = db.skills_snapshot(request(b, 1), Arc::clone(&rules))?;
        assert!(
            db.start_skill_training(request(b, 1), second.revision, 3300, Arc::clone(&rules))
                .is_err()
        );
        let paused = db.pause_skill_training(
            request(a, 1 + 5 * FILETIME_MINUTE),
            first.revision,
            Arc::clone(&rules),
        )?;
        assert_eq!(paused.skills[0].skill_points, 400.0);
        assert!(paused.training.is_none());
        assert_eq!(paused.queue, entries());
        let later = db.skills_snapshot(request(a, 1 + 60 * FILETIME_MINUTE), Arc::clone(&rules))?;
        assert_eq!(later.skills[0].skill_points, 400.0);
        assert_eq!(later.revision, paused.revision);
        let resumed = db.start_skill_training(
            request(a, 1 + 60 * FILETIME_MINUTE),
            later.revision,
            3300,
            Arc::clone(&rules),
        )?;
        assert_eq!(resumed.queue.len(), 3);
        let remapped = db.set_training_attributes(
            request(a, 1 + 65 * FILETIME_MINUTE),
            resumed.revision,
            TrainingAttributes::new([10.0; 5]).unwrap(),
            Arc::clone(&rules),
        )?;
        assert_eq!(remapped.skills[0].skill_points, 550.0);
        assert_eq!(remapped.training.as_ref().unwrap().sp_per_minute, 15.0);
        assert!(
            db.pause_skill_training(
                request(a, 1 + 65 * FILETIME_MINUTE),
                resumed.revision,
                Arc::clone(&rules)
            )
            .is_err()
        );
        db.call(move |c| {
            c.prepare_cached("UPDATE characters SET delete_prepare_time=2 WHERE id=?1")?.execute([a as i64],
            )?;
            Ok(())
        })?;
        let pending =
            db.skills_snapshot(request(a, 1 + 66 * FILETIME_MINUTE), Arc::clone(&rules))?;
        assert_eq!(pending.skills[0].skill_points, 565.0);
        assert!(
            db.start_skill_training(
                request(a, 1 + 66 * FILETIME_MINUTE),
                pending.revision,
                3301,
                Arc::clone(&rules)
            )
            .is_err()
        );
        db.pause_skill_training(
            request(a, 1 + 66 * FILETIME_MINUTE),
            pending.revision,
            rules,
        )?;
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn a_grant_keeps_the_queue_and_drops_only_the_levels_it_completed() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("grant-queue.sqlite"))?;
        let character = db
            .create_character_transaction(command(1, "Queued Pilot", 1))?
            .character_id;
        let starter = skill_manifest();
        let rules = Arc::clone(starter.rules());
        let initial = db.skills_snapshot(request(character, 1), Arc::clone(&rules))?;
        let entry = |type_id, target_level| QueueEntry { type_id, target_level };
        let queued = db.replace_skill_queue(
            QueueUpdate {
                request: request(character, 1),
                expected_revision: initial.revision,
                queue: vec![entry(3300, 2), entry(3301, 2), entry(3301, 3)],
            },
            Arc::clone(&rules),
        )?;
        assert!(queued.training.as_ref().is_some_and(|t| t.type_id == 3300));
        let grant = Arc::new(
            StarterSkillManifest::new(
                3,
                Arc::clone(&rules),
                vec![SkillGrant { type_id: 3300, level: 1 }, SkillGrant { type_id: 3301, level: 2 }],
                starter.attributes(),
            )
            .unwrap(),
        );
        let granted = db.grant_skills(GrantSkills {
            request: request(character, 2),
            expected_revision: queued.revision,
            operation: "gm-grant-keeps-queue".into(),
            manifest: grant,
        })?;
        // 3301 level 2 was granted, so only its level 3 stays; 3300 trains on.
        assert_eq!(
            granted.queue.iter().map(|e| (e.type_id, e.target_level)).collect::<Vec<_>>(),
            vec![(3300, 2), (3301, 3)]
        );
        assert!(granted.training.as_ref().is_some_and(|t| t.type_id == 3300));
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn grants_are_real_idempotent_atomic_and_publication_fenced() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("grants.sqlite");
        let db = fixture(&path)?;
        let character = db
            .create_character_transaction(command(1, "Granted Pilot", 1))?
            .character_id;
        let starter = skill_manifest();
        let rules = Arc::clone(starter.rules());
        let initial = db.skills_snapshot(request(character, 1), Arc::clone(&rules))?;
        let all = Arc::new(
            StarterSkillManifest::new(
                2,
                Arc::clone(&rules),
                rules
                    .type_ids()
                    .map(|type_id| SkillGrant { type_id, level: 5 })
                    .collect(),
                starter.attributes(),
            )
            .unwrap(),
        );
        let (_, fence) = db.reserve_character_publication(1, character)?;
        let make = || GrantSkills {
            request: request(character, 2),
            expected_revision: initial.revision,
            operation: "gm-grant-fixture".into(),
            manifest: Arc::clone(&all),
        };
        assert!(db.grant_skills(make()).is_err());
        drop(fence);
        let granted = db.grant_skills(make())?;
        assert_eq!(granted.total_skill_points(), 512000.0);
        assert_eq!(granted.skills.len(), 2);
        assert!(granted.skills.iter().all(|s| s.level == 5));
        let events = db.pending_skill_events(1, character, 256)?.len();
        let retried = db.grant_skills(make())?;
        assert_eq!(retried.revision, granted.revision);
        assert_eq!(db.pending_skill_events(1, character, 256)?.len(), events);
        let mut wrong = make();
        wrong.manifest = starter;
        assert!(db.grant_skills(wrong).is_err());
        assert!(
            db.start_skill_training(request(character, 3), granted.revision, 3300, rules)
                .is_err()
        );
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn queue_limits_bad_metadata_and_event_backpressure_preserve_transactions() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("bounds.sqlite");
        let db = fixture(&path)?;
        let character = db
            .create_character_transaction(command(1, "Queue Bounds", 1))?
            .character_id;
        let rules = Arc::clone(skill_manifest().rules());
        let initial = db.skills_snapshot(request(character, 1), Arc::clone(&rules))?;
        for invalid_queue in [
            vec![QueueEntry {
                type_id: 3300,
                target_level: 3,
            }],
            vec![
                QueueEntry {
                    type_id: 3300,
                    target_level: 2
                };
                51
            ],
            vec![QueueEntry {
                type_id: 1,
                target_level: 1,
            }],
        ] {
            assert!(
                db.replace_skill_queue(
                    QueueUpdate {
                        request: request(character, 1),
                        expected_revision: initial.revision,
                        queue: invalid_queue
                    },
                    Arc::clone(&rules)
                )
                .is_err()
            );
        }
        let mut slow = initial.attributes.values().to_owned();
        slow.fill(1.0);
        let slow = db.set_training_attributes(
            request(character, 1),
            initial.revision,
            TrainingAttributes::new(slow).unwrap(),
            Arc::clone(&rules),
        )?;
        assert!(
            db.replace_skill_queue(
                QueueUpdate {
                    request: request(character, 1),
                    expected_revision: slow.revision,
                    queue: entries()
                },
                Arc::clone(&rules)
            )
            .is_err()
        );
        let active = db.start_skill_training(
            request(character, 1),
            slow.revision,
            3300,
            Arc::clone(&rules),
        )?;
        let item = active.skills[0].item_id;
        let end = active.training.as_ref().unwrap().ends;
        db.call(move|c|{
            assert!(c.prepare_cached("UPDATE character_training_attributes SET value=20 WHERE character_id=?1")?.execute([character as i64]).is_err());
            assert!(c.prepare_cached("UPDATE items SET location_id=42 WHERE id=?1")?.execute([item as i64]).is_err());
            assert!(c.prepare_cached("UPDATE item_metadata SET flag_id=4 WHERE item_id=?1")?.execute([item as i64]).is_err());
            let tx=c.transaction()?;
            for _ in 1..MAX_EVENTS {tx.prepare_cached("INSERT INTO skill_events(character_id,item_id,type_id,level,occurred,kind,absolute_points,history_code,delivered,training_end,spm,silent) VALUES(?1,?2,3300,1,1,4,250.0,39,0,NULL,NULL,0)")?.execute(params![character as i64,item as i64])?;}
            tx.commit()?;Ok(())
        })?;
        assert!(
            db.skills_snapshot(request(character, end), Arc::clone(&rules))
                .is_err()
        );
        let stored: f64 = db.call(move |c| {
            Ok(c.prepare_cached("SELECT sp FROM skill_progress WHERE item_id=?1")?.query_row([item as i64],
                |r| r.get(0),
            )?)
        })?;
        assert_eq!(stored, 250.0);
        let event = db.pending_skill_events(1, character, 256)?;
        db.ack_skill_events(1, character, event.last().unwrap().id)?;
        let completed = db.skills_snapshot(request(character, end), rules)?;
        assert_eq!(completed.skills[0].level, 2);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn real_remap_entitlement_cooldown_and_history_survive_ack() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("remap.sqlite"))?;
        let character = db
            .create_character_transaction(command(1, "Remap Pilot", 1))?
            .character_id;
        let rules = Arc::clone(skill_manifest().rules());
        let initial = db.skills_snapshot(request(character, 1), Arc::clone(&rules))?;
        assert_eq!(
            initial.remap,
            RemapInfo {
                free_respecs: 2,
                next_timed_respec: None
            }
        );
        let attrs = |values| TrainingAttributes::new(values).unwrap();
        let first = db.respec_character(
            request(character, 1),
            initial.revision,
            attrs([19.0, 20.0, 20.0, 20.0, 20.0]),
            Arc::clone(&rules),
        )?;
        assert_eq!(first.remap.free_respecs, 2);
        assert_eq!(first.remap.next_timed_respec, Some(1 + REMAP_INTERVAL));
        let second = db.respec_character(
            request(character, 2),
            first.revision,
            attrs([20.0, 19.0, 20.0, 20.0, 20.0]),
            Arc::clone(&rules),
        )?;
        let third = db.respec_character(
            request(character, 3),
            second.revision,
            attrs([20.0, 20.0, 19.0, 20.0, 20.0]),
            Arc::clone(&rules),
        )?;
        assert_eq!(third.remap.free_respecs, 0);
        assert!(
            matches!(db.respec_character(request(character,4),third.revision,attrs([20.0,20.0,20.0,19.0,20.0]),Arc::clone(&rules)),Err(Error::SkillRejected(SkillRejection::RespecTooSoon{next_time}))if next_time==1+REMAP_INTERVAL)
        );
        assert!(matches!(
            db.respec_character(
                request(character, 4),
                third.revision,
                attrs([20.0; 5]),
                Arc::clone(&rules)
            ),
            Err(Error::SkillRejected(
                SkillRejection::RespecAttributesMisallocated
            ))
        ));
        let ready = db.respec_character(
            request(character, 1 + REMAP_INTERVAL),
            third.revision,
            attrs([20.0, 20.0, 20.0, 19.0, 20.0]),
            rules,
        )?;
        assert_eq!(ready.remap.free_respecs, 0);
        assert_eq!(ready.remap.next_timed_respec, Some(1 + 2 * REMAP_INTERVAL));
        db.shutdown()?;
        Ok(())
    }
    #[test]
    fn ranked_cyclic_admin_grant_preserves_existing_character_identity_and_real_sp() -> Result<()> {
        use crucysian_domain::skills::{AdministrativeSkillRuleSpec, SkillPrerequisite};
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("admin-ranked.sqlite"))?;
        let starter = skill_manifest();
        let character = db
            .create_character_transaction(command(1, "Ranked Admin", 1))?
            .character_id;
        let trainable = starter
            .rules()
            .type_ids()
            .map(|id| starter.rules().get(id).unwrap().clone())
            .collect();
        let rules = Arc::new(
            SkillRules::new(1, [0xab; 32], trainable)
                .unwrap()
                .with_administrative_rules(vec![AdministrativeSkillRuleSpec {
                    type_id: 9955,
                    rank: Some(0.5),
                    prerequisites: vec![SkillPrerequisite {
                        type_id: 9955,
                        level: 5,
                    }],
                }])
                .unwrap(),
        );
        assert_eq!(rules.identity(), starter.rules().identity());
        let before = db.current_skills_snapshot(request(character, 1), Arc::clone(&rules))?;
        let manifest = Arc::new(
            StarterSkillManifest::new(
                2,
                Arc::clone(&rules),
                vec![SkillGrant {
                    type_id: 9955,
                    level: 5,
                }],
                starter.attributes(),
            )
            .unwrap(),
        );
        let granted = db.grant_skills(GrantSkills {
            request: request(character, 1),
            expected_revision: before.revision,
            operation: "ranked-admin".into(),
            manifest,
        })?;
        let skill = granted.skills.iter().find(|s| s.type_id == 9955).unwrap();
        assert_eq!((skill.level, skill.skill_points), (5, 128_000.0));
        let item = skill.item_id;
        let stored: (f64, Option<i64>) = db.call(move |conn| {
            Ok(conn.prepare_cached("SELECT sp,granted_level FROM skill_progress WHERE item_id=?1")?.query_row([id(item)?],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })?;
        assert_eq!(stored, (128_000.0, None));
        assert!(
            db.start_skill_training(request(character, 2), granted.revision, 9955, rules)
                .is_err()
        );
        db.shutdown()?;
        Ok(())
    }
    #[test]
    fn grant_only_skill_uses_explicit_level_and_never_trains() -> Result<()> {
        use crucysian_domain::skills::GrantOnlySkillRuleSpec;
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("grant-only.sqlite"))?;
        let starter = skill_manifest();
        let trainable = starter
            .rules()
            .type_ids()
            .map(|id| starter.rules().get(id).unwrap().clone())
            .collect();
        let rules = Arc::new(
            SkillRules::with_grant_only(
                1,
                [0xab; 32],
                trainable,
                vec![GrantOnlySkillRuleSpec {
                    type_id: 555001,
                    prerequisites: vec![],
                }],
            )
            .unwrap(),
        );
        let starter_new = Arc::new(
            StarterSkillManifest::new(
                1,
                Arc::clone(&rules),
                starter.grants().to_vec(),
                starter.attributes(),
            )
            .unwrap(),
        );
        let mut input = command(1, "Grant Only Pilot", 1);
        input.starter_skills = starter_new;
        let character = db.create_character_transaction(input)?.character_id;
        let before = db.current_skills_snapshot(request(character, 1), Arc::clone(&rules))?;
        let manifest = Arc::new(
            StarterSkillManifest::new(
                2,
                Arc::clone(&rules),
                vec![SkillGrant {
                    type_id: 555001,
                    level: 5,
                }],
                starter.attributes(),
            )
            .unwrap(),
        );
        let result = db.grant_skills(GrantSkills {
            request: request(character, 1),
            expected_revision: before.revision,
            operation: "grant-only".into(),
            manifest,
        })?;
        let skill = result.skills.iter().find(|s| s.type_id == 555001).unwrap();
        assert_eq!(skill.level, 5);
        assert_eq!(skill.skill_points, 0.0);
        assert!(!skill.training);
        assert!(
            db.start_skill_training(
                request(character, 2),
                result.revision,
                555001,
                Arc::clone(&rules)
            )
            .is_err()
        );
        let item = skill.item_id;
        assert!(
            db.call(move |conn| {
                conn.prepare_cached("UPDATE skill_progress SET sp=1 WHERE item_id=?1")?.execute([id(item)?],
                )?;
                Ok(())
            })
            .is_err()
        );
        db.shutdown()?;
        Ok(())
    }
}

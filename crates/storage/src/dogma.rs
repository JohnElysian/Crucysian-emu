//! One-transaction cold docked inputs, with explicit rookie-state completeness.
//! This is not an effect evaluator or an initialized rechargeable charge state.
pub mod charges;
mod transition;
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters, id,
    inventory::{self, InventoryItem},
    skills::{self, SkillRequest, SkillSnapshot},
};
use crucysian_domain::skills::SkillRules;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::sync::Arc;
pub use transition::{
    DogmaAttributeDelta, DogmaBoardingPlan, DogmaItemChange, DogmaTransitionEvaluator,
    DogmaTransitionPlan, PendingDogmaTransition, SkillTransitionSeed, begin_skill_transition,
    finish_skill_transition, skill_dogma_ready,
};

/// Translate only the exact SQLite guards raised by our publication fences.
/// Both are transient ordering conflicts, not storage failures.
pub(super) fn map_pending_fence(error: Error) -> Error {
    match error {
        Error::Sql(rusqlite::Error::SqliteFailure(code, Some(message)))
            if code.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
                && message == "dogma transition pending" =>
        {
            Error::PendingDogmaTransition
        }
        Error::Sql(rusqlite::Error::SqliteFailure(code, Some(message)))
            if code.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
                && message == "character publication is active" =>
        {
            Error::PublicationBusy
        }
        other => other,
    }
}

pub(crate) const MAX_ITEMS: usize = 10_000;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE character_fleet_state(character_id INTEGER PRIMARY KEY REFERENCES characters(id), fleet_id INTEGER CHECK(fleet_id IS NULL), policy_version INTEGER NOT NULL CHECK(policy_version=1));
       CREATE TRIGGER fleet_initial_no_update BEFORE UPDATE ON character_fleet_state BEGIN SELECT RAISE(ABORT,'fleet transitions unsupported'); END;
       CREATE TRIGGER fleet_initial_no_delete BEFORE DELETE ON character_fleet_state BEGIN SELECT RAISE(ABORT,'fleet authority cannot be deleted'); END;
       CREATE TRIGGER fleet_initial_no_replace BEFORE INSERT ON character_fleet_state WHEN EXISTS(SELECT 1 FROM character_fleet_state WHERE character_id=NEW.character_id) BEGIN SELECT RAISE(ABORT,'fleet authority already exists'); END;
       CREATE TABLE dogma_rookie_state(
       character_id INTEGER PRIMARY KEY REFERENCES characters(id),
       ship_id INTEGER NOT NULL REFERENCES items(id),
       policy_version INTEGER NOT NULL CHECK(policy_version=1),
       manual_effects_initialized INTEGER NOT NULL CHECK(manual_effects_initialized=1),
       weapon_banks_initialized INTEGER NOT NULL CHECK(weapon_banks_initialized=1),
       hull_damage REAL NOT NULL CHECK(hull_damage=0),
       armor_damage REAL NOT NULL CHECK(armor_damage=0),
       online INTEGER NOT NULL CHECK(online=0),
       incapacitated INTEGER NOT NULL CHECK(incapacitated=0));
       CREATE TRIGGER dogma_rookie_no_update BEFORE UPDATE ON dogma_rookie_state
         BEGIN SELECT RAISE(ABORT,'dogma initialization immutable'); END;
       CREATE TRIGGER dogma_rookie_no_delete BEFORE DELETE ON dogma_rookie_state
         BEGIN SELECT RAISE(ABORT,'dogma initialization immutable'); END;
       CREATE TRIGGER dogma_rookie_no_replace BEFORE INSERT ON dogma_rookie_state
         WHEN EXISTS(SELECT 1 FROM dogma_rookie_state WHERE character_id=NEW.character_id)
         BEGIN SELECT RAISE(ABORT,'dogma initialization already exists'); END;",
    )?;
    charges::migrate(tx)?;
    Ok(())
}

/// New-character fleet authority, explicitly initialized before runtime state.
pub(super) fn initialize_no_fleet(tx: &Transaction<'_>, character: i64) -> Result<()> {
    tx.prepare_cached("INSERT INTO character_fleet_state VALUES(?1,NULL,1)")?.execute([character],
    )?;
    Ok(())
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DogmaFleetState {
    Unfleeted,
}

/// Creation-only policy: the just-created ship contains no items and has no
/// manually activated effects or weapon banks. Passive effects must be evaluated
/// from the verified publication; rechargeable charges are not initialized here.
pub(super) fn initialize_character(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    ship: i64,
) -> Result<()> {
    let valid: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM characters c JOIN character_runtime r ON r.character_id=c.id JOIN items s ON s.id=r.active_ship_id JOIN item_metadata m ON m.item_id=s.id WHERE c.id=?1 AND c.account_id=?2 AND r.active_ship_id=?3 AND r.context_valid=1 AND s.owner_id=c.id AND s.location_id=r.station_id AND s.quantity=1 AND m.encoded_singleton=1 AND NOT EXISTS(SELECT 1 FROM items child WHERE child.location_id=s.id))")?.query_row(params![character, account, ship], |r| r.get(0))?;
    if !valid {
        return Err(Error::Invalid("invalid new rookie dogma state"));
    }
    tx.prepare_cached("INSERT INTO dogma_rookie_state VALUES(?1,?2,1,1,1,0.0,0.0,0,0)")?.execute(params![character, ship],
    )?;
    tx.prepare_cached("INSERT INTO docked_ship_initializations VALUES(?1,?2,1,NULL,1,1,1,0.0,0.0,0,0)")?.execute(params![ship, character],
    )?;
    Ok(())
}

/// All fields are from one SQLite transaction at the settled skill time.
#[derive(Clone)]
pub struct DockedDogmaSnapshot {
    pub profile: CharacterStateSnapshot,
    pub ship: InventoryItem,
    pub character_items: Vec<InventoryItem>,
    /// Fitted modules, rigs, subsystems and loaded charges, in flag then item order.
    pub ship_items: Vec<InventoryItem>,
    /// Each fitted module's state row, in module order.
    pub module_states: Vec<super::fitting::ModuleState>,
    pub crystal_damage: std::collections::BTreeMap<u64, f64>,
    /// The hull's weapon banks: `(slave, master)` by master then slave.
    pub banks: Vec<(u64, u64)>,
    pub skills: SkillSnapshot,
    pub rookie_policy_version: u32,
    pub ship_condition: RookieShipCondition,
    pub fleet: DogmaFleetState,
    /// The pilot's active boosters (flag 88) in item order, as consumed.
    pub boosters: Vec<skills::ActiveBooster>,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RookieShipCondition {
    pub hull_damage: f64,
    pub armor_damage: f64,
    pub online: bool,
    pub incapacitated: bool,
}
impl RookieShipCondition {
    pub const fn pristine() -> Self {
        Self {
            hull_damage: 0.0,
            armor_damage: 0.0,
            online: false,
            incapacitated: false,
        }
    }
}

/// Read the authoritative per-hull initialization; absence is distinct from a
/// malformed or incomplete record, and is never interpreted as pristine.
pub(crate) fn ship_condition_in_transaction(
    tx: &Transaction<'_>,
    character: i64,
    ship: i64,
) -> Result<Option<RookieShipCondition>> {
    type Row = (i64, i64, i64, f64, f64, i64, i64);
    let row: Option<Row> = tx.prepare_cached("SELECT policy_version,manual_effects_initialized,weapon_banks_initialized,hull_damage,armor_damage,online,incapacitated FROM docked_ship_initializations WHERE character_id=?1 AND ship_id=?2")?.query_row(params![character, ship], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?)),
    ).optional()?;
    let Some((policy, effects, banks, hull, armor, online, incapacitated)) = row else {
        return Ok(None);
    };
    if (policy, effects, banks) != (1, 1, 1)
        || !hull.is_finite()
        || hull < 0.0
        || !armor.is_finite()
        || armor < 0.0
        || !matches!(online, 0 | 1)
        || !matches!(incapacitated, 0 | 1)
    {
        return Err(Error::IncompleteCharacterProfile);
    }
    Ok(Some(RookieShipCondition {
        hull_damage: hull,
        armor_damage: armor,
        online: online == 1,
        incapacitated: incapacitated == 1,
    }))
}

/// What is fitted to a hull: its modules, rigs, subsystems and loaded charges
/// (flag then item order), each module's state row, and its weapon banks.
pub(crate) type FittedItems = (Vec<InventoryItem>, Vec<super::fitting::ModuleState>, Vec<(u64, u64)>);
/// A hull's fitted modules, rigs, subsystems and loaded charges (flag then item
/// order) with each module's state row and the weapon banks. A module is the item
/// with a state row; the dogma layer checks each item's category (7 or 32 for a
/// module, 8 for a charge) from its catalog. Index reads only.
pub(crate) fn fitted_items(
    tx: &Transaction<'_>,
    ship_id: i64,
    character: i64,
    ship: u64,
    max_items: usize,
) -> Result<FittedItems> {
    let module_states = super::fitting::module_states(tx, ship_id, character)?;
    let mut ship_items = Vec::new();
    let mut query = tx.prepare_cached(&crate::fitting::render_flags("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.location_id=?1 AND NOT {hold(m.flag_id)} ORDER BY m.flag_id,i.id"))?;
    let mut rows = query.query([ship_id])?;
    let mut modules = 0usize;
    while let Some(row) = rows.next()? {
        let item = inventory::decode_item(row, character as u64, ship)?;
        let module = module_states.binary_search_by_key(&item.item.id, |s| s.module_id).is_ok();
        if ship_items.len() >= max_items
            || !crucysian_domain::flags::is_fitted(item.flag_id)
            || (module && (item.item.quantity != 1 || item.encoded_singleton != 1))
        {
            return Err(Error::Integrity("invalid fitted ship item".into()));
        }
        modules += usize::from(module);
        ship_items.push(item);
    }
    if modules != module_states.len() {
        return Err(Error::Integrity("fitted module state without its module".into()));
    }
    // Every slot holds exactly one module (the triggers keep any charge beside it).
    for slot in ship_items.chunk_by(|a, b| a.flag_id == b.flag_id) {
        let fitted = slot
            .iter()
            .filter(|item| module_states.binary_search_by_key(&item.item.id, |s| s.module_id).is_ok())
            .count();
        if fitted != 1 || slot.len() > 2 {
            return Err(Error::Integrity("a fitting slot holds one module and at most one charge".into()));
        }
    }
    let banks = super::fitting::weapon_banks(tx, ship_id, &module_states)?;
    Ok((ship_items, module_states, banks))
}

pub(super) fn snapshot_with_skills_in_transaction(
    tx: &Transaction<'_>,
    request: SkillRequest,
    expected_context_revision: u64,
    max_items: usize,
    skills: SkillSnapshot,
) -> Result<DockedDogmaSnapshot> {
    if !(1..=MAX_ITEMS).contains(&max_items)
        || request.expected_context_revision != Some(expected_context_revision)
    {
        return Err(Error::Invalid("invalid selected dogma snapshot context"));
    }
    let profile = characters::snapshot_in_transaction(tx, id(request.account_id)?, id(request.character_id)?)?;
    if profile.context_revision != expected_context_revision
        || profile.delete_prepare_time.is_some_and(|v| v > 0)
    {
        return Err(Error::Conflict("selected dogma context changed"));
    }
    snapshot_with_profile(tx, profile, max_items, skills)
}

/// A selected request still uses the ordinary playable context. Unbound
/// settlement may instead evaluate a pilot suspended at character selection.
pub(super) fn training_snapshot(
    tx: &Transaction<'_>, request: SkillRequest, skills: SkillSnapshot,
) -> Result<DockedDogmaSnapshot> {
    if let Some(revision) = request.expected_context_revision {
        return snapshot_with_skills_in_transaction(tx, request, revision, MAX_ITEMS, skills);
    }
    let profile = crate::character_termination::training_profile(
        tx, id(request.account_id)?, id(request.character_id)?,
    )?;
    snapshot_with_profile(tx, profile, MAX_ITEMS, skills)
}

fn snapshot_with_profile(
    tx: &Transaction<'_>, profile: CharacterStateSnapshot, max_items: usize, skills: SkillSnapshot,
) -> Result<DockedDogmaSnapshot> {
    let (account, character) = (id(profile.account_id)?, id(profile.character_id)?);
    if skills.character_id != profile.character_id {
        return Err(Error::Integrity(
            "dogma skill snapshot owner mismatch".into(),
        ));
    }
    let ship_condition = ship_condition_in_transaction(tx, character, id(profile.ship_item_id)?)?
        .ok_or(Error::IncompleteCharacterProfile)?;
    let fleet: Option<(Option<i64>, i64)> = tx
        .prepare_cached("SELECT fleet_id,policy_version FROM character_fleet_state WHERE character_id=?1")?.query_row([character],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if fleet != Some((None, 1)) {
        return Err(Error::IncompleteCharacterProfile);
    }
    let ship = {
        let mut query = tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3")?;
        let mut rows = query.query(params![
            id(profile.ship_item_id)?,
            character,
            // The station hangar when docked, the solar system in space.
            id(profile.ship_location_id)?
        ])?;
        let row = rows.next()?.ok_or(Error::IncompleteCharacterProfile)?;
        inventory::decode_item(row, character as u64, profile.ship_location_id)?
    };
    if ship.item.type_id != profile.ship_type_id
        || ship.item.quantity != 1
        || ship.encoded_singleton != 1
        || !super::docked_capsule::active_ship_place(&profile, ship.item.type_id, ship.flag_id)
    {
        return Err(Error::Integrity("invalid active ship dogma row".into()));
    }
    let (character_items, char_more) =
        inventory::read_inventory(tx, account, character, character, 0, max_items)?;
    if char_more {
        return Err(Error::Conflict("dogma snapshot exceeds item limit"));
    }
    // Cargo is carried by the hull but is not part of the fitted Dogma world. Every
    // direct child is the pilot's own, with metadata, in cargo or a fitting slot;
    // a slot holds one module or subsystem (singleton, with its state row) and at
    // most one charge, beside a module (the schema 32 custody triggers).
    let ship_id = id(profile.ship_item_id)?;
    let foreign_ship_items: bool = tx.prepare_cached(&crate::fitting::render_flags("SELECT EXISTS(SELECT 1 FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.location_id=?1 AND (i.owner_id<>?2 OR m.item_id IS NULL OR NOT ({hold(m.flag_id)} OR {fitting(m.flag_id)})))"))?.query_row(params![ship_id, character],
        |r| r.get(0),
    )?;
    if foreign_ship_items {
        return Err(Error::Conflict("unsupported items in the active ship"));
    }
    let (ship_items, module_states, banks) = fitted_items(tx, ship_id, character, profile.ship_item_id, max_items)?;
    let foreign_character_items: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE location_id=?1 AND owner_id<>?1)")?.query_row([character],
        |r| r.get(0),
    )?;
    if foreign_character_items {
        return Err(Error::Conflict("foreign items in character dogma location"));
    }
    for skill in &skills.skills {
        let index = character_items
            .binary_search_by_key(&skill.item_id, |i| i.item.id)
            .map_err(|_| Error::Integrity("skill item missing from dogma snapshot".into()))?;
        let item = &character_items[index];
        if item.item.type_id != u64::from(skill.type_id)
            || item.item.quantity != 1
            || item.encoded_singleton != 1
            || item.flag_id != if skill.training { 61 } else { 7 }
        {
            return Err(Error::Integrity("skill item dogma mismatch".into()));
        }
    }
    let skill_ids = skills
        .skills
        .iter()
        .map(|skill| skill.item_id)
        .collect::<std::collections::BTreeSet<_>>();
    for item in &character_items {
        if skill_ids.contains(&item.item.id) {
            continue;
        }
        // Only singleton implant (89) and booster (88) custody is admitted here;
        // immutable target category, slot and effects are validated by the
        // catalog layer, and every booster must have its consumption record.
        if !matches!(item.flag_id, 88 | 89) || item.item.quantity != 1 || item.encoded_singleton != 1 {
            return Err(Error::Conflict("unsupported character dogma items"));
        }
    }
    let boosters = skills::active_boosters(tx, character)?;
    let worn: Vec<(u64, u64)> = character_items
        .iter()
        .filter(|item| item.flag_id == skills::FLAG_BOOSTER)
        .map(|item| (item.item.id, item.item.type_id))
        .collect();
    if worn.len() != boosters.len()
        || worn
            .iter()
            .zip(&boosters)
            .any(|(item, booster)| *item != (booster.item_id, u64::from(booster.type_id)))
    {
        return Err(Error::Integrity("active booster has no consumption record".into()));
    }
    Ok(DockedDogmaSnapshot {
        profile,
        ship,
        character_items,
        ship_items,
        module_states,
        crystal_damage: super::combat::fitted_crystal_damage(tx, ship_id)?,
        banks,
        skills,
        rookie_policy_version: 1,
        ship_condition,
        fleet: DogmaFleetState::Unfleeted,
        boosters,
    })
}

impl Storage {
    /// Selection reads initialized state, skills, items and charges from ONE
    /// transaction. Re-entry settles at most once; a pending event keeps its
    /// committed facts until recovery. First initialization still writes through
    /// its separate authoritative transition after the world is evaluated.
    pub fn selection_dogma_snapshot(
        &self,
        request: SkillRequest,
        rules: Arc<SkillRules>,
        max_items: usize,
    ) -> Result<SelectionDogmaSnapshot> {
        let expected = request
            .expected_context_revision
            .ok_or(Error::Invalid("selected dogma context required"))?;
        if !(1..=MAX_ITEMS).contains(&max_items) {
            return Err(Error::Invalid("dogma snapshot item limit"));
        }
        let evaluator = self.dogma_transition_evaluator()?;
        self.read_settled_skills(request, Arc::clone(&rules), move |tx, on| {
            let character=id(request.character_id)?;
            let initialized:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_charge_initialization WHERE character_id=?1)")?.query_row([character],|r|r.get(0))?;
            let pending:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0)")?.query_row([character],|r|r.get(0))?;
            let skills=if initialized && pending {skills::current_snapshot_in_transaction(tx,request,&rules,evaluator.as_ref())?} else {
                match skills::settled_snapshot_on(tx,request,&rules,evaluator.clone(),on)? {Some(skills)=>skills,None=>return Ok(None)}};
            let snapshot = snapshot_with_skills_in_transaction(tx,request,expected,max_items,skills)?;
            let charges = if initialized {
                Some(charges::snapshot_with_profile(tx, snapshot.profile.clone())?)
            } else { None };
            Ok(Some(SelectionDogmaSnapshot { snapshot, charges }))
        })
    }

    pub fn docked_dogma_snapshot(
        &self,
        request: SkillRequest,
        expected_context_revision: u64,
        rules: Arc<SkillRules>,
        max_items: usize,
    ) -> Result<DockedDogmaSnapshot> {
        if !(1..=MAX_ITEMS).contains(&max_items) {
            return Err(Error::Invalid("dogma snapshot item limit"));
        }
        if request.expected_context_revision != Some(expected_context_revision) {
            return Err(Error::Invalid(
                "dogma request requires the selected context revision",
            ));
        }
        let evaluator = self.dogma_transition_evaluator()?;
        self.read_settled_skills(request, Arc::clone(&rules), move |tx, on| {
            let Some(skills) =
                skills::settled_snapshot_on(tx, request, &rules, evaluator.clone(), on)?
            else {
                return Ok(None);
            };
            snapshot_with_skills_in_transaction(
                tx,
                request,
                expected_context_revision,
                max_items,
                skills,
            )
            .map(Some)
        })
    }
}

pub struct SelectionDogmaSnapshot {
    pub snapshot: DockedDogmaSnapshot,
    /// None only before the first authoritative charge initialization.
    pub charges: Option<charges::ChargeSnapshot>,
}

/// What a kept dogma preparation is checked against before it is reused: the
/// selected context, every committed change to the pilot's data (`data_revision`
/// is bumped by the item, metadata, skill-state, charge and passive-effect
/// triggers) and the base training attributes, which a remap changes in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DogmaInputRevision {
    pub context_valid: bool,
    pub context_revision: u64,
    pub data_revision: u64,
    /// Attributes 164..=168 as f64 bits, in that order.
    pub attributes: [u64; 5],
}
/// The revision read on any connection, inside the caller's transaction: a
/// context change reads it in its own commit, so the dogma state kept for the
/// moved pilot is checked against it without another storage round trip.
pub(super) fn dogma_input_revision_in(
    conn: &rusqlite::Connection,
    account: i64,
    character: i64,
) -> Result<Option<DogmaInputRevision>> {
    let runtime: Option<(bool, i64, i64)> = conn.prepare_cached("SELECT r.context_valid,r.context_revision,r.data_revision FROM character_runtime r JOIN characters c ON c.id=r.character_id WHERE r.character_id=?1 AND c.account_id=?2")?
        .query_row(params![character, account], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((context_valid, context, data)) = runtime else {
        return Ok(None);
    };
    let mut attributes = [0u64; 5];
    let mut seen = 0usize;
    let mut query = conn.prepare_cached("SELECT attribute_id,value FROM character_training_attributes WHERE character_id=?1 ORDER BY attribute_id")?;
    let mut rows = query.query([character])?;
    while let Some(row) = rows.next()? {
        let (attribute, value): (i64, f64) = (row.get(0)?, row.get(1)?);
        let slot = attribute
            .checked_sub(164)
            .and_then(|v| usize::try_from(v).ok())
            .filter(|v| *v < attributes.len())
            .ok_or_else(|| Error::Integrity("training attribute out of range".into()))?;
        attributes[slot] = value.to_bits();
        seen += 1;
    }
    if seen != attributes.len() {
        return Ok(None);
    }
    Ok(Some(DogmaInputRevision {
        context_valid,
        context_revision: u64::try_from(context).map_err(|_| Error::Integrity("context revision".into()))?,
        data_revision: u64::try_from(data).map_err(|_| Error::Integrity("data revision".into()))?,
        attributes,
    }))
}
impl Storage {
    /// A few indexed rows on a reader; None when the pilot is not the account's.
    pub fn dogma_input_revision(
        &self,
        account_id: u64,
        character_id: u64,
    ) -> Result<Option<DogmaInputRevision>> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.read(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let revision = dogma_input_revision_in(&tx, account, character)?;
            tx.commit()?;
            Ok(revision)
        })
    }
}

/// Read already-settled facts without advancing training, for an ordered pending event.
impl Storage {
    pub fn current_docked_dogma_snapshot(
        &self,
        request: SkillRequest,
        rules: Arc<SkillRules>,
        max_items: usize,
    ) -> Result<DockedDogmaSnapshot> {
        self.read_current_dogma(request, rules, max_items, |_, snapshot| Ok(snapshot))
    }

    /// Read the ship and its stored charge samples at one committed revision.
    /// An item delivery can advance the pilot's data revision even during
    /// undock. Keep the same reader until both projections are complete.
    pub fn current_dogma_with_charges(
        &self,
        request: SkillRequest,
        rules: Arc<SkillRules>,
        max_items: usize,
    ) -> Result<(DockedDogmaSnapshot, charges::ChargeSnapshot)> {
        self.read_current_dogma(request, rules, max_items, |tx, snapshot| {
            let charges = charges::snapshot_with_profile(tx, snapshot.profile.clone())?;
            Ok((snapshot, charges))
        })
    }

    fn read_current_dogma<T>(
        &self,
        request: SkillRequest,
        rules: Arc<SkillRules>,
        max_items: usize,
        project: impl FnOnce(&Transaction<'_>, DockedDogmaSnapshot) -> Result<T>,
    ) -> Result<T> {
        let expected = request
            .expected_context_revision
            .ok_or(Error::Invalid("selected dogma context required"))?;
        let evaluator = self.dogma_transition_evaluator()?;
        self.read(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let skill_snapshot =
                skills::current_snapshot_in_transaction(&tx, request, &rules, evaluator.as_ref())?;
            let snapshot = snapshot_with_skills_in_transaction(
                &tx,
                request,
                expected,
                max_items,
                skill_snapshot,
            )?;
            let result = project(&tx, snapshot)?;
            tx.commit()?;
            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Item,
        characters::tests::{command, fixture, skill_manifest},
        inventory::InventoryItem,
    };
    #[test]
    fn snapshot_uses_real_skills_and_rejects_context_or_unfitted_policy_changes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = fixture(&temp.path().join("dogma.sqlite"))?;
        let created = db.create_character_transaction(command(1, "Dogma Pilot", 7))?;
        let rules = Arc::clone(skill_manifest().rules());
        let request = SkillRequest {
            account_id: 1,
            character_id: created.character_id,
            now_filetime: 1,
            at_sim_time: 1,
            expected_context_revision: Some(1),
        };
        let snapshot = db.docked_dogma_snapshot(request, 1, Arc::clone(&rules), 64)?;
        let selection = db.selection_dogma_snapshot(request, Arc::clone(&rules), 64)?;
        assert!(selection.charges.is_none());
        assert!(matches!(
            db.current_dogma_with_charges(request, Arc::clone(&rules), 64),
            Err(Error::IncompleteCharacterProfile)
        ));
        assert_eq!(selection.snapshot.profile.data_revision, snapshot.profile.data_revision);
        assert!(db.selection_dogma_snapshot(SkillRequest { account_id: 2, ..request }, Arc::clone(&rules), 64).is_err());
        assert!(db.selection_dogma_snapshot(SkillRequest { expected_context_revision: Some(2), ..request }, Arc::clone(&rules), 64).is_err());
        assert_eq!(snapshot.ship.item.id, created.ship_item_id);
        assert_eq!(snapshot.character_items.len(), 2);
        assert_eq!(snapshot.skills.skills.len(), 2);
        assert!(snapshot.ship_items.is_empty());
        assert_eq!(snapshot.fleet, DogmaFleetState::Unfleeted);
        let character = created.character_id;
        assert!(
            db.call(move |conn| {
                conn.prepare_cached("UPDATE character_fleet_state SET fleet_id=123 WHERE character_id=?1")?.execute([id(character)?],
                )?;
                Ok(())
            })
            .is_err()
        );
        assert!(
            db.docked_dogma_snapshot(
                SkillRequest {
                    account_id: 2,
                    ..request
                },
                1,
                Arc::clone(&rules),
                64
            )
            .is_err()
        );
        assert!(
            db.docked_dogma_snapshot(request, 2, Arc::clone(&rules), 64)
                .is_err()
        );
        assert!(
            db.docked_dogma_snapshot(request, 1, Arc::clone(&rules), 1)
                .is_err()
        );
        db.create_inventory_item(InventoryItem {
            item: Item {
                id: 200_000_010,
                type_id: 10,
                owner_id: created.character_id,
                location_id: created.ship_item_id,
                quantity: 1,
            },
            flag_id: 11,
            encoded_singleton: 1,
        })?;
        assert!(db.docked_dogma_snapshot(request, 1, rules, 64).is_err());
        db.shutdown()?;
        Ok(())
    }
}

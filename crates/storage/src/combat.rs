//! Losses in space: a pilot's ship destroyed, leaving a wreck and
//! the pilot in its capsule, in one IMMEDIATE transaction; and a fitted crystal
//! worn out by its own firing. Every destroyed item goes through the
//! general destruction journal (`destruction.rs`); the pilot's change of hull is
//! legal only with its immutable receipt (`runtime_monotonic`,
//! `docked_relocation.rs`). The capsule's dogma state comes from a plan evaluated
//! from an immutable reader snapshot, as boarding a docked ship does
//! (`docked_ship_transitions::apply_boarding_plan`).
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters,
    destruction::{self, DestructionKind},
    docked_capsule::{CAPSULE_TYPE, HANGAR_FLAG},
    dogma::{self, DockedDogmaSnapshot, charges::ChargeSnapshot},
    id,
    inventory::{self, InventoryItem},
    kills::{self, Aftermath, LossReport, Lost},
    skills,
    space::FLAG_IN_SPACE,
};
use crucysian_domain::{flags, skills::SkillRules};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::sync::Arc;

/// Target `const.groupWreck` (01750:626).
pub const GROUP_WRECK: u64 = 186;
/// The flag of an item inside a wreck: none (`const.flagNone`, 01750:90).
pub const WRECK_CONTENTS_FLAG: u32 = 0;
/// Every item a hull may hold, fitted, in cargo or nested: a loss refuses more.
pub(super) const MAX_LOST_ITEMS: usize = 10_000;
/// Corpse types in the target's constants (01750:727-728).
const MALE_CORPSE: u64 = 25;
const FEMALE_CORPSE: u64 = 29148;
/// Installed implants are in the pilot's flag 89, independently of jump clones.
const IMPLANT_FLAG: u32 = 89;

/// Schema 35. Ship and pod loss receipts (the runtime's change of hull in space,
/// and its move to the clone station after a pod loss), and the damage of single
/// crystals worn by firing.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        r#"
      CREATE TABLE ship_loss_receipts(
        operation BLOB PRIMARY KEY CHECK(typeof(operation)='blob' AND length(operation)=16),
        character_id INTEGER NOT NULL REFERENCES characters(id),
        old_ship_id INTEGER NOT NULL REFERENCES items(id),
        new_ship_id INTEGER NOT NULL REFERENCES items(id),
        wreck_id INTEGER NOT NULL REFERENCES items(id),
        solar_system_id INTEGER NOT NULL CHECK(solar_system_id>0),
        old_context INTEGER NOT NULL, new_context INTEGER NOT NULL CHECK(new_context=old_context+1),
        old_data INTEGER NOT NULL, new_data INTEGER NOT NULL CHECK(new_data>old_data),
        at_sim_time INTEGER NOT NULL CHECK(at_sim_time>0),
        CHECK(old_ship_id<>new_ship_id),
        UNIQUE(character_id,new_context));
      CREATE TRIGGER ship_loss_receipt_no_update BEFORE UPDATE ON ship_loss_receipts BEGIN SELECT RAISE(ABORT,'ship loss receipt immutable'); END;
      CREATE TRIGGER ship_loss_receipt_no_delete BEFORE DELETE ON ship_loss_receipts BEGIN SELECT RAISE(ABORT,'ship loss receipt immutable'); END;
      CREATE TABLE pod_loss_receipts(
        operation BLOB PRIMARY KEY CHECK(typeof(operation)='blob' AND length(operation)=16),
        character_id INTEGER NOT NULL REFERENCES characters(id),
        old_ship_id INTEGER NOT NULL REFERENCES items(id),
        new_ship_id INTEGER NOT NULL REFERENCES items(id),
        corpse_id INTEGER NOT NULL REFERENCES items(id),
        old_system INTEGER NOT NULL CHECK(old_system>0),
        new_station INTEGER NOT NULL CHECK(new_station>0),
        new_system INTEGER NOT NULL, new_constellation INTEGER NOT NULL, new_region INTEGER NOT NULL,
        old_context INTEGER NOT NULL, new_context INTEGER NOT NULL CHECK(new_context=old_context+1),
        old_data INTEGER NOT NULL, new_data INTEGER NOT NULL CHECK(new_data>old_data),
        at_sim_time INTEGER NOT NULL CHECK(at_sim_time>0),
        CHECK(old_ship_id<>new_ship_id),
        UNIQUE(character_id,new_context));
      CREATE TRIGGER pod_loss_receipt_no_update BEFORE UPDATE ON pod_loss_receipts BEGIN SELECT RAISE(ABORT,'pod loss receipt immutable'); END;
      CREATE TRIGGER pod_loss_receipt_no_delete BEFORE DELETE ON pod_loss_receipts BEGIN SELECT RAISE(ABORT,'pod loss receipt immutable'); END;
      CREATE TRIGGER pod_loss_receipt_valid BEFORE INSERT ON pod_loss_receipts WHEN NOT EXISTS(
        SELECT 1 FROM static_npcStations s JOIN static_cache_1400011 y ON y.solarSystemID=s.solarSystemID
          JOIN static_cache_1400010 c ON c.constellationID=y.constellationID
        WHERE s.stationID=NEW.new_station AND s.solarSystemID=NEW.new_system
          AND y.constellationID=NEW.new_constellation AND c.regionID=NEW.new_region)
        BEGIN SELECT RAISE(ABORT,'pod loss requires a clone station'); END;
      CREATE TABLE crystal_damage(
        item_id INTEGER PRIMARY KEY REFERENCES items(id),
        character_id INTEGER NOT NULL REFERENCES characters(id),
        damage REAL NOT NULL CHECK(typeof(damage)='real' AND damage>0),
        revision INTEGER NOT NULL CHECK(revision>0));
      CREATE TRIGGER crystal_damage_insert BEFORE INSERT ON crystal_damage
       WHEN NEW.revision<>1 OR NOT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id
            WHERE i.id=NEW.item_id AND i.owner_id=NEW.character_id AND i.quantity=1 AND m.encoded_singleton=1)
       BEGIN SELECT RAISE(ABORT,'crystal damage needs a single crystal'); END;
      CREATE TRIGGER crystal_damage_update BEFORE UPDATE ON crystal_damage
       WHEN NEW.item_id<>OLD.item_id OR NEW.character_id<>OLD.character_id OR NEW.revision<>OLD.revision+1 OR NEW.damage<OLD.damage
       BEGIN SELECT RAISE(ABORT,'invalid crystal damage transition'); END;
      CREATE TRIGGER crystal_damage_no_delete BEFORE DELETE ON crystal_damage BEGIN SELECT RAISE(ABORT,'crystal damage is never removed'); END;
      CREATE TRIGGER crystal_damage_insert_revision AFTER INSERT ON crystal_damage
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER crystal_damage_update_revision AFTER UPDATE ON crystal_damage
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER damaged_crystal_single_insert BEFORE INSERT ON item_metadata
       WHEN NEW.encoded_singleton=0 AND EXISTS(SELECT 1 FROM crystal_damage WHERE item_id=NEW.item_id)
       BEGIN SELECT RAISE(ABORT,'a damaged crystal stays a single unit'); END;
      CREATE TRIGGER damaged_crystal_single_update BEFORE UPDATE OF encoded_singleton ON item_metadata
       WHEN NEW.encoded_singleton=0 AND EXISTS(SELECT 1 FROM crystal_damage WHERE item_id=NEW.item_id)
       BEGIN SELECT RAISE(ABORT,'a damaged crystal stays a single unit'); END;
    "#,
    )?;
    Ok(())
}

/// Evaluates the pilot's change of hull for a loss: the capsule's charges and
/// started effects (`DogmaTransitionEvaluator::evaluate_boarding`, the same plan
/// boarding a docked ship uses). The writer rechecks the prepared snapshots.
pub type LossPlanner = dyn Fn(&DockedDogmaSnapshot, &DockedDogmaSnapshot) -> Result<dogma::DogmaBoardingPlan> + Send + Sync;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LossKind {
    Ship { wreck_type: u64 },
    Pod { home_station: u64 },
}

/// A pilot's active hull destroyed in space.
#[derive(Clone, Copy, Debug)]
pub struct LossRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub ship_id: u64,
    /// Where it died: the wreck and the capsule appear here.
    pub position: [f64; 3],
    pub kind: LossKind,
    pub now_filetime: u64,
    pub at_sim_time: i64,
    /// Names the loss: its receipt and its destruction operation.
    pub operation: [u8; 16],
}

impl LossRequest {
    fn skills(self) -> skills::SkillRequest {
        skills::SkillRequest {
            account_id: self.account_id,
            character_id: self.character_id,
            now_filetime: self.now_filetime,
            at_sim_time: self.at_sim_time,
            expected_context_revision: Some(self.expected_context_revision),
        }
    }

    fn validate_context(self, profile: &CharacterStateSnapshot) -> Result<()> {
        if profile.context_revision != self.expected_context_revision || profile.ship_item_id != self.ship_id
            || !profile.is_in_space()
            || (profile.ship_type_id == CAPSULE_TYPE) != matches!(self.kind, LossKind::Pod { .. })
        {
            return Err(Error::Conflict("ship loss context changed"));
        }
        Ok(())
    }
}

/// What a committed ship or pod loss did.
pub struct CombatLoss<P> {
    /// The pilot afterwards, in its replacement capsule.
    pub profile: CharacterStateSnapshot,
    /// The wreck or corpse in space, owned by the pilot.
    pub debris: InventoryItem,
    /// Its `space_containers` row as committed (its kind and expiry).
    pub standing: crate::space_cargo::SpaceContainer,
    /// The ship's items that dropped into the wreck (top level; nested items went
    /// with their container).
    pub dropped: Vec<InventoryItem>,
    /// Every destroyed item, the ship last, as journaled.
    pub destroyed: Vec<InventoryItem>,
    /// The capsule's stored charges and started effects.
    pub charges: ChargeSnapshot,
    pub aftermath: Aftermath,
    pub publication: super::character_publication::CharacterPublicationGuard,
    pub prepared: P,
}

/// An item the ship holds, as a loss sees it.
#[derive(Clone, Debug)]
pub struct LostItem {
    pub item: InventoryItem,
    /// The item directly in the ship that holds it (itself at the top level).
    pub top: u64,
    /// Its depth under the ship (1: directly in it).
    pub depth: u32,
    /// A fitted module (it has a module state row).
    pub module: bool,
}

/// Every item the ship holds, children after their container.
fn lost_items(tx: &Transaction<'_>, ship: i64, character: i64) -> Result<Vec<LostItem>> {
    let mut query = tx.prepare_cached(
        "WITH RECURSIVE tree(item,top,depth) AS (
           SELECT id,id,1 FROM items WHERE location_id=?1
           UNION ALL SELECT i.id,t.top,t.depth+1 FROM items i JOIN tree t ON i.location_id=t.item LIMIT ?2)
         SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton,t.top,t.depth,i.owner_id,i.location_id,
           EXISTS(SELECT 1 FROM fitted_module_states s WHERE s.module_id=i.id)
         FROM tree t JOIN items i ON i.id=t.item LEFT JOIN item_metadata m ON m.item_id=i.id ORDER BY t.depth,i.id",
    )?;
    let mut rows = query.query(params![ship, (MAX_LOST_ITEMS + 1) as i64])?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        let (owner, location): (i64, i64) = (row.get(7)?, row.get(8)?);
        if owner != character || items.len() >= MAX_LOST_ITEMS {
            return Err(Error::Conflict("ship holds items a loss cannot take"));
        }
        let item = inventory::decode_item(row, owner as u64, location as u64)?;
        let (top, depth): (i64, i64) = (row.get(5)?, row.get(6)?);
        items.push(LostItem { item, top: top as u64, depth: depth as u32, module: row.get(9)? });
    }
    Ok(items)
}

/// A capsule stowed at a station, with empty holds and no active pilot.
fn stowed_capsule(conn: &rusqlite::Connection, character: i64) -> Result<Option<i64>> {
    Ok(conn.prepare_cached("SELECT i.id FROM items i JOIN item_metadata m ON m.item_id=i.id
         WHERE i.owner_id=?1 AND i.type_id=?2 AND i.quantity=1 AND m.encoded_singleton=1
         AND m.flag_id IN (0,4) AND EXISTS(SELECT 1 FROM static_npcStations WHERE stationID=i.location_id)
         AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones t WHERE t.item_id=i.id)
         AND NOT EXISTS(SELECT 1 FROM item_destructions d WHERE d.item_id=i.id)
         AND NOT EXISTS(SELECT 1 FROM items child WHERE child.location_id=i.id)
         AND NOT EXISTS(SELECT 1 FROM character_runtime r WHERE r.active_ship_id=i.id)
         ORDER BY i.id LIMIT 1")?
        .query_row(params![character, CAPSULE_TYPE as i64], |row| row.get(0)).optional()?)
}

fn place_capsule(tx: &Transaction<'_>, row: &InventoryItem, existing: bool, initialized: bool) -> Result<()> {
    let (capsule, character, location) = (id(row.item.id)?, id(row.item.owner_id)?, id(row.item.location_id)?);
    if existing {
        tx.prepare_cached("UPDATE items SET location_id=?2 WHERE id=?1")?.execute(params![capsule, location])?;
    } else {
        tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,1)")?
            .execute(params![capsule, CAPSULE_TYPE as i64, character, location])?;
        tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([capsule])?;
    }
    if !initialized {
        tx.prepare_cached("INSERT INTO docked_ship_initializations VALUES(?1,?2,1,NULL,1,1,1,0.0,0.0,0,0)")?
            .execute(params![capsule, character])?;
    }
    crate::item_moves::restore_metadata(tx, capsule, i64::from(row.flag_id), 1)?;
    Ok(())
}

/// A new item standing in space at `position`, owned by the pilot.
pub(crate) fn place_in_space(tx: &Transaction<'_>, item: i64, type_id: u64, character: i64, system: i64, position: [f64; 3]) -> Result<()> {
    tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,1)")?
        .execute(params![item, id(type_id)?, character, system])?;
    crate::item_moves::restore_metadata(tx, item, i64::from(FLAG_IN_SPACE), 1)?;
    let [x, y, z] = position;
    tx.prepare_cached("INSERT INTO space_positions VALUES(?1,?2,?3,?4,?5)")?
        .execute(params![item, system, x, y, z])?;
    Ok(())
}

/// The row of an item as it stands now.
pub(crate) fn item_row(tx: &Transaction<'_>, item: i64) -> Result<InventoryItem> {
    let mut query = tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton,i.owner_id,i.location_id FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1")?;
    let mut rows = query.query([item])?;
    let row = rows.next()?.ok_or(Error::NotFound)?;
    let (owner, location): (i64, i64) = (row.get(5)?, row.get(6)?);
    inventory::decode_item(row, owner as u64, location as u64)
}

fn operation_text(kind: &str, operation: &[u8; 16]) -> String {
    format!("{kind}_{}", operation.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

fn clone_destination(conn: &rusqlite::Connection, character: i64) -> Result<super::docked_relocation::DockedDestination> {
    Ok(conn.prepare_cached(
        "SELECT s.stationID,s.solarSystemID,y.constellationID,c.regionID
         FROM character_medical_state m JOIN static_npcStations s ON s.stationID=m.home_station_id
         JOIN static_cache_1400011 y ON y.solarSystemID=s.solarSystemID
         JOIN static_cache_1400010 c ON c.constellationID=y.constellationID WHERE m.character_id=?1",
    )?.query_row([character], |row| Ok(super::docked_relocation::DockedDestination {
        station_id: row.get::<_, i64>(0)? as u64,
        system_id: row.get::<_, i64>(1)? as u64,
        constellation_id: row.get::<_, i64>(2)? as u64,
        region_id: row.get::<_, i64>(3)? as u64,
    }))?)
}

pub(crate) fn fitted_crystal_damage(conn: &rusqlite::Connection, ship: i64) -> Result<std::collections::BTreeMap<u64, f64>> {
    let mut query = conn.prepare_cached("SELECT i.id,d.damage FROM items i JOIN crystal_damage d ON d.item_id=i.id WHERE i.location_id=?1")?;
    let rows = query.query_map([ship], |row| Ok((row.get::<_, i64>(0)? as u64, row.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

impl Storage {
    pub fn preview_combat_loss(&self, request: LossRequest, rules: Arc<SkillRules>) -> Result<super::docked_relocation::RelocationPreview> {
        let evaluator = self.dogma_transition_evaluator()?;
        let skills = request.skills();
        self.read_settled_skills(skills, Arc::clone(&rules), move |tx, on| {
            let profile = characters::snapshot_in_transaction(tx, id(request.account_id)?, id(request.character_id)?)?;
            request.validate_context(&profile)?;
            super::docked_relocation::context_change_preview(tx, skills, &rules, evaluator.clone(), profile, on, super::docked_relocation::SkillView::Snapshot)
        })
    }

    /// Static hull and wreck rows used to prepare the server's wreck type map.
    pub fn combat_wreck_types(&self) -> Result<Vec<WreckTypeRow>> {
        self.read(|conn| {
            let mut query = conn.prepare_cached(
                "SELECT t.typeID,t.groupID,coalesce(t.raceID,0),t.typeName,t.published
                 FROM static_cache_600004 t JOIN static_cache_600002 g USING(groupID)
                 WHERE g.categoryID=6 OR t.groupID=186 ORDER BY t.typeID",
            )?;
            let rows = query.query_map([], |row| Ok(WreckTypeRow {
                type_id: row.get(0)?, group_id: row.get(1)?, race_id: row.get(2)?,
                name: row.get(3)?, published: row.get(4)?,
            }))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Reconcile a committed operation after an interrupted publication. The
    /// old hull, character and source system must match the original request.
    pub fn combat_loss_receipt(&self, operation: [u8; 16], character: u64, ship: u64, system: u64) -> Result<Option<LossDebris>> {
        self.read(move |conn| {
            let row: Option<(i64, bool)> = conn.prepare_cached(
                "SELECT r.debris,NOT EXISTS(SELECT 1 FROM items c WHERE c.location_id=r.debris)
                 FROM (SELECT wreck_id AS debris,character_id,old_ship_id,solar_system_id AS system
                       FROM ship_loss_receipts WHERE operation=?1 UNION ALL
                       SELECT corpse_id,character_id,old_ship_id,old_system FROM pod_loss_receipts WHERE operation=?1) r
                 WHERE r.character_id=?2 AND r.old_ship_id=?3 AND r.system=?4",
            )?.query_row(params![operation.as_slice(), id(character)?, id(ship)?, id(system)?], |row|
                Ok((row.get(0)?, row.get(1)?))).optional()?;
            let Some((debris, empty)) = row else { return Ok(None) };
            // The debris' row, written with the loss, is the one source of its state.
            let container = super::space_cargo::container_by_id(conn, debris)?
                .ok_or_else(|| Error::Integrity("a loss's debris has no container row".into()))?;
            Ok(Some(LossDebris { container, empty }))
        })
    }

    /// Medical home and its map context for the station handoff. The loss
    /// transaction checks the station again before committing.
    pub fn combat_clone_destination(&self, character: u64) -> Result<super::docked_relocation::DockedDestination> {
        self.read(move |conn| clone_destination(conn, id(character)?))
    }

    /// Change hull and journal the destruction in the same transaction. Ship
    /// loss can drop whole stacks into a wreck. Pod loss destroys the installed
    /// implants and seats the pilot in a fresh capsule at their medical home.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_combat_loss<P, D, F>(
        &self,
        request: LossRequest,
        report: Arc<LossReport>,
        combat: Option<super::combat_checkpoint::Checkpoint>,
        rules: Arc<SkillRules>,
        planner: Arc<LossPlanner>,
        mut drops: D,
        prepare: F,
    ) -> Result<CombatLoss<P>>
    where
        P: super::docked_ship_transitions::BoardingPublication,
        D: FnMut(&LostItem) -> bool + Send + 'static,
        F: FnOnce(&CharacterStateSnapshot, Option<u64>) -> Result<P> + Send + 'static,
    {
        if request.operation == [0; 16] || request.at_sim_time <= 0 {
            return Err(Error::Invalid("invalid ship loss"));
        }
        let position = super::space::finite(request.position)?;
        let resources = self.publication_resources()?;
        let evaluator = self.dogma_transition_evaluator()?;
        let skill_request = request.skills();
        let (ship_dogma, stowed, capsule_condition, prepared_home) = self.read(|conn| {
            let tx = conn.transaction()?;
            let character = id(request.character_id)?;
            let profile = characters::snapshot_in_transaction(&tx, id(request.account_id)?, character)?;
            request.validate_context(&profile)?;
            let (stowed, home) = match request.kind {
                LossKind::Ship { .. } => (stowed_capsule(&tx, character)?, None),
                LossKind::Pod { home_station } => {
                    let home = clone_destination(&tx, character)?;
                    if home.station_id != home_station { return Err(Error::Conflict("medical home changed")); }
                    (None, Some(home))
                }
            };
            let condition = stowed.map(|capsule| dogma::ship_condition_in_transaction(&tx, character, capsule))
                .transpose()?.flatten();
            let settled = skills::current_snapshot_in_transaction(&tx, skill_request, &rules, evaluator.as_ref())?;
            let ship = dogma::snapshot_with_skills_in_transaction(
                &tx, skill_request, request.expected_context_revision, MAX_LOST_ITEMS, settled)?;
            tx.commit()?;
            Ok((ship, stowed, condition, home))
        })?;
        // Use the same ID reservation as a fitting plan that splits a stack.
        // Reserving an identity creates no inventory or loss receipt.
        let mut allocated = self.reserve_item_ids(if stowed.is_some() { 1 } else { 2 })?.into_iter();
        let capsule_id = stowed.map(|item| item as u64).unwrap_or_else(|| allocated.next().expect("reserved capsule ID"));
        let debris = id(allocated.next().expect("reserved debris ID"))?;
        let destination = prepared_home.map_or(ship_dogma.profile.solar_system_id, |station| station.station_id);
        let flag = if prepared_home.is_some() { HANGAR_FLAG } else { u32::from(FLAG_IN_SPACE) };
        let mut capsule_dogma = ship_dogma.clone();
        capsule_dogma.profile.ship_item_id = capsule_id;
        capsule_dogma.profile.ship_type_id = CAPSULE_TYPE;
        capsule_dogma.profile.ship_location_id = destination;
        capsule_dogma.profile.context_revision = ship_dogma.profile.context_revision.checked_add(1)
            .ok_or(Error::Invalid("ship loss context overflow"))?;
        if let Some(station) = prepared_home {
            capsule_dogma.profile.station_id = Some(station.station_id);
            capsule_dogma.profile.solar_system_id = station.system_id;
            capsule_dogma.profile.constellation_id = station.constellation_id;
            capsule_dogma.profile.region_id = station.region_id;
            capsule_dogma.character_items.retain(|item| item.flag_id != IMPLANT_FLAG);
        }
        capsule_dogma.ship = InventoryItem {
            item: super::Item { id: capsule_id, type_id: CAPSULE_TYPE, owner_id: request.character_id, location_id: destination, quantity: 1 },
            flag_id: flag, encoded_singleton: 1,
        };
        capsule_dogma.ship_condition = capsule_condition.unwrap_or_else(dogma::RookieShipCondition::pristine);
        capsule_dogma.ship_items.clear();
        capsule_dogma.module_states.clear();
        capsule_dogma.crystal_damage.clear();
        capsule_dogma.banks.clear();
        let plan = planner(&ship_dogma, &capsule_dogma)?;
        let (loss, token) = self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (account, character) = (id(request.account_id)?, id(request.character_id)?);
            let before = characters::snapshot_in_transaction(&tx, account, character)?;
            request.validate_context(&before)?;
            if before != ship_dogma.profile {
                return Err(Error::Conflict("loss dogma input changed"));
            }
            let (home, debris_type, kind) = match request.kind {
                LossKind::Ship { wreck_type } => {
                    let group: Option<i64> = tx.prepare_cached("SELECT groupID FROM static_cache_600004 WHERE typeID=?1")?
                        .query_row([id(wreck_type)?], |row| row.get(0)).optional()?;
                    if group != Some(GROUP_WRECK as i64) { return Err(Error::Invalid("not a wreck type")); }
                    (None, wreck_type, DestructionKind::ShipLoss)
                }
                LossKind::Pod { home_station } => {
                    let station = clone_destination(&tx, character)?;
                    if station.station_id != home_station { return Err(Error::Conflict("medical home changed")); }
                    let corpse = if before.gender_id == 0 { FEMALE_CORPSE } else { MALE_CORPSE };
                    (Some(station), corpse, DestructionKind::PodLoss)
                }
            };
            super::reprocessing::require_no_incomplete_reprocessing(&tx, character)?;
            let blocked: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0) OR EXISTS(SELECT 1 FROM development_bulk_operations p WHERE p.character_id=?1 AND (SELECT count(*) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce)<p.chunk_count) OR EXISTS(SELECT 1 FROM inventory_trash_pending WHERE character_id=?1)")?
                .query_row([character], |r| r.get(0))?;
            if blocked {
                return Err(Error::PendingDogmaTransition);
            }
            if let Some(combat) = combat {
                if combat.ship != before.ship_item_id || combat.character != before.character_id
                    || !super::combat_checkpoint::persist_checkpoint(
                        &tx, &combat, super::combat_checkpoint::CheckpointPurpose::Loss, &mut Vec::new(),
                    )? {
                    return Err(Error::Conflict("loss combat context changed"));
                }
            }
            let (ship, system) = (id(before.ship_item_id)?, id(before.solar_system_id)?);
            let capsule = id(capsule_id)?;
            let destination = id(destination)?;
            if home != prepared_home
                || (stowed.is_some() && (stowed_capsule(&tx, character)? != stowed
                    || dogma::ship_condition_in_transaction(&tx, character, capsule)? != capsule_condition)) {
                return Err(Error::Conflict("loss capsule custody changed"));
            }
            let items = lost_items(&tx, ship, character)?;
            let implants: Vec<&InventoryItem> = home.iter().flat_map(|_| &ship_dogma.character_items)
                .filter(|item| item.flag_id == IMPLANT_FLAG).collect();
            let training_at = if implants.is_empty() { None } else {
                Some(skills::settle_before_pod_loss(&tx, skill_request, &rules, evaluator.as_ref())?)
            };
            // Drops are decided per item directly in the ship; a container's
            // contents share its fate.
            let dropping: std::collections::BTreeSet<u64> = items.iter()
                .filter(|i| home.is_none() && i.depth == 1 && !flags::RIG_SLOTS.contains(&i.item.flag_id))
                .filter(|i| drops(i)).map(|i| i.item.item.id).collect();
            let lost = Lost { ship: home.is_none(), items: &items, dropping: &dropping, implants: &implants };
            let aftermath = kills::settle(&tx, &before, &report, lost, request.now_filetime)?;
            place_capsule(&tx, &capsule_dogma.ship, stowed.is_some(), capsule_condition.is_some())?;
            if home.is_none() {
                let [x, y, z] = position;
                tx.prepare_cached("INSERT INTO space_positions VALUES(?1,?2,?3,?4,?5)")?
                    .execute(params![capsule, system, x, y, z])?;
            }
            super::docked_ship_transitions::apply_boarding_plan(&tx, &plan, &ship_dogma, &capsule_dogma, request.at_sim_time, false)?;
            place_in_space(&tx, debris, debris_type, character, system, position)?;
            let current_data: i64 = tx
                .prepare_cached("SELECT data_revision FROM character_runtime WHERE character_id=?1")?
                .query_row([character], |r| r.get(0))?;
            let next_data = current_data.checked_add(1).ok_or(Error::Invalid("ship loss data revision overflow"))?;
            let (old_context, old_data) = (id(before.context_revision)?, id(before.data_revision)?);
            let next_context = old_context.checked_add(1).ok_or(Error::Invalid("ship loss context overflow"))?;
            let changed = if let Some(station) = home {
                let (new_system, constellation, region) = (id(station.system_id)?, id(station.constellation_id)?, id(station.region_id)?);
                tx.prepare_cached("INSERT INTO pod_loss_receipts VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)")?.execute(params![
                    request.operation.as_slice(), character, ship, capsule, debris, system, destination,
                    new_system, constellation, region, old_context, next_context,
                    old_data, next_data, request.at_sim_time])?;
                tx.prepare_cached("UPDATE character_runtime SET active_ship_id=?2,context_revision=?3,data_revision=?4,
                    station_id=?8,solar_system_id=?9,constellation_id=?10,region_id=?11
                    WHERE character_id=?1 AND active_ship_id=?5 AND context_revision=?6 AND data_revision=?7")?
                    .execute(params![character, capsule, next_context, next_data, ship, old_context, current_data,
                        destination, new_system, constellation, region])?
            } else {
                tx.prepare_cached("INSERT INTO ship_loss_receipts VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)")?.execute(params![
                    request.operation.as_slice(), character, ship, capsule, debris, system,
                    old_context, next_context, old_data, next_data, request.at_sim_time])?;
                tx.prepare_cached("UPDATE character_runtime SET active_ship_id=?2,context_revision=?3,data_revision=?4
                    WHERE character_id=?1 AND active_ship_id=?5 AND context_revision=?6 AND data_revision=?7")?
                    .execute(params![character, capsule, next_context, next_data, ship, old_context, current_data])?
            };
            if changed != 1 {
                return Err(Error::Conflict("ship loss revision changed"));
            }
            // The hull's banks go before its modules (`fitted_state_banked_delete`).
            tx.prepare_cached("DELETE FROM weapon_bank_members WHERE ship_id=?1")?.execute([ship])?;
            tx.prepare_cached("DELETE FROM space_positions WHERE item_id=?1")?.execute([ship])?;
            let destroyed_count = items.iter().filter(|i| !dropping.contains(&i.top)).count() + implants.len() + 1;
            let op = operation_text(kind.name(), &request.operation);
            destruction::open_destruction(&tx, &op, kind, Some(request.character_id),
                Some(before.solar_system_id), request.at_sim_time, destroyed_count)?;
            let mut destroyed = Vec::with_capacity(destroyed_count);
            let destroy = |item: &InventoryItem, fitted, destroyed: &mut Vec<InventoryItem>| -> Result<()> {
                let row = destruction::destroy_snapshotted(&tx, &op, destroyed.len(), item.clone(), fitted)?;
                destroyed.push(row);
                Ok(())
            };
            // Children before containers; charges and cargo before the modules whose
            // slots they share (a module's state row goes only from an empty slot).
            let lost = |i: &&LostItem| !dropping.contains(&i.top);
            for item in items.iter().rev().filter(lost).filter(|i| !i.module) {
                destroy(&item.item, false, &mut destroyed)?;
            }
            let mut dropped = Vec::with_capacity(dropping.len());
            let ordered = items.iter().filter(|i| i.depth == 1 && dropping.contains(&i.item.item.id));
            for item in ordered.clone().filter(|i| !i.module).chain(ordered.filter(|i| i.module)) {
                let moved = item.item.item.id;
                let row = id(moved)?;
                if item.module {
                    tx.prepare_cached("DELETE FROM fitted_module_states WHERE module_id=?1")?.execute([row])?;
                }
                tx.prepare_cached("UPDATE items SET location_id=?2 WHERE id=?1")?.execute(params![row, debris])?;
                crate::item_moves::restore_metadata(&tx, row, i64::from(WRECK_CONTENTS_FLAG), item.item.encoded_singleton as i64)?;
                let move_op = format!("{op}_{moved}");
                tx.prepare_cached("INSERT INTO item_moves VALUES(?1,?2,?3,?4,?3,?5)")?
                    .execute(params![move_op, row, character, ship, debris])?;
                tx.prepare_cached("INSERT INTO item_move_metadata VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![
                    move_op, id(item.item.item.type_id)?, id(item.item.item.quantity)?, item.item.encoded_singleton as i64,
                    i64::from(item.item.flag_id), i64::from(WRECK_CONTENTS_FLAG)])?;
                let mut placed = item.item.clone();
                placed.item.location_id = debris as u64;
                placed.flag_id = WRECK_CONTENTS_FLAG;
                dropped.push(placed);
            }
            // The wreck or corpse stands in space with its row,
            // whatever the system's budget.
            let standing = super::space_cargo::record_loss_debris(&tx, debris, &before,
                home.is_none().then_some(ship), dropped.is_empty(), request.at_sim_time)?;
            for item in items.iter().rev().filter(lost).filter(|i| i.module) {
                destroy(&item.item, true, &mut destroyed)?;
            }
            for implant in implants {
                destroy(implant, false, &mut destroyed)?;
            }
            destroy(&ship_dogma.ship, false, &mut destroyed)?;
            if let Some(at) = training_at {
                skills::rebase_after_pod_loss(&tx, skill_request, &rules, evaluator.as_ref(), at)?;
            }
            let training_ends = skills::next_wake(&tx, character)?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            let charges = ChargeSnapshot {
                profile: profile.clone(),
                samples: dogma::charges::read_samples(&tx, character, capsule, plan.embarked_charges.len())?,
                passive_effects: dogma::charges::read_passives(&tx, character, plan.embarked_passive_effects.len())?,
            };
            let mut prepared = prepare(&profile, training_ends)?;
            let fence = super::character_publication::fence_in_transaction(&tx, character, resources)?;
            let debris = item_row(&tx, debris)?;
            tx.commit()?;
            prepared.committed();
            Ok(((profile, debris, standing, dropped, destroyed, charges, aftermath, prepared), fence.committed()))
        })?;
        let (profile, debris, standing, dropped, destroyed, charges, aftermath, prepared) = loss;
        Ok(CombatLoss {
            profile,
            debris,
            standing,
            dropped,
            destroyed,
            charges,
            aftermath,
            publication: self.publication_guard(token),
            prepared,
        })
    }

}

pub struct WreckTypeRow {
    pub type_id: u32,
    pub group_id: u32,
    pub race_id: u32,
    pub name: String,
    pub published: bool,
}

/// A wreck, jetcan or corpse standing in space: its row, and whether it holds
/// nothing now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LossDebris {
    pub container: crate::space_cargo::SpaceContainer,
    pub empty: bool,
}
impl LossDebris {
    pub fn item(&self) -> u64 {
        self.container.item_id
    }
    pub fn wreck(&self) -> bool {
        self.container.kind == crate::space_cargo::ContainerKind::Wreck
    }
}

pub struct PositionedDebris {
    pub debris: LossDebris,
    pub position: [f64; 3],
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dogma::DogmaBoardingPlan;
    use crate::combat_checkpoint::{ChargeUse, Checkpoint, CombatState, SlotUse};
    use crate::kills::{Attacker, Combatant, Kill};
    use crate::fitting::{
        FitStep, UnfitPlace,
        tests::{AMMO, HIGH, LASER, Pilot, RIG, pilot_passive, spec},
    };

    const WRECK: u64 = 26484;
    const AT: [f64; 3] = [1.0e5, 2.0e5, -3.0e5];
    struct Publication(bool);
    impl super::super::docked_ship_transitions::BoardingPublication for Publication {
        fn committed(&mut self) {
            self.0 = true;
        }
    }
    struct ImplantFixture;
    impl dogma::DogmaTransitionEvaluator for ImplantFixture {
        fn effective_training_attributes(&self, snapshot: &DockedDogmaSnapshot) -> Result<crucysian_domain::skills::TrainingAttributes> {
            Ok(snapshot.skills.attributes)
        }
        fn evaluate(&self, _: &DockedDogmaSnapshot, _: &DockedDogmaSnapshot) -> Result<dogma::DogmaTransitionPlan> {
            Err(Error::Invalid("fixture has no skill changes"))
        }
    }
    /// The capsule keeps the pilot's one stored charge and started effect.
    fn planner(character: u64) -> Arc<LossPlanner> {
        Arc::new(move |before: &DockedDogmaSnapshot, after: &DockedDogmaSnapshot| {
            assert_eq!(after.ship.item.type_id, CAPSULE_TYPE);
            assert_ne!(before.profile.ship_item_id, after.profile.ship_item_id);
            Ok(DogmaBoardingPlan {
                before_charges: vec![spec()],
                before_passive_effects: vec![pilot_passive(character)],
                parked_charges: vec![spec()],
                embarked_charges: vec![spec()],
                embarked_passive_effects: vec![pilot_passive(character)],
                offline_modules: vec![],
            })
        })
    }
    /// A loss nobody shot, of a hull nobody covers.
    fn unseen() -> Arc<LossReport> {
        Arc::new(LossReport::default())
    }
    fn report(victim: u64, killer: u64) -> Arc<LossReport> {
        let pirate = Attacker {
            who: Combatant { corporation: Some(1_000_125), ship_type: 600, ..Combatant::default() },
            weapon_type: 0, damage: 12.4, unlawful: false,
        };
        let final_blow = Attacker {
            who: Combatant { character: Some(killer), corporation: Some(1_000_044), security: Some(-1.23), ship_type: 587, ..Combatant::default() },
            weapon_type: 2048, damage: 99.6, unlawful: true,
        };
        Arc::new(LossReport {
            hull_value: Some(1_000_001),
            criminal: false,
            kill: Some(Kill {
                victim: Combatant { character: Some(victim), corporation: Some(1_000_045), ship_type: 606, ..Combatant::default() },
                damage_taken: 112.0, final_blow, others: vec![pirate],
            }),
        })
    }
    fn request(profile: &CharacterStateSnapshot, op: u8) -> LossRequest {
        LossRequest {
            account_id: 1,
            character_id: profile.character_id,
            expected_context_revision: profile.context_revision,
            ship_id: profile.ship_item_id,
            position: AT,
            kind: LossKind::Ship { wreck_type: WRECK },
            now_filetime: 300,
            at_sim_time: 300,
            operation: [op; 16],
        }
    }

    #[test]
    fn a_ship_loss_drops_or_destroys_every_item_once_and_seats_the_pilot_in_its_capsule() -> Result<()> {
        let p = Pilot::new()?;
        let evaluator: Arc<dyn dogma::DogmaTransitionEvaluator> = Arc::new(ImplantFixture);
        p.db.register_dogma_transition_evaluator(&evaluator)?;
        // A wreck type and the corpses (group 14) a pod loss leaves.
        p.sql("INSERT INTO static_cache_600004 VALUES(26484,186,0.0,0.0),(25,14,2.0,0.0),(29148,14,2.0,0.0)", vec![])?;
        crate::space::tests::static_map(&p.db)?;
        let (one, two, rig) = (p.grant(1, LASER as u32, 1)?, p.grant(2, LASER as u32, 1)?, p.grant(3, RIG as u32, 1)?);
        let ammo = p.grant(4, AMMO as u32, 30)?;
        let cargo = p.grant(5, AMMO as u32, 7)?;
        let implant = p.grant(6, AMMO as u32, 1)?;
        p.sql("UPDATE items SET location_id=?2 WHERE id=?1", vec![implant as i64, p.character as i64])?;
        p.sql("INSERT OR REPLACE INTO item_metadata VALUES(?1,89,1)", vec![implant as i64])?;
        let passives = vec![pilot_passive(p.character)];
        p.commit(
            vec![
                FitStep::Fit { item_id: one, source_id: 6, flag: HIGH },
                FitStep::Fit { item_id: two, source_id: 6, flag: HIGH + 1 },
                FitStep::Fit { item_id: rig, source_id: 6, flag: 92 },
            ],
            passives.clone(),
        )?;
        let slots = p.db.reserve_item_ids(2)?;
        let (one_charge, two_charge) = (slots[0], slots[1]);
        let load = |flag, new_id| FitStep::LoadCharge { source_id: ammo, flag, quantity: 10, crystal: false, ready_at: None, new_id: Some(new_id) };
        p.commit(vec![load(HIGH, one_charge), load(HIGH + 1, two_charge)], passives)?;
        let ship = p.ship as i64;
        p.sql("INSERT INTO weapon_bank_members VALUES(?1,?2,?3)", vec![two as i64, one as i64, ship])?;
        p.sql("UPDATE items SET location_id=?2 WHERE id=?1", vec![cargo as i64, ship])?;
        p.sql("INSERT INTO item_metadata VALUES(?1,5,0)", vec![cargo as i64])?;
        let rules = Arc::clone(crate::characters::tests::skill_manifest().rules());
        let docked = p.db.character_state_snapshot(1, p.character)?;
        // A docked ship is not lost.
        assert!(matches!(
            p.db.commit_combat_loss(request(&docked, 1), unseen(), None, Arc::clone(&rules), planner(p.character), |_| true, |_, _| Ok(Publication(false))),
            Err(Error::Conflict(_))
        ));
        let flying = crate::space::tests::commit(&p.db, &docked, crate::space::tests::undock(6), 2)?;
        let killer = p.db.create_character_transaction(crate::characters::tests::command(2, "The Killer", 9))?.character_id;
        let report = report(p.character, killer);
        let balance = p.db.character_state_snapshot(1, p.character)?.wallet_balance;
        p.sql("INSERT INTO insurance_contracts(ship_id,type_id,owner_id,start_filetime,end_filetime,fraction_tenths,premium_minor,quote_source,status)
            SELECT id,type_id,owner_id,100,10000,7,5,zeroblob(32),0 FROM items WHERE id=?1", vec![ship])?;
        let database = p.db.clone();
        let prepare_plan = planner(p.character);
        let competing_plan: Arc<LossPlanner> = Arc::new(move |before, after| {
            let plan = prepare_plan(before, after)?;
            database.call(move |conn| {
                conn.execute("UPDATE docked_ship_initializations SET armor_damage=1.0 WHERE ship_id=?1", [ship])?;
                Ok(())
            })?;
            Ok(plan)
        });
        assert!(matches!(p.db.commit_combat_loss(request(&flying, 3), unseen(), None, Arc::clone(&rules), competing_plan,
            |_| true, |_, _| Ok(Publication(false))), Err(Error::Conflict("loss dogma input changed"))));
        assert_eq!(p.db.character_state_snapshot(1, p.character)?.ship_item_id, p.ship);
        // Laser one drops while its charge is destroyed; laser two is destroyed while
        // its charge drops; the cargo drops; the rig never does.
        let dropped_ids = [one, two_charge, cargo];
        let loss = p.db.commit_combat_loss(
            request(&flying, 3),
            Arc::clone(&report),
            None,
            Arc::clone(&rules),
            planner(p.character),
            move |item| dropped_ids.contains(&item.item.item.id) || item.item.item.id == rig,
            |_, _| Ok(Publication(false)),
        )?;
        assert!(loss.prepared.0, "the publication is told the loss committed");
        // The insurer pays the contract's seven tenths, which ends with the hull, and
        // the victim may kill whoever killed it unlawfully.
        assert_eq!(loss.aftermath.balance, Some(balance + 700_000));
        assert_eq!(loss.profile.wallet_balance, balance + 700_000);
        assert!(p.db.call(move |c| Ok(c.query_row("SELECT status FROM insurance_contracts WHERE ship_id=?1", [ship], |r| r.get::<_, i64>(0))?))? == 1);
        let right = crate::killrights::KillRightChange { set: true, at: 300, holder: p.character, target: killer };
        assert_eq!(loss.aftermath.kill_rights, [right]);
        let (blow, blob): (i64, String) = p.db.call(|c| Ok(c.query_row(
            "SELECT final_character_id,kill_blob FROM ship_kill_reports", [], |r| Ok((r.get(0)?, r.get(1)?)))?))?;
        assert_eq!(blow, killer as i64);
        assert!(blob.starts_with("<attackers><a r=\"1000125\" s=\"600\" d=\"12\"/></attackers><items><i t="), "{blob}");
        assert!(blob.ends_with("</i></items>"), "{blob}");
        for (quantity, dropped) in [(10, false), (10, true), (7, true)] {
            let fate = if dropped { format!("d=\"{quantity}\" x=\"0\"") } else { format!("d=\"0\" x=\"{quantity}\"") };
            assert!(blob.contains(&fate), "{blob}");
        }
        let (capsule, wreck) = (loss.profile.ship_item_id, loss.debris.item.id);
        assert_eq!(loss.profile.ship_type_id, CAPSULE_TYPE);
        assert_eq!((loss.debris.item.type_id, loss.debris.item.owner_id, loss.debris.item.location_id), (WRECK, p.character, 7));
        assert_eq!(loss.profile.ship_item_id, capsule);
        assert_eq!((loss.profile.station_id, loss.profile.solar_system_id), (None, 7));
        assert_eq!(loss.profile.context_revision, flying.context_revision + 1);
        assert_eq!(p.db.character_state_snapshot(1, p.character)?, loss.profile);
        for item in [capsule, wreck] {
            assert_eq!(p.db.space_position(item)?, Some(crate::space::SpacePosition { solar_system_id: 7, position: AT }));
            assert_eq!(p.place(item)?, (7, 1, 0));
        }
        assert_eq!(p.db.space_position(p.ship)?, None);
        let in_wreck = |item| -> Result<bool> { Ok(p.place(item)?.0 == wreck as i64 && p.place(item)?.2 == 0) };
        assert!(in_wreck(one)? && in_wreck(two_charge)? && in_wreck(cargo)?);
        assert_eq!(p.place(cargo)?.1, 7, "a dropped stack keeps its quantity");
        // The wreck stands as a container: the spawn read finds it.
        let standing = p.db.space_debris(7, 4)?.debris;
        assert_eq!(standing.len(), 1);
        let row = standing[0].debris.container;
        assert_eq!(row, loss.standing, "the committed row is the one the system shows");
        assert_eq!((row.item_id, row.kind, row.owner, row.launcher), (wreck, crate::space_cargo::ContainerKind::Wreck, p.character, Some(p.ship)));
        assert_eq!(row.expires_sim - row.created_sim, crate::space_cargo::PLAYER_WRECK_LIFETIME);
        assert!(!standing[0].debris.empty && !row.emptied && standing[0].debris.wreck());
        let destroyed: Vec<u64> = loss.destroyed.iter().map(|d| d.item.id).collect();
        assert_eq!(destroyed.len(), 4);
        assert_eq!(destroyed.last(), Some(&p.ship), "the hull goes last");
        for item in [one_charge, two, rig, p.ship] {
            assert!(destroyed.contains(&item));
            assert_eq!((p.place(item)?.0, p.place(item)?.2), (10, 147));
        }
        let left: (i64, i64, i64) = p.db.call(move |c| {
            Ok(c.query_row(
                "SELECT (SELECT count(*) FROM fitted_module_states),(SELECT count(*) FROM weapon_bank_members),(SELECT item_count FROM item_destruction_operations WHERE kind='ship_loss')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })?;
        assert_eq!(left, (0, 0, 4));
        assert_eq!(loss.charges.samples.len(), 1);
        // The loss happens once: the hull is no longer the pilot's.
        assert!(p
            .db
            .commit_combat_loss(request(&flying, 4), unseen(), None, Arc::clone(&rules), planner(p.character), |_| true, |_, _| Ok(Publication(false)))
            .is_err());
        // The runtime never changes hull in space without a receipt.
        let character = p.character as i64;
        assert!(p
            .sql("UPDATE character_runtime SET active_ship_id=?2,context_revision=context_revision+1,data_revision=data_revision+1 WHERE character_id=?1", vec![character, wreck as i64])
            .is_err());
        drop(loss.publication);
        // Podded by the same criminal while criminal: no payout, the right starts over.
        let mut again = LossReport::clone(&report);
        again.criminal = true;
        let pod_report = Arc::new(again);
        let mut pod_request = request(&loss.profile, 5);
        pod_request.kind = LossKind::Pod { home_station: 6 };
        pod_request.now_filetime += 1;
        pod_request.at_sim_time += 1;
        let revived = p.db.commit_combat_loss(
            pod_request, pod_report, None, rules, planner(p.character), |_| true, |_, _| Ok(Publication(false)),
        )?;
        assert!(revived.prepared.0);
        assert_eq!(revived.aftermath.balance, None);
        assert_eq!(revived.aftermath.kill_rights, [crate::killrights::KillRightChange { at: 301, ..right }]);
        let pods: i64 = p.db.call(|c| Ok(c.query_row("SELECT count(*) FROM ship_kill_reports WHERE kill_blob LIKE '%f=\"89\"%'", [], |r| r.get(0))?))?;
        assert_eq!(pods, 1, "a pod's report lists its implants");
        assert_eq!(revived.profile.station_id, Some(6));
        assert_ne!(revived.profile.ship_item_id, capsule);
        assert_eq!(p.place(revived.profile.ship_item_id)?, (6, 1, 4));
        assert_eq!(p.place(capsule)?, (10, 1, 147));
        assert_eq!(p.place(implant)?, (10, 1, 147));
        assert_eq!(p.db.space_position(capsule)?, None);
        assert_eq!(p.db.space_position(revived.debris.item.id)?, Some(crate::space::SpacePosition { solar_system_id: 7, position: AT }));
        // The corpse stands with its own row and expiry, after the wreck.
        let after = p.db.space_debris(7, 4)?.debris;
        assert_eq!(after.len(), 2);
        let corpse = after[1].debris.container;
        assert_eq!((corpse.item_id, corpse.kind, corpse.launcher), (revived.debris.item.id, crate::space_cargo::ContainerKind::Corpse, None));
        assert_eq!((corpse, corpse.expires_sim - corpse.created_sim), (revived.standing, crate::space_cargo::CORPSE_LIFETIME));
        assert_eq!(p.db.combat_loss_receipt([5; 16], p.character, capsule, 7)?.map(|d| d.container), Some(corpse));
        Ok(())
    }

    #[test]
    fn a_damaged_crystal_stays_single_and_a_worn_one_is_journaled() -> Result<()> {
        let p = Pilot::new()?;
        let laser = p.grant(1, LASER as u32, 1)?;
        let crystal = p.grant(2, AMMO as u32, 1)?;
        let passives = vec![pilot_passive(p.character)];
        p.commit(vec![FitStep::Fit { item_id: laser, source_id: 6, flag: HIGH }], passives.clone())?;
        let load = FitStep::LoadCharge { source_id: crystal, flag: HIGH, quantity: 1, crystal: true, ready_at: None, new_id: None };
        p.commit(vec![load.clone()], passives.clone())?;
        let (item, character) = (crystal as i64, p.character as i64);
        // Damage needs a single unit, only grows, and keeps the crystal single.
        let before = p.revision()?;
        p.sql("INSERT INTO crystal_damage VALUES(?1,?2,0.25,1)", vec![item, character])?;
        assert_eq!(p.revision()?, before + 1);
        assert!(p.sql("UPDATE crystal_damage SET damage=0.1,revision=2 WHERE item_id=?1", vec![item]).is_err());
        assert!(p.sql("UPDATE item_metadata SET encoded_singleton=0 WHERE item_id=?1", vec![item]).is_err());
        assert!(p.sql("DELETE FROM crystal_damage WHERE item_id=?1", vec![item]).is_err());
        p.commit(vec![FitStep::UnloadCharge { charge_id: crystal, to: UnfitPlace::Hangar, quantity: None, merge_into: None }], passives.clone())?;
        let singleton: i64 = p.db.read(move |c| Ok(c.query_row("SELECT encoded_singleton FROM item_metadata WHERE item_id=?1", [item], |r| r.get(0))?))?;
        assert_eq!(singleton, 1);
        let mut loaded = passives.clone();
        loaded.push(dogma::charges::PassiveEffectKey { item_id: crystal, effect_id: 596 });
        p.commit(vec![load], loaded)?;
        crate::space::tests::static_map(&p.db)?;
        let docked = p.db.character_state_snapshot(1, p.character)?;
        let flying = crate::space::tests::commit(&p.db, &docked, crate::space::tests::undock(6), 7)?;
        // Worn out, it leaves the slot for terminal custody under its own kind.
        let wear = ChargeUse::Crystal { damage: 1.0, worn_out: true };
        let module = checkpoint(&flying, laser, wear, 1);
        assert!(p.db.save_combat_checkpoints(vec![module])?.is_empty(), "a module is not a crystal");
        let gone = p.db.save_combat_checkpoints(vec![checkpoint(&flying, crystal, wear, 2)])?.pop().unwrap().item;
        assert_eq!((gone.item.id, gone.flag_id), (crystal, 147));
        assert_eq!(p.place(crystal)?, (10, 1, 147));
        let after = p.db.dogma_charge_snapshot(1, p.character, flying.context_revision)?;
        assert_eq!(after.passive_effects.iter().map(|s| s.key).collect::<Vec<_>>(), passives);
        let kind: String = p.db.call(move |c| {
            Ok(c.query_row("SELECT o.kind FROM item_destructions d JOIN item_destruction_operations o USING(operation) WHERE d.item_id=?1", [item], |r| r.get(0))?)
        })?;
        assert_eq!(kind, "crystal_destroyed");
        Ok(())
    }

    fn checkpoint(profile: &CharacterStateSnapshot, item: u64, value: ChargeUse, sequence: u64) -> Checkpoint {
        Checkpoint {
            character: profile.character_id, ship: profile.ship_item_id, context: profile.context_revision,
            system: profile.solar_system_id, at: 300, sequence, position: AT,
            aggression: Vec::new(),
            state: Some(CombatState { capacitor: 41.0, shield: 30.0, armor_damage: 7.0, hull_damage: 8.0,
                slots: vec![SlotUse { item, flag: HIGH, value }], modules: Vec::new() }),
        }
    }

    #[test]
    fn terminal_slot_retires_only_its_own_passives_before_docking() -> Result<()> {
        check_terminal_slot(false)
    }

    #[test]
    fn terminal_slot_in_the_dock_transaction_preserves_other_passives() -> Result<()> {
        check_terminal_slot(true)
    }

    fn check_terminal_slot(on_dock: bool) -> Result<()> {
        use crate::dogma::charges::PassiveEffectKey;
        let p = Pilot::new()?;
        let module = p.grant(1, LASER as u32, 1)?;
        let stack = p.grant(2, AMMO as u32, 20)?;
        let loaded = p.db.reserve_item_ids(1)?[0];
        let keys = vec![
            pilot_passive(p.character),
            PassiveEffectKey { item_id: module, effect_id: 42 },
            PassiveEffectKey { item_id: loaded, effect_id: 596 },
            PassiveEffectKey { item_id: loaded, effect_id: 804 },
        ];
        p.commit(vec![
            FitStep::Fit { item_id: module, source_id: 6, flag: HIGH },
            FitStep::LoadCharge { source_id: stack, flag: HIGH, quantity: 10, crystal: false, ready_at: None, new_id: Some(loaded) },
        ], keys.clone())?;
        crate::space::tests::static_map(&p.db)?;
        let docked = p.db.character_state_snapshot(1, p.character)?;
        let flying = crate::space::tests::commit(&p.db, &docked, crate::space::tests::undock(6), 7)?;
        let passives = |context| -> Result<_> {
            Ok(p.db.dogma_charge_snapshot(1, p.character, context)?.passive_effects)
        };
        let before = passives(flying.context_revision)?;
        assert_eq!(before.iter().map(|s| s.key).collect::<Vec<_>>(), keys);
        let partial = checkpoint(&flying, loaded, ChargeUse::Ammunition { remaining: 3 }, 1);
        p.db.save_combat_checkpoints(vec![partial.clone()])?;
        assert_eq!(passives(flying.context_revision)?, before);
        let empty = checkpoint(&flying, loaded, ChargeUse::Ammunition { remaining: 0 }, 2);
        if !on_dock {
            // A bad count must roll back the entire terminal operation,
            // including its checkpoint sequence and the destruction journal.
            p.sql("UPDATE dogma_passive_state SET active_count=3 WHERE character_id=?1", vec![p.character as i64])?;
            assert!(matches!(p.db.save_combat_checkpoints(vec![empty.clone()]), Err(Error::Integrity(_))));
            assert_eq!(p.place(loaded)?.1, 3);
            p.sql("UPDATE dogma_passive_state SET active_count=4 WHERE character_id=?1", vec![p.character as i64])?;
            assert_eq!(passives(flying.context_revision)?, before);
            p.db.save_combat_checkpoints(vec![empty.clone(), empty.clone(), partial])?;
            assert_eq!(passives(flying.context_revision)?, &before[..2]);
        }
        let current = p.db.character_state_snapshot(1, p.character)?;
        let mut dock = crate::space::tests::request(&current, crate::space::SpaceMove::Dock { station: 6 });
        dock.at_sim_time = empty.at;
        let home = p.db.commit_space_transition(
            dock, current, [8; 16], on_dock.then_some(empty), |_, _| Ok(Publication(false)),
        )?.profile.clone();
        assert_eq!(passives(home.context_revision)?, &before[..2]);

        // Reproduce an older save with both effects still owned by the spent
        // slot. The immutable receipt survives a reopen and is safe to replay.
        p.sql("INSERT INTO dogma_passive_effects VALUES(?1,?2,596,200),(?1,?2,804,200)",
              vec![p.character as i64, loaded as i64])?;
        p.sql("UPDATE dogma_passive_state SET active_count=active_count+2 WHERE character_id=?1",
              vec![p.character as i64])?;
        assert_eq!(passives(home.context_revision)?, before);
        p.db.call(crate::combat_checkpoint::reconcile_spent_slots)?;
        assert_eq!(passives(home.context_revision)?, &before[..2]);
        let revision = p.revision()?;
        p.db.call(crate::combat_checkpoint::reconcile_spent_slots)?;
        assert_eq!(p.revision()?, revision);
        assert_eq!(p.place(loaded)?.2, 147);
        Ok(())
    }

    #[test]
    fn terminal_slot_in_a_loss_is_retired_by_capsule_boarding() -> Result<()> {
        let p = Pilot::new()?;
        let evaluator: Arc<dyn dogma::DogmaTransitionEvaluator> = Arc::new(ImplantFixture);
        p.db.register_dogma_transition_evaluator(&evaluator)?;
        p.sql("CREATE TABLE static_cache_800006(typeID INTEGER,attributeID INTEGER,value REAL)", vec![])?;
        p.sql("CREATE TABLE static_cache_800004(attributeID INTEGER,defaultValue REAL)", vec![])?;
        p.sql("INSERT INTO static_cache_600004 VALUES(26484,186,0.0,0.0)", vec![])?;
        crate::space::tests::static_map(&p.db)?;
        let module = p.grant(1, LASER as u32, 1)?;
        let stack = p.grant(2, AMMO as u32, 20)?;
        let loaded = p.db.reserve_item_ids(1)?[0];
        let extra = dogma::charges::PassiveEffectKey { item_id: loaded, effect_id: 596 };
        p.commit(vec![
            FitStep::Fit { item_id: module, source_id: 6, flag: HIGH },
            FitStep::LoadCharge { source_id: stack, flag: HIGH, quantity: 10, crystal: false, ready_at: None, new_id: Some(loaded) },
        ], vec![pilot_passive(p.character), extra])?;
        let docked = p.db.character_state_snapshot(1, p.character)?;
        let flying = crate::space::tests::commit(&p.db, &docked, crate::space::tests::undock(6), 7)?;
        let empty = checkpoint(&flying, loaded, ChargeUse::Ammunition { remaining: 0 }, 1);
        let original = planner(p.character);
        let loss = p.db.commit_combat_loss(
            request(&flying, 8), unseen(), Some(empty),
            Arc::clone(crate::characters::tests::skill_manifest().rules()),
            Arc::new(move |before, after| {
                let mut plan = original(before, after)?;
                plan.before_passive_effects.push(extra);
                Ok(plan)
            }),
            |_| false, |_, _| Ok(Publication(false)),
        )?;
        assert_eq!(p.place(loaded)?.2, 147);
        assert_eq!(loss.charges.passive_effects.len(), 1);
        assert_eq!(loss.charges.passive_effects[0].key, pilot_passive(p.character));
        Ok(())
    }

    #[test]
    fn a_stale_combat_checkpoint_cannot_restore_an_empty_stack_or_an_old_position() -> Result<()> {
        let p = Pilot::new()?;
        let laser = p.grant(1, LASER as u32, 1)?;
        let ammunition = p.grant(2, AMMO as u32, 20)?;
        let loaded = p.db.reserve_item_ids(1)?[0];
        p.commit(vec![FitStep::Fit { item_id: laser, source_id: 6, flag: HIGH },
            FitStep::LoadCharge { source_id: ammunition, flag: HIGH, quantity: 10, crystal: false, ready_at: None, new_id: Some(loaded) }], vec![pilot_passive(p.character)])?;
        crate::space::tests::static_map(&p.db)?;
        let docked = p.db.character_state_snapshot(1, p.character)?;
        let flying = crate::space::tests::commit(&p.db, &docked, crate::space::tests::undock(6), 7)?;
        let current = checkpoint(&flying, loaded, ChargeUse::Ammunition { remaining: 4 }, 2);
        p.db.save_combat_checkpoints(vec![current.clone()])?;
        let mut older = checkpoint(&flying, loaded, ChargeUse::Ammunition { remaining: 1 }, 1);
        older.position = [0.0; 3];
        p.db.save_combat_checkpoints(vec![older])?;
        assert_eq!(p.place(loaded)?.1, 4);
        assert_eq!(p.db.space_position(p.ship)?.unwrap().position, AT);
        let ship = p.ship as i64;
        let condition: (f64, f64, f64) = p.db.read(move |conn| Ok(conn.query_row("SELECT i.hull_damage,i.armor_damage,d.value
            FROM docked_ship_initializations i JOIN docked_ship_charges d USING(ship_id) WHERE i.ship_id=?1 AND d.charge_attribute=18", [ship], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?))?;
        assert_eq!(condition, (8.0, 7.0, 41.0));
        let mut empty = checkpoint(&flying, loaded, ChargeUse::Ammunition { remaining: 0 }, 3);
        empty.at += 1;
        p.db.save_combat_checkpoints(vec![empty.clone(), empty.clone()])?;
        assert_eq!(p.place(loaded)?.2, 147);
        let current = p.db.character_state_snapshot(1, p.character)?;
        crate::space::tests::commit(&p.db, &current, crate::space::SpaceMove::Dock { station: 6 }, 8)?;
        empty.at += 1;
        p.db.save_combat_checkpoints(vec![empty])?;
        assert_eq!(p.db.space_position(p.ship)?, None);
        let kind: String = p.db.read(move |conn| Ok(conn.query_row("SELECT o.kind FROM item_destructions d
            JOIN item_destruction_operations o USING(operation) WHERE d.item_id=?1", [loaded as i64], |row| row.get(0))?))?;
        assert_eq!(kind, "ammunition_spent");
        Ok(())
    }

    #[test]
    #[ignore = "release timing on a fitted ship with 24 inventory rows and its final combat sample"]
    fn combat_loss_timing() -> Result<()> {
        use crate::combat_checkpoint::{ChargeUse, Checkpoint, CombatState, SlotUse};

        let warm = std::env::var_os("CRUCYSIAN_COMBAT_WARM").is_some();
        let mut elapsed = Vec::new();
        let mut writer = Vec::new();
        for _ in 0..12 {
            let p = Pilot::new()?;
            p.sql("INSERT INTO static_cache_600004 VALUES(26484,186,0.0,0.0)", vec![])?;
            crate::space::tests::static_map(&p.db)?;
            let mut fit = Vec::new();
            for offset in 0..6 {
                let laser = p.grant(offset as u8 + 1, LASER as u32, 1)?;
                let flag = HIGH + offset;
                fit.push(FitStep::Fit { item_id: laser, source_id: 6, flag });
            }
            let ammunition = p.grant(7, AMMO as u32, 120)?;
            let mut slots = Vec::with_capacity(6);
            for (offset, item) in p.db.reserve_item_ids(6)?.into_iter().enumerate() {
                let flag = HIGH + offset as u32;
                fit.push(FitStep::LoadCharge { source_id: ammunition, flag,
                    quantity: 10, crystal: false, ready_at: None, new_id: Some(item) });
                slots.push(SlotUse { item, flag, value: ChargeUse::Ammunition { remaining: 9 } });
            }
            p.commit(fit, vec![pilot_passive(p.character)])?;
            for nonce in 8..20 {
                let cargo = p.grant(nonce, AMMO as u32, 100)?;
                p.sql("UPDATE items SET location_id=?2 WHERE id=?1", vec![cargo as i64, p.ship as i64])?;
                p.sql("INSERT INTO item_metadata VALUES(?1,5,0)", vec![cargo as i64])?;
            }
            let profile = p.db.character_state_snapshot(1, p.character)?;
            let flying = crate::space::tests::commit(&p.db, &profile, crate::space::tests::undock(6), 2)?;
            let loss_request = request(&flying, 3);
            let checkpoint = Checkpoint {
                character: flying.character_id,
                ship: flying.ship_item_id,
                context: flying.context_revision,
                system: flying.solar_system_id,
                at: loss_request.at_sim_time + 1,
                sequence: 1,
                position: loss_request.position,
                aggression: Vec::new(),
                state: Some(CombatState { capacitor: 100.0, shield: 0.0, armor_damage: 100.0,
                    hull_damage: 100.0, slots, modules: Vec::new() }),
            };
            let rules = Arc::clone(crate::characters::tests::skill_manifest().rules());
            if warm { p.db.warm_statements()?; }
            if std::env::var_os("CRUCYSIAN_PROFILE_STORAGE_MICROS").is_some() { p.db.profile_storage_calls(); }
            p.db.start_ledger();
            let started = std::time::Instant::now();
            let loss = p.db.commit_combat_loss(loss_request, unseen(), Some(checkpoint), rules, planner(p.character),
                |item| item.item.item.id % 2 == 0, |_, _| Ok(Publication(false)))?;
            elapsed.push(started.elapsed());
            let ledger = p.db.take_ledger();
            writer.push(ledger.iter().filter(|site| site.writer).map(|site| site.run).sum::<std::time::Duration>());
            assert_eq!(loss.dropped.len() + loss.destroyed.len(), 25);
        }
        elapsed.sort_unstable();
        writer.sort_unstable();
        let ms = |duration: std::time::Duration| duration.as_secs_f64() * 1e3;
        eprintln!("24 fitting/cargo rows, 6 partially spent stacks, 12 first-loss commits, {} statements: total median {:.3} ms, max {:.3} ms; writer median {:.3} ms, max {:.3} ms",
            if warm { "warm" } else { "cold" }, ms(elapsed[elapsed.len()/2]), ms(*elapsed.last().unwrap()), ms(writer[writer.len()/2]), ms(*writer.last().unwrap()));
        Ok(())
    }
}

//! Ship fitting custody: modules, rigs and subsystems in their slots, each fitted
//! module's state (online, damage, charge readiness), and the one transaction that
//! changes them together with the pilot's started effects and rechargeable values.
//! The dogma plan is computed off the writer; this file only checks and writes it.
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters, id,
    development_commands::{self, CommandError, CommandKind, CommandResult, DevelopmentCommand, DevelopmentExecution, DevelopmentReceipt, ItemGrant},
    dogma::charges::{self, ChargeSpec, PassiveEffectKey},
    inventory::InventoryItem,
    item_moves::{self, MoveReceipt, MoveRequest, RelocatedItem},
    module_repair,
};
use crucysian_domain::flags;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::{BTreeMap, BTreeSet};

/// Schema 33: `fitted_module_states` and the custody triggers. The triggers read
/// only inventory tables (a trigger body is compiled with every statement on its
/// table, so it cannot name a static table a fresh database lacks): an item with a
/// state row is a module, one per slot; any other item in a slot is its charge, at
/// most one, and only beside a module. Categories (7/32 modules, 8 charges) are
/// checked by the commit and by every dogma snapshot.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(&render_flags(r#"
      CREATE TABLE fitted_module_states(
        module_id INTEGER PRIMARY KEY REFERENCES items(id),
        ship_id INTEGER NOT NULL REFERENCES items(id),
        character_id INTEGER NOT NULL REFERENCES characters(id),
        online INTEGER NOT NULL CHECK(online IN (0,1)),
        online_since INTEGER CHECK((online=1)=(online_since IS NOT NULL)),
        damage REAL NOT NULL CHECK(damage>=0),
        ready_at INTEGER,
        revision INTEGER NOT NULL CHECK(revision>0));
      CREATE INDEX fitted_module_states_ship ON fitted_module_states(ship_id);
      CREATE TRIGGER fitted_state_insert BEFORE INSERT ON fitted_module_states
       WHEN NEW.revision<>1 OR NOT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id
            WHERE i.id=NEW.module_id AND i.location_id=NEW.ship_id AND i.owner_id=NEW.character_id AND i.quantity=1
              AND m.encoded_singleton=1
              AND {fitting(m.flag_id)})
         OR EXISTS(SELECT 1 FROM fitted_module_states s JOIN item_metadata om ON om.item_id=s.module_id
            JOIN item_metadata nm ON nm.item_id=NEW.module_id
            WHERE s.ship_id=NEW.ship_id AND om.flag_id=nm.flag_id)
       BEGIN SELECT RAISE(ABORT,'fitted state needs a fitted module, one per slot'); END;
      CREATE TRIGGER fitted_state_update BEFORE UPDATE ON fitted_module_states
       WHEN NEW.module_id<>OLD.module_id OR NEW.ship_id<>OLD.ship_id OR NEW.character_id<>OLD.character_id
         OR NEW.revision<>OLD.revision+1
       BEGIN SELECT RAISE(ABORT,'invalid fitted state transition'); END;
      CREATE TRIGGER fitted_state_delete BEFORE DELETE ON fitted_module_states
       WHEN EXISTS(SELECT 1 FROM items c JOIN item_metadata cm ON cm.item_id=c.id
            JOIN item_metadata mm ON mm.item_id=OLD.module_id
            WHERE c.location_id=OLD.ship_id AND cm.flag_id=mm.flag_id AND c.id<>OLD.module_id)
       BEGIN SELECT RAISE(ABORT,'a module leaves its slot only without a charge'); END;
      CREATE TRIGGER fitted_state_insert_revision AFTER INSERT ON fitted_module_states
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER fitted_state_update_revision AFTER UPDATE ON fitted_module_states
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER fitted_state_delete_revision AFTER DELETE ON fitted_module_states
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=OLD.character_id; END;
      CREATE TRIGGER fitted_module_stays BEFORE UPDATE OF location_id ON items
       WHEN EXISTS(SELECT 1 FROM fitted_module_states s WHERE s.module_id=OLD.id AND s.ship_id<>NEW.location_id)
       BEGIN SELECT RAISE(ABORT,'a fitted module leaves only through its fitting'); END;
      CREATE TRIGGER fitted_module_slot BEFORE INSERT ON item_metadata
       WHEN EXISTS(SELECT 1 FROM fitted_module_states s WHERE s.module_id=NEW.item_id)
         AND NOT {fitting(NEW.flag_id)}
       BEGIN SELECT RAISE(ABORT,'a fitted module leaves only through its fitting'); END;
      CREATE TRIGGER fitted_module_slot_update BEFORE UPDATE OF flag_id ON item_metadata
       WHEN EXISTS(SELECT 1 FROM fitted_module_states s WHERE s.module_id=NEW.item_id)
         AND NOT {fitting(NEW.flag_id)}
       BEGIN SELECT RAISE(ABORT,'a fitted module leaves only through its fitting'); END;
      CREATE TRIGGER fitted_slot_custody BEFORE INSERT ON item_metadata
       WHEN {fitting(NEW.flag_id)}
         AND EXISTS(SELECT 1 FROM items o JOIN item_metadata om ON om.item_id=o.id JOIN items me ON me.id=NEW.item_id
              WHERE o.location_id=me.location_id AND om.flag_id=NEW.flag_id AND o.id<>NEW.item_id
                AND NOT EXISTS(SELECT 1 FROM fitted_module_states s WHERE s.module_id=o.id))
       BEGIN SELECT RAISE(ABORT,'a fitting slot holds one module and at most one charge'); END;
      CREATE TRIGGER fitted_slot_custody_update BEFORE UPDATE OF flag_id ON item_metadata
       WHEN NEW.flag_id<>OLD.flag_id
         AND {fitting(NEW.flag_id)}
         AND EXISTS(SELECT 1 FROM items o JOIN item_metadata om ON om.item_id=o.id JOIN items me ON me.id=NEW.item_id
              WHERE o.location_id=me.location_id AND om.flag_id=NEW.flag_id AND o.id<>NEW.item_id)
       BEGIN SELECT RAISE(ABORT,'a fitting slot holds one module and at most one charge'); END;
    "#))?;
    Ok(())
}
/// SQL that is true when `column` holds a fitting flag: one `BETWEEN` per rack,
/// from `crucysian_domain::flags` (01750:76-134).
pub(crate) fn fitting_flag_sql(column: &str) -> String {
    let ranges: Vec<String> = flags::Rack::ALL
        .iter()
        .map(|rack| format!("{column} BETWEEN {} AND {}", rack.flags().start(), rack.flags().end()))
        .collect();
    format!("({})", ranges.join(" OR "))
}
/// SQL that is true when `column` holds a high-slot flag (`flags::HIGH_SLOTS`).
fn high_slot_sql(column: &str) -> String {
    format!("{column} BETWEEN {} AND {}", flags::HIGH_SLOTS.start(), flags::HIGH_SLOTS.end())
}
/// SQL that is true when `column` holds a hold's flag (`flags::HOLDS`).
fn hold_flag_sql(column: &str) -> String {
    let holds: Vec<String> = flags::HOLDS.iter().map(u32::to_string).collect();
    format!("{column} IN ({})", holds.join(","))
}
/// A template with `{fitting(column)}`, `{high(column)}` and `{hold(column)}`
/// markers, each replaced by `fitting_flag_sql`, `high_slot_sql` or `hold_flag_sql`.
/// `_local/migrations/schema33_fitting.py` and `schema34_weapon_banks.py` render the
/// same markers from the same `flags.rs` ranges, so a migrated database carries
/// exactly the text a fresh one does.
pub(crate) fn render_flags(template: &str) -> String {
    const MARKERS: [(&str, fn(&str) -> String); 3] =
        [("{fitting(", fitting_flag_sql), ("{high(", high_slot_sql), ("{hold(", hold_flag_sql)];
    let mut out = String::with_capacity(template.len() + 1024);
    let mut rest = template;
    while let Some((start, marker, render)) = MARKERS
        .iter()
        .filter_map(|(marker, render)| rest.find(marker).map(|start| (start, *marker, *render)))
        .min_by_key(|(start, _, _)| *start)
    {
        out.push_str(&rest[..start]);
        let after = &rest[start + marker.len()..];
        let end = after.find(")}").expect("closed flag marker");
        out.push_str(&render(&after[..end]));
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

/// Schema 34: weapon banks. One row per slave; its master is
/// implied by `master_id` (no row of its own). Rows are inserted and deleted, never
/// updated. The triggers keep the membership invariants that inventory tables can
/// show (both modules fitted to the ship in high slots, one type, one pilot; a
/// master is never a slave); group, online state, damage and charges are the
/// planner's. A bank is cleared before any member's state row or slot changes.
/// `weapon_bank_members_master` serves the master lookups of the triggers and the
/// foreign keys' parent checks (a module's state row deleted).
pub(super) fn migrate_weapon_banks(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(&render_flags(r#"
      CREATE TABLE weapon_bank_members(
        module_id INTEGER PRIMARY KEY REFERENCES fitted_module_states(module_id),
        master_id INTEGER NOT NULL REFERENCES fitted_module_states(module_id),
        ship_id INTEGER NOT NULL REFERENCES items(id),
        CHECK(module_id<>master_id));
      CREATE INDEX weapon_bank_members_ship ON weapon_bank_members(ship_id,master_id);
      CREATE INDEX weapon_bank_members_master ON weapon_bank_members(master_id);
      CREATE TRIGGER weapon_bank_insert BEFORE INSERT ON weapon_bank_members
       WHEN NOT EXISTS(SELECT 1 FROM fitted_module_states s JOIN fitted_module_states o ON o.module_id=NEW.master_id
              JOIN items si ON si.id=s.module_id JOIN items oi ON oi.id=o.module_id
              JOIN item_metadata sm ON sm.item_id=s.module_id JOIN item_metadata om ON om.item_id=o.module_id
            WHERE s.module_id=NEW.module_id AND s.ship_id=NEW.ship_id AND o.ship_id=NEW.ship_id
              AND o.character_id=s.character_id AND oi.type_id=si.type_id
              AND {high(sm.flag_id)} AND {high(om.flag_id)})
         OR EXISTS(SELECT 1 FROM weapon_bank_members b WHERE b.module_id=NEW.master_id)
         OR EXISTS(SELECT 1 FROM weapon_bank_members b WHERE b.master_id=NEW.module_id)
       BEGIN SELECT RAISE(ABORT,'a weapon bank joins fitted high-slot modules of one type'); END;
      CREATE TRIGGER weapon_bank_no_update BEFORE UPDATE ON weapon_bank_members
       BEGIN SELECT RAISE(ABORT,'weapon bank rows are never updated'); END;
      CREATE TRIGGER weapon_bank_revision_insert AFTER INSERT ON weapon_bank_members
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1
         WHERE character_id=(SELECT character_id FROM fitted_module_states WHERE module_id=NEW.master_id); END;
      CREATE TRIGGER weapon_bank_revision_delete AFTER DELETE ON weapon_bank_members
       BEGIN UPDATE character_runtime SET data_revision=data_revision+1
         WHERE character_id=(SELECT character_id FROM fitted_module_states WHERE module_id=OLD.master_id); END;
      CREATE TRIGGER fitted_state_banked_delete BEFORE DELETE ON fitted_module_states
       WHEN EXISTS(SELECT 1 FROM weapon_bank_members b WHERE b.module_id=OLD.module_id)
         OR EXISTS(SELECT 1 FROM weapon_bank_members b WHERE b.master_id=OLD.module_id)
       BEGIN SELECT RAISE(ABORT,'a banked module leaves only after its bank'); END;
      CREATE TRIGGER banked_module_slot BEFORE UPDATE OF flag_id ON item_metadata
       WHEN NEW.flag_id<>OLD.flag_id
         AND (EXISTS(SELECT 1 FROM weapon_bank_members b WHERE b.module_id=NEW.item_id)
           OR EXISTS(SELECT 1 FROM weapon_bank_members b WHERE b.master_id=NEW.item_id))
       BEGIN SELECT RAISE(ABORT,'a banked module leaves only after its bank'); END;
    "#))?;
    Ok(())
}
/// The bank rows of `ship`, `(slave, master)` by master then slave (an index read),
/// each module a state row of this snapshot (`states`, in module order), and no
/// master a slave: a corrupt row is an integrity error, never dropped.
pub(crate) fn weapon_banks(tx: &Transaction<'_>, ship: i64, states: &[ModuleState]) -> Result<Vec<(u64, u64)>> {
    let mut query = tx.prepare_cached("SELECT module_id,master_id FROM weapon_bank_members WHERE ship_id=?1 ORDER BY master_id,module_id")?;
    let mut rows = query.query([ship])?;
    let mut banks: Vec<(u64, u64)> = Vec::new();
    let known = |id: i64| id > 0 && states.binary_search_by_key(&(id as u64), |s| s.module_id).is_ok();
    while let Some(row) = rows.next()? {
        let (slave, master): (i64, i64) = (row.get(0)?, row.get(1)?);
        if !known(slave) || !known(master) || banks.len() >= flags::HIGH_SLOTS.clone().count() {
            return Err(Error::Integrity("invalid weapon bank row".into()));
        }
        banks.push((slave as u64, master as u64));
    }
    if banks.iter().any(|(_, master)| banks.iter().any(|(slave, _)| slave == master)) {
        return Err(Error::Integrity("a weapon bank master is a slave".into()));
    }
    Ok(banks)
}

/// One fitted module's state row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModuleState {
    pub module_id: u64,
    pub online: bool,
    /// Simulation time the module went online.
    pub online_since: Option<i64>,
    pub damage: f64,
    /// Simulation time a charge being loaded in space becomes usable.
    pub ready_at: Option<i64>,
    pub revision: u64,
}

/// The state rows of every module fitted to `ship`, in module order (an index read).
pub(crate) fn module_states(tx: &Transaction<'_>, ship: i64, character: i64) -> Result<Vec<ModuleState>> {
    let mut query = tx.prepare_cached(
        "SELECT module_id,online,online_since,damage,ready_at,revision,character_id FROM fitted_module_states WHERE ship_id=?1 ORDER BY module_id",
    )?;
    let mut rows = query.query([ship])?;
    let mut states = Vec::new();
    while let Some(row) = rows.next()? {
        let (module, online, since, damage, ready, revision, owner): (i64, i64, Option<i64>, f64, Option<i64>, i64, i64) =
            (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?);
        if owner != character || module <= 0 || revision <= 0 || !damage.is_finite() || states.len() >= super::dogma::MAX_ITEMS {
            return Err(Error::Integrity("invalid fitted module state".into()));
        }
        states.push(ModuleState {
            module_id: module as u64,
            online: online == 1,
            online_since: since,
            damage,
            ready_at: ready,
            revision: revision as u64,
        });
    }
    Ok(states)
}

/// Where an unfitted module goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnfitPlace {
    Hangar,
    /// The active ship's cargo hold, under its evaluated capacity.
    Cargo { capacity_bits: u64 },
}
/// One custody change of a fitting commit, applied in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitStep {
    /// One unit of `item` (standing in `source`: the hangar or the ship's cargo)
    /// into `flag` of the active ship, offline. A single item moves itself; from a
    /// larger stack the slot gets a new item and the stack keeps the rest. The plan
    /// names the new item by the stack's ID (it never enters a dogma world).
    Fit { item_id: u64, source_id: u64, flag: u32 },
    /// A fitted module to another slot of its rack, keeping its state.
    Refit { item_id: u64, flag: u32 },
    /// A fitted module out of its slot, offline, its state row gone.
    Unfit { item_id: u64, to: UnfitPlace },
    /// A rig destroyed in its slot (the only way it leaves).
    DestroyRig { item_id: u64 },
    /// `quantity` units of the charge stack `source_id` (in the hangar or the ship's
    /// cargo; in space the cargo only) into `flag` beside its module: onto a loaded stack of the same type,
    /// or into an empty slot as a new stack named `new_id` (an item ID the plan
    /// reserved, `reserve_item_ids`); either way the source shrinks, or retires
    /// through the destruction journal when used up. Loaded ammunition has no item
    /// ID on the client (godma keys it `(shipID, flagID, typeID)`; unloading makes a
    /// new item, 00299:733-748), so the cargo stack itself never moves into the slot:
    /// the client would keep it in its inventory cache and list it twice there
    /// (00299:962-997). A crystal or script (`crystal`) is a real item in the slot
    /// (00612:205-214): it loads as one singleton, moving itself when it is the whole
    /// stack. `ready_at` (in space) is when the module may use it.
    LoadCharge { source_id: u64, flag: u32, quantity: u64, crystal: bool, ready_at: Option<i64>, new_id: Option<u64> },
    /// A slot's charge (all of it, or `quantity`) to the hangar or the cargo, onto
    /// the stack `merge_into` there when given (RemoveChargeTo*, 00299:733-748).
    UnloadCharge { charge_id: u64, to: UnfitPlace, quantity: Option<u64>, merge_into: Option<u64> },
    /// A fitted module of a parked hull stored online (`FittingCommit::hull`): it
    /// comes online again when its pilot boards (00260:205-237).
    Online { module_id: u64 },
}
/// A slot's loaded charge before and after a commit: godma's sublocation
/// `(shipID, flagID, typeID)` and its `quantity`, or a crystal by its item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChargeChange {
    pub flag: u32,
    pub type_id: u64,
    pub item_id: u64,
    pub old_quantity: u64,
    pub new_quantity: u64,
    pub crystal: bool,
}
/// A complete evaluated fitting change. `passive_effects` and `charges` are the
/// pilot's whole started passive set and rechargeable parameters after it (a new
/// item named by its source stack's ID, see `FitStep::Fit`).
#[derive(Clone)]
pub struct FittingCommit {
    pub base_data_revision: u64,
    pub at_sim_time: i64,
    pub steps: Vec<FitStep>,
    pub passive_effects: Vec<PassiveEffectKey>,
    pub charges: Vec<ChargeSpec>,
    /// Modules taken offline by the same change (the overload rule, an unfit).
    pub offline: Vec<u64>,
    /// Another of the pilot's assembled hulls in its station hangar, fitted while
    /// parked (a GM's fitted hull): only fits, loads and stored online states, and
    /// no started effects or rechargeable values, which boarding installs.
    pub hull: Option<u64>,
    /// The weapon banks (by master) a member's unfit or move clears, deleted before
    /// any other step.
    pub cleared_banks: Vec<u64>,
}
pub struct FittingReceipt {
    pub moves: MoveReceipt,
    /// (planned ID, real ID) for each item the commit created.
    pub created: Vec<(u64, u64)>,
    pub profile: CharacterStateSnapshot,
    /// Each slot charge the commit changed, in step order.
    pub charges: Vec<ChargeChange>,
    /// Where an unloaded charge stands now (the item the client is given).
    pub unloaded: Option<u64>,
    /// The commit's simulation time.
    pub at_sim: i64,
}
pub struct FittingDone<P> {
    pub receipt: FittingReceipt,
    pub reservation: P,
}

/// A fitted GM kit. The first grant is its hull. The remaining indices refer to
/// grants in the same transaction, so a rejected fit publishes no partial kit.
pub struct ParkedKit {
    pub base_data_revision: u64,
    pub at_sim: i64,
    pub fits: Vec<(usize, u32)>,
    pub online: Vec<usize>,
    pub loads: Vec<KitLoad>,
    pub cargo: Vec<(usize, u64)>,
    pub cargo_capacity: f64,
}

pub struct KitLoad {
    pub source: usize,
    pub flag: u32,
    pub quantity: u64,
    pub crystal: bool,
}

struct Unit {
    type_id: i64,
    owner: i64,
    location: i64,
    quantity: i64,
    flag: i64,
    singleton: i64,
    category: i64,
}
fn read_unit(tx: &Transaction<'_>, item: i64) -> Result<Unit> {
    tx.prepare_cached(
        "SELECT i.type_id,i.owner_id,i.location_id,i.quantity,m.flag_id,m.encoded_singleton,g.categoryID
         FROM items i JOIN item_metadata m ON m.item_id=i.id
         JOIN static_cache_600004 t ON t.typeID=i.type_id JOIN static_cache_600002 g ON g.groupID=t.groupID
         WHERE i.id=?1 AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones x WHERE x.item_id=i.id) AND NOT EXISTS(SELECT 1 FROM item_destructions d WHERE d.item_id=i.id)",
    )?
    .query_row([item], |r| {
        Ok(Unit {
            type_id: r.get(0)?,
            owner: r.get(1)?,
            location: r.get(2)?,
            quantity: r.get(3)?,
            flag: r.get(4)?,
            singleton: r.get(5)?,
            category: r.get(6)?,
        })
    })
    .optional()?
    .ok_or(Error::NotFound)
}
fn row(unit: &Unit, item: i64, location: i64, flag: i64, quantity: i64, singleton: i64) -> InventoryItem {
    InventoryItem {
        item: crate::Item {
            id: item as u64,
            type_id: unit.type_id as u64,
            owner_id: unit.owner as u64,
            location_id: location as u64,
            quantity: quantity as u64,
        },
        flag_id: flag as u32,
        encoded_singleton: singleton as u64,
    }
}
fn context(tx: &Transaction<'_>, request: MoveRequest, base: u64) -> Result<CharacterStateSnapshot> {
    let profile = characters::snapshot_in_transaction(tx, id(request.account_id)?, id(request.character_id)?)?;
    if profile.context_revision != request.expected_context_revision
        || profile.station_id != request.station_id
        || profile.delete_prepare_time.is_some_and(|time| time > 0)
    {
        return Err(Error::Conflict("fitting context changed"));
    }
    if profile.data_revision != base {
        return Err(Error::StalePlan);
    }
    Ok(profile)
}

fn insert_fitted_state(tx: &Transaction<'_>, module: i64, ship: i64, character: i64, online_since: Option<i64>) -> Result<()> {
    let damage = module_repair::loose_damage(tx, module)?;
    tx.prepare_cached("INSERT INTO fitted_module_states VALUES(?1,?2,?3,?4 IS NOT NULL,?4,?5,NULL,1)")?
        .execute(params![module, ship, character, online_since, damage])?;
    if damage > 0.0 {
        tx.prepare_cached("DELETE FROM module_damage WHERE item_id=?1")?.execute([module])?;
    }
    Ok(())
}

/// Civilian gun and miner on the four racial starting hulls. The item and slot
/// IDs come from the target type and fitting catalogs. The creation caller
/// grants them once, before publishing the new character.
pub(super) fn initialize_rookie_fit(
    tx: &Transaction<'_>, static_ids: &characters::StaticIdCheck, character: i64,
    ship: i64, ship_type: u64, created: i64,
) -> Result<()> {
    const REAPER: u64 = 588;
    const IMPAIROR: u64 = 596;
    const IBIS: u64 = 601;
    const VELATOR: u64 = 606;
    const CIVILIAN_PULSE_LASER: i64 = 3634;
    const CIVILIAN_AUTOCANNON: i64 = 3636;
    const CIVILIAN_RAILGUN: i64 = 3638;
    const CIVILIAN_BLASTER: i64 = 3640;
    const CIVILIAN_MINER: i64 = 3651;
    let gun = match ship_type {
        REAPER => CIVILIAN_AUTOCANNON,
        IMPAIROR => CIVILIAN_PULSE_LASER,
        IBIS => CIVILIAN_RAILGUN,
        VELATOR => CIVILIAN_BLASTER,
        _ => return Ok(()),
    };
    let modules = [gun, CIVILIAN_MINER];
    let items = characters::allocate_item_batch(tx, static_ids, modules.len())?;
    for ((module, item), flag) in modules.into_iter().zip(items).zip(flags::HIGH_SLOTS) {
        tx.prepare_cached("INSERT INTO items(id,type_id,owner_id,location_id,quantity) VALUES(?1,?2,?3,?4,1)")?
            .execute(params![item, module, character, ship])?;
        tx.prepare_cached("INSERT INTO item_metadata(item_id,flag_id,encoded_singleton) VALUES(?1,?2,1)")?
            .execute(params![item, flag])?;
        insert_fitted_state(tx, item, ship, character, Some(created))?;
    }
    Ok(())
}

/// Apply one change step; its notification facts go into `receipt`.
fn apply_step(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    step: FitStep,
    now_filetime: u64,
    receipt: &mut FittingReceipt,
    allocation: &mut Option<characters::StaticIdCheck>,
) -> Result<()> {
    let (character, ship) = (id(profile.character_id)?, id(profile.ship_item_id)?);
    match step {
        FitStep::Fit { item_id, source_id, flag } => {
            let station = id(profile.docked_station()?)?;
            let item = id(item_id)?;
            let unit = read_unit(tx, item)?;
            let from_hangar = unit.location == station && unit.flag == i64::from(flags::HANGAR);
            let from_cargo = unit.location == ship && unit.flag == i64::from(flags::CARGO);
            if unit.owner != character
                || unit.location != id(source_id)?
                || !(from_hangar || from_cargo)
                || !matches!(unit.category, 7 | 32)
                || !flags::is_fitted(flag)
            {
                return Err(item_moves::changed(tx, false, item, ship));
            }
            let fitted = if unit.quantity == 1 {
                tx.prepare_cached("UPDATE items SET location_id=?2 WHERE id=?1")?
                    .execute(params![item, ship])?;
                item_moves::restore_metadata(tx, item, i64::from(flag), 1)?;
                receipt.moves.moved.push(RelocatedItem {
                    item: row(&unit, item, ship, i64::from(flag), 1, 1),
                    from_location: unit.location as u64,
                    from_flag: unit.flag as u32,
                    from_owner: unit.owner as u64,
                });
                item
            } else {
                let remaining = unit.quantity - 1;
                item_moves::set_stack(tx, item, unit.location, remaining, unit.flag, 0)?;
                receipt.moves.resized.push((
                    row(&unit, item, unit.location, unit.flag, remaining, 0),
                    unit.quantity as u64,
                ));
                if allocation.is_none() {
                    *allocation = Some(characters::StaticIdCheck::load(tx)?);
                }
                let check = allocation.as_ref().expect("loaded allocation ranges");
                let created = characters::allocate_skill_item(tx, check)?;
                tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,1)")?
                    .execute(params![created, unit.type_id, character, ship])?;
                tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,1)")?
                    .execute(params![created, flag])?;
                tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([created])?;
                receipt.moves.created.push(row(&unit, created, ship, i64::from(flag), 1, 1));
                receipt.created.push((item_id, created as u64));
                created
            };
            insert_fitted_state(tx, fitted, ship, character, None)?;
        }
        FitStep::Refit { item_id, flag } => {
            let item = id(item_id)?;
            let unit = read_unit(tx, item)?;
            if unit.owner != character || unit.location != ship || !flags::is_fitted(flag)
                || flags::rack_of(unit.flag as u32) != flags::rack_of(flag)
            {
                return Err(item_moves::changed(tx, false, item, ship));
            }
            tx.prepare_cached("UPDATE item_metadata SET flag_id=?2 WHERE item_id=?1")?
                .execute(params![item, flag])?;
            receipt.moves.moved.push(RelocatedItem {
                item: row(&unit, item, ship, i64::from(flag), 1, 1),
                from_location: ship as u64,
                from_flag: unit.flag as u32,
                from_owner: unit.owner as u64,
            });
        }
        FitStep::Unfit { item_id, to } => {
            let item = id(item_id)?;
            let unit = read_unit(tx, item)?;
            if unit.owner != character || unit.location != ship || !flags::is_fitted(unit.flag as u32) {
                return Err(item_moves::changed(tx, false, item, ship));
            }
            // A rig leaves only destroyed (`DestroyRig`).
            if flags::rack_of(unit.flag as u32) == Some(flags::Rack::Rig) {
                return Err(Error::Invalid("a rig is never unfitted"));
            }
            let (location, flag) = match to {
                UnfitPlace::Hangar => (id(profile.docked_station()?)?, i64::from(flags::HANGAR)),
                UnfitPlace::Cargo { capacity_bits } => {
                    let volume: f64 = tx
                        .prepare_cached("SELECT volume FROM static_cache_600004 WHERE typeID=?1")?
                        .query_row([unit.type_id], |r| r.get(0))?;
                    item_moves::check_hold_space(tx, ship, i64::from(flags::CARGO), f64::from_bits(capacity_bits), volume)?;
                    (ship, i64::from(flags::CARGO))
                }
            };
            if tx.prepare_cached("DELETE FROM fitted_module_states WHERE module_id=?1 AND ship_id=?2")?
                .execute(params![item, ship])? != 1
            {
                return Err(Error::Integrity("fitted module has no state".into()));
            }
            tx.prepare_cached("UPDATE items SET location_id=?2 WHERE id=?1")?.execute(params![item, location])?;
            item_moves::restore_metadata(tx, item, flag, unit.singleton)?;
            receipt.moves.moved.push(RelocatedItem {
                item: row(&unit, item, location, flag, unit.quantity, unit.singleton),
                from_location: ship as u64,
                from_flag: unit.flag as u32,
                from_owner: unit.owner as u64,
            });
        }
        FitStep::LoadCharge { source_id, flag, quantity, crystal, ready_at, new_id } => {
            load_charge(tx, profile, source_id, flag, quantity, crystal, ready_at, new_id, receipt)?;
        }
        FitStep::UnloadCharge { charge_id, to, quantity, merge_into } => {
            unload_charge(tx, profile, charge_id, to, quantity, merge_into, receipt, allocation)?;
        }
        FitStep::Online { module_id } => {
            if tx.prepare_cached("UPDATE fitted_module_states SET online=1,online_since=?3,revision=revision+1 WHERE module_id=?1 AND ship_id=?2 AND online=0")?
                .execute(params![id(module_id)?, ship, receipt.at_sim])? != 1
            {
                return Err(Error::Conflict("module online state changed"));
            }
        }
        FitStep::DestroyRig { item_id } => {
            let item = id(item_id)?;
            let unit = read_unit(tx, item)?;
            if unit.owner != character || unit.location != ship || flags::rack_of(unit.flag as u32) != Some(flags::Rack::Rig) {
                return Err(item_moves::changed(tx, false, item, ship));
            }
            if tx.prepare_cached("DELETE FROM fitted_module_states WHERE module_id=?1 AND ship_id=?2")?
                .execute(params![item, ship])? != 1
            {
                return Err(Error::Integrity("fitted rig has no state".into()));
            }
            super::inventory_trash::destroy_fitted_rig(tx, profile, item_id, unit.flag as u32, now_filetime)?;
            receipt.moves.retired.push(RelocatedItem {
                item: row(&unit, item, super::inventory_trash::JUNKYARD_LOCATION as i64,
                    i64::from(super::inventory_trash::TRASHED_FLAG), 1, 1),
                from_location: ship as u64,
                from_flag: unit.flag as u32,
                from_owner: unit.owner as u64,
            });
        }
    }
    Ok(())
}

/// The charge standing beside the module in `flag` of `ship`, if any.
fn slot_charge(tx: &Transaction<'_>, ship: i64, flag: u32) -> Result<Option<(i64, Unit)>> {
    let found: Option<i64> = tx
        .prepare_cached("SELECT i.id FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.location_id=?1 AND m.flag_id=?2 AND NOT EXISTS(SELECT 1 FROM fitted_module_states s WHERE s.module_id=i.id)")?
        .query_row(params![ship, flag], |r| r.get(0))
        .optional()?;
    found.map(|id| Ok((id, read_unit(tx, id)?))).transpose()
}
/// An item ID the plan reserved: below the item sequence, never used.
fn reserved(tx: &Transaction<'_>, new_id: Option<u64>) -> Result<i64> {
    let item = id(new_id.ok_or(Error::Invalid("a new charge stack needs a reserved ID"))?)?;
    let valid: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM world_id_sequences WHERE namespace='item' AND next_id>?1) AND NOT EXISTS(SELECT 1 FROM world_ids WHERE id=?1)")?
        .query_row([item], |r| r.get(0))?;
    if !valid || !crucysian_domain::ids::ITEMS.contains(&item) {
        return Err(Error::Invalid("item ID was not reserved"));
    }
    Ok(item)
}
fn allocate(tx: &Transaction<'_>, allocation: &mut Option<characters::StaticIdCheck>) -> Result<i64> {
    if allocation.is_none() {
        *allocation = Some(characters::StaticIdCheck::load(tx)?);
    }
    characters::allocate_skill_item(tx, allocation.as_ref().expect("loaded allocation ranges"))
}
#[allow(clippy::too_many_arguments)]
fn load_charge(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    source_id: u64,
    flag: u32,
    quantity: u64,
    crystal: bool,
    ready_at: Option<i64>,
    new_id: Option<u64>,
    receipt: &mut FittingReceipt,
) -> Result<()> {
    let (character, ship) = (id(profile.character_id)?, id(profile.ship_item_id)?);
    let source = id(source_id)?;
    let unit = read_unit(tx, source)?;
    let in_cargo = unit.location == ship && unit.flag == i64::from(flags::CARGO);
    let in_hangar = profile.station_id.is_some_and(|s| s as i64 == unit.location) && unit.flag == i64::from(flags::HANGAR);
    let n = i64::try_from(quantity).map_err(|_| Error::Invalid("charge quantity"))?;
    if unit.owner != character || !(in_cargo || in_hangar) || unit.category != 8 || n <= 0 || n > unit.quantity
        || !flags::is_fitted(flag) || (crystal && n != 1)
    {
        return Err(item_moves::changed(tx, false, source, ship));
    }
    let module: Option<i64> = tx
        .prepare_cached("SELECT s.module_id FROM fitted_module_states s JOIN item_metadata m ON m.item_id=s.module_id WHERE s.ship_id=?1 AND m.flag_id=?2")?
        .query_row(params![ship, flag], |r| r.get(0))
        .optional()?;
    let module = module.ok_or(Error::Invalid("charges load only beside a module"))?;
    let singleton = i64::from(crystal);
    let source_rest = |tx: &Transaction<'_>, receipt: &mut FittingReceipt| -> Result<()> {
        if n == unit.quantity {
            let retired = super::destruction::retire_merged_stack(tx, profile, profile.character_id, source_id, receipt.at_sim)?;
            receipt.moves.retired.push(RelocatedItem {
                item: retired,
                from_location: unit.location as u64,
                from_flag: unit.flag as u32,
                from_owner: unit.owner as u64,
            });
        } else {
            item_moves::set_stack(tx, source, unit.location, unit.quantity - n, unit.flag, unit.singleton)?;
            receipt.moves.resized.push((row(&unit, source, unit.location, unit.flag, unit.quantity - n, unit.singleton), unit.quantity as u64));
        }
        Ok(())
    };
    match slot_charge(tx, ship, flag)? {
        // Topping up the same ammunition.
        Some((loaded, existing)) if existing.type_id == unit.type_id && existing.singleton == 0 && !crystal => {
            let total = existing.quantity + n;
            item_moves::set_stack(tx, loaded, ship, total, i64::from(flag), 0)?;
            source_rest(tx, receipt)?;
            receipt.charges.push(ChargeChange {
                flag,
                type_id: unit.type_id as u64,
                item_id: loaded as u64,
                old_quantity: existing.quantity as u64,
                new_quantity: total as u64,
                crystal: false,
            });
        }
        Some(_) => return Err(Error::Invalid("unload the slot's other charge first")),
        None => {
            let loaded = if crystal && n == unit.quantity {
                // A single crystal or script moves itself, identity kept.
                tx.prepare_cached("UPDATE items SET location_id=?2 WHERE id=?1")?.execute(params![source, ship])?;
                item_moves::restore_metadata(tx, source, i64::from(flag), singleton)?;
                receipt.moves.moved.push(RelocatedItem {
                    item: row(&unit, source, ship, i64::from(flag), n, singleton),
                    from_location: unit.location as u64,
                    from_flag: unit.flag as u32,
                    from_owner: unit.owner as u64,
                });
                source
            } else {
                source_rest(tx, receipt)?;
                let created = reserved(tx, new_id)?;
                tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?
                    .execute(params![created, unit.type_id, character, ship, n])?;
                tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,?3)")?.execute(params![created, flag, singleton])?;
                tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([created])?;
                if crystal {
                    receipt.moves.created.push(row(&unit, created, ship, i64::from(flag), n, singleton));
                }
                created
            };
            receipt.charges.push(ChargeChange {
                flag,
                type_id: unit.type_id as u64,
                item_id: loaded as u64,
                old_quantity: 0,
                new_quantity: n as u64,
                crystal,
            });
        }
    }
    if let Some(ready_at) = ready_at {
        tx.prepare_cached("UPDATE fitted_module_states SET ready_at=?2,revision=revision+1 WHERE module_id=?1")?
            .execute(params![module, ready_at])?;
    }
    Ok(())
}
#[allow(clippy::too_many_arguments)]
fn unload_charge(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    charge_id: u64,
    to: UnfitPlace,
    quantity: Option<u64>,
    merge_into: Option<u64>,
    receipt: &mut FittingReceipt,
    allocation: &mut Option<characters::StaticIdCheck>,
) -> Result<()> {
    let (character, ship) = (id(profile.character_id)?, id(profile.ship_item_id)?);
    let charge = id(charge_id)?;
    let unit = read_unit(tx, charge)?;
    let module_state: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM fitted_module_states WHERE module_id=?1)")?
        .query_row([charge], |r| r.get(0))?;
    let n = match quantity {
        Some(q) => i64::try_from(q).map_err(|_| Error::Invalid("charge quantity"))?,
        None => unit.quantity,
    };
    if unit.owner != character || unit.location != ship || !flags::is_fitted(unit.flag as u32) || module_state
        || n <= 0 || n > unit.quantity
    {
        return Err(item_moves::changed(tx, false, charge, ship));
    }
    let (location, flag) = match to {
        UnfitPlace::Hangar => (id(profile.docked_station()?)?, i64::from(flags::HANGAR)),
        UnfitPlace::Cargo { capacity_bits } => {
            let volume: f64 = tx
                .prepare_cached("SELECT volume FROM static_cache_600004 WHERE typeID=?1")?
                .query_row([unit.type_id], |r| r.get(0))?;
            item_moves::check_hold_space(tx, ship, i64::from(flags::CARGO), f64::from_bits(capacity_bits), volume * n as f64)?;
            (ship, i64::from(flags::CARGO))
        }
    };
    // An undamaged crystal stacks again once unloaded (D-Q1). Worn crystals
    // keep their identity and wear in either hangar or cargo.
    let damaged: bool = unit.singleton != 0 && tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM crystal_damage WHERE item_id=?1)")?
        .query_row([charge], |row| row.get(0))?;
    let singleton = i64::from(damaged);
    if damaged && (merge_into.is_some() || n != unit.quantity) {
        return Err(item_moves::changed(tx, true, charge, location));
    }
    let placed = if let Some(target) = merge_into {
        let target = id(target)?;
        let into = read_unit(tx, target)?;
        if into.owner != character || into.location != location || into.flag != flag || into.type_id != unit.type_id || into.singleton != 0 {
            return Err(item_moves::changed(tx, true, target, location));
        }
        item_moves::set_stack(tx, target, location, into.quantity + n, flag, 0)?;
        receipt.moves.resized.push((row(&into, target, location, flag, into.quantity + n, 0), into.quantity as u64));
        if n == unit.quantity {
            super::destruction::retire_merged_stack(tx, profile, profile.character_id, charge_id, receipt.at_sim)?;
        } else {
            item_moves::set_stack(tx, charge, ship, unit.quantity - n, unit.flag, unit.singleton)?;
        }
        target
    } else if n == unit.quantity {
        tx.prepare_cached("UPDATE items SET location_id=?2 WHERE id=?1")?.execute(params![charge, location])?;
        item_moves::restore_metadata(tx, charge, flag, singleton)?;
        receipt.moves.moved.push(RelocatedItem {
            item: row(&unit, charge, location, flag, n, singleton),
            from_location: ship as u64,
            from_flag: unit.flag as u32,
            from_owner: unit.owner as u64,
        });
        charge
    } else {
        item_moves::set_stack(tx, charge, ship, unit.quantity - n, unit.flag, unit.singleton)?;
        let created = allocate(tx, allocation)?;
        tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?
            .execute(params![created, unit.type_id, character, location, n])?;
        tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,0)")?.execute(params![created, flag])?;
        tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([created])?;
        receipt.moves.created.push(row(&unit, created, location, flag, n, 0));
        created
    };
    receipt.charges.push(ChargeChange {
        flag: unit.flag as u32,
        type_id: unit.type_id as u64,
        item_id: charge as u64,
        old_quantity: unit.quantity as u64,
        new_quantity: (unit.quantity - n) as u64,
        crystal: unit.singleton != 0,
    });
    receipt.unloaded = Some(placed as u64);
    Ok(())
}
/// Install the evaluated passive set and rechargeable parameters after a change,
/// the way a skill transition does (`dogma::transition`): each rechargeable value
/// settles under its old parameters before the new ones apply.
pub(crate) fn settle_dogma(
    tx: &Transaction<'_>,
    character: i64,
    ship: i64,
    passive_effects: &[PassiveEffectKey],
    specs: &[ChargeSpec],
    at_sim_time: i64,
) -> Result<()> {
    let mut specs = specs.to_vec();
    specs.sort_by_key(|s| s.charge_attribute);
    let new: BTreeSet<PassiveEffectKey> = passive_effects.iter().copied().collect();
    charges::digest(&specs, &new.iter().copied().collect::<Vec<_>>())?;
    let (count, passive_count): (i64, i64) = tx
        .prepare_cached("SELECT i.charge_count,s.active_count FROM docked_ship_charge_initializations i JOIN dogma_passive_state s ON s.character_id=i.character_id WHERE i.character_id=?1 AND i.ship_id=?2")?
        .query_row(params![character, ship], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .ok_or(Error::IncompleteCharacterProfile)?;
    let old = charges::read_samples(tx, character, ship, usize::try_from(count).map_err(|_| Error::IncompleteCharacterProfile)?)?;
    let stored: BTreeSet<PassiveEffectKey> = charges::read_passives(tx, character, usize::try_from(passive_count).map_err(|_| Error::IncompleteCharacterProfile)?)?
        .into_iter()
        .map(|p| p.key)
        .collect();
    if old.len() != specs.len()
        || old.iter().zip(&specs).any(|(a, b)| {
            (a.spec.charge_attribute, a.spec.capacity_attribute, a.spec.recharge_attribute)
                != (b.charge_attribute, b.capacity_attribute, b.recharge_attribute)
        })
    {
        return Err(Error::Conflict("dogma charge identity changed"));
    }
    charges::advance_clock(tx, at_sim_time)?;
    for (sample, spec) in old.iter().zip(&specs) {
        if sample.spec != *spec {
            charges::rebase_charge_in_transaction(
                tx, character as u64, ship as u64, spec.charge_attribute, sample.revision,
                at_sim_time, spec.capacity, spec.recharge_millis,
            )?;
        }
    }
    for effect in stored.difference(&new) {
        tx.prepare_cached("DELETE FROM dogma_passive_effects WHERE character_id=?1 AND item_id=?2 AND effect_id=?3")?
            .execute(params![character, id(effect.item_id)?, effect.effect_id])?;
    }
    for effect in new.difference(&stored) {
        tx.prepare_cached("INSERT INTO dogma_passive_effects VALUES(?1,?2,?3,?4)")?
            .execute(params![character, id(effect.item_id)?, effect.effect_id, at_sim_time])?;
    }
    if stored != new {
        tx.prepare_cached("UPDATE dogma_passive_state SET active_count=?2,revision=revision+1 WHERE character_id=?1")?
            .execute(params![character, new.len() as i64])?;
    }
    Ok(())
}
/// Take these fitted modules offline (an unfit, the overload rule).
pub(crate) fn take_offline(tx: &Transaction<'_>, ship: i64, modules: &[u64]) -> Result<()> {
    for module in modules {
        if tx.prepare_cached("UPDATE fitted_module_states SET online=0,online_since=NULL,revision=revision+1 WHERE module_id=?1 AND ship_id=?2 AND online=1")?
            .execute(params![id(*module)?, ship])? != 1
        {
            return Err(Error::Conflict("module online state changed"));
        }
    }
    Ok(())
}

impl Storage {
    /// Grant and fit a new parked ship with one publication reservation for the
    /// entire operation. Fresh single units can start directly in their slots.
    pub fn commit_parked_kit<P, F>(
        &self,
        command: DevelopmentCommand,
        kit: ParkedKit,
        prepare: F,
    ) -> CommandResult<DevelopmentExecution<P>>
    where
        P: Send + 'static,
        F: FnOnce(&DevelopmentReceipt, &MoveReceipt) -> CommandResult<P> + Send + 'static,
    {
        command.validate()?;
        let CommandKind::GrantItems { items } = &command.kind else {
            return Err(Error::Invalid("a fitted kit requires an item grant").into());
        };
        if items.len() > item_moves::MOVE_CHUNK_ITEMS
            || kit.fits.len() + kit.online.len() + kit.loads.len() + kit.cargo.len() > item_moves::MOVE_CHUNK_ITEMS
            || kit.at_sim <= 0 || !kit.cargo_capacity.is_finite() || kit.cargo_capacity < 0.0
        {
            return Err(Error::Invalid("invalid parked kit").into());
        }
        let now = command.effective_filetime;
        self.call(move |conn| {
            let result = (|| -> CommandResult<_> {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let execution = development_commands::execute_with_grant(
                    &tx, command,
                    |tx, profile, grants| parked_kit_slots(tx, profile, grants, &kit),
                    |tx, profile, grant, placed_in_slots| {
                        let moves = apply_parked_kit(tx, profile, grant, &kit, placed_in_slots, now)?;
                        prepare(grant, &moves)
                    },
                )?;
                tx.commit()?;
                Ok(execution)
            })();
            Ok(result.map_err(|error| match error {
                CommandError::Storage(error) => CommandError::Storage(super::dogma::map_pending_fence(error)),
                error => error,
            }))
        })?
    }

    /// Reserve `count` item IDs from the shared allocator for a plan that creates
    /// items (a charge stack cut from a larger one), so the plan names them by their
    /// real IDs. An ID left unused is a gap in the sequence, nothing more.
    pub fn reserve_item_ids(&self, count: usize) -> Result<Vec<u64>> {
        if count == 0 || count > item_moves::MOVE_CHUNK_ITEMS {
            return Err(Error::Invalid("invalid item ID reservation"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let check = characters::StaticIdCheck::load(&tx)?;
            let ids = characters::allocate_item_batch(&tx, &check, count)?;
            tx.commit()?;
            Ok(ids.into_iter().map(|id| id as u64).collect())
        })
    }
    /// The pilot's lowest-ID plain stack of `type_id` in this place (a hold or
    /// the hangar), the stack an unloaded charge merges into.
    pub fn stack_of_type(&self, character_id: u64, location: u64, flag: u32, type_id: u64) -> Result<Option<u64>> {
        let (character, location, type_id) = (id(character_id)?, id(location)?, id(type_id)?);
        self.read(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let found: Option<i64> = tx
                .prepare_cached("SELECT i.id FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.owner_id=?1 AND i.location_id=?2 AND m.flag_id=?3 AND i.type_id=?4 AND m.encoded_singleton=0 ORDER BY i.id LIMIT 1")?
                .query_row(params![character, location, flag, type_id], |r| r.get(0))
                .optional()?;
            tx.commit()?;
            Ok(found.map(|v| v as u64))
        })
    }
    /// The pilot's own live items among `ids` (absent ones are left out), with
    /// their place: what a fitting plan starts from. Primary-key reads.
    pub fn fitting_items(&self, character_id: u64, ids: Vec<u64>) -> Result<Vec<InventoryItem>> {
        if ids.len() > item_moves::MOVE_CHUNK_ITEMS {
            return Err(Error::Invalid("too many fitting items"));
        }
        let character = id(character_id)?;
        self.read(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let mut items = Vec::with_capacity(ids.len());
            {
                let mut query = tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton,i.location_id FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2 AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones x WHERE x.item_id=i.id) AND NOT EXISTS(SELECT 1 FROM item_destructions d WHERE d.item_id=i.id)")?;
                for item in ids {
                    let mut rows = query.query(params![id(item)?, character])?;
                    if let Some(row) = rows.next()? {
                        let location: i64 = row.get(5)?;
                        items.push(super::inventory::decode_item(row, character as u64, location as u64)?);
                    }
                }
            }
            tx.commit()?;
            Ok(items)
        })
    }
}

fn parked_kit_slots(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    grants: &[ItemGrant],
    kit: &ParkedKit,
) -> Result<Vec<Option<u32>>> {
    if profile.data_revision != kit.base_data_revision {
        return Err(Error::StalePlan);
    }
    // A stacked grant still uses the ordinary fitting step that splits a unit.
    if kit.fits.is_empty() || kit.fits.iter().any(|&(index, _)| {
        grants.get(index).is_some_and(|item| item.quantity > 1)
    }) {
        return Ok(Vec::new());
    }
    let mut type_categories = BTreeMap::new();
    let mut category_query = tx.prepare_cached(
        "SELECT g.categoryID FROM static_cache_600004 t JOIN static_cache_600002 g ON g.groupID=t.groupID WHERE t.typeID=?1",
    )?;
    let mut category = |type_id: u32| -> Result<i64> {
        if let Some(&value) = type_categories.get(&type_id) {
            return Ok(value);
        }
        let value = category_query.query_row([type_id], |row| row.get(0))
            .optional()?.ok_or(Error::NotFound)?;
        type_categories.insert(type_id, value);
        Ok(value)
    };
    let hull = grants.first().ok_or(Error::Invalid("kit grant index"))?;
    if category(hull.type_id)? != 6 || !hull.assembled || hull.quantity != 1 {
        return Err(Error::Invalid("kit must start with an assembled hull"));
    }
    let mut slots = vec![None; grants.len()];
    let mut occupied = BTreeSet::new();
    for &(index, flag) in &kit.fits {
        let item = grants.get(index).ok_or(Error::Invalid("kit grant index"))?;
        if index == 0 || !matches!(category(item.type_id)?, 7 | 32) || !flags::is_fitted(flag)
            || slots[index].is_some() || !occupied.insert(flag)
        {
            return Err(Error::Invalid("invalid parked kit fitting"));
        }
        slots[index] = Some(flag);
    }
    Ok(slots)
}

fn apply_parked_kit(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    grant: &DevelopmentReceipt,
    kit: &ParkedKit,
    placed_in_slots: bool,
    now: u64,
) -> Result<MoveReceipt> {
    let granted = |index: usize| grant.new_items.get(index).ok_or(Error::Invalid("kit grant index"));
    let item = |index| granted(index).map(|row| row.item.id);
    let hull_row = granted(0)?;
    let hull = hull_row.item.id;
    let station = profile.docked_station()?;
    if !placed_in_slots {
        let unit = read_unit(tx, id(hull)?)?;
        if unit.category != 6 || unit.singleton != 1 || unit.quantity != 1 {
            return Err(Error::Invalid("kit must start with an assembled hull"));
        }
    }
    let mut parked = profile.clone();
    parked.ship_item_id = hull;
    parked.ship_type_id = hull_row.item.type_id;
    let mut receipt = FittingReceipt {
        moves: MoveReceipt::default(), created: Vec::new(), profile: profile.clone(),
        charges: Vec::new(), unloaded: None, at_sim: kit.at_sim,
    };
    let mut allocation = None;
    if placed_in_slots {
        let ship = id(hull)?;
        let owner = id(profile.character_id)?;
        for &(index, flag) in &kit.fits {
            let original = granted(index)?;
            insert_fitted_state(tx, id(original.item.id)?, ship, owner, None)?;
            let mut fitted = original.clone();
            fitted.item.location_id = hull;
            fitted.flag_id = flag;
            fitted.encoded_singleton = 1;
            receipt.moves.moved.push(RelocatedItem {
                item: fitted, from_location: original.item.location_id,
                from_flag: original.flag_id, from_owner: original.item.owner_id,
            });
        }
    } else {
        for &(index, flag) in &kit.fits {
            let step = FitStep::Fit { item_id: item(index)?, source_id: station, flag };
            apply_step(tx, &parked, step, now, &mut receipt, &mut allocation)?;
        }
    }
    for &index in &kit.online {
        let step = FitStep::Online { module_id: item(index)? };
        apply_step(tx, &parked, step, now, &mut receipt, &mut allocation)?;
    }
    let charge_ids = if kit.loads.is_empty() {
        Vec::new()
    } else {
        let checks = characters::StaticIdCheck::load(tx)?;
        characters::allocate_item_batch(tx, &checks, kit.loads.len())?
    };
    for (load, charge_id) in kit.loads.iter().zip(charge_ids) {
        let step = FitStep::LoadCharge {
            source_id: item(load.source)?, flag: load.flag, quantity: load.quantity,
            crystal: load.crystal, ready_at: None, new_id: Some(charge_id as u64),
        };
        apply_step(tx, &parked, step, now, &mut receipt, &mut allocation)?;
    }
    for &(index, quantity) in &kit.cargo {
        let item = id(item(index)?)?;
        let stack = read_unit(tx, item)?;
        if stack.location != id(station)? || stack.owner != id(profile.character_id)?
            || stack.flag != i64::from(flags::HANGAR) || stack.singleton != 0
            || stack.category != 8 || stack.quantity != id(quantity)?
        {
            return Err(Error::Conflict("kit spare charge stack changed"));
        }
        let volume: f64 = tx.prepare_cached("SELECT volume FROM static_cache_600004 WHERE typeID=?1")?
            .query_row([stack.type_id], |row| row.get(0))?;
        let (hull, flag) = (id(hull)?, i64::from(flags::CARGO));
        item_moves::check_hold_space(tx, hull, flag, kit.cargo_capacity, volume * quantity as f64)?;
        item_moves::set_stack(tx, item, hull, stack.quantity, flag, 0)?;
        receipt.moves.moved.push(RelocatedItem {
            item: row(&stack, item, hull, flag, stack.quantity, 0),
            from_location: station, from_flag: flags::HANGAR, from_owner: profile.character_id,
        });
    }
    Ok(receipt.moves)
}

impl Storage {
    /// One fitting change in one immediate transaction: the custody steps, the
    /// module states, the pilot's started passive effects and rechargeable values,
    /// then the notification reservation. A plan made from an older data revision
    /// is refused (`Conflict`); the caller plans again.
    pub fn commit_fitting<P, F>(
        &self,
        request: MoveRequest,
        commit: FittingCommit,
        prepare: F,
    ) -> Result<FittingDone<P>>
    where
        P: Send + 'static,
        F: FnOnce(&FittingReceipt) -> Result<P> + Send + 'static,
    {
        if commit.steps.is_empty() || commit.steps.len() > item_moves::MOVE_CHUNK_ITEMS || commit.at_sim_time <= 0 {
            return Err(Error::Invalid("invalid fitting commit"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = (|| {
                let profile = context(&tx, request, commit.base_data_revision)?;
                let (character, ship) = (id(profile.character_id)?, id(profile.ship_item_id)?);
                let mut receipt = FittingReceipt {
                    moves: MoveReceipt::default(),
                    created: Vec::new(),
                    profile: profile.clone(),
                    charges: Vec::new(),
                    unloaded: None,
                    at_sim: commit.at_sim_time,
                };
                // A parked hull: the same steps against that hull, as if it were the
                // active ship, which it is not.
                let parked = match commit.hull.filter(|hull| *hull != profile.ship_item_id) {
                    Some(hull) => {
                        let station = id(profile.docked_station()?)?;
                        let valid: bool = tx
                            .prepare_cached("SELECT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3 AND m.flag_id=4 AND m.encoded_singleton=1 AND i.quantity=1)")?
                            .query_row(params![id(hull)?, character, station], |r| r.get(0))?;
                        let only_fits = commit.steps.iter().all(|step| {
                            matches!(step, FitStep::Fit { .. } | FitStep::LoadCharge { .. } | FitStep::Online { .. })
                        });
                        if !valid || !only_fits || !commit.passive_effects.is_empty() || !commit.charges.is_empty() || !commit.offline.is_empty()
                            || !commit.cleared_banks.is_empty()
                        {
                            return Err(Error::Invalid("invalid parked hull fitting"));
                        }
                        let mut hull_profile = profile.clone();
                        hull_profile.ship_item_id = hull;
                        Some(hull_profile)
                    }
                    None => None,
                };
                for master in &commit.cleared_banks {
                    if tx.prepare_cached("DELETE FROM weapon_bank_members WHERE ship_id=?1 AND master_id=?2")?
                        .execute(params![ship, id(*master)?])? == 0
                    {
                        return Err(Error::Conflict("weapon bank changed"));
                    }
                }
                take_offline(&tx, ship, &commit.offline)?;
                let mut allocation = None;
                for step in &commit.steps {
                    apply_step(&tx, parked.as_ref().unwrap_or(&profile), *step, request.now_filetime, &mut receipt, &mut allocation)?;
                }
                crate::mark("fitting steps");
                if parked.is_some() {
                    receipt.profile = characters::snapshot_in_transaction(&tx, id(request.account_id)?, character)?;
                    return Ok(receipt);
                }
                let passives: Vec<PassiveEffectKey> = commit
                    .passive_effects
                    .iter()
                    .map(|key| PassiveEffectKey {
                        item_id: receipt
                            .created
                            .iter()
                            .find(|(planned, _)| *planned == key.item_id)
                            .map_or(key.item_id, |(_, real)| *real),
                        effect_id: key.effect_id,
                    })
                    .collect();
                settle_dogma(&tx, character, ship, &passives, &commit.charges, commit.at_sim_time)?;
                crate::mark("fitting dogma");
                receipt.profile = characters::snapshot_in_transaction(&tx, id(request.account_id)?, character)?;
                Ok(receipt)
            })()
            .map_err(super::dogma::map_pending_fence)?;
            let reservation = prepare(&result)?;
            tx.commit()?;
            Ok(FittingDone { receipt: result, reservation })
        })
    }
    /// Bring a fitted module online or take it offline. In space an online also
    /// sets the capacitor's value (`capacitor`: attribute and new value).
    #[allow(clippy::too_many_arguments)]
    pub fn set_module_online<P, F>(
        &self,
        request: MoveRequest,
        base_data_revision: u64,
        module_id: u64,
        online: bool,
        at_sim_time: i64,
        specs: Vec<ChargeSpec>,
        capacitor: Option<(u32, f64)>,
        offline_too: Vec<u64>,
        prepare: F,
    ) -> Result<(CharacterStateSnapshot, P)>
    where
        P: Send + 'static,
        F: FnOnce(&CharacterStateSnapshot) -> Result<P> + Send + 'static,
    {
        if at_sim_time <= 0 {
            return Err(Error::Invalid("invalid simulation time"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = (|| {
                let profile = characters::snapshot_in_transaction(&tx, id(request.account_id)?, id(request.character_id)?)?;
                if profile.context_revision != request.expected_context_revision
                    || profile.station_id != request.station_id
                {
                    return Err(Error::Conflict("fitting context changed"));
                }
                if profile.data_revision != base_data_revision {
                    return Err(Error::StalePlan);
                }
                let (character, ship) = (id(profile.character_id)?, id(profile.ship_item_id)?);
                let changed = if online {
                    tx.prepare_cached("UPDATE fitted_module_states SET online=1,online_since=?3,revision=revision+1 WHERE module_id=?1 AND ship_id=?2 AND online=0")?
                        .execute(params![id(module_id)?, ship, at_sim_time])?
                } else {
                    tx.prepare_cached("UPDATE fitted_module_states SET online=0,online_since=NULL,revision=revision+1 WHERE module_id=?1 AND ship_id=?2 AND online=1")?
                        .execute(params![id(module_id)?, ship])?
                };
                if changed != 1 {
                    return Err(Error::Conflict("module online state changed"));
                }
                take_offline(&tx, ship, &offline_too)?;
                let passives: Vec<PassiveEffectKey> = {
                    let count: i64 = tx
                        .prepare_cached("SELECT active_count FROM dogma_passive_state WHERE character_id=?1")?
                        .query_row([character], |r| r.get(0))?;
                    charges::read_passives(&tx, character, count as usize)?.into_iter().map(|p| p.key).collect()
                };
                settle_dogma(&tx, character, ship, &passives, &specs, at_sim_time)?;
                if let Some((attribute, value)) = capacitor {
                    charges::set_charge_value_in_transaction(&tx, character, ship, attribute, at_sim_time, value)?;
                }
                characters::snapshot_in_transaction(&tx, id(request.account_id)?, character)
            })()
            .map_err(super::dogma::map_pending_fence)?;
            let reservation = prepare(&profile)?;
            tx.commit()?;
            Ok((profile, reservation))
        })
    }
    /// A planned change of the active ship's weapon banks in one immediate
    /// transaction: the rows `removed` deleted, then `added`
    /// inserted, each `(slave, master)`. A plan made from an older data revision is
    /// refused (`StalePlan`); the caller plans again.
    pub fn commit_weapon_banks<P, F>(&self, request: MoveRequest, commit: BankCommit, prepare: F) -> Result<(CharacterStateSnapshot, P)>
    where
        P: Send + 'static,
        F: FnOnce(&CharacterStateSnapshot) -> Result<P> + Send + 'static,
    {
        let most = flags::HIGH_SLOTS.clone().count();
        if commit.removed.len() > most || commit.added.len() > most || (commit.removed.is_empty() && commit.added.is_empty()) {
            return Err(Error::Invalid("invalid weapon bank commit"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = (|| {
                let profile = context(&tx, request, commit.base_data_revision)?;
                let ship = id(profile.ship_item_id)?;
                if profile.ship_item_id != commit.ship {
                    return Err(Error::Conflict("weapon bank ship changed"));
                }
                for (slave, master) in &commit.removed {
                    if tx.prepare_cached("DELETE FROM weapon_bank_members WHERE module_id=?1 AND master_id=?2 AND ship_id=?3")?
                        .execute(params![id(*slave)?, id(*master)?, ship])? != 1
                    {
                        return Err(Error::Conflict("weapon bank changed"));
                    }
                }
                for (slave, master) in &commit.added {
                    tx.prepare_cached("INSERT INTO weapon_bank_members VALUES(?1,?2,?3)")?
                        .execute(params![id(*slave)?, id(*master)?, ship])?;
                }
                characters::snapshot_in_transaction(&tx, id(request.account_id)?, id(profile.character_id)?)
            })()
            .map_err(super::dogma::map_pending_fence)?;
            let reservation = prepare(&profile)?;
            tx.commit()?;
            Ok((profile, reservation))
        })
    }
}
/// A planned change of one ship's weapon banks: rows `(slave, master)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BankCommit {
    pub base_data_revision: u64,
    pub ship: u64,
    pub removed: Vec<(u64, u64)>,
    pub added: Vec<(u64, u64)>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::development_commands::{CommandKind, DevelopmentCommand, ItemGrant};
    use crate::dogma::charges::InitializeRookieCharges;
    use crucysian_domain::roles::development_game_master;

    pub(crate) const LASER: u64 = 40;
    pub(crate) const RIG: u64 = 41;
    pub(crate) const AMMO: u64 = 20;
    pub(crate) const HIGH: u32 = 27;

    pub(crate) struct Pilot {
        pub(crate) db: Storage,
        pub(crate) character: u64,
        pub(crate) ship: u64,
        pub(crate) request: MoveRequest,
        _directory: tempfile::TempDir,
    }
    pub(crate) fn spec() -> ChargeSpec {
        ChargeSpec { charge_attribute: 18, capacity_attribute: 482, recharge_attribute: 55, capacity: 100.0, recharge_millis: 1000.0 }
    }
    impl Pilot {
        pub(crate) fn new() -> Result<Self> {
            let directory = tempfile::tempdir()?;
            let db = crate::characters::tests::fixture(&directory.path().join("fitting.sqlite"))?;
            db.call(|conn| {
                let tx = conn.transaction()?;
                crate::character_services::initialize_account(&tx, 1)?;
                tx.execute_batch(
                    "CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER,volume REAL,capacity REAL);
                     CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER);
                     INSERT INTO static_cache_600004 VALUES(40,53,5.0,1.0),(41,773,5.0,0.0),(20,83,1.0,0.0);
                     INSERT INTO static_cache_600002 VALUES(53,7),(773,7),(83,8);",
                )?;
                tx.commit()?;
                Ok(())
            })?;
            let created = db.create_character_transaction(crate::characters::tests::command(1, "Fitter", 1))?;
            let profile = db.character_state_snapshot(1, created.character_id)?;
            db.begin_simulation_clock(100)?;
            db.initialize_rookie_charges(InitializeRookieCharges {
                account_id: 1,
                character_id: created.character_id,
                expected_context_revision: profile.context_revision,
                expected_data_revision: profile.data_revision,
                at_sim_time: 100,
                charges: vec![spec()],
                passive_effects: vec![PassiveEffectKey { item_id: created.character_id, effect_id: 7 }],
            })?;
            Ok(Self {
                db,
                character: created.character_id,
                ship: created.ship_item_id,
                request: MoveRequest {
                    account_id: 1,
                    character_id: created.character_id,
                    expected_context_revision: profile.context_revision,
                    station_id: Some(6),
                    now_filetime: 100,
                    at_sim_time: 150,
                    reached: [0; 2],
                    cargo_capacity: None,
                },
                _directory: directory,
            })
        }
        pub(crate) fn grant(&self, nonce: u8, type_id: u32, quantity: u32) -> Result<u64> {
            let issued = self
                .db
                .execute_development_command(
                    DevelopmentCommand {
                        server_nonce: [nonce; 16],
                        account_id: 1,
                        character_id: self.character,
                        expected_context_revision: 1,
                        actor_roles: development_game_master(),
                        catalog_generation: 1,
                        catalog_manifest_sha256: [0xab; 32],
                        effective_filetime: 10,
                        kind: CommandKind::GrantItems { items: vec![ItemGrant { type_id, quantity, assembled: false }] },
                    },
                    |_| Ok(()),
                )
                .map_err(|_| Error::Invalid("test grant failed"))?;
            Ok(issued.receipt.new_items[0].item.id)
        }
        pub(crate) fn revision(&self) -> Result<u64> {
            Ok(self.db.character_state_snapshot(1, self.character)?.data_revision)
        }
        pub(crate) fn commit(&self, steps: Vec<FitStep>, passives: Vec<PassiveEffectKey>) -> Result<FittingReceipt> {
            Ok(self
                .db
                .commit_fitting(
                    self.request,
                    FittingCommit {
                        base_data_revision: self.revision()?,
                        at_sim_time: 200,
                        steps,
                        passive_effects: passives,
                        charges: vec![spec()],
                        offline: vec![],
                        hull: None,
                        cleared_banks: vec![],
                    },
                    |_| Ok(()),
                )?
                .receipt)
        }
        pub(crate) fn place(&self, item: u64) -> Result<(i64, i64, i64)> {
            self.db.call(move |conn| {
                Ok(conn
                    .prepare_cached("SELECT i.location_id,i.quantity,m.flag_id FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1")?
                    .query_row([item as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?)
            })
        }
        pub(crate) fn sql(&self, statement: &'static str, values: Vec<i64>) -> Result<usize> {
            self.db.call(move |conn| Ok(conn.execute(statement, rusqlite::params_from_iter(values))?))
        }
    }
    pub(crate) fn pilot_passive(character: u64) -> PassiveEffectKey {
        PassiveEffectKey { item_id: character, effect_id: 7 }
    }

    #[test]
    fn a_parked_kit_grants_fits_loads_and_stows_spares_atomically() -> CommandResult<()> {
        let p = Pilot::new()?;
        p.sql("INSERT INTO static_cache_600004 VALUES(10,25,5000.0,100.0)", vec![])?;
        p.sql("INSERT INTO static_cache_600002 VALUES(25,6)", vec![])?;
        let command = DevelopmentCommand {
            server_nonce: [31; 16], account_id: 1, character_id: p.character,
            expected_context_revision: p.request.expected_context_revision,
            actor_roles: development_game_master(), catalog_generation: 1,
            catalog_manifest_sha256: [0xab; 32], effective_filetime: 100,
            kind: CommandKind::GrantItems { items: vec![
                ItemGrant { type_id: 10, quantity: 1, assembled: true },
                ItemGrant { type_id: LASER as u32, quantity: 1, assembled: true },
                ItemGrant { type_id: AMMO as u32, quantity: 11, assembled: false },
            ] },
        };
        let revision = p.revision()?;
        let plan = || ParkedKit {
            base_data_revision: revision, at_sim: 200, fits: vec![(1, HIGH)], online: vec![1],
            loads: vec![KitLoad { source: 2, flag: HIGH, quantity: 3, crystal: false }],
            cargo: vec![(2, 8)], cargo_capacity: 100.0,
        };
        let stale = ParkedKit { base_data_revision: revision + 1, ..plan() };
        let stale = p.db.commit_parked_kit::<(), _>(command.clone(), stale, |_, _| panic!("stale fit must not publish"));
        assert!(matches!(stale, Err(CommandError::Storage(Error::StalePlan))));
        let refused = p.db.commit_parked_kit::<(), _>(command.clone(), plan(), |_, _| Err(CommandError::PublicationUnavailable));
        assert!(matches!(refused, Err(CommandError::PublicationUnavailable)));
        assert_eq!(p.revision()?, revision, "the grant and fit rolled back together");

        let committed = p.db.commit_parked_kit(command.clone(), plan(), |grant, moves| {
            let original = &grant.new_items[1];
            assert_eq!(original.item.location_id, grant.location_id);
            assert_eq!(original.flag_id, flags::HANGAR);
            let fit = &moves.moved[0];
            let mut expected = original.clone();
            expected.item.location_id = grant.new_items[0].item.id;
            expected.flag_id = HIGH;
            assert_eq!(fit.item, expected);
            assert_eq!((fit.from_location, fit.from_flag, fit.from_owner),
                (grant.location_id, flags::HANGAR, grant.character_id));
            assert!(moves.moved.iter().any(|change| change.item.flag_id == flags::CARGO && change.item.item.quantity == 8));
            Ok(())
        })?;
        assert!(!committed.receipt.replayed);
        assert!(committed.publication.is_some());
        let ids: Vec<u64> = committed.receipt.new_items.iter().map(|item| item.item.id).collect();
        let [hull, module, ammo] = ids.as_slice() else { panic!("kit grant") };
        assert_eq!(p.place(*hull)?.2, i64::from(flags::HANGAR));
        assert_eq!(p.place(*module)?, (*hull as i64, 1, i64::from(HIGH)));
        assert_eq!(p.place(*ammo)?, (*hull as i64, 8, i64::from(flags::CARGO)));
        let module_id = id(*module)?;
        let nonce = command.server_nonce;
        let (loaded, state, audit) = p.db.call(move |conn| {
            let loaded: i64 = conn.query_row("SELECT i.quantity FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.type_id=20 AND m.flag_id=27", [], |row| row.get(0))?;
            let state: (bool, Option<i64>, i64) = conn.query_row(
                "SELECT online,online_since,revision FROM fitted_module_states WHERE module_id=?1",
                [module_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            let mut query = conn.prepare_cached("SELECT ordinal,item_id FROM development_item_grants WHERE server_nonce=?1 ORDER BY ordinal")?;
            let audit: Vec<(i64, i64)> = query.query_map([nonce.as_slice()], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok((loaded, state, audit))
        })?;
        assert_eq!(loaded, 3);
        assert_eq!(state, (true, Some(200), 2));
        assert_eq!(audit, [(0, *hull as i64), (1, module_id), (2, *ammo as i64)]);
        assert_eq!(p.db.character_state_snapshot(1, p.character)?.ship_item_id, p.ship);
        let replay = p.db.commit_parked_kit(command.clone(), plan(), |_, _| -> CommandResult<()> { panic!("replay must not publish") })?;
        assert!(replay.receipt.replayed);
        assert!(replay.receipt.new_items.is_empty());
        assert_eq!(replay.receipt.items_granted, 3);
        assert!(replay.publication.is_none());

        let mut stacked = command;
        stacked.server_nonce = [32; 16];
        let CommandKind::GrantItems { items } = &mut stacked.kind else { unreachable!() };
        items[1] = ItemGrant { type_id: LASER as u32, quantity: 2, assembled: false };
        let stacked_plan = ParkedKit {
            base_data_revision: p.revision()?, online: vec![], loads: vec![], cargo: vec![], ..plan()
        };
        let stacked = p.db.commit_parked_kit(stacked, stacked_plan, |grant, moves| {
            let created = &moves.created[0];
            assert_ne!(created.item.id, grant.new_items[1].item.id);
            assert_eq!(created.item.location_id, grant.new_items[0].item.id);
            assert_eq!((created.item.quantity, created.flag_id, created.encoded_singleton), (1, HIGH, 1));
            assert_eq!(moves.resized[0].0.item.quantity, 1);
            assert_eq!(moves.resized[0].1, 2);
            Ok(())
        })?;
        assert_eq!(p.place(stacked.receipt.new_items[1].item.id)?.2, i64::from(flags::HANGAR));
        Ok(())
    }

    #[test]
    #[ignore = "release writer timing with a Raven-sized fit, loaded launchers and spare ammo"]
    fn parked_kit_writer_timing() -> CommandResult<()> {
        use std::time::{Duration, Instant};

        let p = Pilot::new()?;
        p.sql("INSERT INTO static_cache_600004 VALUES(10,25,5000.0,1000.0)", vec![])?;
        p.sql("INSERT INTO static_cache_600002 VALUES(25,6)", vec![])?;
        p.db.warm_static_ids()?;
        p.db.warm_statements()?;

        let slots: Vec<u32> = (HIGH..HIGH + 6).chain(19..25).chain(11..16).collect();
        let mut grants = vec![ItemGrant { type_id: 10, quantity: 1, assembled: true }];
        grants.extend(slots.iter().map(|_| ItemGrant { type_id: LASER as u32, quantity: 1, assembled: true }));
        let ammo = grants.len();
        grants.push(ItemGrant { type_id: AMMO as u32, quantity: 600, assembled: false });
        let grant_count = grants.len();

        let mut totals = Vec::new();
        let mut writer = Vec::new();
        for sample in 0..16u8 {
            let command = DevelopmentCommand {
                server_nonce: [sample + 60; 16], account_id: 1, character_id: p.character,
                expected_context_revision: p.request.expected_context_revision,
                actor_roles: development_game_master(), catalog_generation: 1,
                catalog_manifest_sha256: [0xab; 32], effective_filetime: 100,
                kind: CommandKind::GrantItems { items: grants.clone() },
            };
            let kit = ParkedKit {
                base_data_revision: p.revision()?, at_sim: 200 + i64::from(sample),
                fits: (1..=slots.len()).zip(slots.iter().copied()).collect(),
                online: (1..=slots.len()).collect(),
                loads: slots[..6].iter().map(|&flag| KitLoad { source: ammo, flag, quantity: 20, crystal: false }).collect(),
                cargo: vec![(ammo, 480)], cargo_capacity: 1000.0,
            };
            p.db.start_ledger();
            let started = Instant::now();
            let committed = p.db.commit_parked_kit(command, kit, move |grant, _| {
                assert_eq!(grant.new_items.len(), grant_count);
                Ok(())
            })?;
            totals.push(started.elapsed());
            writer.push(p.db.take_ledger().iter().filter(|site| site.writer).map(|site| site.run).sum::<Duration>());
            assert!(!committed.receipt.replayed);
        }
        totals.sort_unstable();
        writer.sort_unstable();
        eprintln!("{} parked kits: writer median {:?}, peak {:?}; transaction call median {:?}, peak {:?}",
            writer.len(), writer[writer.len() / 2], writer.last().unwrap(), totals[totals.len() / 2], totals.last().unwrap());
        Ok(())
    }

    #[test]
    fn a_fit_moves_custody_state_and_effects_in_one_commit() -> Result<()> {
        let p = Pilot::new()?;
        let stack = p.grant(1, LASER as u32, 3)?;
        let base = p.revision()?;
        // A plan from an older revision is refused and changes nothing.
        let stale = p.db.commit_fitting(
            p.request,
            FittingCommit { base_data_revision: base - 1, at_sim_time: 200, steps: vec![FitStep::Fit { item_id: stack, source_id: 6, flag: HIGH }], passive_effects: vec![pilot_passive(p.character)], charges: vec![spec()], offline: vec![], hull: None, cleared_banks: vec![] },
            |_| Ok(()),
        );
        assert!(matches!(stale, Err(Error::StalePlan)));
        // From a stack of three, the slot gets a new item and the stack keeps two;
        // the planned passive key of the stack becomes the new module's.
        let fitted = p.commit(
            vec![FitStep::Fit { item_id: stack, source_id: 6, flag: HIGH }],
            vec![pilot_passive(p.character), PassiveEffectKey { item_id: stack, effect_id: 42 }],
        )?;
        let module = fitted.created[0].1;
        assert_eq!(fitted.created, vec![(stack, module)]);
        assert_eq!(p.place(stack)?, (6, 2, 4));
        assert_eq!(p.place(module)?, (p.ship as i64, 1, i64::from(HIGH)));
        let snapshot = p.db.dogma_charge_snapshot(1, p.character, p.request.expected_context_revision)?;
        assert!(snapshot.passive_effects.iter().any(|e| e.key == PassiveEffectKey { item_id: module, effect_id: 42 }));
        // To another high slot keeps the state; then unfit to the hangar.
        p.commit(vec![FitStep::Refit { item_id: module, flag: HIGH + 1 }], vec![pilot_passive(p.character), PassiveEffectKey { item_id: module, effect_id: 42 }])?;
        assert_eq!(p.place(module)?.2, i64::from(HIGH + 1));
        p.commit(vec![FitStep::Unfit { item_id: module, to: UnfitPlace::Hangar }], vec![pilot_passive(p.character)])?;
        assert_eq!(p.place(module)?, (6, 1, 4));
        let states: i64 = p.db.call(|c| Ok(c.query_row("SELECT count(*) FROM fitted_module_states", [], |r| r.get(0))?))?;
        assert_eq!(states, 0);
        Ok(())
    }

    #[test]
    fn the_database_refuses_custody_that_skips_the_fitting_plan() -> Result<()> {
        let p = Pilot::new()?;
        let one = p.grant(1, LASER as u32, 1)?;
        let two = p.grant(2, LASER as u32, 1)?;
        let rig = p.grant(3, RIG as u32, 1)?;
        let ammo = p.grant(4, AMMO as u32, 50)?;
        p.commit(
            vec![FitStep::Fit { item_id: one, source_id: 6, flag: HIGH }, FitStep::Fit { item_id: rig, source_id: 6, flag: 92 }],
            vec![pilot_passive(p.character)],
        )?;
        let (ship, two_id, one_id, ammo_id) = (p.ship as i64, two as i64, one as i64, ammo as i64);
        // A second module in an occupied slot.
        assert!(p.commit(vec![FitStep::Fit { item_id: two, source_id: 6, flag: HIGH }], vec![pilot_passive(p.character)]).is_err());
        // A state row for an item that is not fitted.
        assert!(p.sql("INSERT INTO fitted_module_states VALUES(?1,?2,?3,0,NULL,0.0,NULL,1)", vec![two_id, ship, p.character as i64]).is_err());
        // A fitted module leaving its slot without its fitting, by place or by flag.
        assert!(p.sql("UPDATE items SET location_id=6 WHERE id=?1", vec![one_id]).is_err());
        assert!(p.sql("UPDATE item_metadata SET flag_id=5 WHERE item_id=?1", vec![one_id]).is_err());
        // A charge beside the module is allowed once; a second is refused, and the
        // module cannot then leave its slot with the charge still in it.
        p.sql("UPDATE items SET location_id=?2 WHERE id=?1", vec![ammo_id, ship])?;
        p.sql("INSERT INTO item_metadata VALUES(?1,27,0)", vec![ammo_id])?;
        let more = p.grant(5, AMMO as u32, 5)? as i64;
        p.sql("UPDATE items SET location_id=?2 WHERE id=?1", vec![more, ship])?;
        assert!(p.sql("INSERT INTO item_metadata VALUES(?1,27,0)", vec![more]).is_err());
        assert!(p.commit(vec![FitStep::Unfit { item_id: one, to: UnfitPlace::Hangar }], vec![pilot_passive(p.character)]).is_err());
        // A rig cannot be unfitted; it is destroyed in place.
        assert!(matches!(
            p.commit(vec![FitStep::Unfit { item_id: rig, to: UnfitPlace::Hangar }], vec![pilot_passive(p.character)]),
            Err(Error::Invalid(_))
        ));
        Ok(())
    }

    #[test]
    fn charges_load_top_up_and_unload_keeping_every_unit_and_identity() -> Result<()> {
        let p = Pilot::new()?;
        let laser = p.grant(1, LASER as u32, 1)?;
        let first = p.grant(2, AMMO as u32, 30)?;
        let second = p.grant(3, AMMO as u32, 5)?;
        let passives = vec![pilot_passive(p.character)];
        p.commit(vec![FitStep::Fit { item_id: laser, source_id: 6, flag: HIGH }], passives.clone())?;
        let load = |source_id, quantity, new_id| FitStep::LoadCharge { source_id, flag: HIGH, quantity, crystal: false, ready_at: None, new_id };
        // Part of a stack becomes a new stack under a reserved ID.
        let reserved = p.db.reserve_item_ids(1)?[0];
        let done = p.commit(vec![load(first, 20, Some(reserved))], passives.clone())?;
        assert_eq!(p.place(reserved)?, (p.ship as i64, 20, i64::from(HIGH)));
        assert_eq!(p.place(first)?, (6, 10, 4));
        assert_eq!(done.charges[0].new_quantity, 20);
        // Topping up retires a used-up source through the general journal.
        p.commit(vec![load(second, 5, None)], passives.clone())?;
        assert_eq!(p.place(reserved)?.1, 25);
        assert_eq!(p.place(second)?.0, 10);
        let journaled: bool = p.db.call(move |c| {
            Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM item_destructions d JOIN item_destruction_operations o USING(operation) WHERE d.item_id=?1 AND o.kind='stack_merge')", [second as i64], |r| r.get(0))?)
        })?;
        assert!(journaled);
        // Part out to the hangar is a new stack; the rest out moves the stack itself.
        let unload = |quantity, merge_into| FitStep::UnloadCharge { charge_id: reserved, to: UnfitPlace::Hangar, quantity, merge_into };
        let part = p.commit(vec![unload(Some(5), None)], passives.clone())?;
        let out = part.unloaded.unwrap();
        assert_eq!(p.place(out)?, (6, 5, 4));
        assert_eq!(p.place(reserved)?.1, 20);
        p.commit(vec![unload(None, Some(first))], passives.clone())?;
        assert_eq!(p.place(first)?, (6, 30, 4));
        // A new stack needs an ID the plan reserved.
        assert!(p.commit(vec![load(first, 1, Some(reserved + 1_000))], passives.clone()).is_err());
        // A whole stack into the empty slot still becomes the slot's own stack (the
        // client never sees loaded ammunition as an item); the source retires.
        assert!(p.commit(vec![load(out, 5, None)], passives.clone()).is_err(), "a new stack needs a reserved ID");
        let slot = p.db.reserve_item_ids(1)?[0];
        p.commit(vec![load(out, 5, Some(slot))], passives)?;
        assert_eq!(p.place(slot)?, (p.ship as i64, 5, i64::from(HIGH)));
        assert_eq!(p.place(out)?, (10, 5, 147), "the used-up source is in terminal custody");
        Ok(())
    }

    #[test]
    fn weapon_banks_commit_their_diff_and_the_database_keeps_their_invariants() -> Result<()> {
        let p = Pilot::new()?;
        p.sql("INSERT INTO static_cache_600004 VALUES(42,53,5.0,1.0)", vec![])?;
        let lasers: Vec<u64> = (1..=4).map(|n| p.grant(n, LASER as u32, 1)).collect::<Result<_>>()?;
        let other = p.grant(5, 42, 1)?;
        let low = p.grant(6, LASER as u32, 1)?;
        let passives = vec![pilot_passive(p.character)];
        let mut steps: Vec<FitStep> = lasers.iter().zip(HIGH..).map(|(&item_id, flag)| FitStep::Fit { item_id, source_id: 6, flag }).collect();
        steps.push(FitStep::Fit { item_id: other, source_id: 6, flag: HIGH + 4 });
        steps.push(FitStep::Fit { item_id: low, source_id: 6, flag: 11 });
        p.commit(steps, passives.clone())?;
        let banks = |removed: Vec<(u64, u64)>, added: Vec<(u64, u64)>| -> Result<()> {
            let commit = BankCommit { base_data_revision: p.revision()?, ship: p.ship, removed, added };
            p.db.commit_weapon_banks(p.request, commit, |_| Ok(())).map(|_| ())
        };
        let read = || -> Result<Vec<(u64, u64)>> {
            Ok(p.db.call(|conn| {
                let tx = conn.transaction()?;
                Ok(fitted_items_banks(&tx)?)
            })?)
        };
        fn fitted_items_banks(tx: &Transaction<'_>) -> Result<Vec<(u64, u64)>> {
            let ship: i64 = tx.query_row("SELECT DISTINCT ship_id FROM fitted_module_states", [], |r| r.get(0))?;
            let character: i64 = tx.query_row("SELECT DISTINCT character_id FROM fitted_module_states", [], |r| r.get(0))?;
            let states = module_states(tx, ship, character)?;
            weapon_banks(tx, ship, &states)
        }
        let (m, a, b, c) = (lasers[0], lasers[1], lasers[2], lasers[3]);
        // A stale plan is refused; a fresh one writes its rows and bumps the revision.
        let stale = BankCommit { base_data_revision: p.revision()? - 1, ship: p.ship, removed: vec![], added: vec![(a, m)] };
        assert!(matches!(p.db.commit_weapon_banks(p.request, stale, |_| Ok(())), Err(Error::StalePlan)));
        let before = p.revision()?;
        banks(vec![], vec![(a, m), (b, m)])?;
        assert_eq!(p.revision()?, before + 2);
        assert_eq!(read()?, vec![(a, m), (b, m)]);
        // Refused: another type, a low slot, a master that is a slave, a slave that
        // is a master, a module in two banks, an update.
        assert!(banks(vec![], vec![(other, m)]).is_err());
        assert!(banks(vec![], vec![(low, m)]).is_err());
        assert!(banks(vec![], vec![(c, a)]).is_err());
        assert!(banks(vec![], vec![(m, c)]).is_err());
        assert!(banks(vec![], vec![(a, c)]).is_err());
        assert!(p.sql("UPDATE weapon_bank_members SET master_id=?1 WHERE module_id=?2", vec![c as i64, a as i64]).is_err());
        // A banked module keeps its state row and its slot until its bank is gone.
        assert!(p.sql("DELETE FROM fitted_module_states WHERE module_id=?1", vec![m as i64]).is_err());
        assert!(p.sql("UPDATE item_metadata SET flag_id=?2 WHERE item_id=?1", vec![b as i64, i64::from(HIGH + 5)]).is_err());
        // The diff: one slave out, another in. Writer time of such a commit
        // (bound 2.5 ms), measured here on a small database.
        let started = std::time::Instant::now();
        banks(vec![(b, m)], vec![(c, m)])?;
        eprintln!("weapon bank commit: {:.3} ms", started.elapsed().as_secs_f64() * 1e3);
        assert_eq!(read()?, vec![(a, m), (c, m)]);
        // A row whose module has no state row in the snapshot is an integrity error.
        let partial = p.db.call(move |conn| {
            let tx = conn.transaction()?;
            let ship: i64 = tx.query_row("SELECT DISTINCT ship_id FROM fitted_module_states", [], |r| r.get(0))?;
            let character: i64 = tx.query_row("SELECT DISTINCT character_id FROM fitted_module_states", [], |r| r.get(0))?;
            let states: Vec<ModuleState> = module_states(&tx, ship, character)?.into_iter().filter(|s| s.module_id != c).collect();
            Ok(weapon_banks(&tx, ship, &states))
        })?;
        assert!(matches!(partial, Err(Error::Integrity(_))));
        // Unfitting a member clears its bank first, in the same commit.
        let unfit = FittingCommit {
            base_data_revision: p.revision()?,
            at_sim_time: 200,
            steps: vec![FitStep::Unfit { item_id: a, to: UnfitPlace::Hangar }],
            passive_effects: passives,
            charges: vec![spec()],
            offline: vec![],
            hull: None,
            cleared_banks: vec![],
        };
        assert!(p.db.commit_fitting(p.request, unfit.clone(), |_| Ok(())).is_err(), "a bank must be cleared first");
        p.db.commit_fitting(p.request, FittingCommit { cleared_banks: vec![m], ..unfit }, |_| Ok(()))?;
        assert_eq!(read()?, vec![]);
        assert_eq!(p.place(a)?, (6, 1, 4));
        Ok(())
    }

    #[test]
    fn a_destroyed_rig_keeps_its_identity_in_terminal_custody() -> Result<()> {
        let p = Pilot::new()?;
        let rig = p.grant(1, RIG as u32, 1)?;
        p.commit(vec![FitStep::Fit { item_id: rig, source_id: 6, flag: 92 }], vec![pilot_passive(p.character)])?;
        let done = p.commit(vec![FitStep::DestroyRig { item_id: rig }], vec![pilot_passive(p.character)])?;
        assert_eq!(done.moves.retired.len(), 1);
        assert_eq!(p.place(rig)?, (10, 1, 147));
        Ok(())
    }

    /// Writer time of a fit and an unfit on a copy of a real database (
    /// bound 2.5 ms): `CRUCYSIAN_FITTING_BENCH=<copy> CRUCYSIAN_FITTING_PILOT=<character>
    /// CRUCYSIAN_FITTING_MODULE=<a module item in the pilot's hangar>
    /// CRUCYSIAN_FITTING_FLAG=<its slot flag> cargo test --release -p crucysian-storage
    /// fitting_timing -- --ignored --nocapture`. The pilot must be docked in an
    /// initialized ship; the started passive set is kept as stored (the bench times
    /// the writer, not the dogma plan).
    #[test]
    #[ignore = "needs CRUCYSIAN_FITTING_BENCH naming a database copy"]
    fn fitting_timing() -> Result<()> {
        let var = |name: &str| std::env::var(name).map_err(|_| Error::Invalid("set the bench variables"));
        let number = |name: &str| -> Result<u64> { var(name)?.parse().map_err(|_| Error::Invalid("bench number")) };
        let db = Storage::open(var("CRUCYSIAN_FITTING_BENCH")?, 64)?;
        db.warm_statements()?;
        let (pilot, module, flag) = (number("CRUCYSIAN_FITTING_PILOT")?, number("CRUCYSIAN_FITTING_MODULE")?, number("CRUCYSIAN_FITTING_FLAG")? as u32);
        let account = db.read(move |conn| {
            Ok(conn.prepare_cached("SELECT account_id FROM characters WHERE id=?1")?.query_row([pilot as i64], |r| r.get::<_, i64>(0))? as u64)
        })?;
        let mut sim = 1_000_000_000_000i64;
        for round in 0..6 {
            let profile = db.character_state_snapshot(account, pilot)?;
            let charges = db.dogma_charge_snapshot(account, pilot, profile.context_revision)?;
            let request = MoveRequest {
                account_id: account,
                character_id: pilot,
                expected_context_revision: profile.context_revision,
                station_id: profile.station_id,
                now_filetime: 1,
                at_sim_time: sim,
                reached: [0; 2],
                cargo_capacity: None,
            };
            let station = profile.docked_station()?;
            let step = if round % 2 == 0 {
                FitStep::Fit { item_id: module, source_id: station, flag }
            } else {
                FitStep::Unfit { item_id: module, to: UnfitPlace::Hangar }
            };
            sim += 10_000_000;
            let commit = FittingCommit {
                base_data_revision: profile.data_revision,
                at_sim_time: sim,
                steps: vec![step],
                passive_effects: charges.passive_effects.iter().map(|p| p.key).collect(),
                charges: charges.samples.iter().map(|s| s.spec).collect(),
                offline: vec![],
                hull: None,
                cleared_banks: vec![],
            };
            let started = std::time::Instant::now();
            db.commit_fitting(request, commit, |_| Ok(()))?;
            eprintln!("{} {round}: {:.3} ms", if round % 2 == 0 { "fit" } else { "unfit" }, started.elapsed().as_secs_f64() * 1e3);
        }
        db.shutdown()?;
        Ok(())
    }

}

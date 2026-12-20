//! A pilot's ship in space: its saved position and the context transitions that
//! move it between a station and that station's solar system (undock and dock) and
//! between two systems through a stargate (jump). Like a docked relocation, each
//! transition is one IMMEDIATE transaction guarded by a permit (the ship move keeps
//! its metadata and the pilot's context) and an immutable receipt (the runtime
//! station or system change is legal), and its publication is prepared before the
//! same writer commits.
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters,
    docked_relocation::{RelocationExecution, RelocationPreview, context_change_preview},
    id, skills,
};
use crucysian_domain::skills::SkillRules;
use crucysian_domain::roles::{ROLE_ADMIN, RoleMask};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::sync::Arc;
pub(crate) mod cost;

/// Inventory flag of an item located directly in a solar system.
pub const FLAG_IN_SPACE: u16 = 0;
/// Inventory flag of a ship in a station hangar.
pub const FLAG_HANGAR: u16 = 4;
/// Every in-system coordinate is far inside this (metres); a larger one is corrupt.
const MAX_COORDINATE: f64 = 1.0e16;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        r#"
      CREATE TABLE space_positions(
        item_id INTEGER PRIMARY KEY REFERENCES items(id),
        solar_system_id INTEGER NOT NULL CHECK(typeof(solar_system_id)='integer' AND solar_system_id>0),
        x REAL NOT NULL CHECK(typeof(x)='real' AND abs(x)<=1e16),
        y REAL NOT NULL CHECK(typeof(y)='real' AND abs(y)<=1e16),
        z REAL NOT NULL CHECK(typeof(z)='real' AND abs(z)<=1e16)
      );
      CREATE TABLE space_transition_permits(
        character_id INTEGER PRIMARY KEY REFERENCES characters(id),
        ship_id INTEGER NOT NULL REFERENCES items(id),
        old_location INTEGER NOT NULL,
        new_location INTEGER NOT NULL CHECK(old_location<>new_location)
      );
      CREATE TABLE space_transition_receipts(
        operation TEXT PRIMARY KEY,
        character_id INTEGER NOT NULL REFERENCES characters(id),
        ship_id INTEGER NOT NULL REFERENCES items(id),
        old_station INTEGER CHECK(old_station IS NULL OR old_station>0),
        new_station INTEGER CHECK(new_station IS NULL OR new_station>0),
        solar_system_id INTEGER NOT NULL CHECK(solar_system_id>0),
        old_context INTEGER NOT NULL, new_context INTEGER NOT NULL,
        old_data INTEGER NOT NULL, new_data INTEGER NOT NULL,
        at_filetime INTEGER NOT NULL, at_sim_time INTEGER NOT NULL,
        CHECK((old_station IS NULL)<>(new_station IS NULL)),
        UNIQUE(character_id,new_context)
      );
      CREATE TRIGGER space_receipt_no_update BEFORE UPDATE ON space_transition_receipts BEGIN SELECT RAISE(ABORT,'space transition receipt immutable'); END;
      CREATE TRIGGER space_receipt_no_delete BEFORE DELETE ON space_transition_receipts BEGIN SELECT RAISE(ABORT,'space transition receipt immutable'); END;
      CREATE TRIGGER space_permit_valid BEFORE INSERT ON space_transition_permits WHEN NOT EXISTS(
        SELECT 1 FROM character_runtime r JOIN items i ON i.id=r.active_ship_id
        WHERE r.character_id=NEW.character_id AND r.context_valid=1 AND r.active_ship_id=NEW.ship_id
          AND i.owner_id=r.character_id AND i.location_id=NEW.old_location AND i.quantity=1
          AND coalesce(r.station_id,r.solar_system_id)=NEW.old_location
          AND (EXISTS(SELECT 1 FROM static_npcStations n WHERE n.stationID=NEW.new_location)
            OR EXISTS(SELECT 1 FROM static_cache_1400011 s WHERE s.solarSystemID=NEW.new_location)))
        BEGIN SELECT RAISE(ABORT,'space transition requires owned active ship and a valid destination'); END;
      CREATE TABLE space_jump_receipts(
        operation TEXT PRIMARY KEY,
        character_id INTEGER NOT NULL REFERENCES characters(id),
        ship_id INTEGER NOT NULL REFERENCES items(id),
        from_gate INTEGER, to_gate INTEGER,
        old_system INTEGER NOT NULL, new_system INTEGER NOT NULL CHECK(old_system<>new_system),
        new_constellation INTEGER NOT NULL, new_region INTEGER NOT NULL,
        old_context INTEGER NOT NULL, new_context INTEGER NOT NULL,
        old_data INTEGER NOT NULL, new_data INTEGER NOT NULL,
        at_filetime INTEGER NOT NULL, at_sim_time INTEGER NOT NULL,
        CHECK((from_gate IS NOT NULL AND to_gate IS NOT NULL AND operation GLOB 'jump_*')
           OR (from_gate IS NULL AND to_gate IS NULL AND operation GLOB 'solar_*')),
        UNIQUE(character_id,new_context)
      );
      CREATE TRIGGER space_jump_receipt_no_update BEFORE UPDATE ON space_jump_receipts BEGIN SELECT RAISE(ABORT,'space jump receipt immutable'); END;
      CREATE TRIGGER space_jump_receipt_no_delete BEFORE DELETE ON space_jump_receipts BEGIN SELECT RAISE(ABORT,'space jump receipt immutable'); END;
      CREATE TRIGGER space_jump_receipt_valid BEFORE INSERT ON space_jump_receipts WHEN NOT EXISTS(
        SELECT 1 FROM static_cache_1400011 s
          JOIN static_cache_1400010 c ON c.constellationID=s.constellationID
        WHERE s.solarSystemID=NEW.new_system AND s.constellationID=NEW.new_constellation AND c.regionID=NEW.new_region
          AND (NEW.from_gate IS NULL OR EXISTS(
            SELECT 1 FROM static_celestials f JOIN static_celestials t ON t.celestialID=NEW.to_gate
            WHERE f.celestialID=NEW.from_gate AND f.groupID=10 AND f.solarSystemID=NEW.old_system
              AND f.celestialNameID=NEW.new_system AND t.groupID=10
              AND t.solarSystemID=NEW.new_system AND t.celestialNameID=NEW.old_system)))
        BEGIN SELECT RAISE(ABORT,'space transfer requires a valid destination and gate pair when used'); END;
    "#,
    )?;
    Ok(())
}

pub(super) fn migrate_tr(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(TR_SCHEMA)?;
    Ok(())
}

const TR_SCHEMA: &str = r#"
    CREATE TABLE space_tr_receipts(
        operation TEXT PRIMARY KEY CHECK(operation GLOB 'tr_*'),
        character_id INTEGER NOT NULL REFERENCES characters(id),
        ship_id INTEGER NOT NULL REFERENCES items(id),
        target_id INTEGER NOT NULL CHECK(target_id>0),
        old_station INTEGER CHECK(old_station IS NULL OR old_station>0),
        new_station INTEGER CHECK(new_station IS NULL OR new_station=target_id),
        old_system INTEGER NOT NULL CHECK(old_system>0),
        new_system INTEGER NOT NULL CHECK(new_system>0),
        new_constellation INTEGER NOT NULL CHECK(new_constellation>0),
        new_region INTEGER NOT NULL CHECK(new_region>0),
        old_context INTEGER NOT NULL, new_context INTEGER NOT NULL,
        old_data INTEGER NOT NULL, new_data INTEGER NOT NULL,
        at_filetime INTEGER NOT NULL, at_sim_time INTEGER NOT NULL,
        CHECK(old_station IS NOT new_station OR old_system<>new_system),
        UNIQUE(character_id,new_context)
    );
    CREATE TRIGGER space_tr_receipt_no_update BEFORE UPDATE ON space_tr_receipts
    BEGIN SELECT RAISE(ABORT,'TR receipt immutable'); END;
    CREATE TRIGGER space_tr_receipt_no_delete BEFORE DELETE ON space_tr_receipts
    BEGIN SELECT RAISE(ABORT,'TR receipt immutable'); END;
    CREATE TRIGGER space_tr_receipt_no_replace BEFORE INSERT ON space_tr_receipts WHEN EXISTS(
        SELECT 1 FROM space_tr_receipts WHERE operation=NEW.operation
            OR (character_id=NEW.character_id AND new_context=NEW.new_context))
    BEGIN SELECT RAISE(ABORT,'TR receipt already exists'); END;
    CREATE TRIGGER space_tr_receipt_valid BEFORE INSERT ON space_tr_receipts WHEN NOT EXISTS(
        SELECT 1 FROM static_cache_1400011 s JOIN static_cache_1400010 c USING(constellationID)
        WHERE s.solarSystemID=NEW.new_system AND c.constellationID=NEW.new_constellation
            AND c.regionID=NEW.new_region
            AND (NEW.new_station IS NULL OR EXISTS(SELECT 1 FROM static_npcStations n
                WHERE n.stationID=NEW.new_station AND n.solarSystemID=NEW.new_system)))
    BEGIN SELECT RAISE(ABORT,'TR requires a valid destination'); END;
"#;

/// Target `const.groupStargate`.
pub const GROUP_STARGATE: i64 = 10;

/// A fixed body in a solar system (static_celestials).
#[derive(Clone, Debug, PartialEq)]
pub struct CelestialRow {
    pub id: u64,
    pub type_id: u32,
    pub group_id: u32,
    pub radius: f64,
    pub position: [f64; 3],
    /// Where a stargate leads.
    pub destination: Option<GateLink>,
}
/// A stargate's far side: the destination system, and the gate there that leads back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateLink {
    pub system: u64,
    pub gate: u64,
}
/// An NPC station (static_npcStations).
#[derive(Clone, Debug, PartialEq)]
pub struct StationRow {
    pub id: u64,
    pub type_id: u32,
    pub owner_id: u64,
    pub position: [f64; 3],
    pub radius: f64,
}
#[derive(Clone, Debug, PartialEq)]
pub struct SystemStaticRows {
    pub solar_system_id: u64,
    pub constellation_id: u64,
    pub region_id: u64,
    pub security: f64,
    /// The system's faction: its own, else its constellation's, else its region's
    /// (the client's `GetFactionOfSolarSystem` order, 00917:46-57).
    pub faction_id: Option<u64>,
    pub celestials: Vec<CelestialRow>,
    pub stations: Vec<StationRow>,
}

/// One ship's place in a solar system, in metres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpacePosition {
    pub solar_system_id: u64,
    pub position: [f64; 3],
}

/// A stock GM menu target resolved against static locations or persisted custody.
/// The system owner still verifies that an object has a live ball before moving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpaceTrTarget {
    Station(super::docked_relocation::DockedDestination),
    Object { system: u64, ball: u64 },
}

/// The destination sampled by the selected object's system owner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SpaceTrDestination {
    Station(u64),
    Object { target: u64, system: u64, ball: u64, position: [f64; 3] },
}

/// Where a space transition takes the pilot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SpaceMove {
    /// Out of the pilot's station into its solar system, appearing at `position`.
    Undock { station: u64, position: [f64; 3] },
    /// Into a station of the pilot's solar system.
    Dock { station: u64 },
    /// Through `from_gate` in the pilot's system to its partner `to_gate` in
    /// `system`, appearing at `position` there.
    Jump { from_gate: u64, to_gate: u64, system: u64, position: [f64; 3] },
    /// An administrator moves their selected ship directly to another system.
    Solar { actor_roles: RoleMask, system: u64, position: [f64; 3] },
    /// An administrator relocates their active ship to an exact clicked target.
    Tr { actor_roles: RoleMask, destination: SpaceTrDestination },
}
impl SpaceMove {
    fn name(self) -> &'static str {
        match self {
            SpaceMove::Undock { .. } => "undock",
            SpaceMove::Dock { .. } => "dock",
            SpaceMove::Jump { .. } => "jump",
            SpaceMove::Solar { .. } => "solar",
            SpaceMove::Tr { .. } => "tr",
        }
    }
}

/// The move, its metadata and the transition each store this identifier
/// both in their row and in a unique index. Keep all 128 bits, including
/// the time prefix, in 22 ASCII digits. The alphabet follows SQLite's
/// BINARY collation so adjacent travel times still land on nearby leaves.
/// Old 32-digit hex suffixes are disjoint and remain directly joinable.
fn travel_key(kind: &str, operation: [u8; 16]) -> String {
    const DIGITS: &[u8; 64] = b"-0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz";
    let mut key = String::with_capacity(kind.len() + 23);
    key.push_str(kind);
    key.push('_');
    let bits = u128::from_be_bytes(operation);
    for group in (0..22).rev() {
        key.push(char::from(DIGITS[((bits >> (group * 6)) & 63) as usize]));
    }
    key
}

#[derive(Clone, Copy, Debug)]
pub struct SpaceTransitionRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub expected_data_revision: u64,
    pub movement: SpaceMove,
    pub now_filetime: u64,
    pub at_sim_time: i64,
}

/// A solar system's constellation and region, from the verified static map.
fn system_place(tx: &Transaction<'_>, system: u64) -> Result<(u64, u64)> {
    let row: Option<(i64, i64)> = tx
        .prepare_cached("SELECT s.constellationID,c.regionID FROM static_cache_1400011 s JOIN static_cache_1400010 c ON c.constellationID=s.constellationID WHERE s.solarSystemID=?1")?
        .query_row([id(system)?], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let (constellation, region) = row.ok_or(Error::NotFound)?;
    Ok((
        u64::try_from(constellation).map_err(|_| Error::Integrity("invalid constellation".into()))?,
        u64::try_from(region).map_err(|_| Error::Integrity("invalid region".into()))?,
    ))
}
/// Whether `from_gate` is a stargate of `from_system` leading to `to_gate` in
/// `to_system` (a gate's map name field is its destination system).
fn stargate_pair(tx: &Transaction<'_>, from_gate: u64, from_system: u64, to_gate: u64, to_system: u64) -> Result<bool> {
    Ok(tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM static_celestials f JOIN static_celestials t ON t.celestialID=?3 WHERE f.celestialID=?1 AND f.groupID=?5 AND f.solarSystemID=?2 AND f.celestialNameID=?4 AND t.groupID=?5 AND t.solarSystemID=?4 AND t.celestialNameID=?2)")?
        .query_row(
            params![id(from_gate)?, id(from_system)?, id(to_gate)?, id(to_system)?, GROUP_STARGATE],
            |r| r.get(0),
        )?)
}

pub(crate) fn finite(position: [f64; 3]) -> Result<[f64; 3]> {
    if position
        .iter()
        .all(|v| v.is_finite() && v.abs() <= MAX_COORDINATE)
    {
        Ok(position)
    } else {
        Err(Error::Invalid("space position out of range"))
    }
}

pub(crate) fn save_position_in_transaction(tx: &Transaction<'_>, item: i64, system: i64, [x, y, z]: [f64; 3]) -> Result<usize> {
    Ok(tx.prepare_cached("UPDATE space_positions SET x=?3,y=?4,z=?5 WHERE item_id=?1 AND solar_system_id=?2 AND EXISTS(SELECT 1 FROM items WHERE id=?1 AND location_id=?2)")?
        .execute(params![item, system, x, y, z])?)
}

/// The station's own system from the verified static map (never conquerable here).
fn station_system(tx: &Transaction<'_>, station: u64) -> Result<u64> {
    let system: Option<i64> = tx
        .prepare_cached("SELECT solarSystemID FROM static_npcStations WHERE stationID=?1")?
        .query_row([id(station)?], |r| r.get(0))
        .optional()?;
    u64::try_from(system.ok_or(Error::NotFound)?)
        .map_err(|_| Error::Integrity("invalid station system".into()))
}

/// Where the transition puts the pilot: its station (None in space), solar system,
/// constellation and region.
struct Destination {
    station: Option<u64>,
    system: u64,
    constellation: u64,
    region: u64,
}

fn resolve_tr_target(conn: &Connection, target: u64) -> Result<Option<SpaceTrTarget>> {
    let key = id(target)?;
    let station = conn.prepare_cached(
        "SELECT n.solarSystemID,c.constellationID,c.regionID
         FROM static_npcStations n JOIN static_cache_1400011 s USING(solarSystemID)
         JOIN static_cache_1400010 c USING(constellationID) WHERE n.stationID=?1",
    )?.query_row([key], |row| Ok(super::docked_relocation::DockedDestination {
        station_id: target,
        system_id: row.get(0)?,
        constellation_id: row.get(1)?,
        region_id: row.get(2)?,
    })).optional()?;
    if let Some(station) = station {
        return Ok(Some(SpaceTrTarget::Station(station)));
    }
    // The client puts a pilot's character ID in TR when available, otherwise
    // it supplies the target's exact world item ID.
    Ok(conn.prepare_cached(
        "SELECT solarSystemID,celestialID FROM static_celestials WHERE celestialID=?1
         UNION ALL SELECT solar_system_id,active_ship_id FROM character_runtime
            WHERE character_id=?1 AND station_id IS NULL AND context_valid=1
         UNION ALL SELECT solar_system_id,item_id FROM space_positions WHERE item_id=?1
         UNION ALL SELECT solar_system_id,item_id FROM space_containers WHERE item_id=?1 AND gone=0
         LIMIT 1",
    )?.query_row([key], |row| Ok(SpaceTrTarget::Object {
        system: row.get(0)?,
        ball: row.get(1)?,
    })).optional()?)
}

fn check_request(
    tx: &Transaction<'_>,
    request: &SpaceTransitionRequest,
    before: &CharacterStateSnapshot,
) -> Result<Destination> {
    if before.context_revision != request.expected_context_revision
        || before.data_revision != request.expected_data_revision
        || request.at_sim_time <= 0
    {
        return Err(Error::Conflict("space transition context changed"));
    }
    let here = Destination {
        station: None,
        system: before.solar_system_id,
        constellation: before.constellation_id,
        region: before.region_id,
    };
    match request.movement {
        SpaceMove::Undock { station, position } => {
            finite(position)?;
            if station_system(tx, station)? != before.solar_system_id {
                return Err(Error::Invalid("station is not in the pilot's solar system"));
            }
            if before.station_id != Some(station) {
                return Err(Error::Conflict("pilot is not docked at that station"));
            }
            Ok(here)
        }
        SpaceMove::Dock { station } => {
            if station_system(tx, station)? != before.solar_system_id {
                return Err(Error::Invalid("station is not in the pilot's solar system"));
            }
            if !before.is_in_space() {
                return Err(Error::Conflict("pilot is not in space"));
            }
            Ok(Destination { station: Some(station), ..here })
        }
        SpaceMove::Tr { actor_roles, destination } => {
            if !actor_roles.contains_all(ROLE_ADMIN) {
                return Err(Error::Invalid("TR requires an administrator"));
            }
            let (station, system) = match destination {
                SpaceTrDestination::Station(station) => (Some(station), station_system(tx, station)?),
                SpaceTrDestination::Object { target, system, ball, position } => {
                    if target == 0 || ball == before.ship_item_id {
                        return Err(Error::Invalid("invalid TR object"));
                    }
                    if resolve_tr_target(tx, target)? != Some(SpaceTrTarget::Object { system, ball }) {
                        return Err(Error::Conflict("TR object moved or disappeared"));
                    }
                    finite(position)?;
                    (None, system)
                }
            };
            if station == before.station_id && system == before.solar_system_id {
                return Err(Error::Conflict("TR did not change context"));
            }
            let (constellation, region) = system_place(tx, system)?;
            Ok(Destination { station, system, constellation, region })
        }
        movement @ (SpaceMove::Jump { system, position, .. } | SpaceMove::Solar { system, position, .. }) => {
            finite(position)?;
            if !before.is_in_space() {
                return Err(Error::Conflict("pilot is not in space"));
            }
            match movement {
                SpaceMove::Jump { from_gate, to_gate, .. } => {
                    if !stargate_pair(tx, from_gate, before.solar_system_id, to_gate, system)? {
                        return Err(Error::Invalid("no such stargate from the pilot's solar system"));
                    }
                }
                SpaceMove::Solar { actor_roles, .. } => {
                    if !actor_roles.contains_all(ROLE_ADMIN) {
                        return Err(Error::Invalid("space relocation requires an administrator"));
                    }
                    if system == before.solar_system_id {
                        return Err(Error::Conflict("pilot is already in that solar system"));
                    }
                }
                _ => unreachable!("a space transfer has a cross-system movement"),
            }
            let (constellation, region) = system_place(tx, system)?;
            Ok(Destination { station: None, system, constellation, region })
        }
    }
}

impl Storage {
    pub fn space_tr_target(&self, target: u64) -> Result<Option<SpaceTrTarget>> {
        self.read(|conn| resolve_tr_target(conn, target))
    }

    /// Settle training up to the transition (shared with docked relocation).
    pub fn preview_space_transition(
        &self,
        request: SpaceTransitionRequest,
        rules: Arc<SkillRules>,
    ) -> Result<RelocationPreview> {
        let evaluator = self.dogma_transition_evaluator()?;
        let skill_request = skills::SkillRequest {
            account_id: request.account_id,
            character_id: request.character_id,
            now_filetime: request.now_filetime,
            at_sim_time: request.at_sim_time,
            expected_context_revision: Some(request.expected_context_revision),
        };
        self.read_settled_skills(skill_request, Arc::clone(&rules), move |tx, on| {
            let character = id(request.character_id)?;
            let before = characters::snapshot_in_transaction(tx, id(request.account_id)?, character)?;
            check_request(tx, &request, &before)?;
            context_change_preview(tx, skill_request, &rules, evaluator.clone(), before, on, super::docked_relocation::SkillView::Deadline)
        })
    }

    /// Move the pilot's active ship as `request.movement` says, in one transaction:
    /// undock (station hangar -> the station's system, the pilot's station becomes
    /// None), dock (the system -> the station's hangar), jump, or a GM move to
    /// an exact location in the map.
    pub fn commit_space_transition<P, F>(
        &self,
        request: SpaceTransitionRequest,
        expected: CharacterStateSnapshot,
        operation: [u8; 16],
        combat: Option<super::combat_checkpoint::Checkpoint>,
        prepare: F,
    ) -> Result<RelocationExecution<P>>
    where
        P: super::docked_ship_transitions::BoardingPublication,
        F: FnOnce(&CharacterStateSnapshot, Option<u64>) -> Result<P> + Send + 'static,
    {
        if operation == [0; 16] {
            return Err(Error::Invalid("invalid space transition operation"));
        }
        let resources = self.publication_resources()?;
        let measure = self.shared.measure_wal;
        let (profile, token, prepared, dogma_input) = self.call(move |conn| {
            let mut cost = cost::Move::new(measure);
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (account, character) = (id(request.account_id)?, id(request.character_id)?);
            let before = characters::snapshot_in_transaction(&tx, account, character)?;
            cost.mark(0);
            if before != expected {
                return Err(Error::Conflict("space transition snapshot changed"));
            }
            let destination = check_request(&tx, &request, &before)?;
            super::reprocessing::require_no_incomplete_reprocessing(&tx, character)?;
            let blocked: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0) OR EXISTS(SELECT 1 FROM development_bulk_operations p WHERE p.character_id=?1 AND (SELECT count(*) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce)<p.chunk_count) OR EXISTS(SELECT 1 FROM inventory_trash_pending WHERE character_id=?1)")?
                .query_row([character], |r| r.get(0))?;
            if blocked {
                return Err(Error::PendingDogmaTransition);
            }
            cost.mark(1);
            if let Some(combat) = combat {
                if combat.ship != before.ship_item_id || combat.character != before.character_id
                    || !super::combat_checkpoint::persist_checkpoint(
                        &tx, &combat, super::combat_checkpoint::CheckpointPurpose::Relocation, &mut Vec::new(),
                    )? {
                    return Err(Error::Conflict("departure combat context changed"));
                }
            }
            let wake = skills::next_wake(&tx, character)?;
            cost.mark(2);
            let ship = id(before.ship_item_id)?;
            let system = id(before.solar_system_id)?;
            let new_system = id(destination.system)?;
            let old_station = before.station_id.map(id).transpose()?;
            let new_station = destination.station.map(id).transpose()?;
            let (from, to, to_flag, arrival) = match request.movement {
                SpaceMove::Undock { station, position } => (id(station)?, system, FLAG_IN_SPACE, Some(position)),
                SpaceMove::Dock { station } => (system, id(station)?, FLAG_HANGAR, None),
                SpaceMove::Jump { position, .. } | SpaceMove::Solar { position, .. } => {
                    (system, new_system, FLAG_IN_SPACE, Some(position))
                }
                SpaceMove::Tr { destination, .. } => match destination {
                    SpaceTrDestination::Station(_) => (old_station.unwrap_or(system), new_station.ok_or(Error::Conflict("TR station changed"))?, FLAG_HANGAR, None),
                    SpaceTrDestination::Object { position, .. } => (old_station.unwrap_or(system), new_system, FLAG_IN_SPACE, Some(position)),
                },
            };
            let from_flag: i64 = tx
                .prepare_cached("SELECT flag_id FROM item_metadata WHERE item_id=?1 AND encoded_singleton=1")?
                .query_row([ship], |r| r.get(0))
                .optional()?
                .ok_or(Error::Conflict("active ship is not assembled"))?;
            tx.prepare_cached("INSERT INTO space_transition_permits VALUES(?1,?2,?3,?4)")?
                .execute(params![character, ship, from, to])?;
            if tx
                .prepare_cached("UPDATE items SET location_id=?2 WHERE id=?1 AND owner_id=?3 AND location_id=?4 AND quantity=1")?
                .execute(params![ship, to, character, from])?
                != 1
            {
                return Err(Error::Conflict("active ship moved"));
            }
            if from_flag != i64::from(to_flag) {
                tx.prepare_cached("UPDATE item_metadata SET flag_id=?2 WHERE item_id=?1")?
                    .execute(params![ship, i64::from(to_flag)])?;
            }
            cost.mark(3);
            let op = travel_key(request.movement.name(), operation);
            tx.prepare_cached("INSERT INTO item_moves VALUES(?1,?2,?3,?4,?3,?5)")?
                .execute(params![op, ship, character, from, to])?;
            tx.prepare_cached("INSERT INTO item_move_metadata VALUES(?1,?2,1,1,?3,?4)")?
                .execute(params![op, id(before.ship_type_id)?, from_flag, i64::from(to_flag)])?;
            tx.prepare_cached("DELETE FROM space_positions WHERE item_id=?1")?.execute([ship])?;
            if let Some(position) = arrival {
                let [x, y, z] = finite(position)?;
                tx.prepare_cached("INSERT INTO space_positions VALUES(?1,?2,?3,?4,?5)")?
                    .execute(params![ship, new_system, x, y, z])?;
            }
            if matches!(request.movement, SpaceMove::Dock { .. })
                && before.ship_type_id == super::docked_capsule::CAPSULE_TYPE
            {
                super::docked_capsule::replace_rookie_ship(
                    &tx, character, ship, to, id(request.now_filetime)?,
                )?;
            }
            cost.mark(4);
            let current_data: i64 = tx
                .prepare_cached("SELECT data_revision FROM character_runtime WHERE character_id=?1")?
                .query_row([character], |r| r.get(0))?;
            let next_data = current_data
                .checked_add(1)
                .ok_or(Error::Invalid("space transition data revision overflow"))?;
            let next_context = id(before
                .context_revision
                .checked_add(1)
                .ok_or(Error::Invalid("space transition context overflow"))?)?;
            let (old_context, old_data) = (id(before.context_revision)?, id(before.data_revision)?);
            let (now, at) = (id(request.now_filetime)?, request.at_sim_time);
            match request.movement {
                SpaceMove::Undock { .. } | SpaceMove::Dock { .. } => {
                    tx.prepare_cached("INSERT INTO space_transition_receipts VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)")?
                        .execute(params![op, character, ship, old_station, new_station, system,
                            old_context, next_context, old_data, next_data, now, at])?;
                }
                SpaceMove::Tr { destination: tr, .. } => {
                    let target = match tr {
                        SpaceTrDestination::Station(station) => station,
                        SpaceTrDestination::Object { target, .. } => target,
                    };
                    tx.prepare_cached("INSERT INTO space_tr_receipts VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)")?
                        .execute(params![op, character, ship, id(target)?, old_station, new_station,
                            system, new_system, id(destination.constellation)?, id(destination.region)?,
                            old_context, next_context, old_data, next_data, now, at])?;
                }
                transfer => {
                    let gates = match transfer {
                        SpaceMove::Jump { from_gate, to_gate, .. } => (Some(id(from_gate)?), Some(id(to_gate)?)),
                        _ => (None, None),
                    };
                    tx.prepare_cached("INSERT INTO space_jump_receipts VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)")?
                        .execute(params![op, character, ship, gates.0, gates.1, system, new_system,
                            id(destination.constellation)?, id(destination.region)?,
                            old_context, next_context, old_data, next_data, now, at])?;
                }
            }
            if tx
                .prepare_cached("UPDATE character_runtime SET station_id=?2,solar_system_id=?3,constellation_id=?4,region_id=?5,context_revision=?6,data_revision=?7 WHERE character_id=?1 AND station_id IS ?8 AND solar_system_id=?9 AND context_revision=?10 AND data_revision=?11")?
                .execute(params![character, new_station, new_system, id(destination.constellation)?,
                    id(destination.region)?, next_context, next_data, old_station, system, old_context, current_data])?
                != 1
            {
                return Err(Error::Conflict("space transition revision changed"));
            }
            tx.prepare_cached("DELETE FROM space_transition_permits WHERE character_id=?1")?
                .execute([character])?;
            cost.mark(5);
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            cost.mark(6);
            let dogma_input = super::dogma::dogma_input_revision_in(&tx, account, character)?;
            cost.mark(7);
            let mut prepared = prepare(&profile, wake)?;
            let fence = super::character_publication::fence_in_transaction(&tx, character, resources)?;
            cost.mark(8);
            tx.commit()?;
            prepared.committed();
            characters::remember_arrival(conn, &profile);
            cost.mark(9);
            Ok((profile, fence.committed(), prepared, dogma_input))
        })?;
        Ok(RelocationExecution {
            profile,
            publication: self.publication_guard(token),
            prepared,
            dogma_input,
        })
    }

    /// Everything fixed in one solar system, from the verified static map: its
    /// celestials (sun, planets, moons, belts, stargates) and NPC stations. A
    /// missing map radius is the type's radius (stargates carry none).
    pub fn solar_system_statics(&self, system_id: u64) -> Result<SystemStaticRows> {
        let system = id(system_id)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let (constellation, region, security, faction): (i64, i64, f64, Option<i64>) = tx
                .prepare_cached("SELECT s.constellationID,c.regionID,s.security,coalesce(s.factionID,c.factionID,g.factionID) FROM static_cache_1400011 s JOIN static_cache_1400010 c ON c.constellationID=s.constellationID JOIN static_cache_1400009 g ON g.regionID=c.regionID WHERE s.solarSystemID=?1")?
                .query_row([system], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .optional()?
                .ok_or(Error::NotFound)?;
            let positive = |v: i64, what: &'static str| {
                u64::try_from(v).ok().filter(|v| *v > 0).ok_or(Error::Integrity(what.into()))
            };
            let mut celestials = Vec::new();
            {
                let mut q = tx.prepare_cached("SELECT c.celestialID,c.typeID,c.groupID,coalesce(c.radius,t.radius),c.x,c.y,c.z,c.celestialNameID FROM static_celestials c JOIN static_cache_600004 t ON t.typeID=c.typeID WHERE c.solarSystemID=?1 ORDER BY c.celestialID")?;
                let mut rows = q.query([system])?;
                while let Some(r) = rows.next()? {
                    let group: i64 = r.get(2)?;
                    celestials.push(CelestialRow {
                        id: positive(r.get(0)?, "invalid celestial")?,
                        type_id: u32::try_from(r.get::<_, i64>(1)?).map_err(|_| Error::Integrity("invalid celestial type".into()))?,
                        group_id: u32::try_from(group).map_err(|_| Error::Integrity("invalid celestial group".into()))?,
                        radius: r.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
                        position: finite([r.get(4)?, r.get(5)?, r.get(6)?])?,
                        // For a stargate the map's name field is its destination
                        // system; the gate there is found below.
                        destination: if group == GROUP_STARGATE {
                            let to = positive(r.get::<_, Option<i64>>(7)?.unwrap_or(0), "stargate without a destination")?;
                            Some(GateLink { system: to, gate: 0 })
                        } else {
                            None
                        },
                    });
                }
            }
            // The destination gate is the one gate in the destination system that
            // leads back here (unique and total in the target map).
            for row in &mut celestials {
                let Some(link) = row.destination.as_mut() else { continue };
                let back: Vec<i64> = tx
                    .prepare_cached("SELECT celestialID FROM static_celestials WHERE solarSystemID=?1 AND groupID=?2 AND celestialNameID=?3 LIMIT 2")?
                    .query_map(params![id(link.system)?, GROUP_STARGATE, system], |r| r.get(0))?
                    .collect::<std::result::Result<_, _>>()?;
                let [gate] = back.as_slice() else {
                    return Err(Error::Integrity(format!("stargate {} has no single partner gate", row.id)));
                };
                link.gate = positive(*gate, "invalid partner gate")?;
            }
            let mut stations = Vec::new();
            {
                let mut q = tx.prepare_cached("SELECT n.stationID,n.typeID,n.ownerID,n.x,n.y,n.z,t.radius FROM static_npcStations n JOIN static_cache_600004 t ON t.typeID=n.typeID WHERE n.solarSystemID=?1 ORDER BY n.stationID")?;
                let mut rows = q.query([system])?;
                while let Some(r) = rows.next()? {
                    stations.push(StationRow {
                        id: positive(r.get(0)?, "invalid station")?,
                        type_id: u32::try_from(r.get::<_, i64>(1)?).map_err(|_| Error::Integrity("invalid station type".into()))?,
                        owner_id: positive(r.get(2)?, "invalid station owner")?,
                        position: finite([r.get(3)?, r.get(4)?, r.get(5)?])?,
                        radius: r.get::<_, Option<f64>>(6)?.unwrap_or(0.0),
                    });
                }
            }
            tx.commit()?;
            Ok(SystemStaticRows {
                solar_system_id: system_id,
                constellation_id: positive(constellation, "invalid constellation")?,
                region_id: positive(region, "invalid region")?,
                security,
                faction_id: faction.map(|f| positive(f, "invalid faction")).transpose()?,
                celestials,
                stations,
            })
        })
    }

    /// A ship's name as others see it: its custom name, else its type's name (the
    /// same rule the location service names unnamed items by).
    pub fn ship_display_name(&self, item_id: u64) -> Result<String> {
        let item = id(item_id)?;
        self.read(move |conn| {
            let name: Option<String> = conn
                .prepare_cached("SELECT coalesce(n.custom_name,t.typeName) FROM items i JOIN static_cache_600004 t ON t.typeID=i.type_id LEFT JOIN item_custom_names n ON n.item_id=i.id WHERE i.id=?1")?
                .query_row([item], |r| r.get(0))
                .optional()?;
            name.ok_or(Error::NotFound)
        })
    }

    /// The saved place of a ship in space, if it has one.
    pub fn space_position(&self, item_id: u64) -> Result<Option<SpacePosition>> {
        let item = id(item_id)?;
        self.read(move |conn| {
            let row: Option<(i64, f64, f64, f64)> = conn
                .prepare_cached("SELECT p.solar_system_id,p.x,p.y,p.z FROM space_positions p JOIN items i ON i.id=p.item_id AND i.location_id=p.solar_system_id WHERE p.item_id=?1")?
                .query_row([item], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .optional()?;
            row.map(|(system, x, y, z)| {
                Ok(SpacePosition {
                    solar_system_id: u64::try_from(system)
                        .map_err(|_| Error::Integrity("invalid space position system".into()))?,
                    position: finite([x, y, z])?,
                })
            })
            .transpose()
        })
    }

    /// Record where ships now are (a pilot logging off in space, or a periodic
    /// save). Only ships still located in that system are updated.
    pub fn save_space_positions(&self, positions: Vec<(u64, SpacePosition)>) -> Result<usize> {
        let mut rows = Vec::with_capacity(positions.len());
        for (item, place) in positions {
            rows.push((id(item)?, id(place.solar_system_id)?, finite(place.position)?));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut saved = 0;
            for (item, system, position) in rows {
                saved += save_position_in_transaction(&tx, item, system, position)?;
            }
            tx.commit()?;
            Ok(saved)
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture, skill_manifest};

    struct Publication(bool);
    impl super::super::docked_ship_transitions::BoardingPublication for Publication {
        fn committed(&mut self) {
            self.0 = true;
        }
    }
    const UNDOCK_POINT: [f64; 3] = [1.0e10, -2.5e9, 3.0e8];
    pub(crate) fn request(profile: &CharacterStateSnapshot, movement: SpaceMove) -> SpaceTransitionRequest {
        SpaceTransitionRequest {
            account_id: profile.account_id,
            character_id: profile.character_id,
            expected_context_revision: profile.context_revision,
            expected_data_revision: profile.data_revision,
            movement,
            now_filetime: 10,
            at_sim_time: 100,
        }
    }
    pub(crate) fn undock(station: u64) -> SpaceMove {
        SpaceMove::Undock { station, position: UNDOCK_POINT }
    }
    pub(crate) fn commit(db: &Storage, profile: &CharacterStateSnapshot, movement: SpaceMove, op: u8) -> Result<CharacterStateSnapshot> {
        let done = db.commit_space_transition(request(profile, movement), profile.clone(), [op; 16], None, |_, _| {
            Ok(Publication(false))
        })?;
        assert!(done.prepared.0, "the publication is told the move committed");
        Ok(done.profile.clone())
    }
    /// The fixture's station 6 is in system 7 (constellation 8, region 9); station
    /// 8 is in system 9. Gate 50000001 in system 7 leads to gate 50000002 in system
    /// 11 (constellation 12, region 13); gate 50000003 in system 7 leads nowhere.
    pub(crate) fn static_map(db: &Storage) -> Result<()> {
        db.call(|conn| {
            let tx = conn.transaction()?;
            tx.execute_batch(
                "CREATE TABLE static_npcStations(stationID INTEGER,solarSystemID INTEGER,isConquerable INTEGER);
                 INSERT INTO static_npcStations VALUES(6,7,0),(8,9,0);
                 CREATE TABLE static_celestials(celestialID INTEGER,solarSystemID INTEGER,groupID INTEGER,celestialNameID INTEGER);
                 INSERT INTO static_celestials VALUES(50000001,7,10,11),(50000002,11,10,7),(50000003,7,10,9);
                 CREATE TABLE static_cache_1400011(solarSystemID INTEGER,constellationID INTEGER);
                 INSERT INTO static_cache_1400011 VALUES(7,8),(11,12);
                 CREATE TABLE static_cache_1400010(constellationID INTEGER,regionID INTEGER);
                 INSERT INTO static_cache_1400010 VALUES(8,9),(12,13);",
            )?;
            tx.commit()?;
            Ok(())
        })
    }
    fn ship_place(db: &Storage, ship: u64) -> Result<(i64, i64)> {
        db.read(move |conn| {
            Ok(conn
                .prepare_cached("SELECT i.location_id,m.flag_id FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1")?
                .query_row([ship as i64], |r| Ok((r.get(0)?, r.get(1)?)))?)
        })
    }

    #[test]
    fn receipt_keys_preserve_every_bit_and_the_original_sort_order() {
        let key = |id: u128| travel_key("jump", id.to_be_bytes());
        let mut previous = key(0);
        assert!(previous.starts_with("jump_"));
        for bit in 0..128 {
            let value = 1u128 << bit;
            let next = key(value);
            assert_eq!(next.len(), 27);
            assert!(previous < next);
            assert!(key(value - 1) < next);
            previous = next;
        }
        assert!(previous < key(u128::MAX));
        for i in 1..64 {
            assert!(key(i-1) < key(i));
        }
    }

    #[test]
    fn undock_and_dock_move_the_active_ship_and_keep_a_valid_context() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("space.sqlite"))?;
        let made = db.create_character_transaction(command(1, "Space Pilot", 1))?;
        let character = made.character_id;
        let rules = Arc::clone(skill_manifest().rules());
        static_map(&db)?;
        let docked = db.character_state_snapshot(1, character)?;
        assert_eq!(docked.station_id, Some(6));
        // Only the pilot's own station, in its own system, can be undocked from.
        assert!(matches!(
            db.preview_space_transition(request(&docked, undock(8)), Arc::clone(&rules)),
            Err(Error::Invalid(_))
        ));
        let RelocationPreview::Ready { profile, .. } =
            db.preview_space_transition(request(&docked, undock(6)), Arc::clone(&rules))?
        else {
            panic!("an idle pilot needs no settlement");
        };
        // A runtime station change without a receipt is refused by the database.
        assert!(db
            .call(move |conn| {
                Ok(conn.execute("UPDATE character_runtime SET station_id=NULL,context_revision=context_revision+1,data_revision=data_revision+1 WHERE character_id=?1", [character as i64])?)
            })
            .is_err());
        let space = commit(&db, &profile, undock(6), 1)?;
        assert_eq!(space.station_id, None);
        assert!(space.is_in_space());
        assert_eq!(space.context_revision, profile.context_revision + 1);
        assert_eq!(ship_place(&db, made.ship_item_id)?, (7, i64::from(FLAG_IN_SPACE)));
        assert_eq!(
            db.space_position(made.ship_item_id)?,
            Some(SpacePosition { solar_system_id: 7, position: UNDOCK_POINT })
        );
        assert_eq!(db.character_state_snapshot(1, character)?, space);
        // A second undock from space is refused; saving a new position works.
        assert!(commit(&db, &space, undock(6), 2).is_err());
        let moved = SpacePosition { solar_system_id: 7, position: [5.0, 6.0, 7.0] };
        assert_eq!(db.save_space_positions(vec![(made.ship_item_id, moved)])?, 1);
        assert_eq!(db.space_position(made.ship_item_id)?, Some(moved));
        let back = commit(&db, &space, SpaceMove::Dock { station: 6 }, 3)?;
        assert_eq!(back.station_id, Some(6));
        assert_eq!(back.context_revision, space.context_revision + 1);
        assert_eq!(ship_place(&db, made.ship_item_id)?, (6, i64::from(FLAG_HANGAR)));
        assert_eq!(db.space_position(made.ship_item_id)?, None);
        assert_eq!(db.character_state_snapshot(1, character)?, back);
        Ok(())
    }

    #[test]
    fn stale_space_snapshot_after_a_wallet_payment_does_not_move_the_ship() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("space-payment.sqlite"))?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            crate::character_services::initialize_account(&tx, 1)?;
            crate::character_services::initialize_account(&tx, 2)?;
            tx.commit()?;
            Ok(())
        })?;
        let pilot = db.create_character_transaction(command(1, "Arriving Pilot", 1))?;
        let payer = db.create_character_transaction(command(2, "Paying Pilot", 2))?;
        static_map(&db)?;
        let docked = db.character_state_snapshot(1, pilot.character_id)?;
        let space = commit(&db, &docked, undock(6), 1)?;
        let dock = SpaceMove::Dock { station: 6 };
        let pending = request(&space, dock);
        let rules = Arc::clone(skill_manifest().rules());
        let RelocationPreview::Ready { profile, .. } =
            db.preview_space_transition(pending, Arc::clone(&rules))?
        else {
            panic!("expected an idle pilot")
        };
        db.personal_isk_transfer(
            crate::wallet_ledger::PersonalTransferRequest {
                account_id: 2,
                character_id: payer.character_id,
                context_revision: 1,
                recipient_id: pilot.character_id,
                amount_minor: 100,
                occurred_filetime: 200,
            },
            "Payment during docking".into(),
            |_| Ok(()),
        )?;
        let paid = db.character_state_snapshot(1, pilot.character_id)?;
        assert_eq!(paid.wallet_balance, profile.wallet_balance + 100);
        assert!(paid.data_revision > profile.data_revision);
        assert_eq!(paid.context_revision, profile.context_revision);
        let refused = db.commit_space_transition::<Publication, _>(
            pending,
            profile,
            [2; 16],
            None,
            |_, _| panic!("stale move reached publication"),
        );
        assert!(matches!(
            refused,
            Err(Error::Conflict("space transition snapshot changed"))
        ));
        assert_eq!(db.character_state_snapshot(1, pilot.character_id)?, paid);
        assert_eq!(
            ship_place(&db, pilot.ship_item_id)?,
            (7, i64::from(FLAG_IN_SPACE))
        );
        assert_eq!(
            db.space_position(pilot.ship_item_id)?,
            Some(SpacePosition {
                solar_system_id: 7,
                position: UNDOCK_POINT
            })
        );
        db.read(|conn| {
            let changed = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM space_transition_permits)
                    OR EXISTS(SELECT 1 FROM space_transition_receipts WHERE new_station IS NOT NULL)",
                [],
                |row| row.get::<_, bool>(0),
            )?;
            assert!(!changed);
            Ok(())
        })?;

        // Only a new request with the current preview may dock. Reusing the
        // operation ID also checks that the failed attempt took no receipt.
        let RelocationPreview::Ready { profile, .. } =
            db.preview_space_transition(request(&paid, dock), rules)?
        else {
            panic!("expected a fresh preview")
        };
        let arrived = commit(&db, &profile, dock, 2)?;
        assert_eq!(arrived.station_id, Some(6));
        assert_eq!(arrived.context_revision, paid.context_revision + 1);
        assert_eq!(arrived.wallet_balance, paid.wallet_balance);
        Ok(())
    }

    #[test]
    fn a_jump_fences_late_samples_even_on_return_to_the_departure_system() -> Result<()> {
        use crate::combat_checkpoint::Checkpoint;
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("handoff.sqlite"))?;
        let pilot = db.create_character_transaction(command(1, "Passing Pilot", 1))?;
        static_map(&db)?;
        let docked = db.character_state_snapshot(1, pilot.character_id)?;
        let here = commit(&db, &docked, undock(6), 1)?;
        let position = [10., 15., 20.];
        let mut sample = Checkpoint {
            ship: here.ship_item_id, character: pilot.character_id, context: here.context_revision,
            system: 7, at: 90, sequence: 5, position, state: None, aggression: vec![],
        };
        db.save_combat_checkpoints(vec![sample.clone()])?;
        let out = SpaceMove::Jump { from_gate: 50000001, to_gate: 50000002, system: 11, position };
        let cross = |s| db.commit_space_transition(
            request(&here, out), here.clone(), [2; 16], Some(s), |_, _| Ok(Publication(false)),
        );
        assert!(matches!(cross(sample.clone()), Err(Error::Conflict(_))));
        sample.sequence = 6;
        let there = cross(sample.clone())?.profile;
        let back = SpaceMove::Jump { from_gate: 50000002, to_gate: 50000001, system: 7, position };
        let returned = commit(&db, &there, back, 3)?;
        sample.at = 101;
        sample.position[0] = -50.;
        db.save_combat_checkpoints(vec![sample.clone()])?;
        let read = || db.call(|c| Ok(c.query_row(
            "SELECT x,sequence FROM space_positions p JOIN space_combat_checkpoints s ON s.ship_id=p.item_id",
            [], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, u64>(1)?)))?));
        assert_eq!(read()?, (10., 5));
        sample.context = returned.context_revision;
        db.save_combat_checkpoints(vec![sample])?;
        assert_eq!(read()?, (-50., 6));
        Ok(())
    }

    #[test]
    fn a_jump_moves_ship_and_pilot_to_the_partner_gates_system_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("jump.sqlite"))?;
        let made = db.create_character_transaction(command(1, "Gate Pilot", 1))?;
        let character = made.character_id;
        static_map(&db)?;
        let jump = |from_gate, to_gate, system| SpaceMove::Jump { from_gate, to_gate, system, position: [4.0e9, 5.0, -6.0e3] };
        let docked = db.character_state_snapshot(1, character)?;
        // A docked pilot cannot jump.
        assert!(matches!(commit(&db, &docked, jump(50000001, 50000002, 11), 1), Err(Error::Conflict(_))));
        let space = commit(&db, &docked, undock(6), 2)?;
        // Only a real pair: a gate of the pilot's system and the gate leading back.
        for wrong in [jump(50000002, 50000001, 7), jump(50000001, 50000003, 11), jump(50000003, 50000002, 11)] {
            assert!(matches!(commit(&db, &space, wrong, 3), Err(Error::Invalid(_))), "{wrong:?}");
        }
        // A stale snapshot is refused.
        let mut stale = space.clone();
        stale.data_revision -= 1;
        assert!(commit(&db, &stale, jump(50000001, 50000002, 11), 4).is_err());
        let there = commit(&db, &space, jump(50000001, 50000002, 11), 5)?;
        assert_eq!(
            (there.station_id, there.solar_system_id, there.constellation_id, there.region_id),
            (None, 11, 12, 13)
        );
        assert_eq!(there.context_revision, space.context_revision + 1);
        assert_eq!(ship_place(&db, made.ship_item_id)?, (11, i64::from(FLAG_IN_SPACE)));
        assert_eq!(
            db.space_position(made.ship_item_id)?,
            Some(SpacePosition { solar_system_id: 11, position: [4.0e9, 5.0, -6.0e3] })
        );
        assert_eq!(db.character_state_snapshot(1, character)?, there);
        // The database refuses a system change without a jump receipt, and a
        // receipt for a gate pair that does not exist.
        let id = character as i64;
        assert!(db
            .call(move |conn| Ok(conn.execute("UPDATE character_runtime SET solar_system_id=7,constellation_id=8,region_id=9,context_revision=context_revision+1,data_revision=data_revision+1 WHERE character_id=?1", [id])?))
            .is_err());
        assert!(db
            .call(move |conn| Ok(conn.execute(
                "INSERT INTO space_jump_receipts VALUES('jump_forged',?1,?2,50000003,50000002,7,11,12,13,1,2,1,2,1,1)",
                params![id, made.ship_item_id as i64]
            )?))
            .is_err());
        // And back the other way.
        let home = commit(&db, &there, jump(50000002, 50000001, 7), 6)?;
        assert_eq!((home.solar_system_id, home.constellation_id, home.region_id), (7, 8, 9));
        Ok(())
    }

    #[test]
    fn solar_relocation_requires_an_administrator_and_records_a_non_gate_transfer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("solar.sqlite"))?;
        let made = db.create_character_transaction(command(1, "Solar Pilot", 1))?;
        static_map(&db)?;
        let position = [4.0e9, 5.0, -6.0e3];
        let solar = |actor_roles, system| SpaceMove::Solar { actor_roles, system, position };
        let docked = db.character_state_snapshot(1, made.character_id)?;
        assert!(matches!(commit(&db, &docked, solar(ROLE_ADMIN, 11), 1), Err(Error::Conflict(_))));
        let space = commit(&db, &docked, undock(6), 2)?;
        assert!(matches!(commit(&db, &space, solar(RoleMask::NONE, 11), 3), Err(Error::Invalid(_))));
        assert!(matches!(commit(&db, &space, solar(ROLE_ADMIN, 7), 4), Err(Error::Conflict(_))));
        let there = commit(&db, &space, solar(ROLE_ADMIN, 11), 5)?;
        assert_eq!((there.station_id, there.solar_system_id, there.constellation_id, there.region_id), (None, 11, 12, 13));
        assert_eq!(db.space_position(made.ship_item_id)?, Some(SpacePosition { solar_system_id: 11, position }));
        let receipt = db.read(|conn| Ok(conn.query_row(
            "SELECT operation,from_gate,to_gate FROM space_jump_receipts",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?, row.get::<_, Option<i64>>(2)?)),
        )?))?;
        assert!(receipt.0.starts_with("solar_"));
        assert_eq!((receipt.1, receipt.2), (None, None));
        Ok(())
    }

    #[test]
    fn tr_keeps_the_clicked_target_and_moves_ship_custody_with_the_pilot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("tr.sqlite"))?;
        let made = db.create_character_transaction(command(1, "TR Pilot", 1))?;
        static_map(&db)?;
        db.call(|conn| {
            conn.execute("INSERT INTO static_npcStations VALUES(60,7,0),(61,11,0)", [])?;
            Ok(())
        })?;

        let tr = |destination| SpaceMove::Tr { actor_roles: ROLE_ADMIN, destination };
        let position = [8.0e9, -250.0, 600.0];
        let gate = |target, ball, system| tr(SpaceTrDestination::Object { target, system, ball, position });
        let station = |station| tr(SpaceTrDestination::Station(station));
        assert!(matches!(db.space_tr_target(60)?, Some(SpaceTrTarget::Station(facts)) if facts.station_id == 60 && facts.system_id == 7));
        assert_eq!(db.space_tr_target(50000002)?, Some(SpaceTrTarget::Object { system: 11, ball: 50000002 }));

        let start = db.character_state_snapshot(1, made.character_id)?;
        let space = commit(&db, &start, undock(6), 1)?;
        assert!(matches!(commit(&db, &space, SpaceMove::Tr {
            actor_roles: RoleMask::NONE, destination: SpaceTrDestination::Station(60),
        }, 2), Err(Error::Invalid(_))));
        let docked = commit(&db, &space, station(60), 3)?;
        assert_eq!((docked.station_id, docked.solar_system_id), (Some(60), 7));
        assert_eq!(ship_place(&db, made.ship_item_id)?, (60, i64::from(FLAG_HANGAR)));

        assert!(matches!(commit(&db, &docked, gate(50000002, 50000002, 7), 4), Err(Error::Conflict(_))));
        let there = commit(&db, &docked, gate(50000002, 50000002, 11), 5)?;
        assert_eq!((there.station_id, there.solar_system_id), (None, 11));
        assert_eq!(db.space_position(made.ship_item_id)?, Some(SpacePosition { solar_system_id: 11, position }));
        let here = commit(&db, &there, gate(50000001, 50000001, 7), 6)?;
        assert_eq!((here.station_id, here.solar_system_id), (None, 7));

        let remote = commit(&db, &here, station(61), 7)?;
        assert_eq!((remote.station_id, remote.solar_system_id, remote.constellation_id, remote.region_id), (Some(61), 11, 12, 13));
        assert_eq!(ship_place(&db, made.ship_item_id)?, (61, i64::from(FLAG_HANGAR)));
        assert_eq!(db.space_position(made.ship_item_id)?, None);
        let returned = commit(&db, &remote, station(6), 8)?;
        assert_eq!((returned.station_id, returned.solar_system_id), (Some(6), 7));
        let receipts: Vec<i64> = db.read(|conn| {
            let mut stmt = conn.prepare("SELECT target_id FROM space_tr_receipts ORDER BY new_context")?;
            Ok(stmt.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?)
        })?;
        assert_eq!(receipts, [60, 50000002, 50000001, 61, 6]);
        Ok(())
    }

    /// Writer time of dock and undock on a copy of a real database, cold then warm:
    /// `CRUCYSIAN_SPACE_BENCH=<copy> CRUCYSIAN_SPACE_PILOT=<character> CRUCYSIAN_SPACE_STATION=<station>
    /// cargo test --release -p crucysian-storage space_transition_timing -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs CRUCYSIAN_SPACE_BENCH naming a database copy"]
    fn space_transition_timing() -> Result<()> {
        let var = |name: &str| std::env::var(name).map_err(|_| Error::Invalid("set the bench variables"));
        let db = Storage::open(var("CRUCYSIAN_SPACE_BENCH")?, 64)?;
        if std::env::var_os("CRUCYSIAN_SPACE_WARM").is_some() {
            let started = std::time::Instant::now();
            let (writer, reader) = db.warm_statements()?;
            eprintln!("warmed {writer}+{reader} statements in {:.0} ms", started.elapsed().as_secs_f64() * 1e3);
        }
        let pilot: u64 = var("CRUCYSIAN_SPACE_PILOT")?.parse().map_err(|_| Error::Invalid("pilot"))?;
        let station: u64 = var("CRUCYSIAN_SPACE_STATION")?.parse().map_err(|_| Error::Invalid("station"))?;
        let account = db.read(move |conn| {
            Ok(conn
                .prepare_cached("SELECT account_id FROM characters WHERE id=?1")?
                .query_row([pilot as i64], |r| r.get::<_, i64>(0))? as u64)
        })?;
        if std::env::var_os("CRUCYSIAN_SPACE_PROFILE").is_some() {
            use rusqlite::trace::{TraceEvent, TraceEventCodes};
            db.call(|conn| {
                conn.trace_v2(
                    TraceEventCodes::SQLITE_TRACE_PROFILE,
                    Some(|event: TraceEvent<'_>| {
                        if let TraceEvent::Profile(statement, took) = event
                            && took >= std::time::Duration::from_micros(40)
                        {
                            let sql = statement.sql();
                            eprintln!("  {:>7.3} ms  {}", took.as_secs_f64() * 1e3, &sql[..sql.len().min(150)]);
                        }
                    }),
                )?;
                Ok(())
            })?;
        }
        let mut sim = 1_000;
        // Operation IDs are unique per run, so the bench can repeat on one copy.
        let run = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        // Optional CRUCYSIAN_SPACE_JUMP=<gate>,<partner gate>,<partner system> from the
        // station's system: the rounds between undock and dock jump there and back.
        let jump: Option<(u64, u64, u64)> = match std::env::var("CRUCYSIAN_SPACE_JUMP") {
            Ok(text) => {
                let v: Vec<u64> = text.split(',').filter_map(|p| p.trim().parse().ok()).collect();
                let [a, b, system] = v[..] else { return Err(Error::Invalid("CRUCYSIAN_SPACE_JUMP")) };
                Some((a, b, system))
            }
            Err(_) => None,
        };
        let home = db.character_state_snapshot(account, pilot)?.solar_system_id;
        for round in 0..6u128 {
            let before = db.character_state_snapshot(account, pilot)?;
            sim += 10;
            let movement = match jump {
                _ if before.is_docked() => undock(station),
                Some((a, b, system)) if round < 5 || before.solar_system_id != home => {
                    if before.solar_system_id == home {
                        SpaceMove::Jump { from_gate: a, to_gate: b, system, position: UNDOCK_POINT }
                    } else {
                        SpaceMove::Jump { from_gate: b, to_gate: a, system: home, position: UNDOCK_POINT }
                    }
                }
                _ => SpaceMove::Dock { station },
            };
            let mut request = request(&before, movement);
            request.at_sim_time = sim;
            let operation = (run.wrapping_mul(8) + round).to_le_bytes();
            let started = std::time::Instant::now();
            let done = db.commit_space_transition(request, before, operation, None, |_, _| Ok(Publication(false)))?;
            let took = started.elapsed();
            drop(done);
            eprintln!("{} {round}: {:.2} ms", movement.name(), took.as_secs_f64() * 1e3);
        }
        Ok(())
    }
}
/// Static entity names and group classification used to prepare NPC templates.
pub struct NpcTypeRow {
    pub id: u32,
    pub group: u32,
    pub name: String,
    pub group_name: String,
    pub graphic: bool,
}

/// A type an NPC may leave in its wreck.
pub struct LootTypeRow {
    pub id: u32,
    pub group: u32,
    pub category: u32,
    pub name: String,
    pub price: f64,
}

impl Storage {
    /// The published modules, charges and types of these groups.
    pub fn loot_type_rows(&self, groups: &[u32]) -> Result<Vec<LootTypeRow>> {
        let groups = groups.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
        self.read(move |conn| {
            let mut query = conn.prepare(&format!(
                "SELECT t.typeID,t.groupID,g.categoryID,t.typeName,coalesce(t.basePrice,0)
                 FROM static_cache_600004 t JOIN static_cache_600002 g USING(groupID)
                 WHERE t.published=1 AND (g.categoryID IN (7,8) OR t.groupID IN ({groups})) ORDER BY t.typeID"
            ))?;
            let rows = query.query_map([], |row| {
                Ok(LootTypeRow { id: row.get(0)?, group: row.get(1)?, category: row.get(2)?, name: row.get(3)?, price: row.get(4)? })
            })?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }
    pub fn npc_catalog_rows(&self) -> Result<(Vec<NpcTypeRow>, Vec<(u64, String, u64)>)> {
        self.read(|conn| {
            let mut types = conn.prepare_cached(
                "SELECT t.typeID,g.groupID,t.typeName,g.groupName,coalesce(t.graphicID,0)>0
                 FROM static_cache_600004 t JOIN static_cache_600002 g USING(groupID)
                 WHERE g.categoryID=11 OR g.groupID=99 ORDER BY t.typeID",
            )?;
            let types = types.query_map([], |row| Ok(NpcTypeRow {
                id: row.get(0)?, group: row.get(1)?, name: row.get(2)?,
                group_name: row.get(3)?, graphic: row.get(4)?,
            }))?.collect::<std::result::Result<_, _>>()?;
            let mut factions = conn.prepare_cached(
                "SELECT factionID,factionName,corporationID FROM static_cache_3200015 WHERE corporationID>0 ORDER BY factionID",
            )?;
            let factions = factions.query_map([], |row| Ok((row.get::<_, i64>(0)? as u64, row.get(1)?, row.get::<_, i64>(2)? as u64)))?
                .collect::<std::result::Result<_, _>>()?;
            Ok((types, factions))
        })
    }
    /// Name a local teleport target. Body aliases follow cfg's stock English
    /// name structure (00682:851-878). The owner still checks the ball itself.
    pub fn space_target_id(&self, system: u64, input: &str) -> Result<Option<i64>> {
        if let Ok(id) = input.parse::<i64>() { return Ok((id > 0).then_some(id)); }
        use crucysian_domain::text::name_key;
        let system = id(system)?;
        let key = name_key(input);
        self.read(|conn| {
            let pilot: Option<i64> = conn.prepare_cached(
                "SELECT r.active_ship_id FROM name_keys n JOIN character_runtime r ON r.character_id=n.owner_id
                 WHERE n.kind=2 AND n.name_key=?1 AND r.solar_system_id=?2 AND r.station_id IS NULL AND r.context_valid=1",
            )?.query_row(params![key, system], |row| row.get(0)).optional()?;
            if pilot.is_some() { return Ok(pilot); }
            let mut stations = conn.prepare_cached(
                "SELECT s.stationID,n.stationName FROM static_npcStations s JOIN static_cache_2209987 n USING(stationID)
                 WHERE s.solarSystemID=?1 ORDER BY s.stationID",
            )?;
            let names = stations.query_map([system], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))?;
            for name in names {
                let (id, label) = name?;
                if name_key(&label) == key { return Ok(Some(id)); }
            }
            let mut bodies = conn.prepare_cached(
                "SELECT c.celestialID,c.groupID,coalesce(c.celestialIndex,0),coalesce(c.orbitIndex,0),
                        s.solarSystemName,d.solarSystemName
                 FROM static_celestials c JOIN static_cache_1400011 s USING(solarSystemID)
                 LEFT JOIN static_cache_1400011 d ON c.groupID=10 AND d.solarSystemID=c.celestialNameID
                 WHERE c.solarSystemID=?1 ORDER BY c.celestialID",
            )?;
            let mut rows = bodies.query([system])?;
            while let Some(row) = rows.next()? {
                let (id, group, index, orbit, name, destination): (i64, u32, u32, u32, String, Option<String>) = (
                    row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?,
                );
                let roman = || roman_index(index);
                let label = match group {
                    6 => format!("{name} - Star"),
                    7 => format!("{name} {}", roman()),
                    8 => format!("{name} {} - Moon {orbit}", roman()),
                    9 => format!("{name} {} - Asteroid Belt {orbit}", roman()),
                    10 => {
                        let Some(destination) = destination else { continue };
                        if name_key(&destination) == key { return Ok(Some(id)); }
                        format!("Stargate ({destination})")
                    }
                    _ => continue,
                };
                if name_key(&label) == key { return Ok(Some(id)); }
            }
            Ok(None)
        })
    }
}

fn roman_index(mut n: u32) -> String {
    if !(1..=3999).contains(&n) { return n.to_string(); }
    let mut roman = String::new();
    for (value, label) in [(1000,"M"),(900,"CM"),(500,"D"),(400,"CD"),(100,"C"),(90,"XC"),(50,"L"),(40,"XL"),(10,"X"),(9,"IX"),(5,"V"),(4,"IV"),(1,"I")] {
        while n >= value { roman.push_str(label); n -= value; }
    }
    roman
}

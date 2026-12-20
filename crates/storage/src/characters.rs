//! Transactional character creation; calls block on the bounded authority writer.
//! Validation of appearance semantics and canonical hashing belongs to the server.
use super::{Error, Result, Storage, id, static_import};
use crucysian_domain::character_names::character_name_policy_error;
use crucysian_domain::skills::StarterSkillManifest;
use rusqlite::{
    Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params, types::ValueRef,
};
use std::sync::Arc;

// Allocation ranges live in `crucysian_domain::ids`.
const CHARACTER_START: i64 = crucysian_domain::ids::PLAYER_CHARACTERS.start;
const CHARACTER_END: i64 = crucysian_domain::ids::PLAYER_CHARACTERS.end;
const ITEM_START: i64 = crucysian_domain::ids::ITEMS.start;
const ITEM_END: i64 = crucysian_domain::ids::ITEMS.end;
const MAX_BLOB: usize = 1024 * 1024;
const MAX_STATIC_COLLISIONS: usize = 32;

/// All IDs are explicit validated authority inputs, not client-supplied defaults.
/// The digest must be computed from the server's canonical validated request.
pub struct CreateCharacterCommand {
    pub account_id: u64,
    pub name: String,
    pub bloodline_id: u64,
    pub race_id: u64,
    pub gender_id: u8,
    pub ancestry_id: u64,
    pub school_id: u64,
    pub corporation_id: u64,
    pub station_id: u64,
    pub solar_system_id: u64,
    pub constellation_id: u64,
    pub region_id: u64,
    pub ship_type_id: u64,
    pub appearance_v1: Vec<u8>,
    pub portrait_v1: Vec<u8>,
    pub request_sha256: [u8; 32],
    pub created_filetime: u64,
    pub catalog_generation: u64,
    pub catalog_manifest_sha256: [u8; 32],
    pub policy_version: u64,
    pub starter_skills: Arc<StarterSkillManifest>,
}
/// A created pilot's choices and appearance, to create another like them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreationTemplate {
    pub bloodline_id: u64,
    pub ancestry_id: u64,
    pub school_id: u64,
    pub gender_id: u8,
    pub appearance_v1: Vec<u8>,
    pub portrait_v1: Vec<u8>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreatedCharacter {
    pub character_id: u64,
    pub ship_item_id: u64,
    pub replayed: bool,
}

/// Consistent account-owned stored facts, not a selected or playable session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharacterStateSnapshot {
    pub character_id: u64,
    pub account_id: u64,
    pub name: String,
    pub delete_prepare_time: Option<u64>,
    pub bloodline_id: u64,
    pub race_id: u64,
    pub gender_id: u8,
    pub ancestry_id: u64,
    pub school_id: u64,
    pub corporation_id: u64,
    /// The station the pilot is docked in, or `None` in space (like the client
    /// session's `stationid`). The ship is then located in `solar_system_id`.
    pub station_id: Option<u64>,
    pub solar_system_id: u64,
    pub constellation_id: u64,
    pub region_id: u64,
    pub ship_type_id: u64,
    pub ship_item_id: u64,
    pub ship_owner_id: u64,
    pub ship_location_id: u64,
    pub ship_quantity: u64,
    pub created_filetime: u64,
    pub catalog_generation: u64,
    pub catalog_manifest_sha256: [u8; 32],
    pub policy_version: u64,
    pub wallet_id: u64,
    pub wallet_balance: i64,
    pub wallet_allows_negative: bool,
    pub context_revision: u64,
    pub data_revision: u64,
}

impl CharacterStateSnapshot {
    /// The station a station-only action acts in; `NotDocked` while in space.
    pub fn docked_station(&self) -> Result<u64> {
        self.station_id.ok_or(Error::NotDocked)
    }
    pub fn is_docked(&self) -> bool {
        self.station_id.is_some()
    }
    /// `location` is the hangar of the station the pilot is docked in (never in space).
    pub fn is_docked_hangar(&self, location: i64) -> bool {
        self.station_id
            .is_some_and(|station| i64::try_from(station) == Ok(location))
    }
    /// The active ship is in space in this solar system (its location is the system).
    pub fn is_in_space(&self) -> bool {
        self.station_id.is_none() && self.ship_location_id == self.solar_system_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharacterIdentitySnapshot {
    pub character_id: u64,
    pub account_id: u64,
    pub bloodline_id: u64,
    pub gender_id: u8,
    pub catalog_generation: u64,
    pub catalog_manifest_sha256: [u8; 32],
}

/// Opaque, bounded server-owned encodings; this does not decode client objects.
pub struct CharacterCustomizationSnapshot {
    pub format_version: u32,
    pub appearance_v1: Vec<u8>,
    pub portrait_v1: Vec<u8>,
}

/// Upgrade under the authority's checked-backup and immediate transaction.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    let overlap: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM characters c JOIN items i ON i.id=c.id)")?.query_row([],
        |r| r.get(0),
    )?;
    if overlap {
        return Err(Error::Conflict(
            "legacy character and item IDs collide; checked backup preserved",
        ));
    }
    tx.execute_batch(r#"
        CREATE TABLE world_ids(id INTEGER PRIMARY KEY CHECK(id>0), kind TEXT NOT NULL CHECK(kind IN ('character','item','other_owner')));
        INSERT INTO world_ids SELECT id,'character' FROM characters;
        INSERT INTO world_ids SELECT id,'item' FROM items;
        CREATE TABLE world_id_sequences(namespace TEXT PRIMARY KEY CHECK(namespace IN ('character','item')), next_id INTEGER NOT NULL CHECK(next_id>0));
        INSERT INTO world_id_sequences VALUES('character',90000000),('item',1000000000000);
        CREATE TRIGGER prohibit_world_id_reuse BEFORE INSERT ON world_ids WHEN EXISTS(SELECT 1 FROM world_ids WHERE id=NEW.id) BEGIN SELECT RAISE(ABORT,'world ID already reserved'); END;
        CREATE TRIGGER reserve_character_world_id BEFORE INSERT ON characters BEGIN SELECT CASE WHEN EXISTS(SELECT 1 FROM world_ids WHERE id=NEW.id) THEN RAISE(ABORT,'world ID already reserved') END; INSERT INTO world_ids(id,kind) VALUES(NEW.id,'character'); END;
        CREATE TRIGGER reserve_item_world_id BEFORE INSERT ON items BEGIN SELECT CASE WHEN EXISTS(SELECT 1 FROM world_ids WHERE id=NEW.id) THEN RAISE(ABORT,'world ID already reserved') END; INSERT INTO world_ids(id,kind) VALUES(NEW.id,'item'); END;
        CREATE TRIGGER prohibit_world_id_delete BEFORE DELETE ON world_ids BEGIN SELECT RAISE(ABORT,'world ID reservations cannot be deleted'); END;
        CREATE TRIGGER prohibit_world_id_update BEFORE UPDATE ON world_ids BEGIN SELECT RAISE(ABORT,'world ID reservations are immutable'); END;
        CREATE TABLE character_profiles (
            character_id INTEGER PRIMARY KEY REFERENCES characters(id),
            bloodline_id INTEGER NOT NULL CHECK(bloodline_id>0), race_id INTEGER NOT NULL CHECK(race_id>0),
            gender_id INTEGER NOT NULL CHECK(gender_id IN (0,1)), ancestry_id INTEGER NOT NULL CHECK(ancestry_id>0),
            school_id INTEGER NOT NULL CHECK(school_id>0), corporation_id INTEGER NOT NULL CHECK(corporation_id>0),
            station_id INTEGER NOT NULL CHECK(station_id>0), solar_system_id INTEGER NOT NULL CHECK(solar_system_id>0),
            constellation_id INTEGER NOT NULL CHECK(constellation_id>0), region_id INTEGER NOT NULL CHECK(region_id>0),
            ship_type_id INTEGER NOT NULL CHECK(ship_type_id>0), ship_item_id INTEGER NOT NULL UNIQUE REFERENCES items(id),
            created_filetime INTEGER NOT NULL CHECK(created_filetime>0), catalog_generation INTEGER NOT NULL CHECK(catalog_generation>0),
            catalog_manifest_sha256 BLOB NOT NULL CHECK(length(catalog_manifest_sha256)=32),
            policy_version INTEGER NOT NULL CHECK(policy_version>0)
        );
        CREATE TABLE character_customization (
            character_id INTEGER PRIMARY KEY REFERENCES characters(id), format_version INTEGER NOT NULL CHECK(format_version=1),
            appearance BLOB NOT NULL CHECK(length(appearance) BETWEEN 1 AND 1048576),
            portrait BLOB NOT NULL CHECK(length(portrait) BETWEEN 1 AND 1048576), paperdoll_state INTEGER
      CHECK(paperdoll_state IS NULL OR (typeof(paperdoll_state)='integer' AND paperdoll_state BETWEEN 0 AND 4))
        );
        CREATE TABLE character_wallets (
            character_id INTEGER PRIMARY KEY REFERENCES characters(id),
            wallet_id INTEGER NOT NULL UNIQUE REFERENCES wallets(id), CHECK(character_id=wallet_id)
        );
        CREATE TABLE character_creation_receipts (
            account_id INTEGER NOT NULL REFERENCES accounts(id), name TEXT NOT NULL COLLATE NOCASE,
            request_sha256 BLOB NOT NULL CHECK(length(request_sha256)=32),
            character_id INTEGER NOT NULL UNIQUE REFERENCES characters(id),
            ship_item_id INTEGER NOT NULL UNIQUE REFERENCES items(id), PRIMARY KEY(account_id,name)
        );
    "#)?;
    let any: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM world_ids)")?.query_row([], |row| {
        row.get(0)
    })?;
    let check = StaticIdCheck::load(tx)?;
    if any && check.conflicts_existing(tx)? {
        return Err(Error::Conflict(
            "legacy world ID collides with static data; checked backup preserved",
        ));
    }
    check.install_guard(tx)?;
    for (namespace, floor, end, wallet) in [
        ("character", CHARACTER_START, CHARACTER_END, true),
        ("item", ITEM_START, ITEM_END, false),
    ] {
        let next = find_available(tx, &check, floor, end, wallet)?;
        tx.prepare_cached("UPDATE world_id_sequences SET next_id=?1 WHERE namespace=?2")?.execute(params![next, namespace],
        )?;
    }
    Ok(())
}

/// Writer-local range cache, tied to the current publication identity.
/// Exact source-table lookup is needed only when a candidate overlaps a range.
pub(super) struct StaticIdCheck {
    ranges: Arc<[(String, String, i64, i64)]>,
}
type StaticRanges = Arc<[(String, String, i64, i64)]>;
thread_local! {
    /// The ranges this thread last loaded, with the publication they belong to. Every
    /// item a pilot creates (a stack split, a grant, a contract) checks its new ID
    /// against them; re-reading and rebuilding the list per transaction cost 0.2 ms,
    /// 1.1 ms on the first one. Static data changes only with a new publication.
    static STATIC_RANGES: std::cell::RefCell<Option<(i64, String, StaticRanges)>> =
        const { std::cell::RefCell::new(None) };
}
impl StaticIdCheck {
    pub(super) fn load(conn: &Connection) -> Result<Self> {
        let generation: i64 = conn.prepare_cached("SELECT generation FROM static_generation WHERE singleton=1")?.query_row([],
            |r| r.get(0),
        )?;
        let manifest: Option<String> = conn.prepare_cached("SELECT manifest_sha256 FROM static_publication WHERE singleton=1 AND generation=?1")?.query_row([generation], |r| r.get(0)).optional()?;
        let has_publication = manifest.is_some();
        let key = manifest.unwrap_or_default();
        if let Some(ranges) = STATIC_RANGES.with(|kept| {
            kept.borrow()
                .as_ref()
                .filter(|(kept_generation, kept_key, _)| *kept_generation == generation && *kept_key == key)
                .map(|(_, _, ranges)| Arc::clone(ranges))
        }) {
            return Ok(Self { ranges });
        }
        let loaded = Self::load_ranges(conn, generation, &key, has_publication)?;
        STATIC_RANGES.with(|kept| {
            *kept.borrow_mut() = Some((generation, key, Arc::clone(&loaded.ranges)));
        });
        Ok(loaded)
    }
    fn load_ranges(conn: &Connection, generation: i64, key: &str, has_publication: bool) -> Result<Self> {
        let key = key.to_owned();
        conn.execute_batch("CREATE TEMP TABLE IF NOT EXISTS world_static_cache_meta(generation INTEGER NOT NULL, manifest TEXT NOT NULL);
          CREATE TEMP TABLE IF NOT EXISTS world_static_ranges(table_name TEXT NOT NULL, column_name TEXT NOT NULL, lo INTEGER NOT NULL, hi INTEGER NOT NULL, PRIMARY KEY(table_name,column_name));")?;
        let old: Option<(i64, String)> = conn
            .prepare_cached("SELECT generation,manifest FROM temp.world_static_cache_meta")?.query_row([],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if old == Some((generation, key.clone())) {
            return Self::cached(conn);
        }
        let mut statement = conn.prepare_cached("SELECT source_name,table_name FROM static_table_registry ORDER BY source_name")?;
        let mut rows = statement.query([])?;
        let mut ranges = Vec::new();
        let mut tables = 0usize;
        while let Some(row) = rows.next()? {
            tables += 1;
            if tables > 4096 {
                return Err(Error::Integrity("too many static tables".into()));
            }
            let source: String = row.get(0)?;
            let table: String = row.get(1)?;
            if !static_import::valid_table(&source) || table != format!("static_{source}") {
                return Err(Error::Integrity("invalid static registry".into()));
            }
            let kind: Option<String> = conn
                .prepare_cached("SELECT type FROM pragma_table_list WHERE schema='main' AND name=?1")?.query_row([&table],
                    |r| r.get(0),
                )
                .optional()?;
            if kind.as_deref() != Some("table") {
                return Err(Error::Integrity("invalid static table".into()));
            }
            let mut columns = conn.prepare_cached("SELECT name FROM pragma_table_info(?1)")?;
            let mut names = columns.query([&table])?;
            let mut count = 0usize;
            while let Some(col) = names.next()? {
                count += 1;
                if count > 256 {
                    return Err(Error::Integrity("too many static columns".into()));
                }
                let name: String = col.get(0)?;
                if is_world_reference(&name) {
                    let qcol = static_import::quote(&name)?;
                    let qtable = static_import::quote(&table)?;
                    let sql = format!(
                        "SELECT min({qcol}),max({qcol}),count(*) FILTER (WHERE {qcol} IS NOT NULL AND typeof({qcol})<>'integer') FROM {qtable}"
                    );
                    let (lo, hi, invalid): (Option<i64>, Option<i64>, i64) =
                        conn.query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                    if invalid != 0 {
                        return Err(Error::Integrity(
                            "invalid static world-reference type".into(),
                        ));
                    }
                    match (lo, hi) {
                        (Some(lo), Some(hi)) if lo <= hi => {
                            if ranges.len() >= 4096 {
                                return Err(Error::Integrity(
                                    "too many static world-reference columns".into(),
                                ));
                            }
                            ranges.push((table.clone(), name, lo, hi))
                        }
                        (None, None) => {}
                        _ => {
                            return Err(Error::Integrity(
                                "invalid static world-reference range".into(),
                            ));
                        }
                    }
                }
            }
        }
        if has_publication != (tables > 0) {
            return Err(Error::Integrity(
                "static publication registry mismatch".into(),
            ));
        }
        drop(rows);
        drop(statement);
        conn.prepare_cached("DELETE FROM temp.world_static_ranges")?.execute([])?;
        conn.prepare_cached("DELETE FROM temp.world_static_cache_meta")?.execute([])?;
        for (table, name, lo, hi) in &ranges {
            conn.prepare_cached("INSERT INTO temp.world_static_ranges VALUES(?1,?2,?3,?4)")?.execute(params![table, name, lo, hi],
            )?;
        }
        conn.prepare_cached("INSERT INTO temp.world_static_cache_meta VALUES(?1,?2)")?.execute(params![generation, key],
        )?;
        Ok(Self { ranges: ranges.into() })
    }
    fn cached(conn: &Connection) -> Result<Self> {
        let mut stmt =
            conn.prepare_cached("SELECT table_name,column_name,lo,hi FROM temp.world_static_ranges")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        Ok(Self {
            ranges: rows.collect::<std::result::Result<Vec<_>, _>>()?.into(),
        })
    }
    fn conflicts(&self, conn: &Connection, value: i64) -> Result<bool> {
        for (table, column, lo, hi) in self.ranges.iter() {
            if value < *lo || value > *hi {
                continue;
            }
            let sql = format!(
                "SELECT EXISTS(SELECT 1 FROM {} WHERE {}=?1)",
                static_import::quote(table)?,
                static_import::quote(column)?
            );
            if conn.query_row(&sql, [value], |r| r.get(0))? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    fn conflicts_existing(&self, conn: &Connection) -> Result<bool> {
        for (table, column, lo, hi) in self.ranges.iter() {
            let overlap: bool = conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM world_ids WHERE id BETWEEN ?1 AND ?2)")?.query_row(params![lo, hi],
                |r| r.get(0),
            )?;
            if !overlap {
                continue;
            }
            let sql = format!(
                "SELECT EXISTS(SELECT 1 FROM {} t JOIN world_ids w ON t.{}=w.id)",
                static_import::quote(table)?,
                static_import::quote(column)?
            );
            if conn.query_row(&sql, [], |r| r.get(0))? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    fn install_guard(&self, conn: &Connection) -> Result<()> {
        conn.execute_batch("DROP TRIGGER IF EXISTS protect_static_world_ids")?;
        if !self.ranges.is_empty() {
            let mut sql = String::from(
                "CREATE TRIGGER protect_static_world_ids BEFORE INSERT ON world_ids BEGIN ",
            );
            for (table, column, lo, hi) in self.ranges.iter() {
                sql.push_str(&format!(
                    "SELECT CASE WHEN NEW.id BETWEEN {lo} AND {hi} THEN CASE WHEN EXISTS(SELECT 1 FROM {} WHERE {}=NEW.id) THEN RAISE(ABORT,'world ID collides with static data') END END;",
                    static_import::quote(table)?, static_import::quote(column)?));
                if sql.len() > 2 * 1024 * 1024 {
                    return Err(Error::Integrity("static ID guard exceeds limit".into()));
                }
            }
            sql.push_str(" END;");
            conn.execute_batch(&sql)?;
        }
        // Published tables are immutable until the next atomic replacement;
        // otherwise an external connection could invalidate these ranges.
        let mut stmt = conn.prepare_cached("SELECT source_name,table_name FROM static_table_registry ORDER BY source_name")?;
        let mut rows = stmt.query([])?;
        let mut index = 0usize;
        while let Some(row) = rows.next()? {
            let source: String = row.get(0)?;
            let table: String = row.get(1)?;
            if !static_import::valid_table(&source)
                || table != format!("static_{source}")
                || index >= 4096
            {
                return Err(Error::Integrity("invalid static table registry".into()));
            }
            for action in ["INSERT", "UPDATE", "DELETE"] {
                let trigger = format!("protect_static_rows_{index}_{action}");
                conn.execute_batch(&format!("DROP TRIGGER IF EXISTS {trigger}; CREATE TRIGGER {trigger} BEFORE {action} ON {} BEGIN SELECT RAISE(ABORT,'published static data is immutable'); END;",static_import::quote(&table)?))?;
            }
            index += 1;
        }
        Ok(())
    }
    pub(super) fn ensure_available(&self, conn: &Connection, value: i64) -> Result<()> {
        if self.conflicts(conn, value)? {
            return Err(Error::Conflict("world ID collides with static data"));
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "publish"))]
pub(super) fn validate_static_publication(conn: &Connection) -> Result<()> {
    let check = StaticIdCheck::load(conn)?;
    if check.conflicts_existing(conn)? {
        return Err(Error::Conflict(
            "static publication collides with existing world ID",
        ));
    }
    check.install_guard(conn)?;
    Ok(())
}

fn is_world_reference(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "itemid",
        "characterid",
        "corporationid",
        "corpid",
        "ownerid",
        "stationid",
        "solarsystemid",
        "constellationid",
        "regionid",
        "factionid",
        "allianceid",
        "locationid",
        "celestialid",
        "orbitid",
        "agentid",
        "ceoid",
        "investorid1",
        "investorid2",
        "investorid3",
        "investorid4",
        "friendid",
        "enemyid",
        "militiacorporationid",
        "worldspaceid",
        "planetid",
        "moonid",
        "asteroidbeltid",
        "spawnid",
        "actionobjectid",
        "actionstationinstanceid",
        "actionexitinstanceid",
    ];
    let key = crucysian_domain::text::name_key(name);
    NAMES.iter().any(|value| key == *value)
}

impl Storage {
    /// What this pilot was created with: their bloodline, ancestry, school, gender and
    /// stored appearance (`CreateCharacterCommand` takes the same).
    pub fn creation_template(&self, character_id: u64) -> Result<CreationTemplate> {
        let character = id(character_id)?;
        self.read(move |conn| {
            let row = conn.prepare_cached("SELECT p.bloodline_id,p.ancestry_id,p.school_id,p.gender_id,c.appearance,c.portrait FROM character_profiles p JOIN character_customization c ON c.character_id=p.character_id WHERE p.character_id=?1")?
                .query_row([character], |r| {
                    Ok(CreationTemplate {
                        bloodline_id: r.get::<_, i64>(0)? as u64,
                        ancestry_id: r.get::<_, i64>(1)? as u64,
                        school_id: r.get::<_, i64>(2)? as u64,
                        gender_id: r.get(3)?,
                        appearance_v1: r.get(4)?,
                        portrait_v1: r.get(5)?,
                    })
                })
                .optional()?;
            row.ok_or(Error::NotFound)
        })
    }
    /// Build the writer connection's static-ID ranges at startup. They are cached per
    /// connection, so otherwise the first allocation a player makes pays for the scan
    /// of every static table (about 90 ms) on the shared writer.
    pub fn warm_static_ids(&self) -> Result<()> {
        self.call(|conn| StaticIdCheck::load(conn).map(|_| ()))
    }
    /// Atomic, idempotent creation. The same account/name and canonical digest
    /// returns the original IDs, including after restart or publication changes.
    pub fn create_character_transaction(
        &self,
        command: CreateCharacterCommand,
    ) -> Result<CreatedCharacter> {
        command.validate()?;
        self.call(move |conn| create(conn, command))
    }

    /// Read an account-owned identity, current docked runtime, ship and wallet
    /// in one transaction. The immutable profile retains the creation origin.
    pub fn character_state_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
    ) -> Result<CharacterStateSnapshot> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.read(move |conn| profile_snapshot(conn, account, character))
    }

    /// Identity only; does not require a current ship or runtime context.
    pub fn character_identity_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
    ) -> Result<CharacterIdentitySnapshot> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.read(move |conn| {
            let tx = conn.transaction()?;
            owned_character(&tx, account, character)?;
            let result = {
                let mut stmt = tx.prepare_cached("SELECT bloodline_id,gender_id,catalog_generation,catalog_manifest_sha256 FROM character_profiles WHERE character_id=?1")?;
                let mut rows = stmt.query([character])?;
                let row = rows.next()?.ok_or(Error::IncompleteCharacterProfile)?;
                let bloodline_id = positive_field(row,0)?;
                let gender = integer_field(row,1)?;
                if !(0..=1).contains(&gender) { return Err(Error::Integrity("invalid character gender".into())); }
                let catalog_generation = positive_field(row,2)?;
                let catalog_manifest_sha256 = match row.get_ref(3)? {
                    ValueRef::Blob(bytes) if bytes.len()==32 => bytes.try_into().expect("validated length"),
                    _ => return Err(Error::Integrity("invalid profile manifest digest".into())),
                };
                CharacterIdentitySnapshot { character_id: character as u64, account_id: account as u64, bloodline_id, gender_id: gender as u8, catalog_generation, catalog_manifest_sha256 }
            };
            tx.commit()?;
            Ok(result)
        })
    }

    /// Read only the owned character's bounded inert customization encodings.
    pub fn character_customization(
        &self,
        account_id: u64,
        character_id: u64,
    ) -> Result<CharacterCustomizationSnapshot> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.read(move |conn| customization_snapshot(conn, account, character))
    }
}

pub(super) struct OwnedCharacter {
    name: String,
    pub(super) delete_prepare_time: Option<u64>,
}

pub(super) fn owned_character(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
) -> Result<OwnedCharacter> {
    let mut stmt = tx
        .prepare_cached("SELECT name,delete_prepare_time FROM characters WHERE id=?1 AND account_id=?2")?;
    let mut rows = stmt.query(params![character, account])?;
    let row = rows.next()?.ok_or(Error::NotFound)?;
    owned_from_row(row, 0)
}

fn owned_from_row(row: &Row<'_>, start: usize) -> Result<OwnedCharacter> {
    let name = match row.get_ref(start)? {
        ValueRef::Text(bytes)
            if !bytes.is_empty() && bytes.len() <= 1024 && !bytes.contains(&0) =>
        {
            std::str::from_utf8(bytes)
                .map_err(|_| Error::Integrity("invalid character name".into()))?
                .to_owned()
        }
        _ => return Err(Error::Integrity("invalid character name".into())),
    };
    let delete_prepare_time = match row.get_ref(start + 1)? {
        ValueRef::Null => None,
        ValueRef::Integer(value) if value >= 0 => Some(value as u64),
        _ => return Err(Error::Integrity("invalid deletion timestamp".into())),
    };
    Ok(OwnedCharacter {
        name,
        delete_prepare_time,
    })
}

fn integer_field(row: &Row<'_>, index: usize) -> Result<i64> {
    match row.get_ref(index)? {
        ValueRef::Integer(value) => Ok(value),
        _ => Err(Error::Integrity(
            "missing or invalid character profile field".into(),
        )),
    }
}
fn positive_field(row: &Row<'_>, index: usize) -> Result<u64> {
    let value = integer_field(row, index)?;
    if value <= 0 {
        return Err(Error::Integrity(
            "invalid character profile ID or timestamp".into(),
        ));
    }
    Ok(value as u64)
}
fn kind_field(row: &Row<'_>, index: usize, expected: &[u8]) -> Result<()> {
    if !matches!(row.get_ref(index)?, ValueRef::Text(value) if value == expected) {
        return Err(Error::Integrity(
            "invalid character world ID reservation".into(),
        ));
    }
    Ok(())
}

fn profile_snapshot(
    conn: &mut Connection,
    account: i64,
    character: i64,
) -> Result<CharacterStateSnapshot> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let snapshot = snapshot_in_transaction(&tx, account, character)?;
    tx.commit()?;
    Ok(snapshot)
}

pub(super) fn snapshot_in_transaction(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
) -> Result<CharacterStateSnapshot> {
    current_snapshot_in_transaction(tx, account, character, false)
}

/// Character selection still reads details while a deletion deadline is active.
/// This permits only that explicit reason for an invalidated playable context;
/// all current ship, wallet, identity and runtime integrity checks still apply.
pub(super) fn detail_snapshot_in_transaction(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
) -> Result<CharacterStateSnapshot> {
    current_snapshot_in_transaction(tx, account, character, true)
}

/// The runtime row a cached profile is checked against. Every table the profile
/// joins either bumps `context_revision` or `data_revision` when it changes (by
/// trigger) or is immutable (character_profiles, world_ids); station, ship and
/// validity are compared too, so a cached profile is exactly what a read returns.
type ProfileCheck = (i64, i64, i64, Option<i64>, i64);
struct CachedProfile {
    database: String,
    account: i64,
    allow_pending_deletion: bool,
    check: ProfileCheck,
    snapshot: CharacterStateSnapshot,
}
/// Profiles a thread keeps before starting over.
const PROFILE_CACHE_PILOTS: usize = 4096;
thread_local! {
    /// Each publication reservation (about 22 per login, on the one writer) and most
    /// transactions read the pilot's 45-column profile join; unchanged, it is reused.
    static PROFILES: std::cell::RefCell<std::collections::HashMap<i64, CachedProfile>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}
fn current_snapshot_in_transaction(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    allow_pending_deletion: bool,
) -> Result<CharacterStateSnapshot> {
    let check: Option<ProfileCheck> = tx
        .prepare_cached("SELECT context_revision,data_revision,context_valid,station_id,active_ship_id FROM character_runtime WHERE character_id=?1")?
        .query_row([character], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .optional()?;
    let database = tx.path().unwrap_or_default();
    if let Some(check) = check
        && let Some(found) = PROFILES.with(|cache| {
            cache
                .borrow()
                .get(&character)
                .filter(|kept| {
                    kept.check == check
                        && kept.account == account
                        && kept.allow_pending_deletion == allow_pending_deletion
                        && kept.database == database
                })
                .map(|kept| kept.snapshot.clone())
        })
    {
        return Ok(found);
    }
    let snapshot = read_snapshot_in_transaction(tx, account, character, allow_pending_deletion)?;
    // While a transaction is open, only a profile read before any write
    // may be kept. A rollback could otherwise let its revisions be reused by
    // the next committed change. (Using a kept profile inside a write transaction
    // is safe: committed revisions only grow, so a kept one never matches a newer
    // uncommitted state.)
    let unwritten = matches!(
        tx.transaction_state(Some("main"))?,
        rusqlite::TransactionState::None | rusqlite::TransactionState::Read
    );
    if let Some(check) = check
        && unwritten
    {
        cache_profile(database, account, character, allow_pending_deletion, check, &snapshot);
    }
    Ok(snapshot)
}
// Travel already loaded and validated this full profile in the writer's
// transaction. Publish it to the same thread's read cache only AFTER a
// successful commit. The next lookup still has to match every revision,
// the station, the active ship and the owning account in this database.
pub(super) fn remember_arrival(conn: &Connection, profile: &CharacterStateSnapshot) {
    // All fields below came from a validated, playable SQLite snapshot.
    let check = (
        profile.context_revision as i64,
        profile.data_revision as i64,
        1,
        profile.station_id.map(|s| s as i64),
        profile.ship_item_id as i64,
    );
    cache_profile(
        conn.path().unwrap_or_default(),
        profile.account_id as i64,
        profile.character_id as i64,
        false,
        check,
        profile,
    );
}
fn cache_profile(
    database: &str,
    account: i64,
    character: i64,
    allow_pending_deletion: bool,
    check: ProfileCheck,
    snapshot: &CharacterStateSnapshot,
) {
    let database = database.to_owned();
    PROFILES.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= PROFILE_CACHE_PILOTS && !cache.contains_key(&character) {
            cache.clear();
        }
        cache.insert(
            character,
            CachedProfile {
                database,
                account,
                allow_pending_deletion,
                check,
                snapshot: snapshot.clone(),
            },
        );
    });
}
fn read_snapshot_in_transaction(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    allow_pending_deletion: bool,
) -> Result<CharacterStateSnapshot> {
    let snapshot = {
        let mut stmt = tx.prepare_cached(r#"SELECT p.bloodline_id,p.race_id,p.gender_id,p.ancestry_id,p.school_id,m.corporation_id,
            rt.station_id,rt.solar_system_id,rt.constellation_id,rt.region_id,i.type_id,rt.active_ship_id,
            p.created_filetime,p.catalog_generation,p.catalog_manifest_sha256,p.policy_version,
            i.id,i.type_id,i.owner_id,i.location_id,i.quantity,cw.wallet_id,w.id,w.balance,w.allow_negative,
            wc.kind,wi.kind,EXISTS(SELECT 1 FROM character_customization u WHERE u.character_id=p.character_id),
            rt.context_revision,rt.data_revision,rt.context_valid,
            m.corporation_id,m.start_filetime,m.title,m.role_masks,a.alliance_id,ap.short_name,
            a.alliance_member_start_filetime,a.war_faction_id,a.policy_version,
            c.name,c.delete_prepare_time,p.character_id,rt.character_id,m.character_id,a.corporation_id
            FROM characters c
            LEFT JOIN character_profiles p ON p.character_id=c.id
            LEFT JOIN current_corporation_memberships m ON m.character_id=c.id
            LEFT JOIN corporation_affiliations a ON a.corporation_id=m.corporation_id
            LEFT JOIN alliance_profiles ap ON ap.alliance_id=a.alliance_id
            LEFT JOIN character_runtime rt ON rt.character_id=c.id
            LEFT JOIN items i ON i.id=rt.active_ship_id
            LEFT JOIN character_wallets cw ON cw.character_id=p.character_id
            LEFT JOIN wallets w ON w.id=cw.wallet_id
            LEFT JOIN world_ids wc ON wc.id=p.character_id
            LEFT JOIN world_ids wi ON wi.id=rt.active_ship_id
            WHERE c.id=?1 AND c.account_id=?2"#)?;
        let mut rows = stmt.query(params![character, account])?;
        let row = rows.next()?.ok_or(Error::NotFound)?;
        let owned = owned_from_row(row, 40)?;
        // Preserve missing membership/affiliation and missing profile/runtime
        // distinctions before decoding nullable joined fields. Membership still
        // receives its full validation, including fields absent from the result.
        if matches!(row.get_ref(44)?, ValueRef::Null)
            || matches!(row.get_ref(45)?, ValueRef::Null)
        {
            return Err(Error::IncompleteCharacterProfile);
        }
        let membership = super::character_services::membership_from_row(row, 31)?;
        if matches!(row.get_ref(42)?, ValueRef::Null)
            || matches!(row.get_ref(43)?, ValueRef::Null)
        {
            return Err(Error::IncompleteCharacterProfile);
        }
        let bloodline_id = positive_field(row, 0)?;
        let race_id = positive_field(row, 1)?;
        let gender = integer_field(row, 2)?;
        if !(0..=1).contains(&gender) {
            return Err(Error::Integrity("invalid character gender".into()));
        }
        let ancestry_id = positive_field(row, 3)?;
        let school_id = positive_field(row, 4)?;
        let corporation_id = positive_field(row, 5)?;
        // NULL while the pilot is in space.
        let station_id = match row.get_ref(6)? {
            ValueRef::Null => None,
            _ => Some(positive_field(row, 6)?),
        };
        let solar_system_id = positive_field(row, 7)?;
        let constellation_id = positive_field(row, 8)?;
        let region_id = positive_field(row, 9)?;
        let ship_type_id = positive_field(row, 10)?;
        let ship_item_id = positive_field(row, 11)?;
        let created_filetime = positive_field(row, 12)?;
        let catalog_generation = positive_field(row, 13)?;
        let catalog_manifest_sha256: [u8; 32] = match row.get_ref(14)? {
            ValueRef::Blob(bytes) if bytes.len() == 32 => {
                bytes.try_into().expect("validated length")
            }
            _ => return Err(Error::Integrity("invalid profile manifest digest".into())),
        };
        let policy_version = positive_field(row, 15)?;
        let actual_ship_id = positive_field(row, 16)?;
        let actual_type = positive_field(row, 17)?;
        let ship_owner_id = positive_field(row, 18)?;
        let ship_location_id = positive_field(row, 19)?;
        let ship_quantity = positive_field(row, 20)?;
        let wallet_id = positive_field(row, 21)?;
        let actual_wallet_id = positive_field(row, 22)?;
        let wallet_balance = integer_field(row, 23)?;
        let allow_negative = integer_field(row, 24)?;
        kind_field(row, 25, b"character")?;
        kind_field(row, 26, b"item")?;
        let customization_exists = integer_field(row, 27)?;
        let context_revision = positive_field(row, 28)?;
        let data_revision = positive_field(row, 29)?;
        let context_valid = integer_field(row, 30)?;
        if !(0..=1).contains(&context_valid)
            || context_valid != 1
                && !(allow_pending_deletion
                    && owned.delete_prepare_time.is_some_and(|time| time > 0))
        {
            return Err(Error::IncompleteCharacterProfile);
        }
        if corporation_id != membership.corporation_id {
            return Err(Error::Integrity(
                "current corporation membership changed within snapshot".into(),
            ));
        }
        if actual_ship_id != ship_item_id
            || actual_type != ship_type_id
            || ship_owner_id != character as u64
            || ship_location_id != station_id.unwrap_or(solar_system_id)
            || ship_quantity != 1
        {
            return Err(Error::Integrity(
                "character ship does not match current context".into(),
            ));
        }
        if wallet_id != character as u64
            || actual_wallet_id != wallet_id
            || !(0..=1).contains(&allow_negative)
            || (allow_negative == 0 && wallet_balance < 0)
        {
            return Err(Error::Integrity(
                "character wallet does not match profile".into(),
            ));
        }
        if customization_exists != 1 {
            return Err(Error::Integrity("character customization missing".into()));
        }
        CharacterStateSnapshot {
            character_id: character as u64,
            account_id: account as u64,
            name: owned.name,
            delete_prepare_time: owned.delete_prepare_time,
            bloodline_id,
            race_id,
            gender_id: gender as u8,
            ancestry_id,
            school_id,
            corporation_id,
            station_id,
            solar_system_id,
            constellation_id,
            region_id,
            ship_type_id,
            ship_item_id,
            ship_owner_id,
            ship_location_id,
            ship_quantity,
            created_filetime,
            catalog_generation,
            catalog_manifest_sha256,
            policy_version,
            wallet_id,
            wallet_balance,
            wallet_allows_negative: allow_negative == 1,
            context_revision,
            data_revision,
        }
    };
    Ok(snapshot)
}

fn customization_snapshot(
    conn: &mut Connection,
    account: i64,
    character: i64,
) -> Result<CharacterCustomizationSnapshot> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let snapshot = customization_in_transaction(&tx, account, character)?;
    tx.commit()?;
    Ok(snapshot)
}

pub(super) fn customization_in_transaction(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
) -> Result<CharacterCustomizationSnapshot> {
    owned_character(tx, account, character)?;
    if !tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_profiles WHERE character_id=?1)")?.query_row([character],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(Error::IncompleteCharacterProfile);
    }
    let snapshot = {
        let mut stmt = tx.prepare_cached("SELECT format_version,appearance,portrait FROM character_customization WHERE character_id=?1")?;
        let mut rows = stmt.query([character])?;
        let row = rows
            .next()?
            .ok_or_else(|| Error::Integrity("character customization missing".into()))?;
        if integer_field(row, 0)? != 1 {
            return Err(Error::Integrity("unsupported customization format".into()));
        }
        let bounded = |index: usize, magic: &[u8]| -> Result<&[u8]> {
            match row.get_ref(index)? {
                ValueRef::Blob(bytes) if bytes.len() <= MAX_BLOB && bytes.starts_with(magic) => {
                    Ok(bytes)
                }
                _ => Err(Error::Integrity(
                    "invalid or oversized customization blob".into(),
                )),
            }
        };
        // Both borrowed values are checked before either is copied.
        let appearance = bounded(1, b"CCA1")?;
        let portrait = bounded(2, b"CCP1")?;
        CharacterCustomizationSnapshot {
            format_version: 1,
            appearance_v1: appearance.to_vec(),
            portrait_v1: portrait.to_vec(),
        }
    };
    Ok(snapshot)
}

impl CreateCharacterCommand {
    fn validate(&self) -> Result<()> {
        if character_name_policy_error(&self.name).is_some() {
            return Err(Error::Invalid("character name policy"));
        }
        for value in [
            self.account_id,
            self.bloodline_id,
            self.race_id,
            self.ancestry_id,
            self.school_id,
            self.corporation_id,
            self.station_id,
            self.solar_system_id,
            self.constellation_id,
            self.region_id,
            self.ship_type_id,
            self.created_filetime,
            self.catalog_generation,
            self.policy_version,
        ] {
            id(value)?;
        }
        if self.gender_id > 1
            || self.appearance_v1.is_empty()
            || self.appearance_v1.len() > MAX_BLOB
            || self.portrait_v1.is_empty()
            || self.portrait_v1.len() > MAX_BLOB
        {
            return Err(Error::Invalid("invalid character creation payload"));
        }
        Ok(())
    }
}

/// CCP's CSM summary (p. 3, note 4) specifies a ship and 5,000 ISK per new pilot.
/// Record that as a school payment after the zero opening balance is attested.
/// This runs inside the creation receipt transaction, never on login or retry.
pub(super) fn pay_starting_funds(
    tx: &Transaction<'_>,
    character: i64,
    school_corporation: i64,
    now: i64,
) -> Result<()> {
    use super::character_services::ISK_MINOR_UNITS_PER_UNIT;
    use super::player_corporations::{LedgerEntry, character_party, ledger_move, treasury_party};
    use crucysian_domain::ids::STARTING_FUNDS_TREASURY;
    ledger_move(
        tx,
        treasury_party(tx, STARTING_FUNDS_TREASURY, school_corporation)?,
        character_party(tx, character)?,
        LedgerEntry {
            ref_type: 11, // refCorporationPayment (01750:2371)
            amount_minor: 5_000 * i64::from(ISK_MINOR_UNITS_PER_UNIT),
            reference: None,
            reason: Some("Starting funds".to_owned()),
            actor: character,
            now,
        },
    )?;
    Ok(())
}

fn create(conn: &mut Connection, command: CreateCharacterCommand) -> Result<CreatedCharacter> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let account = id(command.account_id)?;
    if command.starter_skills.rules().generation() != command.catalog_generation
        || command.starter_skills.rules().manifest_sha256() != &command.catalog_manifest_sha256
    {
        return Err(Error::Invalid(
            "starter skills do not match creation publication",
        ));
    }
    if !tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=?1)")?.query_row([account],
        |r| r.get(0),
    )? {
        return Err(Error::NotFound);
    }
    let prior: Option<(Vec<u8>,i64,i64)> = tx.prepare_cached("SELECT request_sha256,character_id,ship_item_id FROM character_creation_receipts WHERE account_id=?1 AND name=?2 COLLATE NOCASE")?.query_row(params![account,command.name], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional()?;
    if let Some((hash, character, ship)) = prior {
        if hash != command.request_sha256 {
            return Err(Error::Conflict("character creation retry differs"));
        }
        let starter: Option<Vec<u8>> = tx
            .prepare_cached("SELECT starter_sha256 FROM character_skill_state WHERE character_id=?1")?.query_row([character],
                |r| r.get(0),
            )
            .optional()?;
        if starter.as_deref() != Some(command.starter_skills.identity().as_slice()) {
            return Err(Error::Conflict("character starter policy retry differs"));
        }
        return Ok(CreatedCharacter {
            character_id: character as u64,
            ship_item_id: ship as u64,
            replayed: true,
        });
    }
    if tx.prepare_cached("SELECT count(*) FROM characters c WHERE account_id=?1
         AND NOT EXISTS(SELECT 1 FROM character_terminations t WHERE t.character_id=c.id)")?.query_row([account],
        |r| r.get::<_, i64>(0),
    )? >= 3
    {
        return Err(Error::Conflict("character slot limit"));
    }
    if super::name_keys::owner(&tx, super::name_keys::NameKind::Character, &command.name)?.is_some() {
        return Err(Error::Conflict("character name already exists"));
    }
    let publication: Option<(i64, String)> = tx
        .prepare_cached("SELECT generation,manifest_sha256 FROM static_publication WHERE singleton=1")?.query_row([],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let expected_hash = command
        .catalog_manifest_sha256
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if publication != Some((id(command.catalog_generation)?, expected_hash)) {
        return Err(Error::Conflict("character catalog publication changed"));
    }
    let static_ids = StaticIdCheck::load(&tx)?;
    let character = allocate(
        &tx,
        &static_ids,
        "character",
        CHARACTER_START,
        CHARACTER_END,
        true,
    )?;
    let ship = allocate(&tx, &static_ids, "item", ITEM_START, ITEM_END, false)?;
    tx.prepare_cached("INSERT INTO characters(id,account_id,name) VALUES(?1,?2,?3)")?.execute(params![character, account, command.name],
    )?;
    if !super::name_keys::claim(&tx, super::name_keys::NameKind::Character, &command.name, character)? {
        return Err(Error::Conflict("character name already exists"));
    }
    tx.prepare_cached("INSERT INTO items(id,type_id,owner_id,location_id,quantity) VALUES(?1,?2,?3,?4,1)")?.execute(params![
            ship,
            id(command.ship_type_id)?,
            character,
            id(command.station_id)?
        ],
    )?;
    tx.prepare_cached("INSERT INTO item_metadata(item_id,flag_id,encoded_singleton) VALUES(?1,4,1)")?.execute([ship],
    )?;
    tx.prepare_cached("INSERT INTO wallets(id,balance,allow_negative) VALUES(?1,0,0)")?.execute([character],
    )?;
    tx.prepare_cached("INSERT INTO character_wallets(character_id,wallet_id) VALUES(?1,?1)")?.execute([character],
    )?;
    tx.prepare_cached("INSERT INTO character_profiles VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)")?.execute(params![
        character,id(command.bloodline_id)?,id(command.race_id)?,command.gender_id,id(command.ancestry_id)?,id(command.school_id)?,
        id(command.corporation_id)?,id(command.station_id)?,id(command.solar_system_id)?,id(command.constellation_id)?,id(command.region_id)?,
        id(command.ship_type_id)?,ship,id(command.created_filetime)?,id(command.catalog_generation)?,command.catalog_manifest_sha256.as_slice(),id(command.policy_version)?])?;
    tx.prepare_cached("INSERT INTO character_customization(character_id,format_version,appearance,portrait,paperdoll_state) VALUES(?1,1,?2,?3,0)")?.execute(params![character, command.appearance_v1, command.portrait_v1],
    )?;
    crate::skills::initialize_character_skills(
        &tx,
        character,
        &command.starter_skills,
        command.created_filetime,
        &static_ids,
    )?;
    super::character_services::initialize_character(
        &tx,
        character,
        ship,
        id(command.corporation_id)?,
        id(command.created_filetime)?,
    )?;
    pay_starting_funds(
        &tx,
        character,
        id(command.corporation_id)?,
        id(command.created_filetime)?,
    )?;
    // A host may have authorised an additional one-time payment before
    // the account had a wallet. The ordinary school payment stays intact.
    super::opening_capital::redeem(&tx, account, character, id(command.created_filetime)?)?;
    super::mail::initialize_character(&tx, character, id(command.corporation_id)?, id(command.created_filetime)?)?;
    super::contact_bookmarks::initialize_character(&tx, character, id(command.created_filetime)?)?;
    super::character_histories::initialize_character(
        &tx,
        character,
        id(command.created_filetime)?,
    )?;
    super::character_medals::initialize_character(&tx, character, id(command.created_filetime)?)?;
    super::character_sheet::initialize_notes(&tx, character)?;
    super::character_jump_clones::initialize_character(
        &tx,
        character,
        id(command.created_filetime)?,
    )?;
    super::militia::initialize_character(&tx, character, id(command.created_filetime)?)?;
    super::corporation_members::initialize_character(
        &tx,
        character,
        id(command.created_filetime)?,
    )?;
    super::character_certificates::initialize_character(
        &tx,
        character,
        id(command.created_filetime)?,
    )?;
    super::chat::initialize_character(
        &tx,
        account,
        character,
        id(command.corporation_id)?,
        id(command.created_filetime)?,
    )?;
    super::character_sheet::initialize(&tx, character, id(command.station_id)?)?;
    super::standings::initialize_character(&tx, character, id(command.created_filetime)?)?;
    super::agent_journal::initialize_character(&tx, character, id(command.created_filetime)?)?;
    super::dogma::initialize_no_fleet(&tx, character)?;
    tx.prepare_cached("INSERT INTO character_runtime VALUES(?1,?2,?3,?4,?5,?6,1,1,1)")?.execute(params![
            character,
            id(command.station_id)?,
            id(command.solar_system_id)?,
            id(command.constellation_id)?,
            id(command.region_id)?,
            ship
        ],
    )?;
    super::dogma::initialize_character(&tx, account, character, ship)?;
    if let Some(modules) = super::fitting::rookie_fit(command.ship_type_id) {
        super::fitting::initialize_rookie_fit(
            &tx, &static_ids, character, ship, modules, id(command.created_filetime)?,
        )?;
    }
    tx.prepare_cached("INSERT INTO character_creation_receipts VALUES(?1,?2,?3,?4,?5)")?.execute(params![
            account,
            command.name,
            command.request_sha256.as_slice(),
            character,
            ship
        ],
    )?;
    tx.commit()?;
    Ok(CreatedCharacter {
        character_id: character as u64,
        ship_item_id: ship as u64,
        replayed: false,
    })
}

pub(super) fn allocate_skill_item(tx: &Transaction<'_>, static_ids: &StaticIdCheck) -> Result<i64> {
    allocate(tx, static_ids, "item", ITEM_START, ITEM_END, false)
}

/// Reserve a bounded caller's item IDs with one sequence read and update. Each
/// candidate still goes through the single-item allocator's collision checks.
pub(super) fn allocate_item_batch(tx: &Transaction<'_>, static_ids: &StaticIdCheck, count: usize) -> Result<Vec<i64>> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut next: i64 = tx.prepare_cached("SELECT next_id FROM world_id_sequences WHERE namespace=?1")?
        .query_row(["item"], |row| row.get(0))?;
    if !(ITEM_START..=ITEM_END).contains(&next) {
        return Err(Error::Integrity("invalid world ID sequence".into()));
    }
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        let item = find_available(tx, static_ids, next, ITEM_END, false)?;
        items.push(item);
        next = item + 1;
    }
    tx.prepare_cached("UPDATE world_id_sequences SET next_id=?1 WHERE namespace=?2")?
        .execute(params![next, "item"])?;
    Ok(items)
}

fn allocate(
    tx: &Transaction<'_>,
    static_ids: &StaticIdCheck,
    namespace: &str,
    floor: i64,
    end: i64,
    wallet: bool,
) -> Result<i64> {
    let next: i64 = tx.prepare_cached("SELECT next_id FROM world_id_sequences WHERE namespace=?1")?.query_row([namespace],
        |r| r.get(0),
    )?;
    if next < floor || next > end {
        return Err(Error::Integrity("invalid world ID sequence".into()));
    }
    let candidate = find_available(tx, static_ids, next, end, wallet)?;
    tx.prepare_cached("UPDATE world_id_sequences SET next_id=?1 WHERE namespace=?2")?.execute(params![candidate + 1, namespace],
    )?;
    Ok(candidate)
}

fn find_available(
    tx: &Transaction<'_>,
    static_ids: &StaticIdCheck,
    mut next: i64,
    end: i64,
    wallet: bool,
) -> Result<i64> {
    for _ in 0..MAX_STATIC_COLLISIONS {
        if next >= end {
            return Err(Error::Conflict("world ID namespace exhausted"));
        }
        let occupied: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM world_ids WHERE id=?1) OR (?2 AND EXISTS(SELECT 1 FROM wallets WHERE id=?1))")?.query_row(params![next,wallet], |r| r.get(0),
        )?;
        let candidate = if occupied {
            let gap: Option<i64> = tx.prepare_cached("WITH occupied(id) AS (SELECT id FROM world_ids WHERE id>=?1 AND id<?2 UNION SELECT id FROM wallets WHERE ?3 AND id>=?1 AND id<?2), candidates(id) AS (SELECT id+1 FROM occupied WHERE id+1<?2) SELECT MIN(c.id) FROM candidates c WHERE NOT EXISTS(SELECT 1 FROM occupied o WHERE o.id=c.id)")?.query_row(params![next,end,wallet], |r| r.get(0),
            )?;
            gap.ok_or(Error::Conflict("world ID namespace exhausted"))?
        } else {
            next
        };
        if !static_ids.conflicts(tx, candidate)? {
            return Ok(candidate);
        }
        next = candidate + 1;
    }
    Err(Error::Conflict(
        "too many static ID collisions to allocate safely",
    ))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::{path::Path, sync::Arc, thread};
    use tempfile::tempdir;

    pub(crate) fn command(account_id: u64, name: &str, digest: u8) -> CreateCharacterCommand {
        CreateCharacterCommand {
            account_id,
            name: name.into(),
            bloodline_id: 1,
            race_id: 2,
            gender_id: 0,
            ancestry_id: 3,
            school_id: 4,
            corporation_id: 5,
            station_id: 6,
            solar_system_id: 7,
            constellation_id: 8,
            region_id: 9,
            ship_type_id: 10,
            appearance_v1: vec![1, 2],
            portrait_v1: vec![3, 4],
            request_sha256: [digest; 32],
            created_filetime: 1,
            catalog_generation: 1,
            catalog_manifest_sha256: [0xab; 32],
            policy_version: 1,
            starter_skills: skill_manifest(),
        }
    }
    pub(crate) fn skill_manifest() -> Arc<StarterSkillManifest> {
        skill_manifest_for_generation(1)
    }
    fn skill_manifest_for_generation(generation: u64) -> Arc<StarterSkillManifest> {
        use crucysian_domain::skills::{
            SkillGrant, SkillPrerequisite, SkillRuleSpec, SkillRules, TrainingAttributes,
        };
        let rules = Arc::new(
            SkillRules::new(
                generation,
                [0xab; 32],
                vec![
                    SkillRuleSpec {
                        type_id: 3300,
                        rank: 1.0,
                        primary_attribute: 167,
                        secondary_attribute: 168,
                        prerequisites: vec![],
                    },
                    SkillRuleSpec {
                        type_id: 3301,
                        rank: 1.0,
                        primary_attribute: 167,
                        secondary_attribute: 168,
                        prerequisites: vec![SkillPrerequisite {
                            type_id: 3300,
                            level: 1,
                        }],
                    },
                ],
            )
            .expect("valid controlled fixture rules"),
        );
        Arc::new(
            StarterSkillManifest::new(
                1,
                rules,
                vec![
                    SkillGrant {
                        type_id: 3300,
                        level: 1,
                    },
                    SkillGrant {
                        type_id: 3301,
                        level: 1,
                    },
                ],
                TrainingAttributes::new([20.0; 5]).unwrap(),
            )
            .unwrap(),
        )
    }
    pub(crate) fn fixture(path: &Path) -> Result<Storage> {
        let db = Storage::open(path, 4)?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            tx.execute_batch(
                "INSERT INTO accounts VALUES(1,'one','test'),(2,'two','test');
                CREATE TABLE static_cache_123(itemID INTEGER,characterID INTEGER);
                INSERT INTO static_cache_123 VALUES(1000000000000,90000000);
                INSERT INTO static_table_registry VALUES('cache_123','static_cache_123',1);
                UPDATE static_generation SET generation=1 WHERE singleton=1;",
            )?;
            tx.prepare_cached("INSERT INTO static_publication VALUES(1,1,?1,?1,'{}')")?.execute(["ab".repeat(32)],
            )?;
            validate_static_publication(&tx)?;
            tx.commit()?;
            Ok(())
        })?;
        Ok(db)
    }

    /// Timing, run by hand: the writer's share of creating one character.
    #[test]
    #[ignore = "timing; run by hand"]
    fn creation_transaction_time() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("timing.sqlite"))?;
        let mut times = Vec::new();
        for (index, name) in ["Timing One", "Timing Two", "Timing Three"].into_iter().enumerate() {
            let started = std::time::Instant::now();
            db.create_character_transaction(command(1 + (index % 2) as u64, name, 10 + index as u8))?;
            times.push(started.elapsed());
        }
        println!("creation transactions: {times:?}");
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn runtime_revisions_follow_owner_wallet_and_active_ship_with_raw_sql() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("runtime.sqlite");
        let db = fixture(&path)?;
        let one = db.create_character_transaction(command(1, "One Runtime", 1))?;
        let two = db.create_character_transaction(command(2, "Two Runtime", 2))?;
        let item = crate::Item {
            id: 100_000_090,
            type_id: 10,
            owner_id: one.character_id,
            location_id: 6,
            quantity: 1,
        };
        db.create_item(item.clone())?;
        let before1 = db.character_state_snapshot(1, one.character_id)?;
        let before2 = db.character_state_snapshot(2, two.character_id)?;
        let conn = Connection::open(&path)?;
        crate::character_publication::register_unfenced(&conn)?;
        conn.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA recursive_triggers=OFF;")?;
        assert!(conn.prepare_cached("INSERT OR REPLACE INTO character_runtime SELECT * FROM character_runtime WHERE character_id=?1")?.execute([one.character_id as i64]).is_err());
        conn.prepare_cached("UPDATE items SET owner_id=?1 WHERE id=?2")?.execute(params![two.character_id as i64, item.id as i64],
        )?;
        let after1 = db.character_state_snapshot(1, one.character_id)?;
        let after2 = db.character_state_snapshot(2, two.character_id)?;
        assert!(
            after1.data_revision > before1.data_revision
                && after2.data_revision > before2.data_revision
        );
        assert_eq!(after1.context_revision, before1.context_revision);
        assert_eq!(after2.context_revision, before2.context_revision);
        conn.prepare_cached("UPDATE wallets SET balance=5 WHERE id=?1")?.execute([one.character_id as i64],
        )?;
        let wallet = db.character_state_snapshot(1, one.character_id)?;
        assert!(wallet.data_revision > after1.data_revision);
        assert_eq!(wallet.context_revision, after1.context_revision);
        conn.prepare_cached("INSERT OR REPLACE INTO wallets(id,balance,allow_negative) VALUES(?1,6,0)")?.execute([one.character_id as i64],
        )?;
        let replaced_wallet = db.character_state_snapshot(1, one.character_id)?;
        assert_eq!(replaced_wallet.wallet_balance, 6);
        assert!(replaced_wallet.data_revision > wallet.data_revision);
        conn.prepare_cached("INSERT OR REPLACE INTO character_customization(character_id,format_version,appearance,portrait) VALUES(?1,1,x'01',x'02')")?.execute([one.character_id as i64])?;
        let replaced_customization = db.character_state_snapshot(1, one.character_id)?;
        assert!(replaced_customization.data_revision > replaced_wallet.data_revision);
        assert_eq!(
            replaced_customization.context_revision,
            wallet.context_revision
        );
        assert!(
            conn.prepare_cached("INSERT OR IGNORE INTO item_metadata SELECT * FROM item_metadata WHERE item_id=?1")?.execute([one.ship_item_id as i64]
            )
            .is_err()
        );
        conn.prepare_cached("UPDATE items SET location_id=7 WHERE id=?1")?.execute([one.ship_item_id as i64],
        )?;
        assert!(matches!(
            db.character_state_snapshot(1, one.character_id),
            Err(Error::IncompleteCharacterProfile)
        ));
        assert_eq!(
            db.character_identity_snapshot(1, one.character_id)?
                .bloodline_id,
            1
        );
        assert!(
            conn.prepare_cached("UPDATE character_runtime SET context_valid=1 WHERE character_id=?1")?.execute([one.character_id as i64]
            )
            .is_err()
        );
        drop(conn);
        db.shutdown()?;
        let reopened = Storage::open(&path, 4)?;
        assert!(matches!(
            reopened.character_state_snapshot(1, one.character_id),
            Err(Error::IncompleteCharacterProfile)
        ));
        reopened.shutdown()?;
        Ok(())
    }

    #[test]
    fn runtime_revision_overflow_rolls_back_mutation() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("overflow.sqlite");
        let db = fixture(&path)?;
        let one = db.create_character_transaction(command(1, "Overflow Data", 1))?;
        let two = db.create_character_transaction(command(2, "Overflow Context", 2))?;
        let conn = Connection::open(&path)?;
        crate::character_publication::register_unfenced(&conn)?;
        conn.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA recursive_triggers=OFF;")?;
        conn.prepare_cached("UPDATE character_runtime SET data_revision=9223372036854775807 WHERE character_id=?1")?.execute([one.character_id as i64],
        )?;
        assert!(
            conn.prepare_cached("UPDATE wallets SET balance=99 WHERE id=?1")?.execute([one.character_id as i64]
            )
            .is_err()
        );
        assert_eq!(db.wallet_balance(one.character_id)?, 500_000);
        conn.prepare_cached("UPDATE character_runtime SET context_revision=9223372036854775807 WHERE character_id=?1")?.execute([two.character_id as i64])?;
        assert!(
            conn.prepare_cached("UPDATE items SET location_id=7 WHERE id=?1")?.execute([two.ship_item_id as i64]
            )
            .is_err()
        );
        assert_eq!(db.item(two.ship_item_id)?.unwrap().location_id, 6);
        let state = db.character_state_snapshot(2, two.character_id)?;
        assert_eq!(state.context_revision, i64::MAX as u64);
        drop(conn);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn rowid_aliases_cannot_change_reserved_ids_even_without_foreign_keys() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("aliases.sqlite");
        let db = fixture(&path)?;
        let created = db.create_character_transaction(command(1, "Alias Pilot", 1))?;
        let conn = Connection::open(&path)?;
        crate::character_publication::register_unfenced(&conn)?;
        conn.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA recursive_triggers=OFF;")?;
        for alias in ["rowid", "_rowid_", "oid"] {
            for (table, original, replacement) in [
                ("items", created.ship_item_id, 100_099_991_u64),
                ("characters", created.character_id, 90_099_991_u64),
            ] {
                let statement = format!("UPDATE {table} SET {alias}=?1 WHERE id=?2");
                assert!(
                    conn.execute(&statement, params![replacement as i64, original as i64])
                        .is_err()
                );
            }
        }
        assert_eq!(
            db.character_state_snapshot(1, created.character_id)?
                .ship_item_id,
            created.ship_item_id
        );
        drop(conn);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn sqlite_replace_cannot_delete_another_character_or_account() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("replace.sqlite");
        let db = fixture(&path)?;
        let one = db.create_character_transaction(command(1, "First Pilot", 1))?;
        let two = db.create_character_transaction(command(2, "Second Pilot", 2))?;
        let first = db.character_state_snapshot(1, one.character_id)?;
        let second = db.character_state_snapshot(2, two.character_id)?;
        let conn = Connection::open(&path)?;
        crate::character_publication::register_unfenced(&conn)?;
        conn.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA recursive_triggers=OFF;")?;
        assert!(
            conn.prepare_cached("UPDATE OR REPLACE characters SET name='sECOND pILOT' WHERE id=?1")?.execute([one.character_id as i64]
            )
            .is_err()
        );
        assert!(conn.prepare_cached("INSERT OR REPLACE INTO characters(id,account_id,name) VALUES(90099991,1,'SECOND PILOT')")?.execute([]).is_err());
        assert!(
            conn.prepare_cached("UPDATE OR REPLACE accounts SET username='two' WHERE id=1")?.execute([]
            )
            .is_err()
        );
        assert!(
            conn.prepare_cached("INSERT OR REPLACE INTO accounts(id,username,password_hash) VALUES(3,'two','test')")?.execute([]
            )
            .is_err()
        );
        assert!(conn.prepare_cached("INSERT OR REPLACE INTO accounts(id,username,password_hash) VALUES(2,'other','test')")?.execute([]).is_err());
        for alias in ["rowid", "_rowid_", "oid"] {
            assert!(
                conn.execute(&format!("UPDATE accounts SET {alias}=9 WHERE id=1"), [])
                    .is_err()
            );
        }
        assert!(conn.prepare_cached("DELETE FROM accounts WHERE id=2")?.execute([]).is_err());
        conn.execute_batch("BEGIN")?;
        conn.prepare_cached("UPDATE characters SET name='Temporary Name' WHERE id=?1")?.execute([one.character_id as i64],
        )?;
        assert!(
            conn.prepare_cached("UPDATE OR REPLACE characters SET name='second pilot' WHERE id=?1")?.execute([one.character_id as i64]
            )
            .is_err()
        );
        conn.execute_batch("ROLLBACK")?;
        assert_eq!(db.character_state_snapshot(1, one.character_id)?, first);
        assert_eq!(db.character_state_snapshot(2, two.character_id)?, second);
        conn.prepare_cached("UPDATE accounts SET username='one-renamed',password_hash='new-hash' WHERE id=1")?.execute([],
        )?;
        let renamed: i64 = conn.prepare_cached("SELECT id FROM accounts WHERE username='one-renamed'")?.query_row([],
            |r| r.get(0),
        )?;
        assert_eq!(renamed, 1);
        drop(conn);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn pending_deletion_and_account_changes_invalidate_context() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("invalidate.sqlite");
        let db = fixture(&path)?;
        let one = db.create_character_transaction(command(1, "Delete Pilot", 1))?;
        let two = db.create_character_transaction(command(2, "Account Pilot", 2))?;
        let before = db.character_state_snapshot(1, one.character_id)?;
        let conn = Connection::open(&path)?;
        crate::character_publication::register_unfenced(&conn)?;
        conn.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA recursive_triggers=OFF;")?;
        conn.prepare_cached("UPDATE characters SET name='Renamed Pilot' WHERE id=?1")?.execute([one.character_id as i64],
        )?;
        let renamed = db.character_state_snapshot(1, one.character_id)?;
        assert!(renamed.data_revision > before.data_revision);
        assert_eq!(renamed.context_revision, before.context_revision);
        db.set_character_delete_prepare_time(1, one.character_id, Some(1))?;
        assert!(matches!(
            db.character_state_snapshot(1, one.character_id),
            Err(Error::IncompleteCharacterProfile)
        ));
        assert!(
            db.inventory_snapshot_docked(
                1,
                one.character_id,
                6,
                one.ship_item_id,
                renamed.context_revision,
                10
            )
            .is_err()
        );
        db.set_character_delete_prepare_time(1, one.character_id, None)?;
        assert!(matches!(
            db.character_state_snapshot(1, one.character_id),
            Err(Error::IncompleteCharacterProfile)
        ));
        conn.prepare_cached("UPDATE characters SET account_id=1 WHERE id=?1")?.execute([two.character_id as i64],
        )?;
        assert!(matches!(
            db.character_state_snapshot(1, two.character_id),
            Err(Error::IncompleteCharacterProfile)
        ));
        assert!(matches!(
            db.character_state_snapshot(2, two.character_id),
            Err(Error::NotFound)
        ));
        drop(conn);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn atomic_creation_retry_and_restart_preserve_all_records() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("authority.sqlite");
        let db = fixture(&path)?;
        db.create_wallet(90_000_001, false)?;
        db.create_item(crate::Item {
            id: 1_000_000_000_001,
            type_id: 33,
            owner_id: 1,
            location_id: 1,
            quantity: 1,
        })?;
        let first = db.create_character_transaction(command(1, "A Pilot", 7))?;
        assert_eq!(
            first,
            CreatedCharacter {
                character_id: 90_000_002,
                ship_item_id: 1_000_000_000_002,
                replayed: false
            }
        );
        assert_eq!(db.wallet_balance(first.character_id)?, 500_000);
        let ship = db.item(first.ship_item_id)?.unwrap();
        assert_eq!(
            (ship.owner_id, ship.location_id, ship.type_id, ship.quantity),
            (first.character_id, 6, 10, 1)
        );
        let retry = db.create_character_transaction(command(1, "A Pilot", 7))?;
        assert!(retry.replayed);
        assert_eq!(
            (retry.character_id, retry.ship_item_id),
            (first.character_id, first.ship_item_id)
        );
        assert!(matches!(
            db.create_character_transaction(command(1, "A Pilot", 8)),
            Err(Error::Conflict(_))
        ));
        assert!(matches!(
            db.create_character_transaction(command(2, "a pilot", 8)),
            Err(Error::Conflict(_))
        ));
        db.shutdown()?;
        let reopened = Storage::open(&path, 4)?;
        assert_eq!(
            reopened
                .create_character_transaction(command(1, "A Pilot", 7))?
                .character_id,
            first.character_id
        );
        assert_eq!(reopened.wallet_balance(first.character_id)?, 500_000);
        let treasury = crucysian_domain::ids::STARTING_FUNDS_TREASURY;
        assert_eq!(
            reopened.wallet_balance(treasury as u64)?,
            crate::player_corporations::TREASURY_OPENING_MINOR - 500_000
        );
        reopened.call(move |c| {
            let (entries, net, credit): (i64, i64, i64) = c.query_row(
                "SELECT count(*),sum(e.delta),sum(CASE WHEN e.wallet_id=?2 THEN e.delta ELSE 0 END)
                 FROM wallet_transfers t JOIN wallet_entries e ON t.op=e.op
                 JOIN general_wallet_journal j ON j.operation=t.op AND j.wallet_id=e.wallet_id
                 WHERE t.source=?1 AND t.destination=?2 AND j.owner_id1=5 AND j.owner_id2=?2
                   AND j.occurred_filetime=1 AND j.ref_type=11 AND j.balance_after-j.balance_before=e.delta",
                params![treasury, first.character_id as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!((entries, net, credit), (2, 0, 500_000));
            Ok(())
        })?;
        reopened.call(move |c| {
            let row: (i64,i64,i64,Vec<u8>,Vec<u8>)=c.prepare_cached("SELECT p.race_id,p.created_filetime,w.wallet_id,u.appearance,u.portrait FROM character_profiles p JOIN character_wallets w ON w.character_id=p.character_id JOIN character_customization u ON u.character_id=p.character_id WHERE p.character_id=?1")?.query_row([first.character_id as i64],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
            assert_eq!(row,(2,1,first.character_id as i64,vec![1,2],vec![3,4])); Ok(())
        })?;
        reopened.shutdown()?;
        Ok(())
    }

    #[test]
    fn late_failure_rolls_back_every_row_and_sequences() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("authority.sqlite"))?;
        db.call(|c| {c.execute_batch("CREATE TRIGGER fail_receipt BEFORE INSERT ON character_creation_receipts BEGIN SELECT RAISE(ABORT,'fixture failure'); END;")?;Ok(())})?;
        assert!(
            db.create_character_transaction(command(1, "Test Pilot", 1))
                .is_err()
        );
        db.call(|c| {
            for table in [
                "characters",
                "items",
                "wallets",
                "wallet_entries",
                "wallet_transfers",
                "general_wallet_journal",
                "wallet_history_state",
                "wallet_balance_pending",
                "character_profiles",
                "character_customization",
                "character_wallets",
                "character_creation_receipts",
                "world_ids",
            ] {
                assert_eq!(
                    c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                        .get::<_, i64>(0))?,
                    0
                );
            }
            assert_eq!(
                c.prepare_cached("SELECT next_id FROM world_id_sequences WHERE namespace='character'")?.query_row([],
                    |r| r.get::<_, i64>(0)
                )?,
                CHARACTER_START
            );
            c.execute_batch("DROP TRIGGER fail_receipt")?;
            Ok(())
        })?;
        assert_eq!(
            db.create_character_transaction(command(1, "Test Pilot", 1))?
                .character_id,
            90_000_001
        );
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn concurrent_retries_and_slot_races_are_serialized() -> Result<()> {
        let dir = tempdir()?;
        let db = Arc::new(fixture(&dir.path().join("authority.sqlite"))?);
        let joins: Vec<_> = (0..8)
            .map(|_| {
                let db = Arc::clone(&db);
                thread::spawn(move || db.create_character_transaction(command(1, "Same Pilot", 8)))
            })
            .collect();
        let results: Vec<_> = joins
            .into_iter()
            .map(|j| j.join().unwrap())
            .collect::<Result<_>>()?;
        assert!(
            results
                .iter()
                .all(|r| r.character_id == results[0].character_id)
        );
        assert_eq!(results.iter().filter(|r| !r.replayed).count(), 1);
        let joins: Vec<_> = (0..5)
            .map(|i| {
                let db = Arc::clone(&db);
                thread::spawn(move || {
                    db.create_character_transaction(command(1, &format!("Pilot {i}"), i as u8))
                })
            })
            .collect();
        assert_eq!(
            joins
                .into_iter()
                .map(|j| j.join().unwrap())
                .filter(|r| r.is_ok())
                .count(),
            2
        );
        assert_eq!(db.characters_for_selection(1)?.len(), 3);
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn stale_publication_and_invalid_payload_do_not_mutate() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("authority.sqlite"))?;
        let mut request = command(1, "First Pilot", 1);
        request.catalog_generation = 2;
        request.starter_skills = skill_manifest_for_generation(2);
        assert!(matches!(
            db.create_character_transaction(request),
            Err(Error::Conflict(_))
        ));
        let mut request = command(1, "First Pilot", 1);
        request.appearance_v1 = Vec::new();
        assert!(matches!(
            db.create_character_transaction(request),
            Err(Error::Invalid(_))
        ));
        assert!(db.characters_for_selection(1)?.is_empty());
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn owned_snapshots_preserve_real_state_and_reject_foreign_legacy_or_moved_ship() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("authority.sqlite");
        let db = fixture(&path)?;
        let mut request = command(1, "Snapshot Pilot", 21);
        request.appearance_v1 = b"CCA1appearance".to_vec();
        request.portrait_v1 = b"CCP1portrait".to_vec();
        let created = db.create_character_transaction(request)?;
        db.set_character_delete_prepare_time(1, created.character_id, Some(0))?;
        db.create_wallet(999, true)?;
        db.transfer("fund".into(), 999, created.character_id, 123)?;
        let view = db.character_state_snapshot(1, created.character_id)?;
        assert_eq!(
            (view.character_id, view.account_id, view.name.as_str()),
            (created.character_id, 1, "Snapshot Pilot")
        );
        assert_eq!(view.delete_prepare_time, Some(0));
        assert_eq!(
            (
                view.bloodline_id,
                view.race_id,
                view.gender_id,
                view.ancestry_id,
                view.school_id
            ),
            (1, 2, 0, 3, 4)
        );
        assert_eq!(
            (
                view.corporation_id,
                view.station_id,
                view.solar_system_id,
                view.constellation_id,
                view.region_id
            ),
            (5, Some(6), 7, 8, 9)
        );
        assert_eq!(
            (
                view.ship_item_id,
                view.ship_type_id,
                view.ship_owner_id,
                view.ship_location_id,
                view.ship_quantity
            ),
            (created.ship_item_id, 10, created.character_id, 6, 1)
        );
        assert_eq!(
            (
                view.wallet_id,
                view.wallet_balance,
                view.wallet_allows_negative
            ),
            (created.character_id, 500_123, false)
        );
        assert_eq!(
            (
                view.created_filetime,
                view.catalog_generation,
                view.catalog_manifest_sha256,
                view.policy_version
            ),
            (1, 1, [0xab; 32], 1)
        );
        let appearance = db.character_customization(1, created.character_id)?;
        assert_eq!(
            (
                appearance.format_version,
                appearance.appearance_v1.as_slice(),
                appearance.portrait_v1.as_slice()
            ),
            (1, b"CCA1appearance".as_slice(), b"CCP1portrait".as_slice())
        );
        assert!(matches!(
            db.character_state_snapshot(2, created.character_id),
            Err(Error::NotFound)
        ));
        assert!(matches!(
            db.character_customization(2, created.character_id),
            Err(Error::NotFound)
        ));
        assert!(matches!(
            db.character_state_snapshot(1, 12345),
            Err(Error::NotFound)
        ));
        db.create_character(77, 1, "Legacy Pilot".into())?;
        assert!(matches!(
            db.character_state_snapshot(1, 77),
            Err(Error::IncompleteCharacterProfile)
        ));
        assert!(matches!(
            db.character_customization(1, 77),
            Err(Error::IncompleteCharacterProfile)
        ));
        db.move_item(
            "ship-move".into(),
            created.ship_item_id,
            crate::Place {
                owner_id: created.character_id,
                location_id: 6,
            },
            crate::Place {
                owner_id: created.character_id,
                location_id: 7,
            },
        )?;
        assert!(matches!(
            db.character_state_snapshot(1, created.character_id),
            Err(Error::IncompleteCharacterProfile)
        ));
        db.move_item(
            "ship-return".into(),
            created.ship_item_id,
            crate::Place {
                owner_id: created.character_id,
                location_id: 7,
            },
            crate::Place {
                owner_id: created.character_id,
                location_id: 6,
            },
        )?;
        db.shutdown()?;
        let reopened = Storage::open(&path, 4)?;
        assert!(matches!(
            reopened.character_state_snapshot(1, created.character_id),
            Err(Error::IncompleteCharacterProfile)
        ));
        assert_eq!(
            reopened
                .character_customization(1, created.character_id)?
                .portrait_v1,
            b"CCP1portrait"
        );
        reopened.shutdown()?;
        Ok(())
    }

    #[test]
    fn owned_snapshots_reject_corrupt_links_and_oversized_or_invalid_blobs() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("authority.sqlite"))?;
        let mut request = command(1, "Corrupt Pilot", 4);
        request.appearance_v1 = b"CCA1ok".to_vec();
        request.portrait_v1 = b"CCP1ok".to_vec();
        let created = db.create_character_transaction(request)?;
        let character = created.character_id as i64;
        let ship = created.ship_item_id as i64;
        db.call(move |conn| {
            conn.prepare_cached("UPDATE items SET owner_id=2 WHERE id=?1")?.execute([ship])?;
            Ok(())
        })?;
        assert!(matches!(
            db.character_state_snapshot(1, created.character_id),
            Err(Error::IncompleteCharacterProfile)
        ));
        db.call(move |conn| {
            conn.prepare_cached("UPDATE items SET owner_id=?1,type_id=11 WHERE id=?2")?.execute(params![character, ship],
            )?;
            Ok(())
        })?;
        assert!(matches!(
            db.character_state_snapshot(1, created.character_id),
            Err(Error::IncompleteCharacterProfile)
        ));
        db.call(move |conn| {
            conn.prepare_cached("UPDATE items SET type_id=10 WHERE id=?1")?.execute([ship])?;
            Ok(())
        })?;
        db.call(move |conn| {
            conn.prepare_cached("DELETE FROM character_wallets WHERE character_id=?1")?.execute([character],
            )?;
            Ok(())
        })?;
        assert!(matches!(
            db.character_state_snapshot(1, created.character_id),
            Err(Error::Integrity(_))
        ));
        db.call(move |conn| {
            conn.prepare_cached("INSERT INTO character_wallets VALUES(?1,?1)")?.execute([character])?;
            conn.prepare_cached("UPDATE character_customization SET portrait=x'42414421' WHERE character_id=?1")?.execute([character],
            )?;
            Ok(())
        })?;
        assert!(matches!(
            db.character_customization(1, created.character_id),
            Err(Error::Integrity(_))
        ));
        db.call(move |conn| {
            conn.execute_batch("PRAGMA ignore_check_constraints=ON")?;
            conn.prepare_cached("UPDATE character_customization SET appearance=zeroblob(1048577),portrait=x'43435031' WHERE character_id=?1")?.execute([character])?;
            conn.execute_batch("PRAGMA ignore_check_constraints=OFF")?;
            Ok(())
        })?;
        assert!(matches!(
            db.character_customization(1, created.character_id),
            Err(Error::Integrity(_))
        ));
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn exhausted_ranges_and_retired_reservations_never_reuse_ids() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("authority.sqlite"))?;
        db.create_character(97_999_999, 1, "Legacy Pilot".into())?;
        db.call(|c| {
            c.prepare_cached("UPDATE world_id_sequences SET next_id=?1 WHERE namespace='character'")?.execute([CHARACTER_END - 1],
            )?;
            Ok(())
        })?;
        assert!(matches!(
            db.create_character_transaction(command(1, "Next Pilot", 1)),
            Err(Error::Conflict(_))
        ));
        db.call(|c| {
            c.prepare_cached("DELETE FROM characters WHERE id=97999999")?.execute([])?;
            assert!(
                c.prepare_cached("DELETE FROM world_ids WHERE id=97999999")?.execute([])
                    .is_err()
            );
            Ok(())
        })?;
        assert!(
            db.create_item(crate::Item {
                id: 97_999_999,
                type_id: 1,
                owner_id: 1,
                location_id: 1,
                quantity: 1
            })
            .is_err()
        );
        db.shutdown()?;
        Ok(())
    }


}

//! Station office leases in the explicitly initialized new local universe.
//! Policy 1 establishes no leases and exposes no rental/import transitions.
use super::{CharacterStateSnapshot, Error, Result, Storage, corporation_lookup, id, universe};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub const STATION_OFFICES_POLICY_V1: u64 = 1;
pub const MAX_STATION_OFFICES: usize = 4096;
pub struct StationOffice {
    pub corporation_id: u64,
    pub item_id: u64,
    pub office_folder_id: u64,
}
pub struct StationOfficeSnapshot {
    pub profile: CharacterStateSnapshot,
    pub offices: Vec<StationOffice>,
}
pub struct StationOfficeAvailabilitySnapshot {
    pub profile: CharacterStateSnapshot,
    pub leased_offices: u32,
}
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    let (first, last) = (OFFICE_FOLDERS.start, OFFICE_FOLDERS.end - 1);
    tx.execute_batch(&format!("CREATE TABLE station_office_initialization(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1) REFERENCES universe_initialization(singleton),
        policy_version INTEGER NOT NULL CHECK(policy_version=1),
        initialized_filetime INTEGER NOT NULL CHECK(typeof(initialized_filetime)='integer' AND initialized_filetime>0));
        CREATE TABLE station_office_leases(
        office_id INTEGER PRIMARY KEY REFERENCES items(id) CHECK(typeof(office_id)='integer' AND office_id>0),
        station_id INTEGER NOT NULL CHECK(typeof(station_id)='integer' AND station_id>0),
        corporation_id INTEGER NOT NULL CHECK(typeof(corporation_id)='integer' AND corporation_id BETWEEN 1 AND 2147483647),
        office_folder_id INTEGER NOT NULL REFERENCES items(id) CHECK(typeof(office_folder_id)='integer' AND office_folder_id BETWEEN {first} AND {last}),
        created_filetime INTEGER NOT NULL CHECK(typeof(created_filetime)='integer' AND created_filetime>0),
        UNIQUE(station_id,corporation_id));
        CREATE INDEX station_office_leases_station ON station_office_leases(station_id,corporation_id);
        CREATE TRIGGER station_office_initialization_no_replace BEFORE INSERT ON station_office_initialization WHEN EXISTS(SELECT 1 FROM station_office_initialization) BEGIN SELECT RAISE(ABORT,'station office initialization is sealed'); END;
        CREATE TRIGGER station_office_initialization_no_update BEFORE UPDATE ON station_office_initialization BEGIN SELECT RAISE(ABORT,'station office initialization is sealed'); END;
        CREATE TRIGGER station_office_initialization_no_delete BEFORE DELETE ON station_office_initialization BEGIN SELECT RAISE(ABORT,'station office initialization is sealed'); END;"))?;
    Ok(())
}
use crucysian_domain::ids::OFFICE_FOLDERS;
fn require_initialized(tx: &Transaction<'_>) -> Result<()> {
    universe::require_empty_new_universe(tx)?;
    let row:Option<(i64,i64,i64)>=tx.prepare_cached("SELECT o.policy_version,o.initialized_filetime,u.initialized_filetime FROM station_office_initialization o JOIN universe_initialization u USING(singleton) WHERE o.singleton=1")?.query_row([],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional()?;
    let (policy, time, origin_time) = row.ok_or(Error::NotFound)?;
    if policy != STATION_OFFICES_POLICY_V1 as i64 || time <= 0 || time < origin_time {
        return Err(Error::Integrity(
            "invalid station office initialization".into(),
        ));
    }
    Ok(())
}
impl Storage {
    /// Actual occupied slots at the selected station. Capacity is a separately
    /// configured server rule; absence of initialized lease authority is unknown.
    pub fn station_office_availability_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
        station_id: u64,
    ) -> Result<StationOfficeAvailabilitySnapshot> {
        let (account, character, revision, station) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context_revision)?,
            id(station_id)?,
        );
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let context =
                corporation_lookup::context_in_transaction(&tx, account, character, revision)?;
            if context.profile.station_id != Some(station as u64) {
                return Err(Error::NotFound);
            }
            require_initialized(&tx)?;
            let count: i64 = tx.prepare_cached("SELECT count(*) FROM station_office_leases WHERE station_id=?1")?.query_row([station],
                |row| row.get(0),
            )?;
            let leased_offices = u32::try_from(count)
                .map_err(|_| Error::Integrity("station office count exceeds bounds".into()))?;
            tx.commit()?;
            Ok(StationOfficeAvailabilitySnapshot {
                profile: context.profile,
                leased_offices,
            })
        })
    }
    /// Explicit root startup opt-in, after verification of the original receipt.
    /// Neither migration nor an absent-data read may initialize this domain.
    pub fn initialize_local_station_offices(&self) -> Result<bool> {
        let now = crucysian_domain::clock::filetime_now()
            .map_err(|_| Error::Invalid("station office initialization clock"))?;
        let now = id(now)?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            universe::require_empty_new_universe(&tx)?;
            // Runs on every start: once initialized, rented offices are ordinary data.
            let exists: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM station_office_initialization)")?.query_row([],
                |r| r.get(0),
            )?;
            if exists {
                require_initialized(&tx)?;
                tx.commit()?;
                return Ok(false);
            }
            let count: i64 =
                tx.prepare_cached("SELECT count(*) FROM station_office_leases")?.query_row([], |r| {
                    r.get(0)
                })?;
            if count != 0 {
                return Err(Error::Integrity(
                    "new universe already contains office leases".into(),
                ));
            }
            tx.prepare_cached("INSERT INTO station_office_initialization VALUES(1,1,?1)")?.execute([now],
            )?;
            require_initialized(&tx)?;
            tx.commit()?;
            Ok(true)
        })
    }
    /// Blocking current-station/current-corporation lease snapshot. Actual office
    /// identities must refer to inventory items; none are synthesized.
    pub fn station_offices_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
        station_id: u64,
        own_corporation_only: bool,
        max_rows: usize,
    ) -> Result<StationOfficeSnapshot> {
        let (account, character, revision, station) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context_revision)?,
            id(station_id)?,
        );
        if !(1..=MAX_STATION_OFFICES).contains(&max_rows) {
            return Err(Error::Invalid("station office read bounds"));
        }
        self.read(move|conn|{
            let tx=conn.transaction()?;
            let context=corporation_lookup::context_in_transaction(&tx,account,character,revision)?;
            if context.profile.station_id!=Some(station as u64) {return Err(Error::NotFound);}
            require_initialized(&tx)?;
            let mut offices=Vec::new();
            {
                let mut stmt=tx.prepare_cached("SELECT corporation_id,office_id,office_folder_id FROM station_office_leases WHERE station_id=?1 AND (?3=0 OR corporation_id=?2) ORDER BY corporation_id LIMIT ?4")?;
                let mut rows=stmt.query(params![station,id(context.membership.corporation_id)?,own_corporation_only,(max_rows+1) as i64])?;
                while let Some(row)=rows.next()? {
                    if offices.len()==max_rows {return Err(Error::Conflict("station office reply exceeds limit"));}
                    let (corp,item,folder):(i64,i64,i64)=(row.get(0)?,row.get(1)?,row.get(2)?);
                    if !(1..=i64::from(i32::MAX)).contains(&corp)||item<=0||folder<=0||item==folder {return Err(Error::Integrity("invalid station office identities".into()));}
                    offices.push(StationOffice {corporation_id:corp as u64,item_id:item as u64,office_folder_id:folder as u64});
                }
            }
            tx.commit()?;Ok(StationOfficeSnapshot {profile:context.profile,offices})
        })
    }
}

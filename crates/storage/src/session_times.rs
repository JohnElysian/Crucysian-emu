//! When each pilot last logged on and off: corporation member tracking's "last online"
//! (00520.py:48-63 reads hours since then; logonDateTime/logoffDateTime 00520.py:115).
use super::{Result, Storage, id};
use rusqlite::{Transaction, params};

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE character_session_times(
           character_id INTEGER PRIMARY KEY REFERENCES characters(id),
           logon_filetime INTEGER CHECK(logon_filetime IS NULL OR logon_filetime>0),
           logoff_filetime INTEGER CHECK(logoff_filetime IS NULL OR logoff_filetime>0));",
    )?;
    Ok(())
}

impl Storage {
    /// The pilot entered the game (their station) at `at`.
    pub fn record_logon(&self, character_id: u64, at: u64) -> Result<()> {
        let (character, at) = (id(character_id)?, id(at)?);
        self.call(move |conn| {
            conn.prepare_cached("INSERT INTO character_session_times(character_id,logon_filetime) VALUES(?1,?2) ON CONFLICT(character_id) DO UPDATE SET logon_filetime=excluded.logon_filetime")?
                .execute(params![character, at])?;
            Ok(())
        })
    }
    /// The pilot left the game at `at`.
    pub fn record_logoff(&self, character_id: u64, at: u64) -> Result<()> {
        let (character, at) = (id(character_id)?, id(at)?);
        self.call(move |conn| {
            conn.prepare_cached("INSERT INTO character_session_times(character_id,logoff_filetime) VALUES(?1,?2) ON CONFLICT(character_id) DO UPDATE SET logoff_filetime=excluded.logoff_filetime")?
                .execute(params![character, at])?;
            Ok(())
        })
    }
}

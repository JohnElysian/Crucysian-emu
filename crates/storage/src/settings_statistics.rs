//! Explicit local policy for one client-reported window setting.
use super::{Error, Result, Storage, characters, id};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

#[derive(Clone, Copy)]
pub struct SettingsStatistic {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub dock_ships_and_items: bool,
    pub observed_filetime: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredSettingsStatistic {
    pub dock_ships_and_items: bool,
    pub observed_filetime: u64,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        r#"
        CREATE TABLE character_settings_statistics(
          character_id INTEGER PRIMARY KEY REFERENCES character_profiles(character_id),
          dock_ships_and_items INTEGER NOT NULL CHECK(dock_ships_and_items IN (0,1)),
          observed_filetime INTEGER NOT NULL CHECK(observed_filetime>0),
          policy_version INTEGER NOT NULL CHECK(policy_version=1)
        );
    "#,
    )?;
    Ok(())
}

impl Storage {
    /// Return the actual recorded statistic only to the owning account.
    pub fn settings_statistic(
        &self,
        account_id: u64,
        character_id: u64,
    ) -> Result<Option<StoredSettingsStatistic>> {
        let account = id(account_id)?;
        let character = id(character_id)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            characters::owned_character(&tx, account, character)?;
            let row: Option<(i64, i64, i64)> = tx.prepare_cached("SELECT dock_ships_and_items,observed_filetime,policy_version FROM character_settings_statistics WHERE character_id=?1")?.query_row([character], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
            let result = match row {
                None => None,
                Some((value, time, 1)) if (value == 0 || value == 1) && time > 0 => Some(StoredSettingsStatistic { dock_ships_and_items: value != 0, observed_filetime: time as u64 }),
                Some(_) => return Err(Error::Integrity("invalid stored settings statistic".into())),
            };
            tx.commit()?;
            Ok(result)
        })
    }

    /// Persist one actually reported value, checking ownership and context in the same transaction.
    pub fn record_settings_statistic(&self, statistic: SettingsStatistic) -> Result<()> {
        let account = id(statistic.account_id)?;
        let character = id(statistic.character_id)?;
        let _ = id(statistic.expected_context_revision)?;
        let time = id(statistic.observed_filetime)?;
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=statistic.expected_context_revision || profile.delete_prepare_time.is_some_and(|v|v>0) {
                return Err(Error::Conflict("settings statistics selected context changed"));
            }
            tx.prepare_cached("INSERT INTO character_settings_statistics VALUES(?1,?2,?3,1) ON CONFLICT(character_id) DO UPDATE SET dock_ships_and_items=excluded.dock_ships_and_items,observed_filetime=excluded.observed_filetime,policy_version=excluded.policy_version")?.execute(params![character,i64::from(statistic.dock_ships_and_items),time])?;
            tx.commit()?;
            Ok(())
        })
    }
}

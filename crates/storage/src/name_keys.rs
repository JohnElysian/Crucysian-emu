//! The one "same name" authority for every name a player chooses: account and
//! character names, corporation names and tickers, alliance names and short
//! names. Two names are the same when their `crucysian_domain::text::name_key`
//! is, so "Иван" and "иван" (or "Pilot" and full-width "Ｐｉｌｏｔ") never both
//! exist. SQLite's NOCASE folds only A-Z and never decides this.
//!
//! A key row is written in the same transaction as the name it guards, and goes
//! with it. Every start fills keys for names written by other means (a database
//! edited by hand), and refuses a universe where two names already collide.
use super::{Error, Result, Storage};
use crucysian_domain::text::name_key;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

pub(super) const SCHEMA: &str = "
CREATE TABLE name_keys(
  kind INTEGER NOT NULL CHECK(kind BETWEEN 1 AND 6),
  name_key TEXT NOT NULL CHECK(length(name_key) BETWEEN 1 AND 1024),
  owner_id INTEGER NOT NULL CHECK(owner_id>0),
  PRIMARY KEY(kind,name_key)) WITHOUT ROWID;
CREATE UNIQUE INDEX name_key_owners ON name_keys(kind,owner_id);
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameKind {
    Account = 1,
    Character = 2,
    Corporation = 3,
    Ticker = 4,
    Alliance = 5,
    AllianceShortName = 6,
}
impl NameKind {
    const ALL: [Self; 6] = [
        Self::Account,
        Self::Character,
        Self::Corporation,
        Self::Ticker,
        Self::Alliance,
        Self::AllianceShortName,
    ];
    /// The names of this kind that must hold a key: `(owner, name)`.
    fn names(self) -> &'static str {
        match self {
            Self::Account => "SELECT id,username FROM accounts",
            Self::Character => "SELECT id,name FROM characters",
            Self::Corporation => {
                "SELECT corporation_id,name FROM player_corporations WHERE deleted=0"
            }
            Self::Ticker => "SELECT corporation_id,ticker FROM player_corporations WHERE deleted=0",
            Self::Alliance => "SELECT alliance_id,name FROM alliances WHERE deleted=0",
            Self::AllianceShortName => {
                "SELECT a.alliance_id,p.short_name FROM alliances a JOIN alliance_profiles p USING(alliance_id) WHERE a.deleted=0"
            }
        }
    }
}

/// The owner already answering to this name.
pub(crate) fn owner(conn: &Connection, kind: NameKind, name: &str) -> Result<Option<i64>> {
    Ok(conn
        .prepare_cached("SELECT owner_id FROM name_keys WHERE kind=?1 AND name_key=?2")?
        .query_row(params![kind as i64, name_key(name)], |r| r.get(0))
        .optional()?)
}

/// Give `name` to `owner`, in the transaction that writes the name. False when
/// another owner already holds it.
pub(crate) fn claim(conn: &Connection, kind: NameKind, name: &str, owner_id: i64) -> Result<bool> {
    let key = name_key(name);
    if key.is_empty() {
        return Err(Error::Invalid("empty name"));
    }
    let inserted = conn
        .prepare_cached(
            "INSERT INTO name_keys(kind,name_key,owner_id) VALUES(?1,?2,?3) ON CONFLICT(kind,name_key) DO NOTHING",
        )?
        .execute(params![kind as i64, key, owner_id])?;
    Ok(inserted == 1 || owner(conn, kind, name)? == Some(owner_id))
}

/// The owner's name of this kind is free again (a disbanded corporation).
pub(crate) fn release(conn: &Connection, kind: NameKind, owner_id: i64) -> Result<()> {
    conn.prepare_cached("DELETE FROM name_keys WHERE kind=?1 AND owner_id=?2")?
        .execute(params![kind as i64, owner_id])?;
    Ok(())
}

/// Names of this kind whose key starts with `prefix` (already folded), in key
/// order: `(owner, key)`. Uses the primary key as a range.
pub(crate) fn with_prefix(
    conn: &Connection,
    kind: NameKind,
    prefix: &str,
    limit: usize,
) -> Result<Vec<(i64, String)>> {
    let mut statement = conn.prepare_cached(
        "SELECT owner_id,name_key FROM name_keys WHERE kind=?1 AND name_key>=?2 AND name_key<?3 ORDER BY name_key LIMIT ?4",
    )?;
    let rows = statement.query_map(
        params![
            kind as i64,
            prefix,
            crucysian_domain::text::prefix_end(prefix),
            limit as i64
        ],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

impl Storage {
    /// Give every name its key, and refuse a universe where two names collide.
    /// Idempotent and cheap once every name has a key; runs before listeners.
    pub fn initialize_name_keys(&self) -> Result<u64> {
        self.call(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut filled = 0;
            for kind in NameKind::ALL {
                let owner_column = match kind {
                    NameKind::Account | NameKind::Character => "id",
                    NameKind::Corporation | NameKind::Ticker => "corporation_id",
                    NameKind::Alliance | NameKind::AllianceShortName => "alliance_id",
                };
                // Owners covered by an earlier start already hold their keys.
                let pass = format!("name_keys.{kind:?}");
                let covered_through = crate::startup_coverage::covered(&tx, &pass)?;
                let missing: Vec<(i64, String)> = {
                    let sql = format!(
                        "SELECT n.* FROM ({}) n WHERE n.{owner_column}>?1 AND NOT EXISTS(SELECT 1 FROM name_keys k WHERE k.kind={} AND k.owner_id=n.{owner_column})",
                        kind.names(),
                        kind as i64,
                    );
                    let mut statement = tx.prepare_cached(&sql)?;
                    let rows = statement.query_map([covered_through], |r| Ok((r.get(0)?, r.get(1)?)))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                };
                let highest: i64 = tx
                    .prepare_cached(&format!(
                        "SELECT coalesce(max(n.{owner_column}),0) FROM ({}) n",
                        kind.names()
                    ))?
                    .query_row([], |r| r.get(0))?;
                for (owner_id, name) in missing {
                    if !claim(&tx, kind, &name, owner_id)? {
                        return Err(Error::Integrity(format!(
                            "{kind:?} {owner_id} is named {name:?}, the same name as {:?}",
                            owner(&tx, kind, &name)?
                        )));
                    }
                    filled += 1;
                }
                crate::startup_coverage::cover(&tx, &pass, highest)?;
            }
            tx.commit()?;
            Ok(filled)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_owner_per_name_in_every_script() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        assert!(claim(&conn, NameKind::Character, "Иван", 1)?);
        assert!(!claim(&conn, NameKind::Character, "иван", 2)?);
        assert!(claim(&conn, NameKind::Character, "ИВАН", 1)?);
        assert!(claim(&conn, NameKind::Ticker, "иван", 2)?);
        assert_eq!(owner(&conn, NameKind::Character, "иВаН")?, Some(1));
        assert!(claim(&conn, NameKind::Character, "Ивона", 3)?);
        assert!(claim(&conn, NameKind::Character, "Jöhn", 4)?);
        let found = with_prefix(&conn, NameKind::Character, &name_key("ИВ"), 10)?;
        assert_eq!(found.iter().map(|r| r.0).collect::<Vec<_>>(), vec![1, 3]);
        release(&conn, NameKind::Character, 1)?;
        assert!(claim(&conn, NameKind::Character, "иван", 2)?);
        Ok(())
    }
}

//! Startup passes look at each pilot and account once.
//!
//! A pass that checks or fills something for every character (or account) records
//! the highest ID it has covered, in the same transaction as its work. A later
//! start looks only at what was created since, so starting grows with the pilots
//! made since the last start, never with every pilot there is. Creation itself
//! writes every row these passes fill, so a covered pilot never needs them again.
use super::Result;
use rusqlite::{OptionalExtension, Transaction, params};

/// Kept outside the versioned schema: a bookkeeping table any database gains on
/// open, so an existing world needs no rebuild for it.
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS startup_coverage(
    pass TEXT PRIMARY KEY NOT NULL,
    through INTEGER NOT NULL CHECK(typeof(through)='integer' AND through>=0)) WITHOUT ROWID;";

/// The highest ID `pass` has covered (0 before its first run).
pub(crate) fn covered(tx: &Transaction<'_>, pass: &str) -> Result<i64> {
    Ok(tx
        .prepare_cached("SELECT through FROM startup_coverage WHERE pass=?1")?
        .query_row([pass], |r| r.get(0))
        .optional()?
        .unwrap_or(0))
}
/// Record that `pass` has now covered every ID up to `through`.
pub(crate) fn cover(tx: &Transaction<'_>, pass: &str, through: i64) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO startup_coverage(pass,through) VALUES(?1,?2)
         ON CONFLICT(pass) DO UPDATE SET through=max(through,excluded.through)",
    )?
    .execute(params![pass, through])?;
    Ok(())
}
/// Record that `pass` has covered every character there is now.
pub(crate) fn cover_characters(tx: &Transaction<'_>, pass: &str) -> Result<()> {
    let highest = highest(tx, "SELECT coalesce(max(id),0) FROM characters")?;
    cover(tx, pass, highest)
}
/// Record that `pass` has covered every account there is now.
pub(crate) fn cover_accounts(tx: &Transaction<'_>, pass: &str) -> Result<()> {
    let highest = highest(tx, "SELECT coalesce(max(id),0) FROM accounts")?;
    cover(tx, pass, highest)
}
fn highest(tx: &Transaction<'_>, sql: &str) -> Result<i64> {
    Ok(tx.prepare_cached(sql)?.query_row([], |r| r.get(0))?)
}

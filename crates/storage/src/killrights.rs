//! Directed kill rights: the pilot of an unlawfully killed ship or capsule may kill
//! each pilot who attacked it against the law once, within `KILL_RIGHT_LIFETIME`.
//! Missing universe origin is unknown; migration never initializes emptiness.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id, universe};
use crucysian_domain::clock::filetime_now;
use rusqlite::{OptionalExtension, Transaction, params};

/// Thirty days, which the client adds to the time of the kill to show when a right
/// ends (00860:82-83).
pub const KILL_RIGHT_LIFETIME: u64 = 30 * 24 * 60 * 60 * 10_000_000;
pub const MAX_KILL_RIGHTS_PER_DIRECTION: usize = 4096;
#[derive(Debug, Clone, Copy)]
pub struct KillRightsRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KillRight {
    pub counterpart_character_id: u64,
    /// The target UI adds 30 days to this event time; this is not expiry time.
    pub issued_filetime: u64,
}
impl KillRight {
    pub fn is_live_at(self, now: u64) -> bool {
        self.issued_filetime > now.saturating_sub(KILL_RIGHT_LIFETIME)
    }
}
pub struct KillRightsSnapshot {
    pub profile: CharacterStateSnapshot,
    pub outgoing: Vec<KillRight>,
    pub incoming: Vec<KillRight>,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE character_kill_rights(
        holder_character_id INTEGER NOT NULL REFERENCES characters(id)
          CHECK(typeof(holder_character_id)='integer' AND holder_character_id>0),
        target_character_id INTEGER NOT NULL REFERENCES characters(id)
          CHECK(typeof(target_character_id)='integer' AND target_character_id>0),
        issued_filetime INTEGER NOT NULL CHECK(typeof(issued_filetime)='integer' AND issued_filetime>0),
        PRIMARY KEY(holder_character_id,target_character_id),
        CHECK(holder_character_id<>target_character_id)
      );
      CREATE INDEX character_kill_rights_incoming ON character_kill_rights(target_character_id,holder_character_id);
    "#)?;
    Ok(())
}

/// A right given (`set`) or used up, as `OnKillRightChange` tells both pilots
/// (00493:53-69).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KillRightChange {
    pub set: bool,
    pub at: u64,
    pub holder: u64,
    pub target: u64,
}

fn oldest_live(now: u64) -> i64 {
    i64::try_from(now.saturating_sub(KILL_RIGHT_LIFETIME)).unwrap_or(i64::MAX)
}

/// `holder` may kill `target`; a right they already hold starts over.
pub(crate) fn grant(tx: &Transaction<'_>, holder: u64, target: u64, now: u64) -> Result<Option<KillRightChange>> {
    if holder == target {
        return Ok(None);
    }
    tx.prepare_cached("DELETE FROM character_kill_rights WHERE holder_character_id=?1 AND issued_filetime<=?2")?
        .execute(params![id(holder)?, oldest_live(now)])?;
    tx.prepare_cached(
        "INSERT INTO character_kill_rights VALUES(?1,?2,?3)
         ON CONFLICT DO UPDATE SET issued_filetime=excluded.issued_filetime",
    )?
    .execute(params![id(holder)?, id(target)?, id(now)?])?;
    Ok(Some(KillRightChange { set: true, at: now, holder, target }))
}

/// `holder` has killed `target`: the right, if any, is used up.
pub(crate) fn spend(tx: &Transaction<'_>, holder: u64, target: u64) -> Result<Option<KillRightChange>> {
    let issued: Option<i64> = tx
        .prepare_cached("DELETE FROM character_kill_rights WHERE holder_character_id=?1 AND target_character_id=?2 RETURNING issued_filetime")?
        .query_row(params![id(holder)?, id(target)?], |row| row.get(0))
        .optional()?;
    Ok(issued.map(|at| KillRightChange { set: false, at: at as u64, holder, target }))
}

/// The pilots `holder` may kill.
pub(crate) fn held(tx: &Transaction<'_>, holder: i64) -> Result<Vec<KillRight>> {
    let now = filetime_now().map_err(|_| Error::Invalid("kill-right clock"))?;
    read_direction(tx, holder, true, oldest_live(now))
}

impl Storage {
    /// One bounded transaction on the existing SQLite writer. Only explicit
    /// verified new-world initialization permits the empty initial authority.
    pub fn character_kill_rights_snapshot(
        &self,
        request: KillRightsRequest,
    ) -> Result<KillRightsSnapshot> {
        let account = id(request.account_id)?;
        let character = id(request.character_id)?;
        id(request.expected_context_revision)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != request.expected_context_revision {
                return Err(Error::Conflict("kill-right selected context changed"));
            }
            universe::require_empty_new_universe(&tx)?;
            let now = filetime_now().map_err(|_| Error::Invalid("kill-right clock"))?;
            let outgoing = read_direction(&tx, character, true, oldest_live(now))?;
            let incoming = read_direction(&tx, character, false, oldest_live(now))?;
            tx.commit()?;
            Ok(KillRightsSnapshot {
                profile,
                outgoing,
                incoming,
            })
        })
    }
}
fn read_direction(tx: &Transaction<'_>, character: i64, outgoing: bool, oldest: i64) -> Result<Vec<KillRight>> {
    let query = if outgoing {
        "SELECT target_character_id,issued_filetime FROM character_kill_rights WHERE holder_character_id=?1 AND issued_filetime>?2 ORDER BY target_character_id LIMIT 4097"
    } else {
        "SELECT holder_character_id,issued_filetime FROM character_kill_rights WHERE target_character_id=?1 AND issued_filetime>?2 ORDER BY holder_character_id LIMIT 4097"
    };
    let mut statement = tx.prepare(query)?;
    let mut rows = statement.query(params![character, oldest])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        if result.len() == MAX_KILL_RIGHTS_PER_DIRECTION {
            return Err(Error::Integrity("kill-right read exceeds bound".into()));
        }
        let (counterpart, issued): (i64, i64) = (row.get(0)?, row.get(1)?);
        if counterpart <= 0 || counterpart == character || issued <= 0 {
            return Err(Error::Integrity(
                "invalid directed kill-right record".into(),
            ));
        }
        result.push(KillRight {
            counterpart_character_id: counterpart as u64,
            issued_filetime: issued as u64,
        });
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_origin_is_unknown_and_explicit_new_universe_is_owned_sealed_and_durable()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("runtime.sqlite");
        let db = crate::characters::tests::fixture(&path)?;
        db.call(|conn| { conn.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); INSERT INTO static_cache_600004 VALUES(10,100),(3300,200),(3301,200); INSERT INTO static_cache_600002 VALUES(100,6),(200,16);")?; Ok(()) })?;
        let made = db.create_character_transaction(crate::characters::tests::command(
            1,
            "Rights Pilot",
            1,
        ))?;
        let request = KillRightsRequest {
            account_id: 1,
            character_id: made.character_id,
            expected_context_revision: 1,
        };
        let other = db.create_character_transaction(crate::characters::tests::command(
            2,
            "Other Rights",
            2,
        ))?;
        assert!(matches!(
            db.character_kill_rights_snapshot(request),
            Err(Error::NotFound)
        ));
                assert!(db.initialize_new_universe(123)?);
        let initial = db.character_kill_rights_snapshot(request)?;
        assert!(initial.outgoing.is_empty() && initial.incoming.is_empty());
        assert_eq!(initial.profile.character_id, made.character_id);
        assert!(
            db.character_kill_rights_snapshot(KillRightsRequest {
                account_id: 2,
                ..request
            })
            .is_err()
        );
        assert!(
            db.character_kill_rights_snapshot(KillRightsRequest {
                expected_context_revision: 2,
                ..request
            })
            .is_err()
        );
        // A right is held until it is used up or thirty days old.
        let (holder, target) = (made.character_id, other.character_id);
        let now = filetime_now().unwrap();
        let change = |set, at| Some(KillRightChange { set, at, holder, target });
        let given = db.call(move |conn| {
            let tx = conn.transaction()?;
            assert_eq!(grant(&tx, holder, holder, now)?, None);
            grant(&tx, holder, target, now - 10)?;
            let given = grant(&tx, holder, target, now)?;
            let right = KillRight {
                counterpart_character_id: target,
                issued_filetime: now,
            };
            assert_eq!(held(&tx, id(holder)?)?, [right]);
            assert!(right.is_live_at(now + KILL_RIGHT_LIFETIME - 1));
            assert!(!right.is_live_at(now + KILL_RIGHT_LIFETIME));
            tx.commit()?;
            Ok(given)
        })?;
        assert_eq!(given, change(true, now));
        let held_now = db.character_kill_rights_snapshot(request)?;
        assert_eq!(held_now.outgoing, [KillRight { counterpart_character_id: target, issued_filetime: now }]);
        let spent = db.call(move |conn| {
            let tx = conn.transaction()?;
            let spent = spend(&tx, holder, target)?;
            assert_eq!(spend(&tx, holder, target)?, None);
            grant(&tx, holder, target, now - KILL_RIGHT_LIFETIME)?;
            assert!(held(&tx, id(holder)?)?.is_empty());
            tx.commit()?;
            Ok(spent)
        })?;
        assert_eq!(spent, change(false, now));
        assert!(db.character_kill_rights_snapshot(request)?.outgoing.is_empty());
        db.shutdown()?;
        let reopened = Storage::open(&path, 4)?;
        let restored = reopened.character_kill_rights_snapshot(request)?;
        assert!(restored.outgoing.is_empty() && restored.incoming.is_empty());
        reopened.shutdown()?;
        Ok(())
    }
}

//! Alliances and wars, on top of the corporation domain. `corporation_affiliations`
//! stays the one record of which alliance a corporation is in; its triggers move every
//! member's context on, and their sessions catch up through `OutboundHub::change_context`.
use super::{
    Error, Result, Storage, character_services, id,
    player_corporations::{self as corp, LedgerEntry, ROLE_DIRECTOR, division_party, ledger_move, sink_party},
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub const ALLIANCE_COST_MINOR: i64 = 1_000_000_000_00;
/// What declaring a war cost in this era. The client only displays what the server says.
pub const WAR_COST_MINOR: i64 = 50_000_000_00;
const REF_ALLIANCE_REGISTRATION: i64 = 48;
const REF_WAR_FEE: i64 = 49;
pub const APPLICATION_NEW: i64 = 1;
pub const APPLICATION_ACCEPTED: i64 = 2;
pub const APPLICATION_EFFECTIVE: i64 = 3;
pub const APPLICATION_REJECTED: i64 = 4;
const DAY: i64 = crucysian_domain::clock::FILETIME_DAY as i64;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("
      CREATE TABLE alliances(
        alliance_id INTEGER PRIMARY KEY REFERENCES alliance_profiles(alliance_id) CHECK(alliance_id>=99000000),
        name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 100),
        executor_corp_id INTEGER, creator_corp_id INTEGER NOT NULL, creator_char_id INTEGER NOT NULL,
        start_filetime INTEGER NOT NULL, url TEXT NOT NULL, description TEXT NOT NULL,
        dictatorial INTEGER NOT NULL DEFAULT 0, deleted INTEGER NOT NULL DEFAULT 0);
      CREATE UNIQUE INDEX alliance_name ON alliances(name COLLATE NOCASE) WHERE deleted=0;
      CREATE TABLE alliance_members(
        alliance_id INTEGER NOT NULL REFERENCES alliances(alliance_id), corporation_id INTEGER NOT NULL,
        chosen_executor_id INTEGER, start_filetime INTEGER NOT NULL, PRIMARY KEY(alliance_id,corporation_id));
      CREATE INDEX alliance_members_corporation ON alliance_members(corporation_id);
      CREATE TABLE alliance_employment(
        record_id INTEGER PRIMARY KEY AUTOINCREMENT, corporation_id INTEGER NOT NULL, alliance_id INTEGER,
        start_filetime INTEGER NOT NULL);
      CREATE INDEX alliance_employment_corporation ON alliance_employment(corporation_id,record_id);
      CREATE TABLE alliance_applications(
        alliance_id INTEGER NOT NULL, corporation_id INTEGER NOT NULL, application_text TEXT NOT NULL,
        state INTEGER NOT NULL, application_filetime INTEGER NOT NULL, effective_filetime INTEGER,
        PRIMARY KEY(alliance_id,corporation_id));
      CREATE TABLE alliance_relationships(
        alliance_id INTEGER NOT NULL, to_id INTEGER NOT NULL, relationship INTEGER NOT NULL,
        PRIMARY KEY(alliance_id,to_id));
      CREATE TABLE owner_wars(
        war_id INTEGER PRIMARY KEY AUTOINCREMENT, declared_by_id INTEGER NOT NULL, against_id INTEGER NOT NULL,
        time_declared INTEGER NOT NULL, time_finished INTEGER, retracted INTEGER, retracted_by INTEGER,
        billing_id INTEGER, mutual INTEGER NOT NULL DEFAULT 0);
      CREATE INDEX owner_wars_declared ON owner_wars(declared_by_id);
      CREATE INDEX owner_wars_against ON owner_wars(against_id);
      CREATE TABLE corporation_militia_enrollment(
        corporation_id INTEGER PRIMARY KEY, faction_id INTEGER NOT NULL,
        status INTEGER NOT NULL, start_filetime INTEGER NOT NULL);")?;
    Ok(())
}

/// The caller's corporation and whether they may act for it: its CEO, or a director.
fn corporation_authority(tx: &Transaction<'_>, character: i64) -> Result<i64> {
    let membership = character_services::membership_in_transaction(tx, character)?;
    let corporation = membership.corporation_id as i64;
    let ceo: Option<i64> = tx
        .prepare_cached("SELECT ceo_id FROM player_corporations WHERE corporation_id=?1")?.query_row([corporation], |r| r.get(0))
        .optional()?
        .flatten();
    if ceo != Some(character) && membership.roles.roles as i64 & ROLE_DIRECTOR == 0 {
        return Err(Error::Refused("CrpAccessDenied"));
    }
    Ok(corporation)
}
fn alliance_of(tx: &Transaction<'_>, corporation: i64) -> Result<Option<i64>> {
    let alliance: Option<Option<i64>> = tx
        .prepare_cached("SELECT alliance_id FROM corporation_affiliations WHERE corporation_id=?1")?.query_row([corporation], |r| r.get(0))
        .optional()?;
    Ok(alliance.flatten())
}
fn set_affiliation(tx: &Transaction<'_>, corporation: i64, alliance: Option<i64>, now: i64) -> Result<()> {
    tx.prepare_cached("UPDATE corporation_affiliations SET alliance_id=?2,alliance_member_start_filetime=?3 WHERE corporation_id=?1")?.execute(params![corporation, alliance, alliance.map(|_| now)],
    )?;
    tx.prepare_cached("INSERT INTO alliance_employment(corporation_id,alliance_id,start_filetime) VALUES(?1,?2,?3)")?.execute(params![corporation, alliance, now],
    )?;
    Ok(())
}
/// Who, in an alliance's executor corporation or their own corporation, speaks for
/// an owner in a war: the alliance if there is one, else the corporation itself.
fn war_owner(tx: &Transaction<'_>, corporation: i64) -> Result<i64> {
    Ok(alliance_of(tx, corporation)?.unwrap_or(corporation))
}
/// A war that is not over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StandingWar {
    pub declared_by: u64,
    pub against: u64,
    pub declared: u64,
    pub retracted: Option<u64>,
}
pub struct WarChange {
    pub war: i64,
    pub declared_by: i64,
    pub against: i64,
}
/// A corporation's executor vote, with what it replaced.
pub struct ExecutorSupport {
    pub alliance: i64,
    pub supporter: i64,
    pub old_chosen: Option<i64>,
    pub old_executor: Option<i64>,
    pub executor: Option<i64>,
}
/// A retracted war's whole row, as the client's war list needs it.
pub struct RetractedWar {
    pub war: i64,
    pub declared_by: i64,
    pub against: i64,
    pub declared: i64,
    pub finished: i64,
    pub retracted: i64,
    pub retracted_by: i64,
    pub bill: Option<i64>,
    pub mutual: i64,
}

/// A corporation joining or leaving a militia, which takes effect a day later: the
/// window in which the client offers to withdraw (00440:240).
const MILITIA_JOINING: i64 = 0;
const MILITIA_ACTIVE: i64 = 1;
const MILITIA_LEAVING: i64 = 2;
pub struct MilitiaSettled {
    pub corporation: i64,
    pub old: Option<i64>,
    pub new: Option<i64>,
}
fn militia_corporations(tx: &Transaction<'_>, character: i64, whole_alliance: bool) -> Result<Vec<i64>> {
    let corporation = corporation_authority(tx, character)?;
    if !whole_alliance {
        return Ok(vec![corporation]);
    }
    let Some(alliance) = alliance_of(tx, corporation)? else {
        return Err(Error::Refused("CrpAccessDenied"));
    };
    let executor: Option<i64> = tx.prepare_cached("SELECT executor_corp_id FROM alliances WHERE alliance_id=?1")?.query_row([alliance], |r| r.get(0))?;
    if executor != Some(corporation) {
        return Err(Error::Refused("CrpAccessDenied"));
    }
    let mut q = tx.prepare_cached("SELECT corporation_id FROM alliance_members WHERE alliance_id=?1")?;
    let rows = q.query_map([alliance], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
/// `(warID, declaredBy)`. Also what a passed war vote does.
pub(crate) fn declare_war_in(tx: &Transaction<'_>, character: i64, against: i64, now: i64) -> Result<(i64, i64)> {
    let corporation = corporation_authority(tx, character)?;
    let declared_by = war_owner(tx, corporation)?;
    if declared_by == against {
        return Err(Error::Refused("CrpAccessDenied"));
    }
    ledger_move(tx, division_party(tx, corporation, corp::FIRST_DIVISION)?, sink_party(1000125), LedgerEntry {
        ref_type: REF_WAR_FEE,
        amount_minor: WAR_COST_MINOR,
        reference: None,
        reason: None,
        actor: character,
        now,
    })?;
    tx.prepare_cached("INSERT INTO owner_wars(declared_by_id,against_id,time_declared) VALUES(?1,?2,?3)")?.execute(params![declared_by, against, now],
    )?;
    Ok((tx.last_insert_rowid(), declared_by))
}
impl Storage {
    fn alliance_edit<T: Send + 'static>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static) -> Result<T> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = f(&tx)?;
            tx.commit()?;
            Ok(value)
        })
    }
    /// Found an alliance with the caller's corporation as creator and executor.
    pub fn create_alliance(&self, character: u64, name: String, short_name: String, description: String, url: String, now: u64) -> Result<(i64, i64)> {
        let (character, now) = (id(character)?, id(now)?);
        self.alliance_edit(move |tx| {
            let corporation = corporation_authority(tx, character)?;
            if alliance_of(tx, corporation)?.is_some() {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            use super::name_keys::{NameKind, claim, owner};
            use super::text_limits::{CORPORATION_DESCRIPTION, CORPORATION_URL};
            super::fits(&description, CORPORATION_DESCRIPTION, "alliance description too long")?;
            super::fits(&url, CORPORATION_URL, "alliance URL too long")?;
            if crucysian_domain::text::utf16_len(&name) > super::player_corporations::MAX_CORPORATION_NAME {
                return Err(Error::Refused("AllianceNameInvalidMaxLength"));
            }
            if crucysian_domain::text::utf16_len(&short_name) > super::player_corporations::MAX_TICKER {
                return Err(Error::Refused("AllianceShortNameInvalid"));
            }
            if owner(tx, NameKind::Alliance, &name)?.is_some() {
                return Err(Error::Refused("AllianceNameInvalidTaken"));
            }
            if owner(tx, NameKind::AllianceShortName, &short_name)?.is_some() {
                return Err(Error::Refused("AllianceShortNameInvalidTaken"));
            }
            let last: Option<i64> = tx.prepare_cached("SELECT MAX(alliance_id) FROM alliances")?.query_row([], |r| r.get(0))?;
            let alliance = last.map_or(crucysian_domain::ids::FIRST_ALLIANCE, |id| id + 1);
            ledger_move(tx, division_party(tx, corporation, corp::FIRST_DIVISION)?, sink_party(1000125), LedgerEntry {
                ref_type: REF_ALLIANCE_REGISTRATION,
                amount_minor: ALLIANCE_COST_MINOR,
                reference: None,
                reason: None,
                actor: character,
                now,
            })?;
            tx.prepare_cached("INSERT INTO alliance_profiles(alliance_id,short_name) VALUES(?1,?2)")?.execute(params![alliance, short_name])?;
            tx.prepare_cached("INSERT INTO alliances(alliance_id,name,executor_corp_id,creator_corp_id,creator_char_id,start_filetime,url,description) VALUES(?1,?2,?3,?3,?4,?5,?6,?7)")?.execute(params![alliance, name, corporation, character, now, url, description],
            )?;
            if !claim(tx, NameKind::Alliance, &name, alliance)? || !claim(tx, NameKind::AllianceShortName, &short_name, alliance)? {
                return Err(Error::Refused("AllianceNameInvalidTaken"));
            }
            tx.prepare_cached("INSERT INTO alliance_members VALUES(?1,?2,?2,?3)")?.execute(params![alliance, corporation, now])?;
            set_affiliation(tx, corporation, Some(alliance), now)?;
            super::chat::create_alliance_channel(tx, alliance, now)?;
            Ok((alliance, corporation))
        })
    }
    /// Returns the alliance with the description and URL it replaced.
    pub fn update_alliance(&self, character: u64, description: String, url: String) -> Result<(i64, String, String)> {
        use super::text_limits::{CORPORATION_DESCRIPTION, CORPORATION_URL};
        super::fits(&description, CORPORATION_DESCRIPTION, "alliance description too long")?;
        super::fits(&url, CORPORATION_URL, "alliance URL too long")?;
        let character = id(character)?;
        self.alliance_edit(move |tx| {
            let corporation = corporation_authority(tx, character)?;
            let alliance = alliance_of(tx, corporation)?.ok_or(Error::Refused("CrpAccessDenied"))?;
            let (old_description, old_url): (String, String) = tx.prepare_cached("SELECT description,url FROM alliances WHERE alliance_id=?1")?.query_row([alliance],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            tx.prepare_cached("UPDATE alliances SET description=?2,url=?3 WHERE alliance_id=?1")?.execute(params![alliance, description, url])?;
            Ok((alliance, old_description, old_url))
        })
    }
    pub fn apply_to_alliance(&self, character: u64, alliance: i64, text: String, now: u64) -> Result<i64> {
        let (character, now) = (id(character)?, id(now)?);
        self.alliance_edit(move |tx| {
            let corporation = corporation_authority(tx, character)?;
            tx.prepare_cached("INSERT INTO alliance_applications VALUES(?1,?2,?3,?4,?5,NULL) ON CONFLICT(alliance_id,corporation_id) DO UPDATE SET application_text=excluded.application_text,state=excluded.state,application_filetime=excluded.application_filetime,effective_filetime=NULL")?.execute(params![alliance, corporation, text, APPLICATION_NEW, now],
            )?;
            Ok(corporation)
        })
    }
    pub fn delete_alliance_application(&self, character: u64, alliance: i64) -> Result<i64> {
        let character = id(character)?;
        self.alliance_edit(move |tx| {
            let corporation = corporation_authority(tx, character)?;
            tx.prepare_cached("DELETE FROM alliance_applications WHERE alliance_id=?1 AND corporation_id=?2")?.execute(params![alliance, corporation])?;
            Ok(corporation)
        })
    }
    /// An accepted application takes effect after a day, as the client tells the player.
    pub fn answer_alliance_application(&self, character: u64, corporation: i64, text: String, state: i64, now: u64) -> Result<i64> {
        let (character, now) = (id(character)?, id(now)?);
        self.alliance_edit(move |tx| {
            let own = corporation_authority(tx, character)?;
            let alliance = alliance_of(tx, own)?.ok_or(Error::Refused("CrpAccessDenied"))?;
            let effective = (state == APPLICATION_ACCEPTED).then_some(now + DAY);
            let changed = tx.prepare_cached("UPDATE alliance_applications SET state=?3,application_text=?4,effective_filetime=?5 WHERE alliance_id=?1 AND corporation_id=?2")?.execute(params![alliance, corporation, state, text, effective],
            )?;
            if changed == 0 {
                return Err(Error::NotFound);
            }
            Ok(alliance)
        })
    }
    /// Apply any acceptance whose day has passed, when someone next looks. Returns the
    /// corporations that joined, so their members' sessions can be told.
    /// When the next accepted application takes effect, if any is waiting.
    pub fn next_alliance_deadline(&self) -> Result<Option<i64>> {
        self.read(|conn| {
            Ok(conn.prepare_cached("SELECT MIN(effective_filetime) FROM alliance_applications WHERE state=?1")?.query_row([APPLICATION_ACCEPTED],
                |r| r.get(0),
            )?)
        })
    }
    pub fn settle_alliance_applications(&self, now: u64) -> Result<Vec<(i64, i64)>> {
        let now = id(now)?;
        self.alliance_edit(move |tx| {
            let due: Vec<(i64, i64)> = {
                // Only a live corporation outside any alliance can still join.
                let mut q = tx.prepare_cached("SELECT a.alliance_id,a.corporation_id FROM alliance_applications a
                     JOIN player_corporations p ON p.corporation_id=a.corporation_id AND p.deleted=0
                     JOIN corporation_affiliations f ON f.corporation_id=a.corporation_id AND f.alliance_id IS NULL
                     WHERE a.state=?1 AND a.effective_filetime<=?2")?;
                let rows = q.query_map(params![APPLICATION_ACCEPTED, now], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
                rows
            };
            for (alliance, corporation) in &due {
                tx.prepare_cached("UPDATE alliance_applications SET state=?3 WHERE alliance_id=?1 AND corporation_id=?2")?.execute(params![alliance, corporation, APPLICATION_EFFECTIVE])?;
                tx.prepare_cached("INSERT OR IGNORE INTO alliance_members VALUES(?1,?2,NULL,?3)")?.execute(params![alliance, corporation, now])?;
                set_affiliation(tx, *corporation, Some(*alliance), now)?;
            }
            Ok(due)
        })
    }
    pub fn declare_executor_support(&self, character: u64, chosen: i64) -> Result<ExecutorSupport> {
        let character = id(character)?;
        self.alliance_edit(move |tx| {
            let corporation = corporation_authority(tx, character)?;
            let alliance = alliance_of(tx, corporation)?.ok_or(Error::Refused("CrpAccessDenied"))?;
            let dictatorial: i64 = tx.prepare_cached("SELECT dictatorial FROM alliances WHERE alliance_id=?1")?.query_row([alliance], |r| r.get(0))?;
            let executor: Option<i64> = tx.prepare_cached("SELECT executor_corp_id FROM alliances WHERE alliance_id=?1")?.query_row([alliance], |r| r.get(0))?;
            if dictatorial != 0 && Some(chosen) != executor {
                return Err(Error::Refused("CanNotChooseExecutorAsDictatorial"));
            }
            let old_chosen: Option<i64> = tx.prepare_cached("SELECT chosen_executor_id FROM alliance_members WHERE alliance_id=?1 AND corporation_id=?2")?.query_row(params![alliance, corporation],
                |r| r.get(0),
            )?;
            tx.prepare_cached("UPDATE alliance_members SET chosen_executor_id=?3 WHERE alliance_id=?1 AND corporation_id=?2")?.execute(params![alliance, corporation, chosen])?;
            // The corporation most members support becomes the executor.
            let leader: Option<i64> = tx
                .prepare_cached("SELECT chosen_executor_id FROM alliance_members WHERE alliance_id=?1 AND chosen_executor_id IS NOT NULL GROUP BY chosen_executor_id ORDER BY COUNT(*) DESC,chosen_executor_id LIMIT 1")?.query_row([alliance],
                    |r| r.get(0),
                )
                .optional()?;
            if dictatorial == 0 && leader.is_some() && leader != executor {
                tx.prepare_cached("UPDATE alliances SET executor_corp_id=?2 WHERE alliance_id=?1")?.execute(params![alliance, leader])?;
            }
            Ok(ExecutorSupport {
                alliance,
                supporter: corporation,
                old_chosen,
                old_executor: executor,
                executor: if dictatorial == 0 { leader.or(executor) } else { executor },
            })
        })
    }
    /// Quit (the corporation's own director) or kick (the executor's). Returns the alliance.
    pub fn remove_alliance_member(&self, character: u64, corporation: i64, now: u64) -> Result<i64> {
        let (character, now) = (id(character)?, id(now)?);
        self.alliance_edit(move |tx| {
            let own = corporation_authority(tx, character)?;
            let alliance = alliance_of(tx, own)?.ok_or(Error::Refused("CrpAccessDenied"))?;
            let executor: Option<i64> = tx.prepare_cached("SELECT executor_corp_id FROM alliances WHERE alliance_id=?1")?.query_row([alliance], |r| r.get(0))?;
            if own != corporation && Some(own) != executor {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            tx.prepare_cached("DELETE FROM alliance_members WHERE alliance_id=?1 AND corporation_id=?2")?.execute(params![alliance, corporation])?;
            set_affiliation(tx, corporation, None, now)?;
            let left: i64 = tx.prepare_cached("SELECT COUNT(*) FROM alliance_members WHERE alliance_id=?1")?.query_row([alliance], |r| r.get(0))?;
            if left == 0 {
                tx.prepare_cached("UPDATE alliances SET deleted=1,executor_corp_id=NULL WHERE alliance_id=?1")?.execute([alliance])?;
                // A dissolved alliance's names are free again.
                super::name_keys::release(tx, super::name_keys::NameKind::Alliance, alliance)?;
                super::name_keys::release(tx, super::name_keys::NameKind::AllianceShortName, alliance)?;
            } else if Some(corporation) == executor {
                tx.prepare_cached("UPDATE alliances SET executor_corp_id=(SELECT corporation_id FROM alliance_members WHERE alliance_id=?1 ORDER BY start_filetime LIMIT 1) WHERE alliance_id=?1")?.execute([alliance],
                )?;
            }
            Ok(alliance)
        })
    }
    /// Returns the alliance and the relationship it replaced, if there was one.
    pub fn set_alliance_relationship(&self, character: u64, to: i64, relationship: Option<i64>) -> Result<(i64, Option<i64>)> {
        let character = id(character)?;
        self.alliance_edit(move |tx| {
            let corporation = corporation_authority(tx, character)?;
            let alliance = alliance_of(tx, corporation)?.ok_or(Error::Refused("CrpAccessDenied"))?;
            let previous: Option<i64> = tx
                .prepare_cached("SELECT relationship FROM alliance_relationships WHERE alliance_id=?1 AND to_id=?2")?.query_row(params![alliance, to],
                    |r| r.get(0),
                )
                .optional()?;
            match relationship {
                Some(value) => tx.prepare_cached("INSERT INTO alliance_relationships VALUES(?1,?2,?3) ON CONFLICT(alliance_id,to_id) DO UPDATE SET relationship=excluded.relationship")?.execute(params![alliance, to, value],
                )?,
                None => tx.prepare_cached("DELETE FROM alliance_relationships WHERE alliance_id=?1 AND to_id=?2")?.execute(params![alliance, to])?,
            };
            Ok((alliance, previous))
        })
    }
    /// Declare a war, paid from the master wallet of the corporation acting.
    pub fn declare_war(&self, character: u64, against: i64, now: u64) -> Result<(i64, i64)> {
        let (character, now) = (id(character)?, id(now)?);
        self.alliance_edit(move |tx| declare_war_in(tx, character, against, now))
    }
    /// Retract a war this side declared. It stays hostile for the day the client expects.
    pub fn retract_war(&self, character: u64, war: i64, now: u64) -> Result<RetractedWar> {
        let (character, now) = (id(character)?, id(now)?);
        self.alliance_edit(move |tx| {
            let corporation = corporation_authority(tx, character)?;
            let owner = war_owner(tx, corporation)?;
            let (declared_by, against): (i64, i64) = tx.prepare_cached("SELECT declared_by_id,against_id FROM owner_wars WHERE war_id=?1")?.query_row([war], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if owner != declared_by && owner != against {
                return Err(Error::Refused("NotYourWarToEnd"));
            }
            tx.prepare_cached("UPDATE owner_wars SET retracted=?2,retracted_by=?3,time_finished=?4 WHERE war_id=?1 AND retracted IS NULL")?.execute(params![war, now, owner, now + DAY],
            )?;
            tx.prepare_cached("SELECT time_declared,time_finished,retracted,retracted_by,billing_id,mutual FROM owner_wars WHERE war_id=?1")?.query_row([war],
                |r| {
                    Ok(RetractedWar {
                        war,
                        declared_by,
                        against,
                        declared: r.get(0)?,
                        finished: r.get(1)?,
                        retracted: r.get(2)?,
                        retracted_by: r.get(3)?,
                        bill: r.get(4)?,
                        mutual: r.get(5)?,
                    })
                },
            )
            .map_err(Into::into)
        })
    }
    /// Every war not retracted by `cutoff`.
    pub fn standing_wars(&self, cutoff: u64) -> Result<Vec<StandingWar>> {
        let cutoff = id(cutoff)?;
        self.read(move |conn| {
            let mut query = conn.prepare_cached(
                "SELECT declared_by_id,against_id,time_declared,retracted FROM owner_wars WHERE retracted IS NULL OR retracted>?1",
            )?;
            let rows = query.query_map([cutoff], |row| {
                let value = |column| row.get::<_, i64>(column).map(|value| value as u64);
                Ok(StandingWar {
                    declared_by: value(0)?,
                    against: value(1)?,
                    declared: value(2)?,
                    retracted: row.get::<_, Option<i64>>(3)?.map(|value| value as u64),
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }
    pub fn change_war_mutual(&self, character: u64, war: i64, mutual: bool) -> Result<WarChange> {
        let character = id(character)?;
        self.alliance_edit(move |tx| {
            let corporation = corporation_authority(tx, character)?;
            let owner = war_owner(tx, corporation)?;
            let (declared_by, against): (i64, i64) = tx.prepare_cached("SELECT declared_by_id,against_id FROM owner_wars WHERE war_id=?1")?.query_row([war], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if owner != against {
                return Err(Error::Refused("NotYourWarToEnd"));
            }
            tx.prepare_cached("UPDATE owner_wars SET mutual=?2 WHERE war_id=?1 AND retracted IS NULL")?.execute(params![war, i64::from(mutual)])?;
            Ok(WarChange { war, declared_by, against })
        })
    }
    pub fn join_militia(&self, character: u64, faction: i64, whole_alliance: bool, now: u64) -> Result<()> {
        let (character, now) = (id(character)?, id(now)?);
        self.alliance_edit(move |tx| {
            for corporation in militia_corporations(tx, character, whole_alliance)? {
                tx.prepare_cached("INSERT OR REPLACE INTO corporation_militia_enrollment VALUES(?1,?2,?3,?4)")?.execute(params![corporation, faction, MILITIA_JOINING, now + DAY],
                )?;
            }
            Ok(())
        })
    }
    pub fn leave_militia(&self, character: u64, whole_alliance: bool, now: u64) -> Result<()> {
        let (character, now) = (id(character)?, id(now)?);
        self.alliance_edit(move |tx| {
            for corporation in militia_corporations(tx, character, whole_alliance)? {
                tx.prepare_cached("UPDATE corporation_militia_enrollment SET status=?2,start_filetime=?3 WHERE corporation_id=?1 AND status=?4")?.execute(params![corporation, MILITIA_LEAVING, now + DAY, MILITIA_ACTIVE],
                )?;
            }
            Ok(())
        })
    }
    /// Take back a request to join, or a notice of leaving, before it takes effect.
    pub fn withdraw_militia(&self, character: u64, joining: bool, whole_alliance: bool, now: u64) -> Result<()> {
        let (character, now) = (id(character)?, id(now)?);
        self.alliance_edit(move |tx| {
            for corporation in militia_corporations(tx, character, whole_alliance)? {
                if joining {
                    tx.prepare_cached("DELETE FROM corporation_militia_enrollment WHERE corporation_id=?1 AND status=?2")?.execute(params![corporation, MILITIA_JOINING],
                    )?;
                } else {
                    tx.prepare_cached("UPDATE corporation_militia_enrollment SET status=?2,start_filetime=?3 WHERE corporation_id=?1 AND status=?4")?.execute(params![corporation, MILITIA_ACTIVE, now, MILITIA_LEAVING],
                    )?;
                }
            }
            Ok(())
        })
    }
    /// Apply a join or leave whose day has passed. Done when someone next looks, as with
    /// votes: nothing in the client depends on an earlier moment.
    pub fn settle_militia(&self, corporation: i64, now: i64) -> Result<Option<MilitiaSettled>> {
        self.alliance_edit(move |tx| {
            let row: Option<(i64, i64, i64)> = tx
                .prepare_cached("SELECT faction_id,status,start_filetime FROM corporation_militia_enrollment WHERE corporation_id=?1")?.query_row([corporation],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((faction, status, when)) = row else {
                return Ok(None);
            };
            if status == MILITIA_ACTIVE || when > now {
                return Ok(None);
            }
            let (old, new) = if status == MILITIA_JOINING {
                tx.prepare_cached("UPDATE corporation_militia_enrollment SET status=?2,start_filetime=?3 WHERE corporation_id=?1")?.execute(params![corporation, MILITIA_ACTIVE, now],
                )?;
                (None, Some(faction))
            } else {
                tx.prepare_cached("DELETE FROM corporation_militia_enrollment WHERE corporation_id=?1")?.execute([corporation])?;
                (Some(faction), None)
            };
            tx.prepare_cached("UPDATE corporation_affiliations SET war_faction_id=?2 WHERE corporation_id=?1")?.execute(params![corporation, new],
            )?;
            Ok(Some(MilitiaSettled { corporation, old, new }))
        })
    }
    /// Names and types for owners that are not characters, for the owner cache.
    pub fn organization_owners(&self, ids: Vec<u64>) -> Result<Vec<(u32, String, u32)>> {
        self.read(move |conn| {
            let mut out = Vec::new();
            let mut corporations = conn.prepare_cached("SELECT name FROM player_corporations WHERE corporation_id=?1")?;
            let mut alliances = conn.prepare_cached("SELECT name FROM alliances WHERE alliance_id=?1")?;
            for owner in ids {
                let owner = owner as i64;
                if crucysian_domain::ids::is_player_corporation(owner) {
                    if let Some(name) = corporations.query_row([owner], |r| r.get::<_, String>(0)).optional()? {
                        out.push((owner as u32, name, crucysian_domain::ids::CORPORATION_TYPE_ID as u32));
                    }
                } else if crucysian_domain::ids::is_alliance(owner)
                    && let Some(name) = alliances.query_row([owner], |r| r.get::<_, String>(0)).optional()?
                {
                    out.push((owner as u32, name, crucysian_domain::ids::ALLIANCE_TYPE_ID as u32));
                }
            }
            Ok(out)
        })
    }
}

pub mod queries {
    pub const ALLIANCE: &str = "SELECT a.alliance_id,a.name,p.short_name,a.executor_corp_id,a.creator_corp_id,a.creator_char_id,a.start_filetime,a.url,a.description,a.dictatorial,a.deleted FROM alliances a JOIN alliance_profiles p USING(alliance_id) WHERE a.alliance_id=?1";
    pub const RANKED: &str = "SELECT a.alliance_id,a.name,p.short_name,a.executor_corp_id,a.start_filetime,
        (SELECT COUNT(*) FROM alliance_members am JOIN current_corporation_memberships m ON m.corporation_id=am.corporation_id WHERE am.alliance_id=a.alliance_id) AS members
        FROM alliances a JOIN alliance_profiles p USING(alliance_id) WHERE a.deleted=0 ORDER BY members DESC LIMIT ?1";
    pub const MEMBERS: &str = "SELECT alliance_id,corporation_id,chosen_executor_id FROM alliance_members WHERE alliance_id=?1";
    pub const MILITIA_ENROLLMENT: &str = "SELECT faction_id,start_filetime,status FROM corporation_militia_enrollment WHERE corporation_id=?1";
    pub const MILITIA_HEADCOUNT: &str = "SELECT a.war_faction_id,COUNT(*) FROM current_corporation_memberships m JOIN corporation_affiliations a ON a.corporation_id=m.corporation_id WHERE a.war_faction_id IS NOT NULL GROUP BY a.war_faction_id";
    pub const CORPORATION_HEADCOUNT: &str = "SELECT COUNT(*) FROM current_corporation_memberships WHERE corporation_id=?1";
    pub const MEMBER_CORPORATIONS: &str = "SELECT corporation_id FROM alliance_members WHERE alliance_id=?1";
    pub const APPLICATIONS: &str = "SELECT alliance_id,corporation_id,application_text,state FROM alliance_applications WHERE alliance_id=?1";
    pub const CORPORATION_APPLICATIONS: &str = "SELECT alliance_id,corporation_id,application_text,state FROM alliance_applications WHERE corporation_id=?1";
    pub const RELATIONSHIPS: &str = "SELECT to_id,relationship FROM alliance_relationships WHERE alliance_id=?1";
    /// Newest first; the client reads the LAST record as the corporation's founding
    /// (00067:1777-1801), so a player corporation's history ends with it.
    pub const EMPLOYMENT: &str = "SELECT alliance_id,start_filetime,deleted FROM (
        SELECT e.alliance_id,e.start_filetime,COALESCE((SELECT a.deleted FROM alliances a WHERE a.alliance_id=e.alliance_id),0) AS deleted,e.record_id AS k
          FROM alliance_employment e WHERE e.corporation_id=?1
        UNION ALL SELECT NULL,created_filetime,0,0 FROM player_corporations WHERE corporation_id=?1)
        ORDER BY k DESC";
    pub const WARS: &str = "SELECT war_id,declared_by_id,against_id,time_declared,time_finished,retracted,retracted_by,billing_id,mutual FROM owner_wars WHERE declared_by_id=?1 OR against_id=?1";
    pub const ALLIANCE_ONLINE_CORPORATION_MEMBERS: &str = "SELECT m.character_id FROM alliance_members am JOIN current_corporation_memberships m ON m.corporation_id=am.corporation_id WHERE am.alliance_id=?1";
    pub const SHORT_NAME: &str = "SELECT alliance_id,short_name FROM alliance_profiles WHERE alliance_id=?1";
    pub const TICKER: &str = "SELECT corporation_id,ticker,shape1,shape2,shape3,color1,color2,color3 FROM player_corporations WHERE corporation_id=?1";
}

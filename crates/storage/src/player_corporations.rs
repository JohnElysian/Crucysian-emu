//! Player corporations: the corporation itself, its members' roles and titles, shares,
//! applications, bulletins, contacts, votes, recruitment and wallets. Wire shapes and
//! client rules come from the client's own code. SQLite is the only
//! authority; every method here is one transaction.
use super::{
    CharacterStateSnapshot, Error, Result, Storage,
    character_publication::TransitionPublication,
    character_services, characters,
    corporation_transitions::{MembershipBefore, MembershipExecution, MembershipRequest},
    id,
};
use rusqlite::{
    OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter, types::Value,
};

pub type Rows = Vec<Vec<Value>>;

// Target const values.
pub const ROLE_DIRECTOR: i64 = 1;
pub const ROLE_PERSONNEL_MANAGER: i64 = 128;
pub const ROLE_ACCOUNTANT: i64 = 256;
pub const ROLE_JUNIOR_ACCOUNTANT: i64 = 4503599627370496;
pub const ROLE_CHAT_MANAGER: i64 = 36028797018963968;
pub const ROLE_CAN_RENT_OFFICE: i64 = 562949953421312;
const ROLE_ACCOUNT_CAN_TAKE_1: i64 = 134217728;
/// Every role the target defines, as the CEO holds on founding.
pub const ALL_ROLES: i64 = 1
    | 128
    | 256
    | 512
    | 1024
    | 2048
    | 4096
    | (0x7F << 13)
    | (0x7F << 20)
    | (0x7F << 27)
    | 17179869184
    | 2199023255552
    | (0x7F << 42)
    | 562949953421312
    | 1125899906842624
    | 2251799813685248
    | 4503599627370496
    | 9007199254740992
    | 18014398509481984
    | 36028797018963968
    | 72057594037927936
    | 144115188075855872
    | 288230376151711744
    | 576460752303423488;
pub const STARTUP_COST_MINOR: i64 = 1_599_800_00;
pub const LOGO_CHANGE_COST_MINOR: i64 = 100_00;
const FOUNDING_SHARES: i64 = 1000;
/// The client's corporation name and ticker fields (`maxLength` 100 and 5).
pub const MAX_CORPORATION_NAME: usize = 100;
pub const MAX_TICKER: usize = 5;
const REF_CORP_AD_FEE: i64 = 86;
const REF_OFFICE_RENTAL: i64 = 13;
const REF_MEDAL_CREATION: i64 = 87;
const REF_MEDAL_ISSUING: i64 = 88;
// The flags the client's asset window groups by (00245:279). Nothing lists anything at
// location 10, which is where retired items stand.
pub const FLAG_IMPOUNDED: i64 = 72;
pub const FLAG_CORP_MARKET: i64 = 62;
const RETIRED_LOCATION: i64 = 10;
const MAX_ASSET_ROWS: usize = 200_000;
use crucysian_domain::ids::{OFFICE_FOLDER_TYPE_ID as TYPE_OFFICE_FOLDER, OFFICE_TYPE_ID as TYPE_OFFICE};
const REF_CORP_LOGO_CHANGE: i64 = 40;
const REF_CORP_REGISTRATION_FEE: i64 = 39;
const REF_PLAYER_DONATION: i64 = 10;
const REF_CORP_ACCOUNT_WITHDRAWAL: i64 = 37;
const REF_CORP_DIVIDEND: i64 = 38;
const REF_CORP_DIVISION_TRANSFER: i64 = 37;
pub const FIRST_DIVISION: i64 = 1000;
pub const LAST_DIVISION: i64 = 1006;
const SKILL_CORPORATION_MANAGEMENT: i64 = 3363;
const SKILL_MEGACORP_MANAGEMENT: i64 = 3364;
const SKILL_EMPIRE_CONTROL: i64 = 3365;
const SKILL_SOVEREIGNTY: i64 = 3731;
const SKILL_ETHNIC_RELATIONS: i64 = 3368;
pub const VOTE_CEO: i64 = 0;
pub const VOTE_WAR: i64 = 1;
pub const VOTE_SHARES: i64 = 2;
pub const VOTE_KICK: i64 = 3;
pub const VOTE_LOCKDOWN: i64 = 5;
pub const VOTE_UNLOCK: i64 = 6;
pub const APPLIED_BY_CHARACTER: i64 = 0;
pub const REJECTED_BY_CORPORATION: i64 = 4;
pub const ACCEPTED_BY_CORPORATION: i64 = 6;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    use crucysian_domain::ids::{CASH_ACCOUNT_KEYS, PLAYER_CORPORATIONS};
    let (corporations, last_corporation) = (PLAYER_CORPORATIONS.start, PLAYER_CORPORATIONS.end);
    let (first_key, last_key) = (CASH_ACCOUNT_KEYS.start(), CASH_ACCOUNT_KEYS.end());
    tx.execute_batch(&format!("
      CREATE TABLE player_corporations(
        corporation_id INTEGER PRIMARY KEY CHECK(corporation_id>={corporations} AND corporation_id<{last_corporation}),
        name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 100),
        ticker TEXT NOT NULL CHECK(length(ticker) BETWEEN 1 AND 5),
        description TEXT NOT NULL, url TEXT NOT NULL,
        ceo_id INTEGER, creator_id INTEGER NOT NULL REFERENCES characters(id),
        station_id INTEGER NOT NULL, shares INTEGER NOT NULL CHECK(shares>=0),
        member_limit INTEGER NOT NULL, allowed_races INTEGER NOT NULL,
        tax_rate REAL NOT NULL CHECK(tax_rate BETWEEN 0.0 AND 1.0),
        is_recruiting INTEGER NOT NULL CHECK(is_recruiting IN (0,1)),
        shape1 INTEGER, shape2 INTEGER, shape3 INTEGER,
        color1 INTEGER, color2 INTEGER, color3 INTEGER, typeface INTEGER,
        division1 TEXT NOT NULL DEFAULT '', division2 TEXT NOT NULL DEFAULT '', division3 TEXT NOT NULL DEFAULT '',
        division4 TEXT NOT NULL DEFAULT '', division5 TEXT NOT NULL DEFAULT '', division6 TEXT NOT NULL DEFAULT '',
        division7 TEXT NOT NULL DEFAULT '',
        wallet_division2 TEXT NOT NULL DEFAULT '', wallet_division3 TEXT NOT NULL DEFAULT '', wallet_division4 TEXT NOT NULL DEFAULT '',
        wallet_division5 TEXT NOT NULL DEFAULT '', wallet_division6 TEXT NOT NULL DEFAULT '', wallet_division7 TEXT NOT NULL DEFAULT '',
        deleted INTEGER NOT NULL DEFAULT 0 CHECK(deleted IN (0,1)),
        created_filetime INTEGER NOT NULL CHECK(created_filetime>0));
      CREATE UNIQUE INDEX player_corporation_name ON player_corporations(name COLLATE NOCASE) WHERE deleted=0;
      CREATE UNIQUE INDEX player_corporation_ticker ON player_corporations(ticker COLLATE NOCASE) WHERE deleted=0;
      CREATE TABLE corporation_wallets(
        corporation_id INTEGER NOT NULL REFERENCES player_corporations(corporation_id),
        account_key INTEGER NOT NULL CHECK(account_key BETWEEN {first_key} AND {last_key}),
        wallet_id INTEGER NOT NULL UNIQUE REFERENCES wallets(id),
        PRIMARY KEY(corporation_id,account_key));
      CREATE TABLE corporation_titles(
        corporation_id INTEGER NOT NULL, title_id INTEGER NOT NULL,
        name TEXT NOT NULL CHECK(length(name)<=100),
        roles INTEGER NOT NULL, grantable_roles INTEGER NOT NULL,
        roles_at_hq INTEGER NOT NULL, grantable_roles_at_hq INTEGER NOT NULL,
        roles_at_base INTEGER NOT NULL, grantable_roles_at_base INTEGER NOT NULL,
        roles_at_other INTEGER NOT NULL, grantable_roles_at_other INTEGER NOT NULL,
        PRIMARY KEY(corporation_id,title_id));
      CREATE TABLE corporation_shares(
        corporation_id INTEGER NOT NULL, shareholder_id INTEGER NOT NULL,
        shareholder_corporation_id INTEGER, shares INTEGER NOT NULL CHECK(shares>0),
        PRIMARY KEY(corporation_id,shareholder_id));
      CREATE INDEX corporation_shares_holder ON corporation_shares(shareholder_id);
      CREATE TABLE corporation_applications(
        corporation_id INTEGER NOT NULL, character_id INTEGER NOT NULL REFERENCES characters(id),
        application_text TEXT NOT NULL CHECK(length(application_text)<=1000),
        status INTEGER NOT NULL, application_filetime INTEGER NOT NULL,
        PRIMARY KEY(corporation_id,character_id));
      CREATE INDEX corporation_applications_character ON corporation_applications(character_id);
      CREATE TABLE owner_bulletins(
        bulletin_id INTEGER PRIMARY KEY AUTOINCREMENT, owner_id INTEGER NOT NULL,
        title TEXT NOT NULL CHECK(length(title) BETWEEN 1 AND 100),
        body TEXT NOT NULL CHECK(length(body) BETWEEN 1 AND 2000),
        edit_filetime INTEGER NOT NULL, edit_character_id INTEGER NOT NULL);
      CREATE INDEX owner_bulletins_owner ON owner_bulletins(owner_id);
      CREATE TABLE owner_contacts(
        owner_id INTEGER NOT NULL, contact_id INTEGER NOT NULL,
        relationship_id REAL NOT NULL, label_mask INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(owner_id,contact_id));
      CREATE TABLE owner_labels(
        owner_id INTEGER NOT NULL, label_id INTEGER NOT NULL,
        name TEXT NOT NULL, color INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(owner_id,label_id));
      CREATE TABLE corporation_vote_cases(
        vote_case_id INTEGER PRIMARY KEY AUTOINCREMENT, corporation_id INTEGER NOT NULL,
        vote_type INTEGER NOT NULL CHECK(vote_type BETWEEN 0 AND 6),
        vote_case_text TEXT NOT NULL, description TEXT NOT NULL,
        start_filetime INTEGER NOT NULL, end_filetime INTEGER NOT NULL,
        settled INTEGER NOT NULL DEFAULT 0);
      CREATE INDEX corporation_vote_cases_corporation ON corporation_vote_cases(corporation_id);
      CREATE TABLE corporation_vote_options(
        vote_case_id INTEGER NOT NULL REFERENCES corporation_vote_cases(vote_case_id), option_id INTEGER NOT NULL,
        option_text TEXT NOT NULL, parameter INTEGER NOT NULL, parameter1 INTEGER, parameter2 INTEGER,
        votes_for INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(vote_case_id,option_id));
      CREATE TABLE corporation_votes(
        vote_case_id INTEGER NOT NULL REFERENCES corporation_vote_cases(vote_case_id),
        character_id INTEGER NOT NULL REFERENCES characters(id), option_id INTEGER NOT NULL,
        weight INTEGER NOT NULL, PRIMARY KEY(vote_case_id,character_id));
      CREATE TABLE corporation_sanctioned_actions(
        vote_case_id INTEGER PRIMARY KEY REFERENCES corporation_vote_cases(vote_case_id),
        corporation_id INTEGER NOT NULL, vote_type INTEGER NOT NULL, option_id INTEGER NOT NULL,
        parameter INTEGER NOT NULL, parameter1 INTEGER, parameter2 INTEGER,
        expires INTEGER NOT NULL, acted_upon INTEGER NOT NULL DEFAULT 0, in_effect INTEGER NOT NULL DEFAULT 0,
        time_acted_upon INTEGER, time_rescended INTEGER);
      CREATE TABLE corporation_recruitment_ads(
        ad_id INTEGER PRIMARY KEY AUTOINCREMENT, corporation_id INTEGER NOT NULL, alliance_id INTEGER,
        type_mask INTEGER NOT NULL, title TEXT NOT NULL, description TEXT NOT NULL, channel_id INTEGER NOT NULL,
        create_filetime INTEGER NOT NULL, expiry_filetime INTEGER NOT NULL);
      CREATE INDEX corporation_recruitment_ads_corporation ON corporation_recruitment_ads(corporation_id);
      CREATE TABLE corporation_ad_recruiters(
        ad_id INTEGER NOT NULL REFERENCES corporation_recruitment_ads(ad_id), character_id INTEGER NOT NULL,
        PRIMARY KEY(ad_id,character_id));
      CREATE TABLE corporation_locked_items(
        corporation_id INTEGER NOT NULL, item_id INTEGER NOT NULL, type_id INTEGER NOT NULL,
        location_id INTEGER NOT NULL, flag_id INTEGER NOT NULL, PRIMARY KEY(corporation_id,item_id));
      CREATE TABLE corporation_audit_events(
        event_id INTEGER PRIMARY KEY AUTOINCREMENT, character_id INTEGER NOT NULL, corporation_id INTEGER,
        event_type INTEGER NOT NULL, event_filetime INTEGER NOT NULL);
      CREATE INDEX corporation_audit_events_character ON corporation_audit_events(character_id,event_filetime);
      CREATE TABLE corporation_role_history(
        change_id INTEGER PRIMARY KEY AUTOINCREMENT, character_id INTEGER NOT NULL, corporation_id INTEGER NOT NULL,
        issuer_id INTEGER NOT NULL, change_filetime INTEGER NOT NULL,
        old_roles INTEGER NOT NULL, new_roles INTEGER NOT NULL, grantable INTEGER NOT NULL);
      CREATE INDEX corporation_role_history_character ON corporation_role_history(character_id,change_filetime);
      CREATE TABLE general_wallet_journal(
        transaction_id INTEGER PRIMARY KEY CHECK(transaction_id>0),
        operation TEXT NOT NULL, wallet_id INTEGER NOT NULL,
        ref_type INTEGER NOT NULL CHECK(ref_type>0),
        owner_id1 INTEGER NOT NULL, owner_id2 INTEGER NOT NULL, reference_id INTEGER,
        reason TEXT, actor_id INTEGER NOT NULL,
        occurred_filetime INTEGER NOT NULL CHECK(occurred_filetime>0),
        balance_before INTEGER NOT NULL, balance_after INTEGER NOT NULL,
        UNIQUE(operation,wallet_id),
        FOREIGN KEY(operation,wallet_id) REFERENCES wallet_entries(op,wallet_id));
      CREATE INDEX general_wallet_journal_wallet ON general_wallet_journal(wallet_id,transaction_id);
      CREATE TRIGGER general_wallet_journal_no_update BEFORE UPDATE ON general_wallet_journal BEGIN SELECT RAISE(ABORT,'wallet journal immutable'); END;
      CREATE TRIGGER general_wallet_journal_no_delete BEFORE DELETE ON general_wallet_journal BEGIN SELECT RAISE(ABORT,'wallet journal immutable'); END;
      CREATE TRIGGER general_journal_finish AFTER INSERT ON general_wallet_journal BEGIN
        INSERT INTO wallet_history_permits VALUES(NEW.wallet_id);
        DELETE FROM wallet_balance_pending WHERE wallet_id=NEW.wallet_id;
        DELETE FROM wallet_history_permits WHERE wallet_id=NEW.wallet_id;
      END;"))?;
    Ok(())
}

/// A party to a money movement: a wallet and the owner named in the journal.
#[derive(Clone, Copy)]
pub struct Party {
    pub wallet: i64,
    pub owner: i64,
}
/// The wallet fees are paid into, which every service sink shares.
const SINK: i64 = 1000125;
/// What each of the world's treasuries opens with.
pub(crate) const TREASURY_OPENING_MINOR: i64 = 5_000_000_000_000_000;
pub struct LedgerEntry {
    pub ref_type: i64,
    pub amount_minor: i64,
    pub reference: Option<i64>,
    pub reason: Option<String>,
    pub actor: i64,
    pub now: i64,
}
fn ensure_wallet(tx: &Transaction<'_>, wallet: i64) -> Result<()> {
    tx.prepare_cached("INSERT INTO wallets(id,balance,allow_negative) SELECT ?1,0,0 WHERE NOT EXISTS(SELECT 1 FROM wallets WHERE id=?1)")?.execute([wallet],
    )?;
    tx.prepare_cached("INSERT INTO wallet_history_state(wallet_id,valid) SELECT ?1,1 WHERE NOT EXISTS(SELECT 1 FROM wallet_history_state WHERE wallet_id=?1)")?.execute([wallet],
    )?;
    Ok(())
}
/// Move ISK between two wallets inside the caller's transaction, journaled on both
/// sides. Every new money flow goes through here, so no flow can skip the history.
pub(crate) fn ledger_move(
    tx: &Transaction<'_>,
    from: Party,
    to: Party,
    entry: LedgerEntry,
) -> Result<(i64, i64)> {
    if entry.amount_minor <= 0 || from.wallet == to.wallet || entry.now <= 0 {
        return Err(Error::Invalid("invalid ledger movement"));
    }
    ensure_wallet(tx, from.wallet)?;
    ensure_wallet(tx, to.wallet)?;
    let balance = |wallet: i64| -> Result<i64> {
        Ok(
            tx.prepare_cached("SELECT balance FROM wallets WHERE id=?1")?.query_row([wallet], |r| {
                r.get(0)
            })?,
        )
    };
    let (from_before, to_before) = (balance(from.wallet)?, balance(to.wallet)?);
    let from_after = from_before
        .checked_sub(entry.amount_minor)
        .ok_or(Error::Invalid("wallet overflow"))?;
    let to_after = to_before
        .checked_add(entry.amount_minor)
        .ok_or(Error::Invalid("wallet overflow"))?;
    if from_after < 0 {
        return Err(Error::InsufficientIsk {
            balance_minor: from_before,
            amount_minor: entry.amount_minor,
        });
    }
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| Error::Invalid("ledger randomness unavailable"))?;
    let operation = format!(
        "ledger:{}",
        nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
    );
    tx.prepare_cached("UPDATE wallets SET balance=?2 WHERE id=?1")?.execute(params![from.wallet, from_after],
    )?;
    tx.prepare_cached("UPDATE wallets SET balance=?2 WHERE id=?1")?.execute(params![to.wallet, to_after],
    )?;
    tx.prepare_cached("INSERT INTO wallet_transfers(op,source,destination,amount) VALUES(?1,?2,?3,?4)")?.execute(params![operation, from.wallet, to.wallet, entry.amount_minor],
    )?;
    tx.prepare_cached("INSERT INTO wallet_entries(op,wallet_id,delta) VALUES(?1,?2,?3),(?1,?4,?5)")?.execute(params![
            operation,
            from.wallet,
            -entry.amount_minor,
            to.wallet,
            entry.amount_minor
        ],
    )?;
    for (wallet, before, after) in [
        (from.wallet, from_before, from_after),
        (to.wallet, to_before, to_after),
    ] {
        let journal = super::wallet_ledger::allocate_journal_id(tx)?;
        tx.prepare_cached("INSERT INTO general_wallet_journal VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)")?.execute(params![
                journal,
                operation,
                wallet,
                entry.ref_type,
                from.owner,
                to.owner,
                entry.reference,
                entry.reason,
                entry.actor,
                entry.now,
                before,
                after
            ],
        )?;
    }
    Ok((from_after, to_after))
}
pub(crate) fn character_party(tx: &Transaction<'_>, character: i64) -> Result<Party> {
    let wallet = tx
        .prepare_cached("SELECT wallet_id FROM character_wallets WHERE character_id=?1")?.query_row([character],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(Error::NotFound)?;
    Ok(Party {
        wallet,
        owner: character,
    })
}
/// A private wallet the world pays pilots from, opened at the first payment.
pub(crate) fn treasury_party(tx: &Transaction<'_>, wallet: i64, owner: i64) -> Result<Party> {
    tx.prepare_cached(
        "INSERT INTO wallets(id,balance,allow_negative) VALUES(?1,?2,0) ON CONFLICT(id) DO NOTHING",
    )?
    .execute(params![wallet, TREASURY_OPENING_MINOR])?;
    Ok(Party { wallet, owner })
}
pub(crate) fn sink_party(owner: i64) -> Party {
    Party {
        wallet: SINK,
        owner,
    }
}
pub(crate) fn division_party(tx: &Transaction<'_>, corporation: i64, key: i64) -> Result<Party> {
    let wallet = tx
        .prepare_cached("SELECT wallet_id FROM corporation_wallets WHERE corporation_id=?1 AND account_key=?2")?.query_row(params![corporation, key],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(Error::Refused("CrpAccessDenied"))?;
    Ok(Party {
        wallet,
        owner: corporation,
    })
}

/// A station's office folder, by the rule in `crucysian_domain::ids`.
fn office_folder_of(station: i64) -> Result<i64> {
    crucysian_domain::ids::office_folder_of(station)
        .ok_or(Error::Invalid("office folder for a non-station"))
}

/// Cancel and overdue expiry share the exact custody transition. Identities
/// remain auditable; contents move to the station's impound, never disappear.
pub(crate) fn end_office_lease(
    tx: &Transaction<'_>,
    corporation: i64,
    station: i64,
    office: i64,
) -> Result<()> {
    let held: Vec<(i64, i64)> = {
        let mut q = tx.prepare_cached("SELECT i.id,m.encoded_singleton FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.location_id=?1 AND i.owner_id=?2 ORDER BY i.id")?;
        q.query_map(params![office, corporation], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    for (item, singleton) in held {
        super::item_moves::set_stack_keeping_quantity(
            tx,
            item,
            station,
            FLAG_IMPOUNDED,
            singleton,
        )?;
    }
    // The station keeps its folder: other corporations' offices may stand in it.
    super::item_moves::set_stack_keeping_quantity(tx, office, RETIRED_LOCATION, 0, 1)?;
    tx.prepare_cached("UPDATE owner_bills SET cancelled_filetime=due_filetime WHERE office_id=?1 AND paid_filetime IS NULL AND cancelled_filetime IS NULL")?.execute([office])?;
    tx.prepare_cached("DELETE FROM station_office_leases WHERE office_id=?1")?.execute([office],
    )?;
    tx.prepare_cached("DELETE FROM office_rent_periods WHERE office_id=?1")?.execute([office],
    )?;
    Ok(())
}

/// What a caller is to their own corporation, read inside the transaction it guards.
pub(crate) struct Standing {
    pub(crate) corporation: i64,
    pub(crate) ceo: bool,
    pub(crate) roles: i64,
    /// Every role bit held in any mask, grantable included.
    pub(crate) held_roles: u64,
}
/// The quit rule, in one place: a member leaves only in stasis, holding no role in any
/// mask, and a CEO resigns first. `Some(bits still held)` refuses; the client's prompts
/// list those bits (`{rolelist}`, messages 257361 and 259869).
pub(crate) fn quit_refusal(tx: &Transaction<'_>, character: i64) -> Result<Option<u64>> {
    let who = standing(tx, character)?;
    Ok((who.ceo || who.held_roles != 0).then_some(who.held_roles))
}
pub(crate) fn standing(tx: &Transaction<'_>, character: i64) -> Result<Standing> {
    let membership = character_services::membership_in_transaction(tx, character)?;
    let corporation = id(membership.corporation_id)?;
    let ceo: Option<i64> = tx
        .prepare_cached("SELECT ceo_id FROM player_corporations WHERE corporation_id=?1")?.query_row([corporation],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(Standing {
        corporation,
        ceo: ceo == Some(character),
        roles: membership.roles.roles as i64,
        held_roles: membership.roles.held(),
    })
}
/// `session.corprole` here: a member's global roles and those of this location. The
/// client treats a director as holding everything, so the server does too.
pub(crate) fn local_roles(tx: &Transaction<'_>, character: i64, station: i64) -> Result<i64> {
    let membership = character_services::membership_in_transaction(tx, character)?;
    let roles = membership.roles;
    let hq: Option<i64> = tx
        .prepare_cached("SELECT station_id FROM player_corporations WHERE corporation_id=?1")?.query_row([membership.corporation_id as i64],
            |r| r.get(0),
        )
        .optional()?;
    let base: Option<i64> = tx
        .prepare_cached("SELECT base_id FROM corporation_member_metadata WHERE character_id=?1")?.query_row([character],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let here = if hq == Some(station) {
        roles.roles_at_hq
    } else if base == Some(station) {
        roles.roles_at_base
    } else {
        roles.roles_at_other
    };
    let held = (roles.roles | here) as i64;
    Ok(if held & ROLE_DIRECTOR != 0 {
        ALL_ROLES
    } else {
        held
    })
}
pub(crate) fn require_role(standing: &Standing, mask: i64, refusal: &'static str) -> Result<()> {
    if standing.ceo || standing.roles & (ROLE_DIRECTOR | mask) != 0 {
        Ok(())
    } else {
        Err(Error::Refused(refusal))
    }
}
fn require_player_corporation(corporation: i64) -> Result<()> {
    if crucysian_domain::ids::is_player_corporation(corporation) {
        Ok(())
    } else {
        Err(Error::Refused("CrpAccessDenied"))
    }
}
pub(crate) fn skill_level(tx: &Transaction<'_>, character: i64, skill: i64) -> Result<i64> {
    // A skill's rank is its dogma attribute 275.
    let level: Option<i64> = tx
        .prepare_cached("SELECT p.granted_level,p.sp,(SELECT a.value FROM static_cache_800006 a WHERE a.typeID=p.type_id AND a.attributeID=275)
             FROM skill_progress p WHERE p.character_id=?1 AND p.type_id=?2")?.query_row(params![character, skill],
            |r| {
                let (granted, sp, rank): (Option<i64>, f64, Option<f64>) = (r.get(0)?, r.get(1)?, r.get(2)?);
                Ok(granted.unwrap_or_else(|| {
                    (1..=5)
                        .take_while(|level| {
                            crucysian_domain::skills::skill_sp_threshold(rank.unwrap_or(1.0), *level)
                                .is_ok_and(|needed| sp >= needed as f64)
                        })
                        .count() as i64
                }))
            },
        )
        .optional()?;
    Ok(level.unwrap_or(0))
}
/// From the skills' published per-level member bonuses.
fn member_limit(tx: &Transaction<'_>, ceo: i64) -> Result<i64> {
    Ok(skill_level(tx, ceo, SKILL_CORPORATION_MANAGEMENT)? * 10
        + skill_level(tx, ceo, SKILL_MEGACORP_MANAGEMENT)? * 50
        + skill_level(tx, ceo, SKILL_EMPIRE_CONTROL)? * 200
        + skill_level(tx, ceo, SKILL_SOVEREIGNTY)? * 1000)
}
fn allowed_races(tx: &Transaction<'_>, ceo: i64, race: i64) -> Result<i64> {
    Ok(if skill_level(tx, ceo, SKILL_ETHNIC_RELATIONS)? > 0 {
        1 | 2 | 4 | 8
    } else {
        race
    })
}

/// One corporation application's columns, as the client's caches hold them.
#[derive(Clone)]
pub struct ApplicationRow {
    pub corporation: i64,
    pub character: i64,
    pub text: Option<String>,
    pub status: i64,
    pub filetime: i64,
}
/// An answered application, with the values it replaced so the change can be an update.
pub struct AnsweredApplication {
    pub corporation: i64,
    pub accepted: bool,
    /// The applicant's corporation before this answer.
    pub previous_corporation: i64,
    pub previous_status: i64,
    pub previous_text: Option<String>,
    pub previous_filetime: i64,
}

#[derive(Clone)]
pub struct NewCorporation {
    pub name: String,
    pub ticker: String,
    pub description: String,
    pub url: String,
    pub tax_rate: f64,
    pub shape: [Option<i64>; 3],
    pub color: [Option<i64>; 3],
    pub typeface: Option<i64>,
    pub recruiting: bool,
}
pub fn has_session_change(
    before: &MembershipBefore,
    after: &character_services::CurrentMembership,
) -> bool {
    before.membership.corporation_id != after.corporation_id
}

/// Change a member's corporation without a session transition of their own: they were
/// kicked or accepted while another session acted. `character_runtime`'s triggers move
/// their context on, and their session catches up through `OutboundHub::change_context`.
pub(crate) fn move_member(
    tx: &Transaction<'_>,
    character: i64,
    destination: i64,
    now: i64,
) -> Result<()> {
    let before = character_services::membership_in_transaction(tx, character)?;
    let from = id(before.corporation_id)?;
    if from == destination {
        return Ok(());
    }
    if now <= before.start_filetime as i64 {
        return Err(Error::Invalid("membership time must advance"));
    }
    super::corporation_transitions::move_membership(
        tx,
        character,
        from,
        destination,
        now,
        character_services::CorporationRoles::default(),
    )
}

impl Storage {
    /// Rows for one statement on a read snapshot. Fixed SQL borrows its literal;
    /// bounded queries with a dynamic number of placeholders can pass owned SQL.
    pub fn read_rows(
        &self,
        sql: impl Into<std::borrow::Cow<'static, str>>,
        values: Vec<Value>,
    ) -> Result<Rows> {
        let sql = sql.into();
        self.read(move |conn| {
            let mut statement = conn.prepare_cached(sql.as_ref())?;
            let width = statement.column_count();
            let mut rows = statement.query(params_from_iter(values))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(
                    (0..width)
                        .map(|i| row.get::<_, Value>(i))
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                );
            }
            Ok(out)
        })
    }
    fn edit<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = f(&tx)?;
            tx.commit()?;
            Ok(value)
        })
    }

    /// `AddCorporation`: found a corporation with the caller as CEO, through the shared
    /// membership transition so the session change is ordered like every other.
    pub fn found_corporation<P, F>(
        &self,
        request: MembershipRequest,
        fields: NewCorporation,
        prepare: F,
    ) -> Result<MembershipExecution<P>>
    where
        P: TransitionPublication,
        F: FnOnce(
                &CharacterStateSnapshot,
                &MembershipBefore,
                &character_services::CurrentMembership,
            ) -> Result<P>
            + Send
            + 'static,
    {
        let corporation = request.destination_corporation_id as i64;
        self.commit_corporation_membership(
            request,
            move |tx, before| {
                let character = before.character_id as i64;
                let current = standing(tx, character)?;
                if current.ceo {
                    return Err(Error::Refused("CEOCannotCreateCorporation"));
                }
                if skill_level(tx, character, SKILL_CORPORATION_MANAGEMENT)? < 1 {
                    return Err(Error::Refused("PlayerCantCreateCorporation"));
                }
                if fields.name.trim().is_empty() {
                    return Err(Error::Refused("EnterCorporationName"));
                }
                if fields.ticker.trim().is_empty() {
                    return Err(Error::Refused("EnterTickerName"));
                }
                // The client's own field limits, in its units (UTF-16).
                use crucysian_domain::text::utf16_len;
                use super::text_limits::{CORPORATION_DESCRIPTION, CORPORATION_URL};
                super::fits(&fields.description, CORPORATION_DESCRIPTION, "corporation description too long")?;
                super::fits(&fields.url, CORPORATION_URL, "corporation URL too long")?;
                if utf16_len(&fields.name) > MAX_CORPORATION_NAME {
                    return Err(Error::Refused("CorpNameInvalidMaxLength"));
                }
                if utf16_len(&fields.ticker) > MAX_TICKER {
                    return Err(Error::Refused("CorpTickerNameInvalid"));
                }
                use super::name_keys::{NameKind, owner};
                if owner(tx, NameKind::Corporation, &fields.name)?.is_some() {
                    return Err(Error::Refused("CorpNameInvalidTaken"));
                }
                if owner(tx, NameKind::Ticker, &fields.ticker)?.is_some() {
                    return Err(Error::Refused("CorpTickerNameInvalidTaken"));
                }
                let now = request.now_filetime as i64;
                tx.prepare_cached("INSERT INTO corporation_affiliations VALUES(?1,NULL,NULL,NULL,1)")?.execute([corporation])?;
                let limit = member_limit(tx, character)?.max(1);
                let races = allowed_races(tx, character, before.race_id as i64)?;
                tx.prepare_cached("INSERT INTO player_corporations(corporation_id,name,ticker,description,url,ceo_id,creator_id,station_id,shares,member_limit,allowed_races,tax_rate,is_recruiting,shape1,shape2,shape3,color1,color2,color3,typeface,created_filetime)
                     VALUES(?1,?2,?3,?4,?5,?6,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)")?.execute(params![corporation, fields.name, fields.ticker, fields.description, fields.url, character,
                        before.docked_station()? as i64, FOUNDING_SHARES, limit, races, fields.tax_rate.clamp(0.0, 1.0),
                        i64::from(fields.recruiting), fields.shape[0], fields.shape[1], fields.shape[2],
                        fields.color[0], fields.color[1], fields.color[2], fields.typeface, now],
                )?;
                if !super::name_keys::claim(tx, super::name_keys::NameKind::Corporation, &fields.name, corporation)?
                    || !super::name_keys::claim(tx, super::name_keys::NameKind::Ticker, &fields.ticker, corporation)?
                {
                    return Err(Error::Refused("CorpNameInvalidTaken"));
                }
                for key in FIRST_DIVISION..=LAST_DIVISION {
                    let wallet = corporation * 10 + (key - FIRST_DIVISION);
                    ensure_wallet(tx, wallet)?;
                    tx.prepare_cached("INSERT INTO corporation_wallets VALUES(?1,?2,?3)")?.execute(params![corporation, key, wallet])?;
                }
                tx.prepare_cached("INSERT INTO corporation_shares VALUES(?1,?2,NULL,?3)")?.execute(params![corporation, character, FOUNDING_SHARES],
                )?;
                ledger_move(tx, character_party(tx, character)?, sink_party(1000125), LedgerEntry {
                    ref_type: REF_CORP_REGISTRATION_FEE,
                    amount_minor: STARTUP_COST_MINOR,
                    reference: None,
                    reason: None,
                    actor: character,
                    now,
                })?;
                for event in [12, 16] {
                    tx.prepare_cached("INSERT INTO corporation_audit_events(character_id,corporation_id,event_type,event_filetime) VALUES(?1,?2,?3,?4)")?.execute(params![character, corporation, event, now],
                    )?;
                }
                Ok(None)
            },
            prepare,
            Some(ceo_roles()),
        )
    }
    pub fn next_corporation_id(&self) -> Result<u64> {
        self.read(|conn| {
            let last: Option<i64> = conn.prepare_cached("SELECT MAX(corporation_id) FROM player_corporations")?.query_row([],
                |r| r.get(0),
            )?;
            Ok(last.map_or(crucysian_domain::ids::FIRST_PLAYER_CORPORATION, |id| id + 1) as u64)
        })
    }
    pub fn update_corporation(
        &self,
        character: u64,
        description: String,
        url: String,
        tax_rate: f64,
        recruiting: bool,
    ) -> Result<i64> {
        use super::text_limits::{CORPORATION_DESCRIPTION, CORPORATION_URL};
        super::fits(&description, CORPORATION_DESCRIPTION, "corporation description too long")?;
        super::fits(&url, CORPORATION_URL, "corporation URL too long")?;
        let character = id(character)?;
        self.edit(move |tx| {
            let who = standing(tx, character)?;
            require_player_corporation(who.corporation)?;
            require_role(&who, ROLE_DIRECTOR, "OnlyCEOOrEquivCanEditCorp")?;
            tx.prepare_cached("UPDATE player_corporations SET description=?2,url=?3,tax_rate=?4,is_recruiting=?5 WHERE corporation_id=?1")?.execute(params![who.corporation, description, url, tax_rate.clamp(0.0, 1.0), i64::from(recruiting)],
            )?;
            Ok(who.corporation)
        })
    }
    /// The logo fee comes out of the master wallet: the client calls it a cost to the
    /// corporation and shows it to whoever edits, who need not have the money themselves.
    pub fn update_corporation_logo(
        &self,
        character: u64,
        shape: [Option<i64>; 3],
        color: [Option<i64>; 3],
        typeface: Option<i64>,
        now: u64,
    ) -> Result<i64> {
        let (character, now) = (id(character)?, id(now)?);
        self.edit(move |tx| {
            let who = standing(tx, character)?;
            require_player_corporation(who.corporation)?;
            require_role(&who, ROLE_DIRECTOR, "OnlyCEOOrEquivCanEditCorp")?;
            ledger_move(tx, division_party(tx, who.corporation, FIRST_DIVISION)?, sink_party(1000125), LedgerEntry {
                ref_type: REF_CORP_LOGO_CHANGE,
                amount_minor: LOGO_CHANGE_COST_MINOR,
                reference: None,
                reason: None,
                actor: character,
                now,
            })?;
            tx.prepare_cached("UPDATE player_corporations SET shape1=?2,shape2=?3,shape3=?4,color1=?5,color2=?6,color3=?7,typeface=?8 WHERE corporation_id=?1")?.execute(params![who.corporation, shape[0], shape[1], shape[2], color[0], color[1], color[2], typeface],
            )?;
            Ok(who.corporation)
        })
    }
    pub fn update_corporation_divisions(
        &self,
        character: u64,
        divisions: [String; 7],
        wallets: [String; 6],
    ) -> Result<i64> {
        let character = id(character)?;
        self.edit(move |tx| {
            let who = standing(tx, character)?;
            require_player_corporation(who.corporation)?;
            if !who.ceo {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            tx.prepare_cached("UPDATE player_corporations SET division1=?2,division2=?3,division3=?4,division4=?5,division5=?6,division6=?7,division7=?8,wallet_division2=?9,wallet_division3=?10,wallet_division4=?11,wallet_division5=?12,wallet_division6=?13,wallet_division7=?14 WHERE corporation_id=?1")?.execute(params![who.corporation, divisions[0], divisions[1], divisions[2], divisions[3], divisions[4], divisions[5], divisions[6],
                    wallets[0], wallets[1], wallets[2], wallets[3], wallets[4], wallets[5]],
            )?;
            Ok(who.corporation)
        })
    }
    pub fn update_corporation_abilities(&self, character: u64) -> Result<(i64, i64, i64)> {
        let character = id(character)?;
        self.edit(move |tx| {
            let who = standing(tx, character)?;
            require_player_corporation(who.corporation)?;
            if !who.ceo {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            let race: i64 = tx.prepare_cached("SELECT race_id FROM character_profiles WHERE character_id=?1")?.query_row([character], |r| r.get(0))?;
            let (limit, races) = (member_limit(tx, character)?.max(1), allowed_races(tx, character, race)?);
            tx.prepare_cached("UPDATE player_corporations SET member_limit=?2,allowed_races=?3 WHERE corporation_id=?1")?.execute(params![who.corporation, limit, races])?;
            Ok((who.corporation, limit, races))
        })
    }
    /// Apply one member edit. `None` leaves a value alone. Returns the member's corporation
    /// and whether anything session-visible changed.
    pub fn update_member(&self, issuer: u64, edit: MemberEdit, now: u64) -> Result<MemberEdited> {
        let (issuer, now) = (id(issuer)?, id(now)?);
        self.edit(move |tx| apply_member_edit(tx, issuer, &edit, now))
    }
    pub fn update_members(
        &self,
        issuer: u64,
        edits: Vec<MemberEdit>,
        now: u64,
    ) -> Result<Vec<MemberEdited>> {
        let (issuer, now) = (id(issuer)?, id(now)?);
        self.edit(move |tx| {
            edits
                .iter()
                .map(|edit| apply_member_edit(tx, issuer, edit, now))
                .collect()
        })
    }
    pub fn set_corporation_account_key(&self, character: u64, key: i64) -> Result<i64> {
        let character = id(character)?;
        if !(FIRST_DIVISION..=LAST_DIVISION).contains(&key) {
            return Err(Error::Invalid("account key"));
        }
        self.edit(move |tx| {
            let old: i64 = tx.prepare_cached("SELECT account_key FROM corporation_member_metadata WHERE character_id=?1")?.query_row([character],
                |r| r.get(0),
            )?;
            tx.prepare_cached("UPDATE corporation_member_metadata SET account_key=?2 WHERE character_id=?1")?.execute(params![character, key],
            )?;
            Ok(old)
        })
    }
    /// Remove a member. A CEO cannot leave without resigning; a director needs roles
    /// removed first. `destination` is the kicked pilot's NPC corporation.
    pub fn kick_member(&self, issuer: u64, target: u64, destination: u64, now: u64) -> Result<i64> {
        let (issuer, target, destination, now) =
            (id(issuer)?, id(target)?, id(destination)?, id(now)?);
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            let them = standing(tx, target)?;
            if who.corporation != them.corporation {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            require_player_corporation(them.corporation)?;
            if them.ceo {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            require_role(&who, ROLE_DIRECTOR, "CrpAccessDenied")?;
            move_member(tx, target, destination, now)?;
            tx.prepare_cached("INSERT INTO corporation_audit_events(character_id,corporation_id,event_type,event_filetime) VALUES(?1,?2,14,?3)")?.execute(params![target, them.corporation, now],
            )?;
            Ok(them.corporation)
        })
    }
    /// `None` when the member may leave now, else every role bit they still hold
    /// (see `quit_refusal`).
    pub fn can_leave_corporation(&self, character: u64) -> Result<Option<u64>> {
        let character = id(character)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            quit_refusal(&tx, character)
        })
    }
    pub fn resign_ceo(
        &self,
        character: u64,
        successor: Option<u64>,
        now: u64,
    ) -> Result<ResignOutcome> {
        let (character, now) = (id(character)?, id(now)?);
        let successor = successor.map(id).transpose()?;
        self.edit(move |tx| {
            let who = standing(tx, character)?;
            if !who.ceo {
                return Err(Error::Refused("OnlyCEOCanResign"));
            }
            let candidates = potential_ceos(tx, who.corporation, character)?;
            let Some(next) = successor else {
                if candidates.is_empty() {
                    let others: i64 = tx.prepare_cached("SELECT COUNT(*) FROM current_corporation_memberships WHERE corporation_id=?1 AND character_id<>?2")?.query_row(params![who.corporation, character],
                        |r| r.get(0),
                    )?;
                    if others > 0 {
                        return Err(Error::Refused("CrpDestroyNonEmptyCorpWarning"));
                    }
                    return Ok(ResignOutcome::LastMember { corporation: who.corporation });
                }
                return Ok(ResignOutcome::Candidates(candidates));
            };
            if !candidates.contains(&next) {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            install_ceo(tx, who.corporation, character, next, now)?;
            Ok(ResignOutcome::Replaced { corporation: who.corporation, successor: next })
        })
    }
    pub fn can_kick(&self, issuer: u64, target: u64) -> Result<bool> {
        let (issuer, target) = (id(issuer)?, id(target)?);
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let (who, them) = (standing(&tx, issuer)?, standing(&tx, target)?);
            Ok(who.corporation == them.corporation
                && !them.ceo
                && (who.ceo || who.roles & ROLE_DIRECTOR != 0)
                && (who.ceo || them.roles & ROLE_DIRECTOR == 0))
        })
    }
    /// A character's bloodline, which is public and decides their fallback corporation.
    pub fn character_identity_snapshot_public(&self, character: u64) -> Result<u64> {
        let character = id(character)?;
        self.read(move |conn| {
            let bloodline: i64 = conn.prepare_cached("SELECT bloodline_id FROM character_profiles WHERE character_id=?1")?.query_row([character],
                |r| r.get(0),
            )?;
            Ok(bloodline as u64)
        })
    }
    pub fn corporation_alliance(&self, corporation: i64) -> Result<Option<i64>> {
        self.read(move |conn| {
            let alliance: Option<Option<i64>> = conn
                .prepare_cached("SELECT alliance_id FROM corporation_affiliations WHERE corporation_id=?1")?.query_row([corporation],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(alliance.flatten())
        })
    }
    /// Rent an office for the caller's corporation. It is an item in the station, with
    /// the folder its hangar divisions hang from.
    pub fn rent_office(
        &self,
        character: u64,
        station: u64,
        cost_minor: i64,
        capacity: u32,
        now: u64,
    ) -> Result<(i64, i64, i64)> {
        let (character, station, now) = (id(character)?, id(station)?, id(now)?);
        self.edit(move |tx| {
            let who = standing(tx, character)?;
            require_player_corporation(who.corporation)?;
            require_role(&who, ROLE_CAN_RENT_OFFICE, "CrpAccessDenied")?;
            let leased: i64 = tx.prepare_cached("SELECT count(*) FROM station_office_leases WHERE station_id=?1")?.query_row([station], |r| r.get(0))?;
            if leased >= i64::from(capacity) {
                return Err(Error::Refused("NoOfficesAreAvailableForRenting"));
            }
            let own: i64 = tx.prepare_cached("SELECT count(*) FROM station_office_leases WHERE station_id=?1 AND corporation_id=?2")?.query_row(params![station, who.corporation], |r| r.get(0))?;
            if own > 0 {
                return Err(Error::Refused("RentingYouHaveAnOfficeHere"));
            }
            let station_owner: i64 = tx.prepare_cached("SELECT ownerID FROM static_npcStations WHERE stationID=?1")?.query_row([station], |r| r.get(0))?;
            ledger_move(tx, division_party(tx, who.corporation, FIRST_DIVISION)?, sink_party(station_owner), LedgerEntry {
                ref_type: REF_OFFICE_RENTAL,
                amount_minor: cost_minor,
                reference: None,
                reason: None,
                actor: character,
                now,
            })?;
            let check = characters::StaticIdCheck::load(tx)?;
            let office = characters::allocate_skill_item(tx, &check)?;
            // The folder stands in the station and each office in the folder (00339:739).
            // A station has one, the station's own, in the target's folder range (00682:1286).
            let folder = office_folder_of(station)?;
            let exists: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE id=?1)")?.query_row([folder], |r| r.get(0))?;
            let mut placed = vec![(office, TYPE_OFFICE, who.corporation, folder)];
            if !exists {
                placed.push((folder, TYPE_OFFICE_FOLDER, station_owner, station));
            }
            for (item, type_id, owner, location) in placed {
                tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,1)")?.execute(params![item, type_id, owner, location])?;
                tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,0,1)")?.execute([item])?;
                tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([item])?;
            }
            tx.prepare_cached("INSERT INTO station_office_leases(office_id,station_id,corporation_id,office_folder_id,created_filetime) VALUES(?1,?2,?3,?4,?5)")?.execute(params![office, station, who.corporation, folder, now],
            )?;
            super::bills::start_rent(tx, office, now, cost_minor)?;
            Ok((who.corporation, office, folder))
        })
    }
    /// Giving up an office impounds what is left in it, and the corporation can pay to
    /// have it returned once it rents here again.
    pub fn cancel_office(&self, character: u64, station: u64) -> Result<(i64, i64)> {
        let (character, station) = (id(character)?, id(station)?);
        self.edit(move |tx| {
            let who = standing(tx, character)?;
            require_role(&who, ROLE_DIRECTOR, "CrpAccessDenied")?;
            let lease: Option<i64> = tx
                .prepare_cached("SELECT office_id FROM station_office_leases WHERE corporation_id=?1 AND station_id=?2")?.query_row(params![who.corporation, station],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(office) = lease else {
                return Err(Error::Refused("CrpAccessDenied"));
            };
            end_office_lease(tx, who.corporation, station, office)?;
            Ok((who.corporation,office))
        })
    }
    /// Impounded property comes back into division one of this station's office.
    pub fn recover_impounded(
        &self,
        character: u64,
        station: u64,
        cost_minor: i64,
        now: u64,
    ) -> Result<()> {
        let (character, station, now) = (id(character)?, id(station)?, id(now)?);
        self.edit(move |tx| {
            let who = standing(tx, character)?;
            require_role(&who, ROLE_DIRECTOR, "CrpJunkOnlyAvailableToDirector")?;
            let office: Option<i64> = tx
                .prepare_cached("SELECT office_id FROM station_office_leases WHERE corporation_id=?1 AND station_id=?2")?.query_row(params![who.corporation, station],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(office) = office else {
                return Err(Error::Refused("OpenCorpHangarNoHangar"));
            };
            let held: Vec<(i64, i64)> = {
                let mut q = tx.prepare_cached("SELECT i.id,m.encoded_singleton FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.location_id=?1 AND i.owner_id=?2 AND m.flag_id=?3")?;
                let rows = q.query_map(params![station, who.corporation, FLAG_IMPOUNDED], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<std::result::Result<_, _>>()?
            };
            if held.is_empty() {
                return Err(Error::Refused("OpenCorpHangarNoHangar"));
            }
            let station_owner: i64 = tx.prepare_cached("SELECT ownerID FROM static_npcStations WHERE stationID=?1")?.query_row([station], |r| r.get(0))?;
            ledger_move(tx, division_party(tx, who.corporation, FIRST_DIVISION)?, sink_party(station_owner), LedgerEntry {
                ref_type: REF_OFFICE_RENTAL,
                amount_minor: cost_minor,
                reference: None,
                reason: None,
                actor: character,
                now,
            })?;
            for (item, singleton) in held {
                super::item_moves::set_stack_keeping_quantity(tx, item, office, 4, singleton)?;
            }
            Ok(())
        })
    }
    /// Stations where a corporation holds stacks the asset search matches.
    pub fn search_corporate_assets(
        &self,
        corporation: i64,
        flag: Option<i64>,
        category: Option<i64>,
        group: Option<i64>,
        type_id: Option<i64>,
        quantity: i64,
    ) -> Result<Vec<i64>> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let (place, flagged) = if flag.is_some() { ("i.location_id", "m.flag_id=?2") } else { ("l.station_id", "?2 IS NULL") };
            let office = if flag.is_some() { "LEFT JOIN station_office_leases l ON 0" } else { "JOIN station_office_leases l ON l.office_id=i.location_id" };
            let sql = format!(
                "SELECT DISTINCT {place} FROM items i JOIN item_metadata m ON m.item_id=i.id
                 JOIN static_cache_600004 t ON t.typeID=i.type_id JOIN static_cache_600002 g ON g.groupID=t.groupID
                 {office}
                 WHERE i.owner_id=?1 AND {flagged}
                 AND (?3 IS NULL OR g.categoryID=?3) AND (?4 IS NULL OR t.groupID=?4) AND (?5 IS NULL OR i.type_id=?5)
                 AND i.quantity>=?6 LIMIT 4096"
            );
            let found = {
                let mut q = tx.prepare(&sql)?;
                let rows = q.query_map(params![corporation, flag, category, group, type_id, quantity], |r| r.get(0))?;
                rows.collect::<std::result::Result<Vec<i64>, _>>()?
            };
            tx.commit()?;
            Ok(found)
        })
    }
    /// What a corporation's asset window lists under a place, as inventory rows.
    pub fn require_corporation_asset_reader(&self, character: u64, corporation: i64) -> Result<()> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let who = standing(&tx, id(character)?)?;
            if who.corporation != corporation {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            require_role(
                &who,
                ROLE_ACCOUNTANT | ROLE_JUNIOR_ACCOUNTANT,
                "CrpAccessDenied",
            )
        })
    }
    pub fn corporate_assets_at(
        &self,
        character: u64,
        corporation: u64,
        location: u64,
        which: &'static str,
    ) -> Result<Vec<crate::inventory::InventoryItem>> {
        let (corporation, location) = (id(corporation)?, id(location)?);
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let who=standing(&tx,id(character)?)?;
            if who.corporation!=corporation as i64 { return Err(Error::Refused("CrpAccessDenied")); }
            require_role(&who,ROLE_ACCOUNTANT|ROLE_JUNIOR_ACCOUNTANT,"CrpAccessDenied")?;
            let mut places: Vec<(i64, Option<i64>)> = Vec::new();
            match which {
                "offices" => {
                    let office: Option<i64> = tx
                        .prepare_cached("SELECT office_id FROM station_office_leases WHERE corporation_id=?1 AND station_id=?2")?.query_row(params![corporation, location],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if let Some(office) = office {
                        places.push((office, None));
                    }
                }
                "junk" => places.push((location, Some(FLAG_IMPOUNDED))),
                "deliveries" => places.push((location, Some(FLAG_CORP_MARKET))),
                _ => {}
            }
            let mut items = Vec::new();
            for (place, flag) in places {
                let (found, _) = crate::inventory::read_location(&tx, corporation, place, 0, MAX_ASSET_ROWS)?;
                items.extend(found.into_iter().filter(|item| flag.is_none_or(|flag| i64::from(item.flag_id) == flag)));
            }
            tx.commit()?;
            Ok(items)
        })
    }
    pub fn move_corporation_hq(&self, character: u64, station: u64) -> Result<(i64, i64)> {
        let (character, station) = (id(character)?, id(station)?);
        self.edit(move |tx| {
            let who = standing(tx, character)?;
            require_player_corporation(who.corporation)?;
            require_role(&who, ROLE_DIRECTOR, "CrpAccessDenied")?;
            let old: i64 = tx.prepare_cached("SELECT station_id FROM player_corporations WHERE corporation_id=?1")?.query_row([who.corporation],
                |r| r.get(0),
            )?;
            tx.prepare_cached("UPDATE player_corporations SET station_id=?2 WHERE corporation_id=?1")?.execute(params![who.corporation, station],
            )?;
            Ok((who.corporation, old))
        })
    }
    /// A personnel manager's master wallet must cover a medal charge before the client
    /// is asked to confirm it: it shows a shortfall's amounts only then (00356:50, :130).
    pub fn require_medal_funds(&self, character: u64, cost_minor: i64) -> Result<()> {
        let character = id(character)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let who = standing(&tx, character)?;
            require_player_corporation(who.corporation)?;
            require_role(&who, ROLE_PERSONNEL_MANAGER, "CrpAccessDenied")?;
            let wallet = division_party(&tx, who.corporation, FIRST_DIVISION)?.wallet;
            let balance: i64 =
                tx.prepare_cached("SELECT balance FROM wallets WHERE id=?1")?.query_row([wallet], |r| r.get(0))?;
            if balance < cost_minor {
                return Err(Error::InsufficientIsk {
                    balance_minor: balance,
                    amount_minor: cost_minor,
                });
            }
            Ok(())
        })
    }
    /// A medal definition with its graphic layers, paid for from the master wallet.
    pub fn create_medal(
        &self,
        character: u64,
        title: String,
        description: String,
        parts: Vec<MedalPart>,
        cost_minor: i64,
        now: u64,
    ) -> Result<(i64, i64)> {
        let (character, now) = (id(character)?, id(now)?);
        self.edit(move |tx| {
            let who = standing(tx, character)?;
            require_player_corporation(who.corporation)?;
            require_role(&who, ROLE_PERSONNEL_MANAGER, "CrpAccessDenied")?;
            ledger_move(tx, division_party(tx, who.corporation, FIRST_DIVISION)?, sink_party(1000125), LedgerEntry {
                ref_type: REF_MEDAL_CREATION,
                amount_minor: cost_minor,
                reference: None,
                reason: None,
                actor: character,
                now,
            })?;
            tx.prepare_cached("INSERT INTO medal_definitions(corporation_id,title,description,created_filetime,creator_id) VALUES(?1,?2,?3,?4,?5)")?.execute(params![who.corporation, title, description, now, character],
            )?;
            let medal = tx.last_insert_rowid();
            for (layer, part) in parts.iter().enumerate() {
                tx.prepare_cached("INSERT INTO medal_graphics VALUES(?1,?2,?3,?4,?5)")?.execute(params![medal, part.part, layer as i64, part.graphic, part.color],
                )?;
            }
            Ok((who.corporation, medal))
        })
    }
    pub fn give_medal(
        &self,
        character: u64,
        medal: i64,
        recipients: Vec<i64>,
        reason: String,
        cost_each_minor: i64,
        now: u64,
    ) -> Result<()> {
        let (character, now) = (id(character)?, id(now)?);
        self.edit(move |tx| {
            let who = standing(tx, character)?;
            require_role(&who, ROLE_PERSONNEL_MANAGER, "CrpAccessDenied")?;
            let owner: i64 = tx.prepare_cached("SELECT corporation_id FROM medal_definitions WHERE medal_id=?1")?.query_row([medal], |r| r.get(0))?;
            if owner != who.corporation {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            let total = cost_each_minor.saturating_mul(recipients.len() as i64);
            ledger_move(tx, division_party(tx, who.corporation, FIRST_DIVISION)?, sink_party(1000125), LedgerEntry {
                ref_type: REF_MEDAL_ISSUING,
                amount_minor: total,
                reference: None,
                reason: None,
                actor: character,
                now,
            })?;
            for recipient in recipients {
                tx.prepare_cached("INSERT INTO character_medal_awards(character_id,medal_id,issued_filetime,issuer_id,reason,status) VALUES(?1,?2,?3,?4,?5,2)")?.execute(params![recipient, medal, now, character, reason],
                )?;
            }
            Ok(())
        })
    }
    /// Needs the Corporation Management skill and nobody already sitting as CEO here.
    pub fn member_can_run_for_ceo(&self, character: u64) -> Result<bool> {
        let character = id(character)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let who = standing(&tx, character)?;
            Ok(!who.ceo && skill_level(&tx, character, SKILL_CORPORATION_MANAGEMENT)? > 0)
        })
    }
    pub fn potential_ceo_count(&self, character: u64) -> Result<i64> {
        let character = id(character)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let who = standing(&tx, character)?;
            Ok(potential_ceos(&tx, who.corporation, character)?.len() as i64)
        })
    }
    pub fn delete_empty_corporation(&self, corporation: i64) -> Result<()> {
        self.edit(move |tx| {
            let members: i64 = tx.prepare_cached("SELECT COUNT(*) FROM current_corporation_memberships WHERE corporation_id=?1")?.query_row([corporation],
                |r| r.get(0),
            )?;
            if members == 0 {
                tx.prepare_cached("UPDATE player_corporations SET deleted=1,ceo_id=NULL WHERE corporation_id=?1")?.execute([corporation],
                )?;
                // A disbanded corporation's name and ticker are free again.
                super::name_keys::release(tx, super::name_keys::NameKind::Corporation, corporation)?;
                super::name_keys::release(tx, super::name_keys::NameKind::Ticker, corporation)?;
            }
            Ok(())
        })
    }

    pub fn insert_application(
        &self,
        character: u64,
        corporation: u64,
        text: String,
        now: u64,
    ) -> Result<()> {
        let (character, corporation, now) = (id(character)?, id(corporation)?, id(now)?);
        self.edit(move |tx| {
            let who = standing(tx, character)?;
            if who.corporation == corporation {
                return Err(Error::Refused("CanNotJoinCorpAlreadyAMember"));
            }
            if who.ceo {
                return Err(Error::Refused("CeoCanNotJoinACorp"));
            }
            require_player_corporation(corporation)?;
            tx.prepare_cached("INSERT INTO corporation_applications VALUES(?1,?2,?3,?4,?5) ON CONFLICT(corporation_id,character_id) DO UPDATE SET application_text=excluded.application_text,status=excluded.status,application_filetime=excluded.application_filetime")?.execute(params![corporation, character, text, APPLIED_BY_CHARACTER, now],
            )?;
            tx.prepare_cached("INSERT INTO corporation_audit_events(character_id,corporation_id,event_type,event_filetime) VALUES(?1,?2,15,?3)")?.execute(params![character, corporation, now],
            )?;
            Ok(())
        })
    }
    /// A personnel manager's answer. Accepting moves the applicant at once: the client
    /// has no step for them to confirm, though the status for it exists.
    pub fn answer_application(
        &self,
        issuer: u64,
        applicant: u64,
        text: String,
        status: i64,
        now: u64,
    ) -> Result<AnsweredApplication> {
        let (issuer, applicant, now) = (id(issuer)?, id(applicant)?, id(now)?);
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            require_player_corporation(who.corporation)?;
            require_role(&who, ROLE_PERSONNEL_MANAGER, "CrpAccessDenied")?;
            let previous: (i64, Option<String>, i64) = tx
                .prepare_cached("SELECT status,application_text,application_filetime FROM corporation_applications WHERE corporation_id=?1 AND character_id=?2")?.query_row(params![who.corporation, applicant],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .ok_or(Error::NotFound)?;
            tx.prepare_cached("UPDATE corporation_applications SET status=?3,application_text=?4,application_filetime=?5 WHERE corporation_id=?1 AND character_id=?2")?.execute(params![who.corporation, applicant, status, text, now],
            )?;
            let accepted = status == ACCEPTED_BY_CORPORATION;
            let previous_corporation = character_services::membership_in_transaction(tx, applicant)?
                .corporation_id as i64;
            if accepted {
                let (members, limit): (i64, i64) = tx.prepare_cached("SELECT (SELECT COUNT(*) FROM current_corporation_memberships WHERE corporation_id=?1),member_limit FROM player_corporations WHERE corporation_id=?1")?.query_row([who.corporation],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if members >= limit {
                    return Err(Error::Refused("CrpMemberLimitReached"));
                }
                move_member(tx, applicant, who.corporation, now)?;
                tx.prepare_cached("INSERT INTO corporation_audit_events(character_id,corporation_id,event_type,event_filetime) VALUES(?1,?2,44,?3)")?.execute(params![applicant, who.corporation, now],
                )?;
                // The join consumes the application. Left behind, the client would find it
                // and open it instead of letting the pilot apply again (00069:518).
                tx.prepare_cached("DELETE FROM corporation_applications WHERE corporation_id=?1 AND character_id=?2")?.execute(params![who.corporation, applicant],
                )?;
            }
            Ok(AnsweredApplication {
                corporation: who.corporation,
                accepted,
                previous_corporation,
                previous_status: previous.0,
                previous_text: previous.1,
                previous_filetime: previous.2,
            })
        })
    }
    /// Returns the row it removed, if there was one, so the removal can be announced.
    pub fn delete_application(&self, issuer: u64, corporation: u64, applicant: u64) -> Result<Option<ApplicationRow>> {
        let (issuer, corporation, applicant) = (id(issuer)?, id(corporation)?, id(applicant)?);
        self.edit(move |tx| {
            if issuer != applicant {
                let who = standing(tx, issuer)?;
                if who.corporation != corporation {
                    return Err(Error::Refused("CrpAccessDenied"));
                }
                require_role(&who, ROLE_PERSONNEL_MANAGER, "CrpAccessDenied")?;
            }
            let removed = tx
                .prepare_cached("SELECT application_text,status,application_filetime FROM corporation_applications WHERE corporation_id=?1 AND character_id=?2")?.query_row(params![corporation, applicant],
                    |r| Ok(ApplicationRow { corporation, character: applicant, text: r.get(0)?, status: r.get(1)?, filetime: r.get(2)? }),
                )
                .optional()?;
            tx.prepare_cached("DELETE FROM corporation_applications WHERE corporation_id=?1 AND character_id=?2")?.execute(params![corporation, applicant],
            )?;
            Ok(removed)
        })
    }

    /// Saves titles and returns each one's previous name and masks, an unsaved slot
    /// reading as blank with zero masks, as GetTitles shows it.
    pub fn update_titles(&self, issuer: u64, titles: Vec<TitleEdit>) -> Result<TitlesSaved> {
        let issuer = id(issuer)?;
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            require_player_corporation(who.corporation)?;
            require_role(&who, ROLE_DIRECTOR, "CrpAccessDenied")?;
            // Holders' session roles include their titles', so note them before and after.
            let holders: Vec<i64> = {
                let mut q = tx.prepare_cached("SELECT character_id FROM corporation_member_metadata WHERE corporation_id=?1 AND title_mask<>zeroblob(8)")?;
                let rows = q.query_map([who.corporation], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
                rows
            };
            let mut before = Vec::with_capacity(holders.len());
            for holder in &holders {
                let direct = character_services::membership_in_transaction(tx, *holder)?.roles;
                before.push((*holder, direct, effective_roles(tx, *holder, direct)?));
            }
            let mut changed = Vec::with_capacity(titles.len());
            for title in titles {
                if title.title_id <= 0 || title.title_id > 32768 || title.title_id & (title.title_id - 1) != 0 {
                    return Err(Error::Invalid("title identity"));
                }
                // The client strips Director from titles before sending; never store it.
                let m = title.masks.map(|mask| mask & !ROLE_DIRECTOR);
                let previous: Option<(String, [i64; 8])> = tx
                    .prepare_cached("SELECT name,roles,grantable_roles,roles_at_hq,grantable_roles_at_hq,roles_at_base,grantable_roles_at_base,roles_at_other,grantable_roles_at_other
                         FROM corporation_titles WHERE corporation_id=?1 AND title_id=?2")?.query_row(params![who.corporation, title.title_id],
                        |r| Ok((r.get(0)?, [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?])),
                    )
                    .optional()?;
                let (old_name, old) = previous.unwrap_or_default();
                changed.push(TitleChanged {
                    title_id: title.title_id,
                    old_name,
                    new_name: title.name.clone(),
                    old,
                    new: m,
                });
                tx.prepare_cached("INSERT INTO corporation_titles VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
                     ON CONFLICT(corporation_id,title_id) DO UPDATE SET name=excluded.name,roles=excluded.roles,grantable_roles=excluded.grantable_roles,roles_at_hq=excluded.roles_at_hq,grantable_roles_at_hq=excluded.grantable_roles_at_hq,roles_at_base=excluded.roles_at_base,grantable_roles_at_base=excluded.grantable_roles_at_base,roles_at_other=excluded.roles_at_other,grantable_roles_at_other=excluded.grantable_roles_at_other")?.execute(params![who.corporation, title.title_id, title.name, m[0], m[1], m[2], m[3], m[4], m[5], m[6], m[7]],
                )?;
            }
            let mut holders = Vec::new();
            for (character, direct, old) in before {
                let new = effective_roles(tx, character, direct)?;
                if new != old {
                    holders.push(RolesMoved { character, old, new });
                }
            }
            Ok(TitlesSaved { corporation: who.corporation, titles: changed, holders })
        })
    }
    pub fn delete_title(&self, issuer: u64, title: i64) -> Result<i64> {
        let issuer = id(issuer)?;
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            require_role(&who, ROLE_DIRECTOR, "CrpAccessDenied")?;
            tx.prepare_cached("DELETE FROM corporation_titles WHERE corporation_id=?1 AND title_id=?2")?.execute(params![who.corporation, title],
            )?;
            Ok(who.corporation)
        })
    }

    pub fn add_bulletin(
        &self,
        issuer: u64,
        owner: i64,
        title: String,
        body: String,
        existing: Option<i64>,
        seen: Option<i64>,
        now: u64,
    ) -> Result<()> {
        use super::text_limits::{BULLETIN_BODY, BULLETIN_TITLE};
        super::fits(&title, BULLETIN_TITLE, "bulletin title too long")?;
        super::fits(&body, BULLETIN_BODY, "bulletin too long")?;
        let (issuer, now) = (id(issuer)?, id(now)?);
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            require_role(&who, ROLE_CHAT_MANAGER, "CrpAccessDenied")?;
            if title.is_empty() || body.is_empty() {
                return Err(Error::Refused("CorpBulletinMustFillIn"));
            }
            match existing {
                Some(bulletin) => {
                    let changed = tx.prepare_cached("UPDATE owner_bulletins SET title=?3,body=?4,edit_filetime=?5,edit_character_id=?6 WHERE bulletin_id=?1 AND owner_id=?2 AND (?7 IS NULL OR edit_filetime=?7)")?.execute(params![bulletin, owner, title, body, now, issuer, seen],
                    )?;
                    if changed == 0 {
                        return Err(Error::Refused("CorpBulletinNotFound"));
                    }
                }
                None => {
                    let count: i64 = tx.prepare_cached("SELECT COUNT(*) FROM owner_bulletins WHERE owner_id=?1")?.query_row([owner], |r| r.get(0))?;
                    if count >= 10 {
                        return Err(Error::Refused("CorpTooManyBulletins"));
                    }
                    tx.prepare_cached("INSERT INTO owner_bulletins(owner_id,title,body,edit_filetime,edit_character_id) VALUES(?1,?2,?3,?4,?5)")?.execute(params![owner, title, body, now, issuer],
                    )?;
                }
            }
            Ok(())
        })
    }
    pub fn delete_bulletin(&self, issuer: u64, owner: i64, bulletin: i64) -> Result<()> {
        let issuer = id(issuer)?;
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            require_role(&who, ROLE_CHAT_MANAGER, "CrpAccessDenied")?;
            tx.prepare_cached("DELETE FROM owner_bulletins WHERE bulletin_id=?1 AND owner_id=?2")?.execute(params![bulletin, owner],
            )?;
            Ok(())
        })
    }

    /// One contact change for a corporation or alliance. `relationship` None removes it.
    pub fn set_owner_contacts(
        &self,
        owner: i64,
        contacts: Vec<i64>,
        relationship: Option<f64>,
    ) -> Result<()> {
        self.edit(move |tx| {
            for contact in contacts {
                match relationship {
                    Some(value) => {
                        tx.prepare_cached("INSERT INTO owner_contacts(owner_id,contact_id,relationship_id) VALUES(?1,?2,?3) ON CONFLICT(owner_id,contact_id) DO UPDATE SET relationship_id=excluded.relationship_id")?.execute(params![owner, contact, value],
                        )?;
                    }
                    None => {
                        tx.prepare_cached("DELETE FROM owner_contacts WHERE owner_id=?1 AND contact_id=?2")?.execute(params![owner, contact])?;
                    }
                }
            }
            Ok(())
        })
    }
    pub fn create_owner_label(&self, owner: i64, name: String, color: i64) -> Result<i64> {
        self.edit(move |tx| {
            let used: i64 = tx.prepare_cached("SELECT COALESCE(SUM(label_id),0) FROM owner_labels WHERE owner_id=?1")?.query_row([owner],
                |r| r.get(0),
            )?;
            let label = (0..63)
                .map(|bit| 1_i64 << bit)
                .find(|bit| used & bit == 0)
                .ok_or(Error::Refused("CrpAccessDenied"))?;
            tx.prepare_cached("INSERT INTO owner_labels VALUES(?1,?2,?3,?4)")?.execute(params![owner, label, name, color],
            )?;
            Ok(label)
        })
    }
    pub fn edit_owner_label(
        &self,
        owner: i64,
        label: i64,
        name: Option<String>,
        color: Option<i64>,
    ) -> Result<()> {
        self.edit(move |tx| {
            tx.prepare_cached("UPDATE owner_labels SET name=COALESCE(?3,name),color=COALESCE(?4,color) WHERE owner_id=?1 AND label_id=?2")?.execute(params![owner, label, name, color],
            )?;
            Ok(())
        })
    }
    pub fn delete_owner_label(&self, owner: i64, label: i64) -> Result<()> {
        self.edit(move |tx| {
            tx.prepare_cached("DELETE FROM owner_labels WHERE owner_id=?1 AND label_id=?2")?.execute(params![owner, label],
            )?;
            tx.prepare_cached("UPDATE owner_contacts SET label_mask=label_mask&~?2 WHERE owner_id=?1")?.execute(params![owner, label],
            )?;
            Ok(())
        })
    }
    pub fn assign_owner_labels(
        &self,
        owner: i64,
        contacts: Vec<i64>,
        mask: i64,
        add: bool,
    ) -> Result<()> {
        self.edit(move |tx| {
            for contact in contacts {
                let sql = if add {
                    "UPDATE owner_contacts SET label_mask=label_mask|?3 WHERE owner_id=?1 AND contact_id=?2"
                } else {
                    "UPDATE owner_contacts SET label_mask=label_mask&~?3 WHERE owner_id=?1 AND contact_id=?2"
                };
                tx.execute(sql, params![owner, contact, mask])?;
            }
            Ok(())
        })
    }

    /// Shares move only between real holdings. `company` takes them from the corporation's
    /// own holding; otherwise from the caller's. Returns (from holder, its balance after,
    /// to holder, its balance after) for the two `OnShareChange` events.
    pub fn move_shares(
        &self,
        issuer: u64,
        corporation: i64,
        company: bool,
        to: i64,
        count: i64,
    ) -> Result<SharesMoved> {
        let issuer = id(issuer)?;
        if count <= 0 {
            return Err(Error::Invalid("share count"));
        }
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            let from = if company {
                require_role(&who, ROLE_DIRECTOR, "CrpAccessDenied")?;
                who.corporation
            } else {
                issuer
            };
            let held: i64 = tx
                .prepare_cached("SELECT shares FROM corporation_shares WHERE corporation_id=?1 AND shareholder_id=?2")?.query_row(params![corporation, from], |r| r.get(0))
                .optional()?
                .unwrap_or(0);
            if held < count {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            if held == count {
                tx.prepare_cached("DELETE FROM corporation_shares WHERE corporation_id=?1 AND shareholder_id=?2")?.execute(params![corporation, from])?;
            } else {
                tx.prepare_cached("UPDATE corporation_shares SET shares=shares-?3 WHERE corporation_id=?1 AND shareholder_id=?2")?.execute(params![corporation, from, count])?;
            }
            let holder_corporation = crucysian_domain::ids::is_player_corporation(to).then_some(to);
            tx.prepare_cached("INSERT INTO corporation_shares VALUES(?1,?2,?3,?4) ON CONFLICT(corporation_id,shareholder_id) DO UPDATE SET shares=shares+excluded.shares")?.execute(params![corporation, to, holder_corporation, count],
            )?;
            let to_after: i64 = tx.prepare_cached("SELECT shares FROM corporation_shares WHERE corporation_id=?1 AND shareholder_id=?2")?.query_row(params![corporation, to], |r| r.get(0))?;
            Ok(SharesMoved { from, from_after: held - count, to, to_after, from_before: held, to_before: to_after - count })
        })
    }
    /// Pay out of the master wallet, per share to shareholders or equally to members.
    pub fn pay_dividend(
        &self,
        issuer: u64,
        to_shareholders: bool,
        amount_minor: i64,
        now: u64,
    ) -> Result<(i64, Vec<i64>)> {
        let (issuer, now) = (id(issuer)?, id(now)?);
        if amount_minor <= 0 {
            return Err(Error::Refused("CorpHasNoMoneyToPayoutDividends"));
        }
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            if !who.ceo {
                return Err(Error::Refused("OnlyCEOCanPayoutDividends"));
            }
            let weights: Vec<(i64, i64)> = if to_shareholders {
                let mut q = tx.prepare_cached("SELECT shareholder_id,shares FROM corporation_shares WHERE corporation_id=?1 AND shareholder_id<>?1 AND shareholder_corporation_id IS NULL")?;
                let rows = q.query_map([who.corporation], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
                rows
            } else {
                let mut q = tx.prepare_cached("SELECT character_id,1 FROM current_corporation_memberships WHERE corporation_id=?1")?;
                let rows = q.query_map([who.corporation], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
                rows
            };
            let total: i64 = weights.iter().map(|w| w.1).sum();
            if total == 0 {
                return Err(Error::Refused("CorpHasNoMoneyToPayoutDividends"));
            }
            let master = division_party(tx, who.corporation, FIRST_DIVISION)?;
            let mut paid = Vec::with_capacity(weights.len());
            for (recipient, weight) in weights {
                let share = i64::try_from(i128::from(amount_minor) * i128::from(weight) / i128::from(total))
                    .map_err(|_| Error::Invalid("dividend overflow"))?;
                if share > 0 {
                    ledger_move(tx, master, character_party(tx, recipient)?, LedgerEntry {
                        ref_type: REF_CORP_DIVIDEND,
                        amount_minor: share,
                        reference: None,
                        reason: None,
                        actor: issuer,
                        now,
                    })?;
                    paid.push(recipient);
                }
            }
            Ok((who.corporation, paid))
        })
    }
    /// `GiveCashFromCorpAccount`, gated by the division's take role.
    pub fn give_cash_from_corporation(
        &self,
        issuer: u64,
        to: i64,
        amount_minor: i64,
        from_key: i64,
        to_key: Option<i64>,
        reason: String,
        now: u64,
    ) -> Result<CorpCash> {
        let (issuer, now) = (id(issuer)?, id(now)?);
        if !(FIRST_DIVISION..=LAST_DIVISION).contains(&from_key) {
            return Err(Error::Invalid("account key"));
        }
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            require_player_corporation(who.corporation)?;
            let role = ROLE_ACCOUNT_CAN_TAKE_1 << (from_key - FIRST_DIVISION);
            if !who.ceo && who.roles & (ROLE_DIRECTOR | role) == 0 {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            let from = division_party(tx, who.corporation, from_key)?;
            let destination = if to == who.corporation {
                division_party(tx, who.corporation, to_key.unwrap_or(FIRST_DIVISION))?
            } else if crucysian_domain::ids::is_player_corporation(to) {
                division_party(tx, to, FIRST_DIVISION)?
            } else {
                character_party(tx, to)?
            };
            let ref_type = if to == who.corporation {
                REF_CORP_DIVISION_TRANSFER
            } else {
                REF_CORP_ACCOUNT_WITHDRAWAL
            };
            let (from_after, to_after) = ledger_move(
                tx,
                from,
                destination,
                LedgerEntry {
                    ref_type,
                    amount_minor,
                    // A corporation withdrawal names who made it as argID1 (00920:152).
                    reference: Some(issuer),
                    reason: Some(reason),
                    actor: issuer,
                    now,
                },
            )?;
            Ok(CorpCash {
                corporation: who.corporation,
                from_key,
                from_after,
                to_key,
                to_after,
            })
        })
    }
    /// `GiveCash` from a pilot to a corporation division.
    pub fn give_cash_to_corporation(
        &self,
        issuer: u64,
        corporation: i64,
        to_key: i64,
        amount_minor: i64,
        reason: String,
        now: u64,
    ) -> Result<(i64, i64)> {
        let (issuer, now) = (id(issuer)?, id(now)?);
        self.edit(move |tx| {
            ledger_move(
                tx,
                character_party(tx, issuer)?,
                division_party(tx, corporation, to_key)?,
                LedgerEntry {
                    ref_type: REF_PLAYER_DONATION,
                    amount_minor,
                    reference: None,
                    reason: Some(reason),
                    actor: issuer,
                    now,
                },
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_vote_case(
        &self,
        issuer: u64,
        corporation: i64,
        kind: i64,
        text: String,
        description: String,
        options: Vec<VoteOption>,
        start: i64,
        end: i64,
    ) -> Result<VoteCase> {
        let issuer = id(issuer)?;
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            if who.corporation != corporation {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            if kind != VOTE_CEO {
                require_role(&who, ROLE_DIRECTOR, "CrpOnlyDirectorsCanProposeVotes")?;
            }
            tx.prepare_cached("INSERT INTO corporation_vote_cases(corporation_id,vote_type,vote_case_text,description,start_filetime,end_filetime) VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![corporation, kind, text, description, start, end],
            )?;
            let case = tx.last_insert_rowid();
            for (index, option) in options.iter().enumerate() {
                tx.prepare_cached("INSERT INTO corporation_vote_options(vote_case_id,option_id,option_text,parameter,parameter1,parameter2) VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![case, index as i64, option.text, option.parameter, option.parameter1, option.parameter2],
                )?;
            }
            Ok(VoteCase { id: case, options })
        })
    }
    /// A share is a vote. Returns the votes now behind that option.
    pub fn insert_vote(
        &self,
        character: u64,
        corporation: i64,
        case: i64,
        option: i64,
        now: i64,
    ) -> Result<(i64, i64)> {
        let character = id(character)?;
        self.edit(move |tx| {
            let (end, owner): (i64, i64) = tx
                .prepare_cached("SELECT end_filetime,corporation_id FROM corporation_vote_cases WHERE vote_case_id=?1")?.query_row([case], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?
                .ok_or(Error::NotFound)?;
            if owner != corporation || now >= end {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            let weight: i64 = tx
                .prepare_cached("SELECT shares FROM corporation_shares WHERE corporation_id=?1 AND shareholder_id=?2")?.query_row(params![corporation, character], |r| r.get(0))
                .optional()?
                .unwrap_or(0);
            if weight == 0 {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            tx.prepare_cached("INSERT INTO corporation_votes VALUES(?1,?2,?3,?4)")?.execute(params![case, character, option, weight],
            )?;
            tx.prepare_cached("UPDATE corporation_vote_options SET votes_for=votes_for+?3 WHERE vote_case_id=?1 AND option_id=?2")?.execute(params![case, option, weight],
            )?;
            let total: i64 = tx.prepare_cached("SELECT votes_for FROM corporation_vote_options WHERE vote_case_id=?1 AND option_id=?2")?.query_row(params![case, option], |r| r.get(0))?;
            // Old and new totals: the vote weighs the voter's shares.
            Ok((total - weight, total))
        })
    }
    /// When the next open vote case ends, for the maintenance clock.
    pub fn next_vote_deadline(&self) -> Result<Option<i64>> {
        self.read(|conn| {
            Ok(conn.prepare_cached("SELECT MIN(end_filetime) FROM corporation_vote_cases WHERE settled=0")?.query_row([],
                |r| r.get(0),
            )?)
        })
    }
    /// Close every case past its end into a sanctioned action for its winning option. The
    /// maintenance clock calls this at the deadline, as Tranquility closed votes on
    /// schedule; a read never settles anything.
    pub fn settle_vote_cases(&self, now: i64) -> Result<Vec<CeoElected>> {
        self.edit(move |tx| {
            let mut elected = Vec::new();
            let due: Vec<(i64, i64, i64)> = {
                let mut q = tx.prepare_cached("SELECT vote_case_id,corporation_id,vote_type FROM corporation_vote_cases WHERE settled=0 AND end_filetime<=?1")?;
                let rows = q.query_map([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
                rows
            };
            for (case, corporation, kind) in due {
                let winner: Option<(i64, i64, Option<i64>, Option<i64>)> = tx
                    .prepare_cached("SELECT option_id,parameter,parameter1,parameter2 FROM corporation_vote_options WHERE vote_case_id=?1 ORDER BY votes_for DESC,option_id LIMIT 1")?.query_row([case],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?;
                if let Some((option, parameter, parameter1, parameter2)) = winner {
                    // Thirty days to act, the same window the UI offers for a vote's run.
                    let expires = now + 30 * (crucysian_domain::clock::FILETIME_DAY as i64);
                    tx.prepare_cached("INSERT OR IGNORE INTO corporation_sanctioned_actions(vote_case_id,corporation_id,vote_type,option_id,parameter,parameter1,parameter2,expires) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")?.execute(params![case, corporation, kind, option, parameter, parameter1, parameter2, expires],
                    )?;
                    // An election takes effect by itself; only the others wait on the CEO
                    // (00078:251). A winner who has since left the corporation wins nothing.
                    if kind == VOTE_CEO && parameter > 0 {
                        let still_here: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM current_corporation_memberships WHERE character_id=?1 AND corporation_id=?2)")?.query_row(params![parameter, corporation],
                            |r| r.get(0),
                        )?;
                        let old: Option<i64> = tx.prepare_cached("SELECT ceo_id FROM player_corporations WHERE corporation_id=?1")?.query_row([corporation], |r| r.get(0))?;
                        if let (true, Some(old)) = (still_here && old != Some(parameter), old) {
                            install_ceo(tx, corporation, old, parameter, now)?;
                            tx.prepare_cached("UPDATE corporation_sanctioned_actions SET acted_upon=1,in_effect=1,time_acted_upon=?2 WHERE vote_case_id=?1")?.execute(params![case, now],
                            )?;
                            elected.push(CeoElected { corporation, old, new: parameter });
                        }
                    }
                }
                tx.prepare_cached("UPDATE corporation_vote_cases SET settled=1 WHERE vote_case_id=?1")?.execute([case])?;
            }
            Ok(elected)
        })
    }
    pub fn implement_sanctioned_action(
        &self,
        issuer: u64,
        case: i64,
        in_effect: bool,
        now: i64,
    ) -> Result<SanctionedAction> {
        let issuer = id(issuer)?;
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            if !who.ceo {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            let row: Option<(i64, i64, i64, i64, Option<i64>)> = tx
                .prepare_cached("SELECT corporation_id,vote_type,parameter,expires,parameter1 FROM corporation_sanctioned_actions WHERE vote_case_id=?1 AND acted_upon=0")?.query_row([case],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            let (corporation, kind, parameter, expires, parameter1) = row.ok_or(Error::NotFound)?;
            if corporation != who.corporation || now >= expires {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            tx.prepare_cached("UPDATE corporation_sanctioned_actions SET acted_upon=1,in_effect=?2,time_acted_upon=?3 WHERE vote_case_id=?1")?.execute(params![case, i64::from(in_effect), now],
            )?;
            if in_effect && kind == VOTE_SHARES {
                tx.prepare_cached("UPDATE player_corporations SET shares=shares+?2 WHERE corporation_id=?1")?.execute(params![corporation, parameter])?;
                tx.prepare_cached("INSERT INTO corporation_shares VALUES(?1,?1,?1,?2) ON CONFLICT(corporation_id,shareholder_id) DO UPDATE SET shares=shares+excluded.shares")?.execute(params![corporation, parameter],
                )?;
            }
            if in_effect && kind == VOTE_LOCKDOWN {
                if let Some(type_id) = parameter1 {
                    tx.prepare_cached("INSERT OR IGNORE INTO corporation_locked_items SELECT ?1,?2,?3,location_id,COALESCE((SELECT flag_id FROM item_metadata WHERE item_id=?2),0) FROM items WHERE id=?2")?.execute(params![corporation, parameter, type_id],
                    )?;
                }
            }
            if in_effect && kind == VOTE_UNLOCK {
                tx.prepare_cached("DELETE FROM corporation_locked_items WHERE corporation_id=?1 AND item_id=?2")?.execute(params![corporation, parameter])?;
            }
            // Declared in this transaction: a corporation that cannot pay has not acted.
            let war = if in_effect && kind == VOTE_WAR && parameter > 0 {
                Some(super::alliances::declare_war_in(tx, issuer, parameter, now)?)
            } else {
                None
            };
            Ok(SanctionedAction { corporation, kind, parameter, war })
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_recruitment_ad(
        &self,
        issuer: u64,
        days: i64,
        type_mask: i64,
        alliance: Option<i64>,
        description: String,
        channel: i64,
        recruiters: Vec<i64>,
        title: String,
        now: i64,
        cost_minor: i64,
    ) -> Result<(i64, i64)> {
        let issuer = id(issuer)?;
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            require_role(&who, ROLE_PERSONNEL_MANAGER, "CrpAccessDenied")?;
            let count: i64 = tx.prepare_cached("SELECT COUNT(*) FROM corporation_recruitment_ads WHERE corporation_id=?1 AND expiry_filetime>?2")?.query_row(params![who.corporation, now], |r| r.get(0))?;
            if count >= 3 || recruiters.len() > 6 {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            ledger_move(tx, division_party(tx, who.corporation, FIRST_DIVISION)?, sink_party(1000125), LedgerEntry {
                ref_type: REF_CORP_AD_FEE,
                amount_minor: cost_minor,
                reference: None,
                reason: None,
                actor: issuer,
                now,
            })?;
            tx.prepare_cached("INSERT INTO corporation_recruitment_ads(corporation_id,alliance_id,type_mask,title,description,channel_id,create_filetime,expiry_filetime) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")?.execute(params![who.corporation, alliance, type_mask, title, description, channel, now, now + days * (crucysian_domain::clock::FILETIME_DAY as i64)],
            )?;
            let ad = tx.last_insert_rowid();
            for recruiter in recruiters {
                tx.prepare_cached("INSERT OR IGNORE INTO corporation_ad_recruiters VALUES(?1,?2)")?.execute(params![ad, recruiter])?;
            }
            Ok((who.corporation, ad))
        })
    }
    #[allow(clippy::too_many_arguments)]
    pub fn update_recruitment_ad(
        &self,
        issuer: u64,
        ad: i64,
        type_mask: i64,
        description: String,
        channel: i64,
        recruiters: Vec<i64>,
        title: String,
        added_days: i64,
        now: i64,
        cost_minor: i64,
    ) -> Result<i64> {
        let issuer = id(issuer)?;
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            require_role(&who, ROLE_PERSONNEL_MANAGER, "CrpAccessDenied")?;
            if cost_minor > 0 {
                ledger_move(tx, division_party(tx, who.corporation, FIRST_DIVISION)?, sink_party(1000125), LedgerEntry {
                    ref_type: REF_CORP_AD_FEE,
                    amount_minor: cost_minor,
                    reference: None,
                    reason: None,
                    actor: issuer,
                    now,
                })?;
            }
            tx.prepare_cached("UPDATE corporation_recruitment_ads SET type_mask=?3,description=?4,channel_id=?5,title=?6,expiry_filetime=expiry_filetime+?7 WHERE ad_id=?1 AND corporation_id=?2")?.execute(params![ad, who.corporation, type_mask, description, channel, title, added_days * (crucysian_domain::clock::FILETIME_DAY as i64)],
            )?;
            tx.prepare_cached("DELETE FROM corporation_ad_recruiters WHERE ad_id=?1")?.execute([ad])?;
            for recruiter in recruiters {
                tx.prepare_cached("INSERT OR IGNORE INTO corporation_ad_recruiters VALUES(?1,?2)")?.execute(params![ad, recruiter])?;
            }
            Ok(who.corporation)
        })
    }
    pub fn delete_recruitment_ad(&self, issuer: u64, ad: i64) -> Result<i64> {
        let issuer = id(issuer)?;
        self.edit(move |tx| {
            let who = standing(tx, issuer)?;
            require_role(&who, ROLE_PERSONNEL_MANAGER, "CrpAccessDenied")?;
            tx.prepare_cached("DELETE FROM corporation_ad_recruiters WHERE ad_id=?1")?.execute([ad])?;
            tx.prepare_cached("DELETE FROM corporation_recruitment_ads WHERE ad_id=?1 AND corporation_id=?2")?.execute(params![ad, who.corporation],
            )?;
            Ok(who.corporation)
        })
    }
    /// What a session needs about its corporation at login, and when any of it moves.
    pub fn corporation_session_facts(&self, character: u64) -> Result<CorporationSessionFacts> {
        let character = id(character)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let membership = character_services::membership_in_transaction(&tx, character)?;
            let (base, key): (Option<i64>, i64) = tx.prepare_cached("SELECT base_id,account_key FROM corporation_member_metadata WHERE character_id=?1")?.query_row([character],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let hq: Option<i64> = tx
                .prepare_cached("SELECT station_id FROM player_corporations WHERE corporation_id=?1")?.query_row([membership.corporation_id as i64],
                    |r| r.get(0),
                )
                .optional()?;
            let roles = effective_roles(&tx, character, membership.roles)?;
            Ok(CorporationSessionFacts {
                corporation: membership.corporation_id,
                alliance: membership.affiliation.alliance_id,
                war_faction: membership.affiliation.war_faction_id,
                roles,
                hq: hq.map(|id| id as u64),
                base: base.map(|id| id as u64),
                account_key: key,
            })
        })
    }
}
/// The title mask a member holds, from its 8-byte little-endian column.
fn member_title_mask(tx: &Transaction<'_>, character: i64) -> Result<i64> {
    let mask: Vec<u8> = tx.prepare_cached("SELECT title_mask FROM corporation_member_metadata WHERE character_id=?1")?.query_row([character],
        |r| r.get(0),
    )?;
    Ok(i64::from_le_bytes(
        mask.as_slice()
            .try_into()
            .map_err(|_| Error::Integrity("member title mask width".into()))?,
    ))
}
/// A member's roles as their session carries them: direct roles with the roles of every
/// title in `title_mask` folded in. The one place title roles reach a session.
fn roles_with_titles(
    tx: &Transaction<'_>,
    corporation: i64,
    title_mask: i64,
    direct: character_services::CorporationRoles,
) -> Result<character_services::CorporationRoles> {
    let mut roles = direct;
    if title_mask == 0 {
        return Ok(roles);
    }
    let mut titles = tx.prepare_cached(
        "SELECT roles,grantable_roles,roles_at_hq,grantable_roles_at_hq,roles_at_base,grantable_roles_at_base,roles_at_other,grantable_roles_at_other
         FROM corporation_titles WHERE corporation_id=?1 AND title_id & ?2 <> 0",
    )?;
    let mut rows = titles.query(params![corporation, title_mask])?;
    while let Some(row) = rows.next()? {
        let mask = |index: usize| -> rusqlite::Result<u64> { Ok(row.get::<_, i64>(index)? as u64) };
        roles.roles |= mask(0)?;
        roles.roles_at_all |= mask(0)?;
        roles.grantable_roles |= mask(1)?;
        roles.grantable_roles_at_all |= mask(1)?;
        roles.roles_at_hq |= mask(2)?;
        roles.grantable_roles_at_hq |= mask(3)?;
        roles.roles_at_base |= mask(4)?;
        roles.grantable_roles_at_base |= mask(5)?;
        roles.roles_at_other |= mask(6)?;
        roles.grantable_roles_at_other |= mask(7)?;
    }
    Ok(roles)
}
/// `roles_with_titles` for a member's current corporation and titles.
pub(crate) fn effective_roles(
    tx: &Transaction<'_>,
    character: i64,
    direct: character_services::CorporationRoles,
) -> Result<character_services::CorporationRoles> {
    let corporation = character_services::membership_in_transaction(tx, character)?.corporation_id as i64;
    roles_with_titles(tx, corporation, member_title_mask(tx, character)?, direct)
}
pub struct CorporationSessionFacts {
    pub corporation: u64,
    pub alliance: Option<u64>,
    pub war_faction: Option<u64>,
    pub roles: character_services::CorporationRoles,
    pub hq: Option<u64>,
    pub base: Option<u64>,
    pub account_key: i64,
}
pub fn ceo_roles() -> character_services::CorporationRoles {
    character_services::CorporationRoles {
        roles: ALL_ROLES as u64,
        roles_at_all: ALL_ROLES as u64,
        grantable_roles: ALL_ROLES as u64,
        grantable_roles_at_all: ALL_ROLES as u64,
        ..Default::default()
    }
}
fn install_ceo(
    tx: &Transaction<'_>,
    corporation: i64,
    old: i64,
    next: i64,
    now: i64,
) -> Result<()> {
    tx.prepare_cached("UPDATE player_corporations SET ceo_id=?2 WHERE corporation_id=?1")?.execute(params![corporation, next],
    )?;
    let ceo = ceo_roles().encode();
    tx.prepare_cached("UPDATE current_corporation_memberships SET role_masks=?2 WHERE character_id=?1")?.execute(params![next, ceo.as_slice()],
    )?;
    tx.prepare_cached("UPDATE current_corporation_memberships SET role_masks=?2 WHERE character_id=?1")?.execute(params![
            old,
            character_services::CorporationRoles::default()
                .encode()
                .as_slice()
        ],
    )?;
    for (member, event) in [(old, 17), (next, 16)] {
        tx.prepare_cached("INSERT INTO corporation_audit_events(character_id,corporation_id,event_type,event_filetime) VALUES(?1,?2,?3,?4)")?.execute(params![member, corporation, event, now],
        )?;
    }
    Ok(())
}
fn potential_ceos(tx: &Transaction<'_>, corporation: i64, except: i64) -> Result<Vec<i64>> {
    let mut q = tx.prepare_cached("SELECT p.character_id FROM skill_progress p JOIN current_corporation_memberships m ON m.character_id=p.character_id
         WHERE m.corporation_id=?1 AND p.character_id<>?2 AND p.type_id=?3 AND (COALESCE(p.granted_level,0)>0 OR p.sp>=250)")?;
    let rows = q
        .query_map(
            params![corporation, except, SKILL_CORPORATION_MANAGEMENT],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}
/// Everything `UpdateMember` can set. `None` leaves that value as it is.
#[derive(Clone, Debug, Default)]
pub struct MemberEdit {
    pub character: i64,
    pub title: Option<String>,
    pub division: Option<i64>,
    pub squadron: Option<i64>,
    pub masks: [Option<i64>; 8],
    pub base: Option<i64>,
    pub title_mask: Option<i64>,
    pub block_roles: Option<bool>,
}
pub struct MemberEdited {
    pub character: i64,
    pub corporation: i64,
    pub old: character_services::CorporationRoles,
    pub new: character_services::CorporationRoles,
    /// The roles with titles folded in, before and after: what the session carries.
    pub old_effective: character_services::CorporationRoles,
    pub new_effective: character_services::CorporationRoles,
    pub old_base: Option<i64>,
    pub new_base: Option<i64>,
    pub title: Option<String>,
    pub title_mask: Option<i64>,
    pub block_roles: Option<bool>,
    /// The values the edit replaced, so its change is an update (00325:43).
    pub old_title: String,
    pub old_title_mask: i64,
    pub old_block_roles: bool,
}
fn apply_member_edit(
    tx: &Transaction<'_>,
    issuer: i64,
    edit: &MemberEdit,
    now: i64,
) -> Result<MemberEdited> {
    let who = standing(tx, issuer)?;
    let them = standing(tx, edit.character)?;
    if who.corporation != them.corporation {
        return Err(Error::Refused("CrpAccessDenied"));
    }
    require_player_corporation(who.corporation)?;
    let self_only = edit.character == issuer
        && edit
            .masks
            .iter()
            .all(|mask| mask.is_none_or(|value| value == 0))
        && edit.base.is_none();
    if !self_only {
        if them.ceo && !who.ceo {
            return Err(Error::Refused("CrpAccessDenied"));
        }
        if them.roles & ROLE_DIRECTOR != 0 && !who.ceo {
            return Err(Error::Refused("CrpAccessDenied"));
        }
        // Granting Director needs the active CEO; other grants need a director or CEO
        // here, with the finer per-role checks the client already applies before sending.
        let grants_director = edit.masks[0].is_some_and(|value| value & ROLE_DIRECTOR != 0);
        if grants_director && !who.ceo {
            return Err(Error::Refused("CrpAccessDenied"));
        }
        require_role(&who, ROLE_PERSONNEL_MANAGER, "CrpAccessDenied")?;
    }
    let membership = character_services::membership_in_transaction(tx, edit.character)?;
    let old = membership.roles;
    let pick = |value: Option<i64>, current: u64| value.map_or(current, |mask| mask as u64);
    let new = character_services::CorporationRoles {
        roles: pick(edit.masks[0], old.roles),
        roles_at_all: pick(edit.masks[0], old.roles_at_all),
        grantable_roles: pick(edit.masks[1], old.grantable_roles),
        grantable_roles_at_all: pick(edit.masks[1], old.grantable_roles_at_all),
        roles_at_hq: pick(edit.masks[2], old.roles_at_hq),
        grantable_roles_at_hq: pick(edit.masks[3], old.grantable_roles_at_hq),
        roles_at_base: pick(edit.masks[4], old.roles_at_base),
        grantable_roles_at_base: pick(edit.masks[5], old.grantable_roles_at_base),
        roles_at_other: pick(edit.masks[6], old.roles_at_other),
        grantable_roles_at_other: pick(edit.masks[7], old.grantable_roles_at_other),
    };
    let (old_base, old_title_mask, old_block_roles): (Option<i64>, Vec<u8>, bool) = tx.prepare_cached("SELECT base_id,title_mask,block_roles FROM corporation_member_metadata WHERE character_id=?1")?.query_row([edit.character],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let old_title_mask = i64::from_le_bytes(
        old_title_mask
            .as_slice()
            .try_into()
            .map_err(|_| Error::Integrity("member title mask width".into()))?,
    );
    let old_title = membership.title.clone();
    tx.prepare_cached("UPDATE current_corporation_memberships SET role_masks=?2,title=COALESCE(?3,title) WHERE character_id=?1")?.execute(params![edit.character, new.encode().as_slice(), edit.title],
    )?;
    tx.prepare_cached("UPDATE corporation_member_metadata SET division_id=COALESCE(?2,division_id),squadron_id=COALESCE(?3,squadron_id),base_id=COALESCE(?4,base_id),title_mask=COALESCE(?5,title_mask),block_roles=COALESCE(?6,block_roles) WHERE character_id=?1")?.execute(params![edit.character, edit.division.filter(|v| *v > 0), edit.squadron.filter(|v| *v > 0), edit.base.filter(|v| *v > 0),
            edit.title_mask.map(|mask| mask.to_le_bytes().to_vec()), edit.block_roles.map(i64::from)],
    )?;
    if new.roles != old.roles {
        tx.prepare_cached("INSERT INTO corporation_role_history(character_id,corporation_id,issuer_id,change_filetime,old_roles,new_roles,grantable) VALUES(?1,?2,?3,?4,?5,?6,0)")?.execute(params![edit.character, who.corporation, issuer, now, old.roles as i64, new.roles as i64],
        )?;
    }
    if new.grantable_roles != old.grantable_roles {
        tx.prepare_cached("INSERT INTO corporation_role_history(character_id,corporation_id,issuer_id,change_filetime,old_roles,new_roles,grantable) VALUES(?1,?2,?3,?4,?5,?6,1)")?.execute(params![edit.character, who.corporation, issuer, now, old.grantable_roles as i64, new.grantable_roles as i64],
        )?;
    }
    let new_title_mask = edit.title_mask.unwrap_or(old_title_mask);
    Ok(MemberEdited {
        character: edit.character,
        corporation: who.corporation,
        old_effective: roles_with_titles(tx, who.corporation, old_title_mask, old)?,
        new_effective: roles_with_titles(tx, who.corporation, new_title_mask, new)?,
        old,
        new,
        old_base,
        new_base: edit.base.filter(|v| *v > 0).or(old_base),
        title: edit.title.clone(),
        title_mask: edit.title_mask,
        block_roles: edit.block_roles,
        old_title,
        old_title_mask,
        old_block_roles,
    })
}
/// Saved titles, and the holders whose session roles moved because of them.
pub struct TitlesSaved {
    pub corporation: i64,
    pub titles: Vec<TitleChanged>,
    pub holders: Vec<RolesMoved>,
}
/// A member's session roles (titles folded in) before and after a change.
pub struct RolesMoved {
    pub character: i64,
    pub old: character_services::CorporationRoles,
    pub new: character_services::CorporationRoles,
}
/// One saved title, with what it replaced. Masks are in TitleEdit's order.
pub struct TitleChanged {
    pub title_id: i64,
    pub old_name: String,
    pub new_name: String,
    pub old: [i64; 8],
    pub new: [i64; 8],
}
pub struct TitleEdit {
    pub title_id: i64,
    pub name: String,
    pub masks: [i64; 8],
}
pub enum ResignOutcome {
    Replaced { corporation: i64, successor: i64 },
    Candidates(Vec<i64>),
    LastMember { corporation: i64 },
}
pub struct SharesMoved {
    pub from: i64,
    pub from_before: i64,
    pub from_after: i64,
    pub to: i64,
    pub to_before: i64,
    pub to_after: i64,
}
pub struct CorpCash {
    pub corporation: i64,
    pub from_key: i64,
    pub from_after: i64,
    pub to_key: Option<i64>,
    pub to_after: i64,
}
pub struct MedalPart {
    pub part: i64,
    pub graphic: String,
    pub color: i64,
}
#[derive(Clone)]
pub struct VoteOption {
    pub text: String,
    pub parameter: i64,
    pub parameter1: Option<i64>,
    pub parameter2: Option<i64>,
}
pub struct VoteCase {
    pub id: i64,
    pub options: Vec<VoteOption>,
}
pub struct SanctionedAction {
    pub corporation: i64,
    pub kind: i64,
    pub parameter: i64,
    /// `(warID, declaredBy)` when this action declared one.
    pub war: Option<(i64, i64)>,
}
pub struct CeoElected {
    pub corporation: i64,
    pub old: i64,
    pub new: i64,
}

/// One statement per read. Column order matches the server's wire column lists.
pub mod queries {
    pub const CORPORATION: &str = "SELECT c.corporation_id,c.name,c.ticker,c.description,c.url,c.ceo_id,c.creator_id,c.station_id,c.shares,
        (SELECT COUNT(*) FROM current_corporation_memberships m WHERE m.corporation_id=c.corporation_id),c.member_limit,c.allowed_races,c.tax_rate,c.is_recruiting,
        (SELECT a.alliance_id FROM corporation_affiliations a WHERE a.corporation_id=c.corporation_id),
        c.shape1,c.shape2,c.shape3,c.color1,c.color2,c.color3,c.typeface,
        c.division1,c.division2,c.division3,c.division4,c.division5,c.division6,c.division7,
        c.wallet_division2,c.wallet_division3,c.wallet_division4,c.wallet_division5,c.wallet_division6,c.wallet_division7,c.deleted
        FROM player_corporations c WHERE c.corporation_id=?1";
    pub const MEMBER_IDS: &str =
        "SELECT character_id FROM current_corporation_memberships WHERE corporation_id=?1";
    pub const MEMBERS: &str = "SELECT m.character_id,m.corporation_id,m.title,x.division_id,x.squadron_id,m.role_masks,x.base_id,x.title_mask,x.block_roles,m.start_filetime
        FROM current_corporation_memberships m JOIN corporation_member_metadata x ON x.character_id=m.character_id WHERE m.corporation_id=?1 ORDER BY m.character_id";
    pub const MEMBERS_PAGE: &str = "SELECT m.character_id,m.corporation_id,m.title,x.division_id,x.squadron_id,m.role_masks,x.base_id,x.title_mask,x.block_roles,m.start_filetime
        FROM current_corporation_memberships m JOIN corporation_member_metadata x ON x.character_id=m.character_id WHERE m.corporation_id=?1 ORDER BY m.character_id LIMIT ?2 OFFSET ?3";
    pub const MEMBER: &str = "SELECT m.character_id,m.corporation_id,m.title,x.division_id,x.squadron_id,m.role_masks,x.base_id,x.title_mask,x.block_roles,m.start_filetime
        FROM current_corporation_memberships m JOIN corporation_member_metadata x ON x.character_id=m.character_id WHERE m.character_id=?1";
    pub const TITLES: &str = "SELECT title_id,name,roles,grantable_roles,roles_at_hq,grantable_roles_at_hq,roles_at_base,grantable_roles_at_base,roles_at_other,grantable_roles_at_other FROM corporation_titles WHERE corporation_id=?1 ORDER BY title_id";
    pub const SHARES_BY_HOLDER: &str =
        "SELECT corporation_id,shares FROM corporation_shares WHERE shareholder_id=?1";
    pub const SHAREHOLDERS: &str = "SELECT shareholder_id,shareholder_corporation_id,corporation_id,shares FROM corporation_shares WHERE corporation_id=?1";
    pub const ABOVE_AVERAGE_SHARES: &str = "SELECT shareholder_id FROM corporation_shares WHERE corporation_id=?1 AND shareholder_corporation_id IS NULL AND shares>(SELECT AVG(shares) FROM corporation_shares WHERE corporation_id=?1)";
    pub const APPLICATIONS: &str = "SELECT corporation_id,character_id,application_text,status,application_filetime FROM corporation_applications WHERE corporation_id=?1";
    pub const MY_APPLICATIONS: &str = "SELECT corporation_id,character_id,application_text,status,application_filetime FROM corporation_applications WHERE character_id=?1";
    pub const BULLETINS: &str = "SELECT bulletin_id,owner_id,title,body,edit_filetime,edit_character_id FROM owner_bulletins WHERE owner_id=?1";
    pub const CONTACTS: &str =
        "SELECT contact_id,relationship_id,label_mask FROM owner_contacts WHERE owner_id=?1";
    pub const LABELS: &str = "SELECT label_id,name,color FROM owner_labels WHERE owner_id=?1";
    pub const VOTE_CASES: &str = "SELECT vote_case_id,corporation_id,vote_type,vote_case_text,description,start_filetime,end_filetime FROM corporation_vote_cases WHERE corporation_id=?1";
    pub const VOTE_CASES_OPEN: &str = "SELECT vote_case_id,corporation_id,vote_type,vote_case_text,description,start_filetime,end_filetime FROM corporation_vote_cases WHERE corporation_id=?1 AND end_filetime>?2";
    pub const VOTE_CASES_CLOSED: &str = "SELECT vote_case_id,corporation_id,vote_type,vote_case_text,description,start_filetime,end_filetime FROM corporation_vote_cases WHERE corporation_id=?1 AND end_filetime<=?2 ORDER BY end_filetime DESC LIMIT ?3";
    pub const VOTE_OPTIONS: &str = "SELECT option_id,option_text,parameter,parameter1,parameter2,CAST(votes_for AS REAL) FROM corporation_vote_options WHERE vote_case_id=?1";
    pub const VOTES: &str =
        "SELECT character_id,option_id FROM corporation_votes WHERE vote_case_id=?1";
    pub const SANCTIONED: &str = "SELECT vote_case_id,vote_type,option_id,parameter,parameter1,parameter2,expires,acted_upon,in_effect,time_acted_upon,time_rescended FROM corporation_sanctioned_actions WHERE corporation_id=?1";
    pub const ADS: &str = "SELECT ad_id,corporation_id,alliance_id,type_mask,title,description,channel_id,create_filetime,expiry_filetime FROM corporation_recruitment_ads WHERE corporation_id=?1 AND expiry_filetime>?2";
    /// The search mask is every ticked criterion together, and the client ranks what comes
    /// back by how many it matches (00962:69, :88, :609), so an ad that shares any one is a
    /// result. Our reading of the client: CCP's exact filter is not in it.
    pub const AD_SEARCH: &str = "SELECT a.ad_id,a.corporation_id,a.alliance_id,a.type_mask,a.title,a.description,a.channel_id,a.create_filetime,a.expiry_filetime,
        (SELECT COUNT(*) FROM current_corporation_memberships m WHERE m.corporation_id=a.corporation_id) AS members
        FROM corporation_recruitment_ads a WHERE a.expiry_filetime>?1 AND (a.type_mask&?2)<>0 AND members BETWEEN ?3 AND ?4";
    pub const RECRUITERS: &str = "SELECT r.character_id FROM corporation_ad_recruiters r JOIN corporation_recruitment_ads a ON a.ad_id=r.ad_id WHERE a.corporation_id=?1 AND r.ad_id=?2";
    pub const LOCKED_LOCATIONS: &str =
        "SELECT DISTINCT location_id FROM corporation_locked_items WHERE corporation_id=?1";
    pub const LOCKED_ITEMS: &str = "SELECT item_id,type_id,?1,location_id,flag_id FROM corporation_locked_items WHERE corporation_id=?1 AND location_id=?2";
    pub const DIVISIONS: &str = "SELECT w.account_key,b.balance FROM corporation_wallets w JOIN wallets b ON b.id=w.wallet_id WHERE w.corporation_id=?1 ORDER BY w.account_key";
    pub const DIVISION_BALANCE: &str = "SELECT b.balance FROM corporation_wallets w JOIN wallets b ON b.id=w.wallet_id WHERE w.corporation_id=?1 AND w.account_key=?2";
    /// Paging runs both ways from a cursor (00105:1437), a page at a time.
    pub const DIVISION_JOURNAL_BACK: &str = "SELECT j.transaction_id,j.occurred_filetime,j.ref_type,j.owner_id1,j.owner_id2,j.reference_id,e.delta,j.balance_after,j.reason,0
        FROM general_wallet_journal j JOIN wallet_entries e ON e.op=j.operation AND e.wallet_id=j.wallet_id
        JOIN corporation_wallets w ON w.wallet_id=j.wallet_id WHERE w.corporation_id=?1 AND w.account_key=?2 AND (?3 IS NULL OR j.occurred_filetime<?3) AND (?4 IS NULL OR j.ref_type=?4) AND (?5 IS NULL OR j.transaction_id<?5)
        ORDER BY j.transaction_id DESC LIMIT 25";
    pub const DIVISION_JOURNAL_FORWARD: &str = "SELECT j.transaction_id,j.occurred_filetime,j.ref_type,j.owner_id1,j.owner_id2,j.reference_id,e.delta,j.balance_after,j.reason,0
        FROM general_wallet_journal j JOIN wallet_entries e ON e.op=j.operation AND e.wallet_id=j.wallet_id
        JOIN corporation_wallets w ON w.wallet_id=j.wallet_id WHERE w.corporation_id=?1 AND w.account_key=?2 AND (?3 IS NULL OR j.occurred_filetime<?3) AND (?4 IS NULL OR j.ref_type=?4) AND (?5 IS NULL OR j.transaction_id>?5)
        ORDER BY j.transaction_id ASC LIMIT 25";
    pub const AUDIT_EVENTS: &str = "SELECT event_filetime,event_type,corporation_id FROM corporation_audit_events WHERE character_id=?1 AND event_filetime BETWEEN ?2 AND ?3 ORDER BY event_filetime DESC LIMIT ?4";
    pub const ROLE_HISTORY: &str = "SELECT change_filetime,old_roles,new_roles,issuer_id,character_id,corporation_id,grantable FROM corporation_role_history WHERE character_id=?1 AND change_filetime BETWEEN ?2 AND ?3 ORDER BY change_filetime DESC LIMIT ?4";
    /// The tracking row's `shipTypeID` is the active hull's TYPE (the client looks it up
    /// in cfg.invtypes), so the runtime's active ship item is joined to its item row.
    pub const MEMBER_TRACKING: &str = "SELECT m.character_id,m.corporation_id,m.role_masks,x.base_id,m.title,m.start_filetime,s.type_id,r.station_id,t.logon_filetime,t.logoff_filetime
        FROM current_corporation_memberships m JOIN corporation_member_metadata x ON x.character_id=m.character_id LEFT JOIN character_runtime r ON r.character_id=m.character_id
        LEFT JOIN items s ON s.id=r.active_ship_id LEFT JOIN character_session_times t ON t.character_id=m.character_id WHERE m.corporation_id=?1";
    pub const OFFICES: &str = "SELECT l.office_id,l.station_id,s.typeID FROM station_office_leases l LEFT JOIN static_npcStations s ON s.stationID=l.station_id WHERE l.corporation_id=?1 ORDER BY l.office_id";
    pub const OFFICE_AT: &str = "SELECT office_id,office_folder_id FROM station_office_leases WHERE corporation_id=?1 AND station_id=?2";
    pub const ASSET_OFFICE_LOCATIONS: &str =
        "SELECT DISTINCT station_id FROM station_office_leases WHERE corporation_id=?1";
    pub const ASSET_LOCATIONS_FLAGGED: &str = "SELECT DISTINCT i.location_id FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.owner_id=?1 AND m.flag_id=?2";
    pub const IMPOUNDED_AT: &str = "SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.owner_id=?1 AND i.location_id=?2 AND m.flag_id=72 LIMIT 1";
    pub const MEDALS: &str =
        "SELECT d.medal_id,d.title,d.description,d.created_filetime,d.creator_id,
        (SELECT COUNT(*) FROM character_medal_awards a WHERE a.medal_id=d.medal_id)
        FROM medal_definitions d WHERE d.corporation_id=?1";
    pub const MEDAL_PARTS: &str = "SELECT g.medal_id,g.part,g.graphic,g.color FROM medal_graphics g JOIN medal_definitions d ON d.medal_id=g.medal_id WHERE d.corporation_id=?1";
    pub const MEDAL_PARTS_OF: &str =
        "SELECT medal_id,part,graphic,color FROM medal_graphics WHERE medal_id=?1";
    pub const MEDAL_RECIPIENTS: &str = "SELECT character_id,issuer_id,issued_filetime,reason,status FROM character_medal_awards WHERE medal_id=?1";
    pub const MEDAL_INFO: &str = "SELECT d.corporation_id,(SELECT COUNT(*) FROM character_medal_awards a WHERE a.medal_id=d.medal_id),d.title,d.description FROM medal_definitions d WHERE d.medal_id=?1";
    /// Takes `text::name_key` of the name.
    pub const CORP_NAME_EXISTS: &str = "SELECT 1 FROM name_keys WHERE kind=3 AND name_key=?1";
    /// Takes `text::name_key` of the ticker.
    pub const TICKER_EXISTS: &str = "SELECT 1 FROM name_keys WHERE kind=4 AND name_key=?1";
    pub const PLAYER_CORP_OWNERS: &str =
        "SELECT corporation_id,name,ticker FROM player_corporations WHERE corporation_id=?1";
    pub const CORP_SEARCH: &str = "SELECT corporation_id,name,ticker FROM player_corporations WHERE deleted=0 AND (name LIKE ?1 OR ticker LIKE ?1) ORDER BY name LIMIT ?2";
}

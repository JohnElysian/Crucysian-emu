//! Owned wallet reads using canonical balances and immutable issuance receipts.
//! Journal IDs identify real records; they are not a second amount/date ledger.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id};
use rusqlite::{OptionalExtension, Transaction, params};

pub const JOURNAL_PAGE_SIZE: usize = 25;
pub const WALLET_READ_POLICY: u64 = 1;
#[derive(Clone, Copy)]
pub struct WalletReadRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
}
#[derive(Clone, Copy)]
pub struct WalletJournalQuery {
    pub account_key: u32,
    pub before_filetime: Option<u64>,
    pub entry_type_id: Option<u32>,
    pub transaction_id: Option<u64>,
    pub reverse: bool,
}
pub struct WalletJournalEntry {
    pub transaction_id: u64,
    pub transaction_filetime: u64,
    pub actor_account_id: u64,
    pub character_id: u64,
    pub delta_minor_units: i64,
    pub balance_after: i64,
    pub entry_type_id: u32,
    pub owner_id1: u64,
    pub owner_id2: u64,
    pub reference_id: Option<i64>,
    pub description: Option<String>,
}
pub struct WalletReadSnapshot {
    pub profile: CharacterStateSnapshot,
    pub isk_minor_units: i64,
    pub aur_minor_units: i64,
    pub isk_scale: u32,
    pub aur_scale: u32,
    pub entries: Vec<WalletJournalEntry>,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE wallet_journal_ids(
      transaction_id INTEGER PRIMARY KEY AUTOINCREMENT CHECK(transaction_id>0),
      server_nonce BLOB NOT NULL UNIQUE REFERENCES development_wallet_entries(server_nonce)
        CHECK(typeof(server_nonce)='blob' AND length(server_nonce)=16), wallet_id INTEGER REFERENCES wallets(id));
      CREATE TRIGGER wallet_journal_ids_no_replace BEFORE INSERT ON wallet_journal_ids
        WHEN EXISTS(SELECT 1 FROM wallet_journal_ids WHERE server_nonce=NEW.server_nonce OR transaction_id=NEW.transaction_id)
        BEGIN SELECT RAISE(ABORT,'wallet journal identity cannot be replaced'); END;
      CREATE TRIGGER wallet_journal_ids_no_update BEFORE UPDATE ON wallet_journal_ids
        BEGIN SELECT RAISE(ABORT,'wallet journal identity immutable'); END;
      CREATE TRIGGER wallet_journal_ids_no_delete BEFORE DELETE ON wallet_journal_ids
        BEGIN SELECT RAISE(ABORT,'wallet journal identity immutable'); END;
      CREATE INDEX development_wallet_entries_owned ON development_wallet_entries(wallet_id);")?;
    Ok(())
}
/// v19 adds real timestamp/actor metadata for future canonical AUR entries.
/// Older entries remain undated and are never silently backfilled.
pub(crate) fn migrate_aur_journal(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE account_aur_journal_metadata(
      transaction_id INTEGER PRIMARY KEY AUTOINCREMENT CHECK(transaction_id>0),
      operation TEXT NOT NULL UNIQUE REFERENCES account_aur_entries(operation),
      account_id INTEGER NOT NULL REFERENCES accounts(id),
      character_id INTEGER NOT NULL REFERENCES characters(id),
      occurred_filetime INTEGER NOT NULL CHECK(typeof(occurred_filetime)='integer' AND occurred_filetime>0),
      ref_type INTEGER CHECK(ref_type IS NULL OR (typeof(ref_type)='integer' AND ref_type>0)));
      CREATE INDEX account_aur_entries_account ON account_aur_entries(account_id,operation);
      CREATE INDEX account_aur_journal_account ON account_aur_journal_metadata(account_id,transaction_id);
      CREATE TRIGGER aur_journal_no_replace BEFORE INSERT ON account_aur_journal_metadata
      WHEN EXISTS(SELECT 1 FROM account_aur_journal_metadata WHERE operation=NEW.operation OR transaction_id=NEW.transaction_id)
        OR NOT EXISTS(SELECT 1 FROM account_aur_entries a JOIN characters c ON c.account_id=a.account_id
                      WHERE a.operation=NEW.operation AND c.id=NEW.character_id AND a.account_id=NEW.account_id)
      BEGIN SELECT RAISE(ABORT,'invalid AUR journal metadata'); END;
      CREATE TRIGGER aur_journal_no_update BEFORE UPDATE ON account_aur_journal_metadata
      BEGIN SELECT RAISE(ABORT,'AUR journal metadata immutable'); END;
      CREATE TRIGGER aur_journal_no_delete BEFORE DELETE ON account_aur_journal_metadata
      BEGIN SELECT RAISE(ABORT,'AUR journal metadata immutable'); END;")?;
    Ok(())
}
impl Storage {
    pub fn wallet_read_snapshot(
        &self,
        request: WalletReadRequest,
        journal: Option<WalletJournalQuery>,
    ) -> Result<WalletReadSnapshot> {
        let (account, character, context) = (
            id(request.account_id)?,
            id(request.character_id)?,
            id(request.expected_context_revision)?,
        );
        if let Some(query) = journal {
            if ![
                crucysian_domain::ids::MASTER_ACCOUNT_KEY,
                crucysian_domain::ids::AUR_ACCOUNT_KEY,
            ]
            .contains(&i64::from(query.account_key))
                || query.before_filetime == Some(0)
                || query.transaction_id == Some(0)
            {
                return Err(Error::Invalid("wallet journal query"));
            }
            query.before_filetime.map(id).transpose()?;
            query.transaction_id.map(id).transpose()?;
        }
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != context as u64
                || profile.delete_prepare_time.is_some_and(|time| time > 0)
            {
                return Err(Error::Conflict("wallet selected context changed"));
            }
            let origin: Option<(i64, i64, i64, i64)> = tx.prepare_cached("SELECT s.policy_version,a.minor_units,a.policy_version,p.policy_version
                 FROM character_service_initializations s
                 JOIN account_aur_balances a ON a.account_id=?2
                 JOIN local_currency_policy p ON p.singleton=1
                 WHERE s.character_id=?1")?.query_row(params![character,account], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
            ).optional()?;
            let (origin, aur, aur_policy, currency) = origin.ok_or(Error::IncompleteCharacterProfile)?;
            let (isk_scale,aur_scale):(u32,u32)=tx.prepare_cached("SELECT isk_minor_units_per_unit,aur_minor_units_per_unit FROM local_currency_policy WHERE singleton=1")?.query_row([], |r| Ok((r.get(0)?,r.get(1)?)),
            )?;
            if origin != 1 || aur_policy != 1 || currency != 1 || aur < 0 || isk_scale != 100 || aur_scale != 100 {
                return Err(Error::Integrity("wallet origin/denomination is not established".into()));
            }
            let entries = match journal {
                Some(query) => journal_in_transaction(&tx, &profile, query, aur)?,
                None => Vec::new(),
            };
            tx.commit()?;
            Ok(WalletReadSnapshot {
                isk_minor_units: profile.wallet_balance,
                profile,
                aur_minor_units: aur,
                isk_scale,
                aur_scale,
                entries,
            })
        })
    }
}
fn journal_in_transaction(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    query: WalletJournalQuery,
    aur: i64,
) -> Result<Vec<WalletJournalEntry>> {
    if query.account_key == 1200 {
        return aur_journal(tx, profile, query, aur);
    }
    let wallet = id(profile.wallet_id)?;
    validate_isk_history(tx, profile)?;
    let before = query.before_filetime.map(id).transpose()?;
    let cursor = query.transaction_id.map(id).transpose()?;
    if let Some(cursor) = cursor {
        let owned:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM wallet_journal_ids j JOIN development_wallet_entries w USING(server_nonce) WHERE j.transaction_id=?1 AND w.wallet_id=?2 UNION ALL SELECT 1 FROM wallet_transfer_journal WHERE transaction_id=?1 AND wallet_id=?2 UNION ALL SELECT 1 FROM insurance_wallet_journal WHERE transaction_id=?1 AND wallet_id=?2 UNION ALL SELECT 1 FROM service_wallet_journal WHERE transaction_id=?1 AND wallet_id=?2 UNION ALL SELECT 1 FROM general_wallet_journal WHERE transaction_id=?1 AND wallet_id=?2)")?.query_row(params![cursor,wallet],|r|r.get(0))?;
        if !owned {
            return Err(Error::Invalid("wallet journal cursor ownership"));
        }
    }
    let order = if query.reverse { "DESC" } else { "ASC" };
    let compare = if query.reverse { "<" } else { ">" };
    let mut entries = Vec::with_capacity(JOURNAL_PAGE_SIZE * 2);
    if query.entry_type_id.is_none_or(|kind| kind == 3) {
        let sql=format!("SELECT j.transaction_id,d.effective_filetime,d.account_id,d.character_id,w.delta_minor_units,w.balance_after,3,d.character_id,d.character_id,d.account_id,NULL
          FROM wallet_journal_ids j INDEXED BY wallet_issuance_journal_wallet JOIN development_wallet_entries w USING(server_nonce) JOIN development_command_receipts d USING(server_nonce)
          WHERE j.wallet_id=?1 AND (?2 IS NULL OR d.effective_filetime<?2) AND (?3 IS NULL OR j.transaction_id {compare} ?3)
          ORDER BY j.transaction_id {order} LIMIT 25");
        collect_isk_rows(tx, &sql, wallet, before, cursor, profile, &mut entries)?;
    }
    if query.entry_type_id.is_none_or(|kind| kind == 10) {
        let sql=format!("SELECT j.transaction_id,m.occurred_filetime,s.account_id,cw.character_id,e.delta,j.balance_after,10,m.sender_character,m.recipient_character,NULL,m.reason
          FROM wallet_transfer_journal j INDEXED BY wallet_transfer_journal_wallet JOIN wallet_entries e ON e.op=j.operation AND e.wallet_id=j.wallet_id
          JOIN wallet_transfer_metadata m ON m.operation=j.operation JOIN characters s ON s.id=m.sender_character JOIN character_wallets cw ON cw.wallet_id=j.wallet_id
          WHERE j.wallet_id=?1 AND (?2 IS NULL OR m.occurred_filetime<?2) AND (?3 IS NULL OR j.transaction_id {compare} ?3)
          ORDER BY j.transaction_id {order} LIMIT 25");
        collect_isk_rows(tx, &sql, wallet, before, cursor, profile, &mut entries)?;
    }
    if query.entry_type_id.is_none_or(|kind| kind == 19) {
        let sql=format!("SELECT j.transaction_id,ev.occurred_filetime,c.account_id,cw.character_id,e.delta,j.balance_after,19,ev.character_id,j.insurer_owner,-ev.ship_id,NULL
          FROM insurance_wallet_journal j INDEXED BY insurance_wallet_journal_wallet JOIN wallet_entries e ON e.op=j.operation AND e.wallet_id=j.wallet_id
          JOIN insurance_contract_events ev ON ev.event_id=j.event_id JOIN character_wallets cw ON cw.wallet_id=j.wallet_id JOIN characters c ON c.id=cw.character_id
          WHERE j.wallet_id=?1 AND (?2 IS NULL OR ev.occurred_filetime<?2) AND (?3 IS NULL OR j.transaction_id {compare} ?3)
          ORDER BY j.transaction_id {order} LIMIT 25");
        collect_isk_rows(tx, &sql, wallet, before, cursor, profile, &mut entries)?;
    }
    if query
        .entry_type_id
        .is_none_or(|kind| !matches!(kind, 3 | 10 | 19))
    {
        let kind = query
            .entry_type_id
            .map_or(String::new(), |kind| format!("AND j.ref_type={kind}"));
        let sql=format!("SELECT j.transaction_id,j.occurred_filetime,c.account_id,cw.character_id,e.delta,j.balance_after,j.ref_type,cw.character_id,j.owner_to,j.reference_id,NULL
          FROM service_wallet_journal j INDEXED BY service_wallet_journal_wallet JOIN wallet_entries e ON e.op=j.operation AND e.wallet_id=j.wallet_id
          JOIN character_wallets cw ON cw.wallet_id=j.wallet_id JOIN characters c ON c.id=cw.character_id
          WHERE j.wallet_id=?1 {kind} AND (?2 IS NULL OR j.occurred_filetime<?2) AND (?3 IS NULL OR j.transaction_id {compare} ?3)
          ORDER BY j.transaction_id {order} LIMIT 25");
        collect_isk_rows(tx, &sql, wallet, before, cursor, profile, &mut entries)?;
    }
    if query.entry_type_id.is_none_or(|kind| !matches!(kind, 3 | 19)) {
        let kind = query
            .entry_type_id
            .map_or(String::new(), |kind| format!("AND j.ref_type={kind}"));
        let sql=format!("SELECT j.transaction_id,j.occurred_filetime,c.account_id,cw.character_id,e.delta,j.balance_after,j.ref_type,j.owner_id1,j.owner_id2,j.reference_id,j.reason
          FROM general_wallet_journal j INDEXED BY general_wallet_journal_wallet JOIN wallet_entries e ON e.op=j.operation AND e.wallet_id=j.wallet_id
          JOIN character_wallets cw ON cw.wallet_id=j.wallet_id JOIN characters c ON c.id=cw.character_id
          WHERE j.wallet_id=?1 {kind} AND (?2 IS NULL OR j.occurred_filetime<?2) AND (?3 IS NULL OR j.transaction_id {compare} ?3)
          ORDER BY j.transaction_id {order} LIMIT 25");
        collect_isk_rows(tx, &sql, wallet, before, cursor, profile, &mut entries)?;
    }
    entries.sort_unstable_by_key(|entry| entry.transaction_id);
    if query.reverse {
        entries.reverse();
    }
    entries.truncate(JOURNAL_PAGE_SIZE);
    Ok(entries)
}

fn collect_isk_rows(
    tx: &Transaction<'_>,
    sql: &str,
    wallet: i64,
    before: Option<i64>,
    cursor: Option<i64>,
    profile: &CharacterStateSnapshot,
    entries: &mut Vec<WalletJournalEntry>,
) -> Result<()> {
    let mut stmt = tx.prepare(sql)?;
    let rows = stmt.query_map(params![wallet, before, cursor], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, u32>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, i64>(8)?,
            r.get::<_, Option<i64>>(9)?,
            r.get::<_, Option<String>>(10)?,
        ))
    })?;
    for row in rows {
        let (
            transaction,
            time,
            actor,
            owner,
            delta,
            balance,
            ref_type,
            owner1,
            owner2,
            reference,
            description,
        ) = row?;
        if transaction <= 0
            || time <= 0
            || actor <= 0
            || owner != id(profile.character_id)?
            || owner1 <= 0
            || owner2 <= 0
            || delta == 0
            || balance < 0
            || reference.is_some_and(|v| if ref_type == 19 { v >= 0 } else { v <= 0 })
        {
            return Err(Error::Integrity("invalid wallet journal metadata".into()));
        }
        entries.push(WalletJournalEntry {
            transaction_id: transaction as u64,
            transaction_filetime: time as u64,
            actor_account_id: actor as u64,
            character_id: owner as u64,
            delta_minor_units: delta,
            balance_after: balance,
            entry_type_id: ref_type,
            owner_id1: owner1 as u64,
            owner_id2: owner2 as u64,
            reference_id: reference,
            description,
        });
    }
    Ok(())
}

/// Reject undated or unexplained history before adding another posting.
pub(crate) fn validate_isk_history(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
) -> Result<()> {
    let wallet = id(profile.wallet_id)?;
    let state:Option<(i64,bool)>=tx.prepare_cached("SELECT valid,(EXISTS(SELECT 1 FROM wallet_balance_pending p WHERE p.wallet_id=s.wallet_id) OR EXISTS(SELECT 1 FROM wallet_history_permits p WHERE p.wallet_id=s.wallet_id)) FROM wallet_history_state s WHERE s.wallet_id=?1")?.query_row([wallet],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    if state != Some((1, false)) {
        return Err(Error::Integrity(
            "wallet history origin is unknown or has an unmatched posting".into(),
        ));
    }
    Ok(())
}

fn aur_journal(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    query: WalletJournalQuery,
    balance: i64,
) -> Result<Vec<WalletJournalEntry>> {
    let account = id(profile.account_id)?;
    let (count,sum,unknown):(i64,i64,i64)=tx.prepare_cached("SELECT count(*),coalesce(sum(a.delta_minor_units),0),coalesce(sum(m.operation IS NULL),0) FROM (SELECT operation,delta_minor_units FROM account_aur_entries WHERE account_id=?1 LIMIT 100001) a LEFT JOIN account_aur_journal_metadata m ON m.operation=a.operation")?.query_row([account], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    if count > 100_000 || unknown != 0 || sum != balance {
        return Err(Error::Integrity(
            "AUR journal has unversioned or unexplained history".into(),
        ));
    }
    let before = query.before_filetime.map(id).transpose()?;
    let cursor = query.transaction_id.map(id).transpose()?;
    if let Some(cursor) = cursor {
        let owned:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM account_aur_journal_metadata m JOIN account_aur_entries a ON a.operation=m.operation WHERE m.transaction_id=?1 AND a.account_id=?2)")?.query_row(params![cursor,account],|r|r.get(0))?;
        if !owned {
            return Err(Error::Invalid("AUR journal cursor ownership"));
        }
    }
    let sql = if query.reverse {
        "SELECT m.transaction_id,m.occurred_filetime,a.account_id,m.character_id,a.delta_minor_units,a.balance_after,COALESCE(m.ref_type,3) FROM account_aur_journal_metadata m JOIN account_aur_entries a ON a.operation=m.operation WHERE m.account_id=?1 AND (?2 IS NULL OR m.occurred_filetime<?2) AND (?3 IS NULL OR COALESCE(m.ref_type,3)=?3) AND (?4 IS NULL OR m.transaction_id<?4) ORDER BY m.transaction_id DESC LIMIT 25"
    } else {
        "SELECT m.transaction_id,m.occurred_filetime,a.account_id,m.character_id,a.delta_minor_units,a.balance_after,COALESCE(m.ref_type,3) FROM account_aur_journal_metadata m JOIN account_aur_entries a ON a.operation=m.operation WHERE m.account_id=?1 AND (?2 IS NULL OR m.occurred_filetime<?2) AND (?3 IS NULL OR COALESCE(m.ref_type,3)=?3) AND (?4 IS NULL OR m.transaction_id>?4) ORDER BY m.transaction_id ASC LIMIT 25"
    };
    let mut stmt = tx.prepare(sql)?;
    let rows = stmt.query_map(params![account, before, query.entry_type_id, cursor], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, i64>(6)?,
        ))
    })?;
    let mut output = Vec::new();
    for row in rows {
        let (transaction, time, owner, character, delta, after, reference) = row?;
        if transaction <= 0
            || time <= 0
            || owner != account
            || character <= 0
            || delta == 0
            || after < 0
            || reference <= 0
        {
            return Err(Error::Integrity("invalid AUR journal metadata".into()));
        }
        output.push(WalletJournalEntry {
            transaction_id: transaction as u64,
            transaction_filetime: time as u64,
            actor_account_id: owner as u64,
            character_id: character as u64,
            delta_minor_units: delta,
            balance_after: after,
            entry_type_id: reference as u32,
            owner_id1: character as u64,
            owner_id2: character as u64,
            reference_id: Some(owner),
            description: None,
        });
    }
    Ok(output)
}

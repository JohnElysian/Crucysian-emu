//! Explicit account redemption authority. V1 has no issuance/claim/import
//! transition; token absence is established by initialization plus a real query.
use super::{Error, Result, Storage, account_profile, id, universe};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub const ACCOUNT_REDEMPTIONS_POLICY_V1: u64 = 1;
pub struct AccountRedemptionSnapshot {
    pub account_id: u64,
    pub policy_version: u64,
    pub initialized_filetime: u64,
}
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE account_redeem_initializations(
        account_id INTEGER PRIMARY KEY REFERENCES account_profiles(account_id),
        policy_version INTEGER NOT NULL CHECK(policy_version=1),
        initialized_filetime INTEGER NOT NULL CHECK(typeof(initialized_filetime)='integer' AND initialized_filetime>0),
        origin_kind INTEGER NOT NULL CHECK(origin_kind IN (1,2)),
        origin_receipt_sha256 BLOB,
        CHECK((origin_kind=1 AND origin_receipt_sha256 IS NULL) OR (origin_kind=2 AND typeof(origin_receipt_sha256)='blob' AND length(origin_receipt_sha256)=32)));
        CREATE TABLE account_redeem_tokens(
        token_id INTEGER PRIMARY KEY CHECK(typeof(token_id)='integer' AND token_id>0),
        account_id INTEGER NOT NULL REFERENCES account_redeem_initializations(account_id));
        CREATE INDEX account_redeem_tokens_account ON account_redeem_tokens(account_id,token_id);
        CREATE TRIGGER account_redeem_initializations_no_replace BEFORE INSERT ON account_redeem_initializations WHEN EXISTS(SELECT 1 FROM account_redeem_initializations WHERE account_id=NEW.account_id) BEGIN SELECT RAISE(ABORT,'redeem initialization is sealed'); END;
        CREATE TRIGGER account_redeem_initializations_no_update BEFORE UPDATE ON account_redeem_initializations BEGIN SELECT RAISE(ABORT,'redeem initialization is sealed'); END;
        CREATE TRIGGER account_redeem_initializations_no_delete BEFORE DELETE ON account_redeem_initializations BEGIN SELECT RAISE(ABORT,'redeem initialization is sealed'); END;
        CREATE TRIGGER account_redeem_tokens_no_insert BEFORE INSERT ON account_redeem_tokens BEGIN SELECT RAISE(ABORT,'redeem token mutation unsupported by policy'); END;
        CREATE TRIGGER account_redeem_tokens_no_update BEFORE UPDATE ON account_redeem_tokens BEGIN SELECT RAISE(ABORT,'redeem token mutation unsupported by policy'); END;
        CREATE TRIGGER account_redeem_tokens_no_delete BEFORE DELETE ON account_redeem_tokens BEGIN SELECT RAISE(ABORT,'redeem token mutation unsupported by policy'); END;")?;
    Ok(())
}
/// Called only inside the genuine new-account creation transaction.
pub(super) fn initialize_new_account(
    tx: &Transaction<'_>,
    account: i64,
    filetime: i64,
) -> Result<()> {
    let profile = account_profile::read(tx, account)?;
    if filetime <= 0 || profile.created_filetime != filetime as u64 {
        return Err(Error::Invalid("redeem origin is not account creation"));
    }
    tx.prepare_cached("INSERT INTO account_redeem_initializations(account_id,policy_version,initialized_filetime,origin_kind,origin_receipt_sha256) VALUES(?1,1,?2,1,NULL)")?.execute(params![account,filetime])?;
    Ok(())
}
fn origin_digest(tx: &Transaction<'_>) -> Result<Vec<u8>> {
    universe::require_empty_new_universe(tx)?;
    Ok(tx.prepare_cached("SELECT origin_receipt_sha256 FROM universe_initialization WHERE singleton=1")?.query_row([],
        |row| row.get(0),
    )?)
}
impl Storage {
    /// Explicit reviewed local-world initialization, called only under the same
    /// pristine-origin opt-in. Unknown original accounts have no account profile
    /// and are not initialized. This is never a migration or read fallback.
    pub fn initialize_local_account_redemptions(&self) -> Result<usize> {
        let now = crucysian_domain::clock::filetime_now()
            .map_err(|_| Error::Invalid("redeem initialization clock"))?;
        let now = id(now)?;
        self.call(move|conn|{
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let covered_through = crate::startup_coverage::covered(&tx, "account_redemptions")?;
            let digest=origin_digest(&tx)?;
            let contradiction:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM account_redeem_tokens LIMIT 1)")?.query_row([],|row|row.get(0))?;
            if contradiction {return Err(Error::Integrity("v1 account redemption tokens are unsupported".into()));}
            let inserted=tx.prepare_cached("INSERT INTO account_redeem_initializations(account_id,policy_version,initialized_filetime,origin_kind,origin_receipt_sha256) SELECT account_id,1,?1,2,?2 FROM (SELECT * FROM account_profiles WHERE account_id>?3) p WHERE p.created_filetime<=?1 AND NOT EXISTS(SELECT 1 FROM account_redeem_initializations r WHERE r.account_id=p.account_id)")?.execute(rusqlite::params![now,digest, covered_through])?;
            crate::startup_coverage::cover_accounts(&tx, "account_redemptions")?; tx.commit()?; Ok(inserted)
        })
    }
    pub fn account_redemptions_snapshot(
        &self,
        account_id: u64,
    ) -> Result<AccountRedemptionSnapshot> {
        let account = id(account_id)?;
        self.read(move|conn|{
            let tx=conn.transaction()?;
            let profile=account_profile::read(&tx,account)?;
            let initialized:Option<(i64,i64,i64,Option<Vec<u8>>)>=tx.prepare_cached("SELECT policy_version,initialized_filetime,origin_kind,origin_receipt_sha256 FROM account_redeem_initializations WHERE account_id=?1")?.query_row([account],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).optional()?;
            let (policy,time,kind,digest)=initialized.ok_or(Error::IncompleteAccountProfile)?;
            if policy!=1 || time<=0 || (time as u64)<profile.created_filetime {return Err(Error::Integrity("invalid redeem account initialization".into()));}
            match kind {
                1 if digest.is_none() && time as u64==profile.created_filetime=>(),
                2 if digest.as_deref()==Some(origin_digest(&tx)?.as_slice())=>(),
                _=>return Err(Error::Integrity("invalid redeem account provenance".into())),
            }
            let count:i64=tx.prepare_cached("SELECT count(*) FROM account_redeem_tokens WHERE account_id=?1")?.query_row([account],|row|row.get(0))?;
            if count!=0 {return Err(Error::Integrity("v1 redeem token contents are unsupported".into()));}
            tx.commit()?;
            Ok(AccountRedemptionSnapshot {account_id:account as u64,policy_version:policy as u64,initialized_filetime:time as u64})
        })
    }
}

//! An optional owner-authorised, once-per-account capital allocation.
//! This is an offline provisioning API. There is no client RPC. Character
//! creation can redeem a pending payment but cannot select its beneficiaries.
//! The normal treasury, journal and wallet invariants apply to both paths.
use super::{
    Error, Result, Storage,
    player_corporations::{LedgerEntry, character_party, ledger_move, treasury_party},
};
use crucysian_domain::ids::STARTING_FUNDS_TREASURY;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS account_opening_capital(
        account_id INTEGER PRIMARY KEY REFERENCES accounts(id),
        target_minor INTEGER NOT NULL CHECK(target_minor BETWEEN 1 AND 50000000),
        approved_filetime INTEGER NOT NULL CHECK(approved_filetime>0),
        character_id INTEGER UNIQUE REFERENCES characters(id),
        applied_filetime INTEGER,
        paid_minor INTEGER,
        CHECK((character_id IS NULL AND applied_filetime IS NULL AND paid_minor IS NULL)
          OR (character_id IS NOT NULL AND applied_filetime IS NOT NULL AND applied_filetime>0
            AND paid_minor IS NOT NULL AND paid_minor BETWEEN 0 AND target_minor))
    );
    CREATE TRIGGER IF NOT EXISTS opening_capital_no_replace BEFORE INSERT ON account_opening_capital
      WHEN EXISTS(SELECT 1 FROM account_opening_capital WHERE account_id=NEW.account_id)
      BEGIN SELECT RAISE(ABORT,'Capital already authorised'); END;
    CREATE TRIGGER IF NOT EXISTS opening_capital_keep_receipt BEFORE DELETE ON account_opening_capital
      WHEN OLD.character_id IS NOT NULL
      BEGIN SELECT RAISE(ABORT,'Capital receipt is permanent'); END;
    CREATE TRIGGER IF NOT EXISTS opening_capital_final BEFORE UPDATE ON account_opening_capital
      WHEN OLD.character_id IS NOT NULL OR NEW.account_id<>OLD.account_id
      OR NEW.target_minor<>OLD.target_minor OR NEW.approved_filetime<>OLD.approved_filetime
      BEGIN SELECT RAISE(ABORT,'Capital receipt is final'); END;
";

fn enabled(tx: &Transaction<'_>) -> Result<bool> {
    Ok(tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='account_opening_capital')")?.query_row([],|r|r.get(0))?)
}

pub(super) fn redeem(tx: &Transaction<'_>, account: i64, character: i64, now: i64) -> Result<()> {
    if !enabled(tx)? {
        return Ok(());
    }
    let Some((target, school)) = tx
        .prepare_cached(
            "SELECT a.target_minor,p.corporation_id FROM account_opening_capital a
        JOIN characters c ON c.account_id=a.account_id
        JOIN character_profiles p ON p.character_id=c.id
        WHERE a.account_id=?1 AND a.character_id IS NULL AND c.id=?2
          AND coalesce(c.delete_prepare_time,0)=0
          AND NOT EXISTS (SELECT 1 FROM account_roles WHERE account_id=a.account_id)
          AND NOT EXISTS (SELECT 1 FROM account_access WHERE account_id=a.account_id)
          AND NOT EXISTS (SELECT 1 FROM character_terminations WHERE character_id=c.id)
          AND NOT EXISTS (SELECT 1 FROM characters WHERE account_id=a.account_id AND id<>c.id)",
        )?
        .query_row(params![account, character], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })
        .optional()?
    else {
        return Ok(());
    };
    let recipient = character_party(tx, character)?;
    let balance: i64 = tx
        .prepare_cached("SELECT balance FROM wallets WHERE id=?1 AND allow_negative=0")?
        .query_row([recipient.wallet], |r| r.get(0))?;
    if balance < 0 {
        return Err(Error::Invalid("negative opening wallet"));
    }
    let payment = (target - balance).max(0);
    if payment > 0 {
        ledger_move(
            tx,
            treasury_party(tx, STARTING_FUNDS_TREASURY, school)?,
            recipient,
            LedgerEntry {
                amount_minor: payment,
                ref_type: 11,
                reference: None,
                reason: Some("Industry startup capital".to_owned()),
                actor: character,
                now,
            },
        )?;
    }
    // An already wealthy character uses the allocation too. Spending later
    // or creating another character must never unlock a second transfer.
    if tx.execute(
        "UPDATE account_opening_capital SET character_id=?2,applied_filetime=?3,paid_minor=?4
        WHERE account_id=?1 AND character_id IS NULL",
        params![account, character, now, payment],
    )? != 1
    {
        return Err(Error::Conflict("capital allocation changed"));
    }
    Ok(())
}

impl Storage {
    /// Apply the host's ordered shortlist under the same exclusive writer as
    /// enrolment. The limit is lifetime per universe, including accounts no
    /// longer in the pool. Only unclaimed allocations can be reselected.
    pub fn allocate_opening_capital(
        &self,
        accounts: Vec<i64>,
        limit: usize,
        target_minor: i64,
        now: i64,
    ) -> Result<usize> {
        if accounts.len() > 9999
            || limit > accounts.len()
            || now <= 0
            || !(1..=50_000_000).contains(&target_minor)
            || accounts.iter().any(|&id| id <= 0)
        {
            return Err(Error::Invalid("invalid opening capital authorisation"));
        }
        self.call(move|conn|{
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !enabled(&tx)? {
                if limit==0 {return Ok(0)}
                tx.execute_batch(SCHEMA)?;
            }
            // Recompute only outstanding invitations. Never delete or
            // reassign a paid participant, even after an installation reset.
            tx.execute("DELETE FROM account_opening_capital WHERE character_id IS NULL",[])?;
            let completed:usize=tx.query_row("SELECT count(*) FROM account_opening_capital",[],|r|r.get(0))?;
            let mut remaining=limit.saturating_sub(completed);
            for account in accounts {
                if remaining==0 {break}
                let candidate:Option<Option<i64>>=tx.prepare_cached(
                    "SELECT min(c.id) FROM accounts a LEFT JOIN characters c ON c.account_id=a.id
                     WHERE a.id=?1 AND NOT EXISTS(SELECT 1 FROM account_opening_capital WHERE account_id=a.id)
                       AND NOT EXISTS(SELECT 1 FROM account_roles WHERE account_id=a.id)
                       AND NOT EXISTS(SELECT 1 FROM account_access WHERE account_id=a.id)
                     GROUP BY a.id HAVING count(c.id)<=1 AND max(coalesce(c.delete_prepare_time,0))=0
                       AND NOT EXISTS(SELECT 1 FROM character_terminations WHERE character_id=c.id)")?
                    .query_row([account],|r|r.get(0)).optional()?;
                let Some(character)=candidate else {continue};
                tx.prepare_cached("INSERT INTO account_opening_capital(account_id,target_minor,approved_filetime)
                    VALUES(?1,?2,?3)")?.execute(params![account,target_minor,now])?;
                if let Some(id)=character {redeem(&tx,account,id,now)?;}
                remaining-=1;
            }
            tx.commit()?;
            Ok(limit.saturating_sub(completed)-remaining)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    use tempfile::tempdir;
    #[test]
    fn one_balanced_payment_per_account_even_after_replay_and_population_changes() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("authority.sqlite");
        let db = fixture(&path)?;
        let a = db.create_character_transaction(command(1, "First Pilot", 1))?;
        assert_eq!(db.wallet_balance(a.character_id)?, 500_000);
        assert_eq!(
            db.allocate_opening_capital(vec![1, 2], 1, 50_000_000, 2)?,
            1
        );
        assert_eq!(db.wallet_balance(a.character_id)?, 50_000_000);
        assert_eq!(
            db.allocate_opening_capital(vec![2, 1], 1, 50_000_000, 3)?,
            0
        );
        assert_eq!(
            db.allocate_opening_capital(vec![2, 1], 2, 50_000_000, 4)?,
            1
        );
        let b = db.create_character_transaction(command(2, "Second Pilot", 2))?;
        assert_eq!(db.wallet_balance(b.character_id)?, 50_000_000);
        assert!(
            db.create_character_transaction(command(2, "Second Pilot", 2))?
                .replayed
        );
        let other = db.create_character_transaction(command(2, "Another Pilot", 3))?;
        assert_eq!(db.wallet_balance(other.character_id)?, 500_000);
        db.shutdown()?;
        let db = Storage::open(&path, 4)?;
        assert_eq!(db.allocate_opening_capital(vec![], 0, 50_000_000, 5)?, 0);
        assert_eq!(
            db.allocate_opening_capital(vec![1, 2], 2, 50_000_000, 6)?,
            0
        );
        db.read(|c|{
            let rows:(i64,i64,i64)=c.query_row(
                "SELECT count(*),sum(balance_after-balance_before),sum(max(0,balance_after-balance_before))
                  FROM general_wallet_journal WHERE reason='Industry startup capital'",[],
                |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            assert_eq!(rows,(4,0,99_000_000));
            Ok(())
        })?;
        db.shutdown()
    }
    #[test]
    fn an_unclaimed_allocation_can_be_cancelled_and_a_gm_cannot_claim_one() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("authority.sqlite"))?;
        db.call(|c| {
            c.execute("INSERT INTO account_roles VALUES(1,1)", [])?;
            Ok(())
        })?;
        assert_eq!(
            db.allocate_opening_capital(vec![1, 2], 2, 50_000_000, 1)?,
            1
        );
        db.allocate_opening_capital(vec![], 0, 50_000_000, 2)?;
        for (n, name) in [(1, "Owner Pilot"), (2, "Regular Pilot")] {
            let a = db.create_character_transaction(command(n, name, n as u8))?;
            assert_eq!(db.wallet_balance(a.character_id)?, 500_000);
        }
        db.shutdown()
    }
}

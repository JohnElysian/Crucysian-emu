//! Dated personal ISK postings over the existing balanced wallet ledger.
use super::{Error, Result, Storage, characters, id};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

#[derive(Clone, Copy)]
pub struct PersonalTransferRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub context_revision: u64,
    pub recipient_id: u64,
    pub amount_minor: i64,
    pub occurred_filetime: u64,
}
#[derive(Clone, Debug)]
pub struct PersonalTransfer {
    pub operation: String,
    pub sender: u64,
    pub recipient: u64,
    pub amount_minor: i64,
    pub sender_after: i64,
    pub recipient_after: i64,
}

/// Version 21 remains unchanged; no legacy transfer is assigned a date here.
pub(crate) fn migrate_v22(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE INDEX wallet_issuance_journal_wallet ON wallet_journal_ids(wallet_id,transaction_id);
      CREATE TRIGGER wallet_issuance_journal_owner BEFORE INSERT ON wallet_journal_ids WHEN NOT EXISTS(SELECT 1 FROM development_wallet_entries e WHERE e.server_nonce=NEW.server_nonce AND e.wallet_id=NEW.wallet_id) BEGIN SELECT RAISE(ABORT,'wallet journal owner mismatch'); END;
      CREATE TABLE wallet_journal_sequence(singleton INTEGER PRIMARY KEY CHECK(singleton=1), next_id INTEGER NOT NULL CHECK(next_id>0));
      CREATE INDEX wallet_entries_wallet ON wallet_entries(wallet_id,op);
      INSERT INTO wallet_journal_sequence VALUES(1,1);
      CREATE TRIGGER development_wallet_journal_identity AFTER INSERT ON development_wallet_entries BEGIN
        UPDATE wallet_journal_sequence SET next_id=next_id+1 WHERE singleton=1;
        INSERT INTO wallet_journal_ids(transaction_id,server_nonce,wallet_id) SELECT next_id-1,NEW.server_nonce,NEW.wallet_id FROM wallet_journal_sequence WHERE singleton=1;
      END;
      CREATE TABLE wallet_transfer_metadata(
        operation TEXT PRIMARY KEY REFERENCES wallet_transfers(op),
        sender_character INTEGER NOT NULL REFERENCES characters(id), recipient_character INTEGER NOT NULL REFERENCES characters(id),
        occurred_filetime INTEGER NOT NULL CHECK(occurred_filetime>0), reason TEXT NOT NULL CHECK(length(reason)<=160));
      CREATE TABLE wallet_transfer_journal(
        transaction_id INTEGER PRIMARY KEY CHECK(transaction_id>0), operation TEXT NOT NULL, wallet_id INTEGER NOT NULL,
        balance_before INTEGER NOT NULL, balance_after INTEGER NOT NULL, UNIQUE(operation,wallet_id),
        FOREIGN KEY(operation,wallet_id) REFERENCES wallet_entries(op,wallet_id));
      CREATE INDEX wallet_transfer_journal_wallet ON wallet_transfer_journal(wallet_id,transaction_id);
      CREATE TRIGGER wallet_transfer_metadata_no_update BEFORE UPDATE ON wallet_transfer_metadata BEGIN SELECT RAISE(ABORT,'wallet transfer metadata immutable'); END;
      CREATE TRIGGER wallet_transfer_metadata_no_delete BEFORE DELETE ON wallet_transfer_metadata BEGIN SELECT RAISE(ABORT,'wallet transfer metadata immutable'); END;
      CREATE TRIGGER wallet_transfer_journal_no_update BEFORE UPDATE ON wallet_transfer_journal BEGIN SELECT RAISE(ABORT,'wallet transfer journal immutable'); END;
      CREATE TRIGGER wallet_transfer_journal_no_delete BEFORE DELETE ON wallet_transfer_journal BEGIN SELECT RAISE(ABORT,'wallet transfer journal immutable'); END;
      CREATE TRIGGER wallet_transfer_journal_no_collision BEFORE INSERT ON wallet_transfer_journal WHEN EXISTS(SELECT 1 FROM wallet_journal_ids WHERE transaction_id=NEW.transaction_id) BEGIN SELECT RAISE(ABORT,'wallet journal identity collision'); END;
      CREATE TRIGGER wallet_dev_journal_no_collision BEFORE INSERT ON wallet_journal_ids WHEN EXISTS(SELECT 1 FROM wallet_transfer_journal WHERE transaction_id=NEW.transaction_id) BEGIN SELECT RAISE(ABORT,'wallet journal identity collision'); END;
      CREATE TRIGGER wallet_metadata_no_replace BEFORE INSERT ON wallet_transfer_metadata WHEN EXISTS(SELECT 1 FROM wallet_transfer_metadata WHERE operation=NEW.operation) BEGIN SELECT RAISE(ABORT,'wallet metadata exists'); END;
      CREATE TRIGGER wallet_journal_no_replace BEFORE INSERT ON wallet_transfer_journal WHEN EXISTS(SELECT 1 FROM wallet_transfer_journal WHERE transaction_id=NEW.transaction_id OR (operation=NEW.operation AND wallet_id=NEW.wallet_id)) BEGIN SELECT RAISE(ABORT,'wallet journal record exists'); END;
      CREATE TABLE wallet_history_state(wallet_id INTEGER PRIMARY KEY REFERENCES wallets(id), valid INTEGER NOT NULL CHECK(valid IN(0,1)));
      CREATE TABLE wallet_balance_pending(wallet_id INTEGER PRIMARY KEY REFERENCES wallet_history_state(wallet_id), before_balance INTEGER NOT NULL, after_balance INTEGER NOT NULL, entry_seen INTEGER NOT NULL CHECK(entry_seen IN(0,1)));
      CREATE TABLE wallet_history_permits(wallet_id INTEGER PRIMARY KEY REFERENCES wallet_history_state(wallet_id));
    ")?;
    let missing_owner: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM wallet_journal_ids j LEFT JOIN development_wallet_entries e USING(server_nonce) WHERE e.server_nonce IS NULL OR j.wallet_id IS NOT e.wallet_id)")?.query_row([], |row| row.get(0))?;
    if missing_owner {
        return Err(Error::Integrity("issuance journal owner is unknown".into()));
    }
    initialize_wallet_history(tx)?;
    tx.execute_batch("
      CREATE TRIGGER wallet_history_no_replace BEFORE INSERT ON wallet_history_state WHEN EXISTS(SELECT 1 FROM wallet_history_state WHERE wallet_id=NEW.wallet_id) BEGIN SELECT RAISE(ABORT,'wallet history identity exists'); END;
      CREATE TRIGGER wallet_history_no_delete BEFORE DELETE ON wallet_history_state BEGIN SELECT RAISE(ABORT,'wallet history state retained'); END;
      CREATE TRIGGER wallet_history_update_guard BEFORE UPDATE ON wallet_history_state WHEN NEW.wallet_id<>OLD.wallet_id OR NOT EXISTS(SELECT 1 FROM wallet_history_permits WHERE wallet_id=OLD.wallet_id) BEGIN SELECT RAISE(ABORT,'wallet history is ledger-derived'); END;
      CREATE TRIGGER wallet_pending_insert_guard BEFORE INSERT ON wallet_balance_pending WHEN NOT EXISTS(SELECT 1 FROM wallet_history_permits WHERE wallet_id=NEW.wallet_id) BEGIN SELECT RAISE(ABORT,'wallet pending is ledger-derived'); END;
      CREATE TRIGGER wallet_pending_update_guard BEFORE UPDATE ON wallet_balance_pending WHEN NEW.wallet_id<>OLD.wallet_id OR NOT EXISTS(SELECT 1 FROM wallet_history_permits WHERE wallet_id=OLD.wallet_id) BEGIN SELECT RAISE(ABORT,'wallet pending is ledger-derived'); END;
      CREATE TRIGGER wallet_pending_delete_guard BEFORE DELETE ON wallet_balance_pending WHEN NOT EXISTS(SELECT 1 FROM wallet_history_permits WHERE wallet_id=OLD.wallet_id) BEGIN SELECT RAISE(ABORT,'wallet pending is ledger-derived'); END;
      CREATE TRIGGER wallet_history_initialize AFTER INSERT ON character_service_initializations BEGIN
        INSERT INTO wallet_history_state(wallet_id,valid)
        SELECT cw.wallet_id,CASE WHEN NEW.policy_version=1 AND NEW.initialized_filetime=p.created_filetime AND w.allow_negative=0 AND w.balance=0
          AND NOT EXISTS(SELECT 1 FROM wallet_entries e WHERE e.wallet_id=cw.wallet_id)
          AND NOT EXISTS(SELECT 1 FROM development_wallet_entries e WHERE e.wallet_id=cw.wallet_id) THEN 1 ELSE 0 END
        FROM character_wallets cw JOIN wallets w ON w.id=cw.wallet_id JOIN character_profiles p ON p.character_id=cw.character_id WHERE cw.character_id=NEW.character_id;
      END;
      CREATE TRIGGER wallet_history_balance_change AFTER UPDATE OF balance ON wallets WHEN NEW.balance<>OLD.balance AND EXISTS(SELECT 1 FROM wallet_history_state WHERE wallet_id=NEW.id) BEGIN
        INSERT INTO wallet_history_permits VALUES(NEW.id);
        UPDATE wallet_history_state SET valid=0 WHERE wallet_id=NEW.id AND (valid<>1 OR EXISTS(SELECT 1 FROM wallet_balance_pending WHERE wallet_id=NEW.id));
        INSERT INTO wallet_balance_pending(wallet_id,before_balance,after_balance,entry_seen)
          SELECT NEW.id,OLD.balance,NEW.balance,0 WHERE EXISTS(SELECT 1 FROM wallet_history_state WHERE wallet_id=NEW.id AND valid=1);
        DELETE FROM wallet_history_permits WHERE wallet_id=NEW.id;
      END;
      CREATE TRIGGER wallet_history_entry_insert AFTER INSERT ON wallet_entries WHEN EXISTS(SELECT 1 FROM wallet_history_state WHERE wallet_id=NEW.wallet_id) BEGIN
        INSERT INTO wallet_history_permits VALUES(NEW.wallet_id);
        UPDATE wallet_history_state SET valid=0 WHERE wallet_id=NEW.wallet_id AND NOT EXISTS(SELECT 1 FROM wallet_balance_pending WHERE wallet_id=NEW.wallet_id AND entry_seen=0);
        UPDATE wallet_balance_pending SET entry_seen=1 WHERE wallet_id=NEW.wallet_id AND entry_seen=0;
        DELETE FROM wallet_history_permits WHERE wallet_id=NEW.wallet_id;
      END;
      CREATE TRIGGER wallet_history_development_post AFTER INSERT ON development_wallet_entries WHEN EXISTS(SELECT 1 FROM wallet_history_state WHERE wallet_id=NEW.wallet_id) BEGIN
        INSERT INTO wallet_history_permits VALUES(NEW.wallet_id);
        UPDATE wallet_history_state SET valid=0 WHERE wallet_id=NEW.wallet_id AND NOT EXISTS(
          SELECT 1 FROM wallet_balance_pending p JOIN wallets w ON w.id=p.wallet_id
          JOIN character_wallets cw ON cw.wallet_id=p.wallet_id JOIN characters c ON c.id=cw.character_id
          JOIN development_command_receipts d ON d.server_nonce=NEW.server_nonce
          WHERE p.wallet_id=NEW.wallet_id AND p.entry_seen=0 AND d.character_id=cw.character_id AND d.account_id=c.account_id
          AND p.before_balance=NEW.balance_before AND p.after_balance=NEW.balance_after AND p.before_balance+NEW.delta_minor_units=p.after_balance AND w.balance=p.after_balance);
        DELETE FROM wallet_balance_pending WHERE wallet_id=NEW.wallet_id AND EXISTS(SELECT 1 FROM wallet_history_state WHERE wallet_id=NEW.wallet_id AND valid=1);
        DELETE FROM wallet_history_permits WHERE wallet_id=NEW.wallet_id;
      END;
      CREATE TRIGGER wallet_history_dated_post AFTER INSERT ON wallet_transfer_journal WHEN EXISTS(SELECT 1 FROM wallet_history_state WHERE wallet_id=NEW.wallet_id) BEGIN
        INSERT INTO wallet_history_permits VALUES(NEW.wallet_id);
        UPDATE wallet_history_state SET valid=0 WHERE wallet_id=NEW.wallet_id AND NOT EXISTS(
          SELECT 1 FROM wallet_balance_pending p JOIN wallets w ON w.id=p.wallet_id JOIN wallet_entries e ON e.op=NEW.operation AND e.wallet_id=p.wallet_id
          JOIN wallet_transfers t ON t.op=e.op JOIN wallet_transfer_metadata m ON m.operation=e.op
          JOIN character_wallets sender ON sender.character_id=m.sender_character JOIN character_wallets recipient ON recipient.character_id=m.recipient_character
          WHERE p.wallet_id=NEW.wallet_id AND p.entry_seen=1 AND p.before_balance=NEW.balance_before AND p.after_balance=NEW.balance_after
          AND p.before_balance+e.delta=p.after_balance AND w.balance=p.after_balance AND sender.wallet_id=t.source AND recipient.wallet_id=t.destination
          AND ((p.wallet_id=t.source AND e.delta=-t.amount) OR (p.wallet_id=t.destination AND e.delta=t.amount)));
        DELETE FROM wallet_balance_pending WHERE wallet_id=NEW.wallet_id AND EXISTS(SELECT 1 FROM wallet_history_state WHERE wallet_id=NEW.wallet_id AND valid=1);
        DELETE FROM wallet_history_permits WHERE wallet_id=NEW.wallet_id;
      END;
      CREATE TRIGGER wallet_entry_immutable_update BEFORE UPDATE ON wallet_entries BEGIN SELECT RAISE(ABORT,'wallet entry immutable'); END;
      CREATE TRIGGER wallet_entry_immutable_delete BEFORE DELETE ON wallet_entries BEGIN SELECT RAISE(ABORT,'wallet entry immutable'); END;
      CREATE TRIGGER wallet_entry_immutable_insert BEFORE INSERT ON wallet_entries WHEN EXISTS(SELECT 1 FROM wallet_entries WHERE op=NEW.op AND wallet_id=NEW.wallet_id) BEGIN SELECT RAISE(ABORT,'wallet entry exists'); END;
      CREATE TRIGGER wallet_transfer_immutable_update BEFORE UPDATE ON wallet_transfers BEGIN SELECT RAISE(ABORT,'wallet transfer immutable'); END;
      CREATE TRIGGER wallet_transfer_immutable_delete BEFORE DELETE ON wallet_transfers BEGIN SELECT RAISE(ABORT,'wallet transfer immutable'); END;
      CREATE TRIGGER wallet_transfer_immutable_insert BEFORE INSERT ON wallet_transfers WHEN EXISTS(SELECT 1 FROM wallet_transfers WHERE op=NEW.op) BEGIN SELECT RAISE(ABORT,'wallet transfer exists'); END;")?;
    Ok(())
}

/// Initialize the validity marker only from existing, fully explained origins.
fn initialize_wallet_history(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"      INSERT INTO wallet_history_state(wallet_id,valid)
        SELECT cw.wallet_id,CASE WHEN s.policy_version=1 AND s.initialized_filetime=p.created_filetime AND w.allow_negative=0 AND w.balance>=0
          AND NOT EXISTS(SELECT 1 FROM wallet_entries e WHERE e.wallet_id=cw.wallet_id)
          AND w.balance=(SELECT coalesce(sum(e.delta_minor_units),0) FROM development_wallet_entries e WHERE e.wallet_id=cw.wallet_id)
          AND NOT EXISTS(SELECT 1 FROM development_wallet_entries e LEFT JOIN development_command_receipts d USING(server_nonce) LEFT JOIN wallet_journal_ids j USING(server_nonce)
                         WHERE e.wallet_id=cw.wallet_id AND (d.server_nonce IS NULL OR j.transaction_id IS NULL OR d.character_id<>cw.character_id OR d.account_id<>c.account_id))
          AND NOT EXISTS(SELECT 1 FROM (SELECT e.balance_before,lag(e.balance_after,1,0) OVER (ORDER BY j.transaction_id) AS previous_balance
                         FROM development_wallet_entries e JOIN wallet_journal_ids j USING(server_nonce) WHERE e.wallet_id=cw.wallet_id) WHERE balance_before<>previous_balance)
          THEN 1 ELSE 0 END
        FROM character_wallets cw JOIN wallets w ON w.id=cw.wallet_id JOIN characters c ON c.id=cw.character_id
        LEFT JOIN character_profiles p ON p.character_id=cw.character_id LEFT JOIN character_service_initializations s ON s.character_id=cw.character_id;"#)?;
    Ok(())
}

/// Allocate from the shared ISK journal sequence inside the caller's transaction.
pub(crate) fn allocate_journal_id(tx: &Transaction<'_>) -> Result<i64> {
    let id: i64 = tx.prepare_cached("SELECT next_id FROM wallet_journal_sequence WHERE singleton=1")?.query_row([],
        |r| r.get(0),
    )?;
    tx.prepare_cached("UPDATE wallet_journal_sequence SET next_id=next_id+1 WHERE singleton=1")?.execute([],
    )?;
    Ok(id)
}

/// Add insurance journal support without initializing any financial authority.
/// The separately initialized sink is a real wallet, not a character wallet.
pub(crate) fn migrate_insurance_journal(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE insurance_wallet_journal(
      transaction_id INTEGER PRIMARY KEY CHECK(transaction_id>0),
      operation TEXT NOT NULL UNIQUE, wallet_id INTEGER NOT NULL,
      event_id INTEGER NOT NULL UNIQUE REFERENCES insurance_contract_events(event_id),
      insurer_owner INTEGER NOT NULL CHECK(insurer_owner=1000113),
      balance_before INTEGER NOT NULL, balance_after INTEGER NOT NULL,
      FOREIGN KEY(operation,wallet_id) REFERENCES wallet_entries(op,wallet_id));
      CREATE INDEX insurance_wallet_journal_wallet ON insurance_wallet_journal(wallet_id,transaction_id);
      CREATE TRIGGER insurance_wallet_journal_no_update BEFORE UPDATE ON insurance_wallet_journal BEGIN SELECT RAISE(ABORT,'insurance journal immutable'); END;
      CREATE TRIGGER insurance_wallet_journal_no_delete BEFORE DELETE ON insurance_wallet_journal BEGIN SELECT RAISE(ABORT,'insurance journal immutable'); END;
      CREATE TRIGGER insurance_wallet_journal_guard BEFORE INSERT ON insurance_wallet_journal
      WHEN EXISTS(SELECT 1 FROM insurance_wallet_journal WHERE transaction_id=NEW.transaction_id OR operation=NEW.operation OR event_id=NEW.event_id)
        OR EXISTS(SELECT 1 FROM wallet_journal_ids WHERE transaction_id=NEW.transaction_id)
        OR EXISTS(SELECT 1 FROM wallet_transfer_journal WHERE transaction_id=NEW.transaction_id)
        OR NEW.transaction_id<>(SELECT next_id-1 FROM wallet_journal_sequence WHERE singleton=1)
        OR NOT EXISTS(SELECT 1 FROM insurance_contract_events ev
          JOIN insurance_contracts ic ON ic.contract_id=ev.contract_id AND ic.ship_id=ev.ship_id AND ic.owner_id=ev.character_id AND ic.start_filetime=ev.occurred_filetime AND ic.status=0
          JOIN character_wallets cw ON cw.character_id=ev.character_id
          JOIN wallet_transfers t ON t.op=NEW.operation AND t.source=cw.wallet_id AND t.destination=1000113
          JOIN wallet_entries debit ON debit.op=t.op AND debit.wallet_id=t.source AND debit.delta=-t.amount
          JOIN wallet_entries credit ON credit.op=t.op AND credit.wallet_id=t.destination AND credit.delta=t.amount
          JOIN wallet_balance_pending payer ON payer.wallet_id=t.source AND payer.entry_seen=1
          JOIN wallet_balance_pending sink ON sink.wallet_id=t.destination AND sink.entry_seen=1
          JOIN wallet_history_state ph ON ph.wallet_id=t.source AND ph.valid=1
          JOIN wallet_history_state sh ON sh.wallet_id=t.destination AND sh.valid=1
          JOIN wallets pw ON pw.id=t.source JOIN wallets sw ON sw.id=t.destination
          WHERE ev.event_id=NEW.event_id AND ev.event_kind=1 AND ev.occurred_filetime>0 AND ev.ship_id>0
          AND t.amount=ic.premium_minor AND (SELECT count(*) FROM wallet_entries WHERE op=t.op)=2
          AND NEW.wallet_id=t.source AND NEW.balance_before=payer.before_balance AND NEW.balance_after=payer.after_balance
          AND payer.before_balance+debit.delta=payer.after_balance AND pw.balance=payer.after_balance
          AND sink.before_balance+credit.delta=sink.after_balance AND sw.balance=sink.after_balance)
      BEGIN SELECT RAISE(ABORT,'invalid insurance premium journal'); END;
      CREATE TRIGGER insurance_journal_finish AFTER INSERT ON insurance_wallet_journal BEGIN
        INSERT INTO wallet_history_permits VALUES(NEW.wallet_id),(1000113);
        DELETE FROM wallet_balance_pending WHERE wallet_id IN (NEW.wallet_id,1000113);
        DELETE FROM wallet_history_permits WHERE wallet_id IN (NEW.wallet_id,1000113);
      END;
      CREATE TRIGGER insurance_sink_not_character BEFORE INSERT ON character_wallets WHEN NEW.wallet_id=1000113 BEGIN SELECT RAISE(ABORT,'insurance sink is not a character wallet'); END;
      CREATE TRIGGER insurance_dev_journal_no_collision BEFORE INSERT ON wallet_journal_ids WHEN EXISTS(SELECT 1 FROM insurance_wallet_journal WHERE transaction_id=NEW.transaction_id) BEGIN SELECT RAISE(ABORT,'wallet journal identity collision'); END;
      CREATE TRIGGER insurance_transfer_journal_no_collision BEFORE INSERT ON wallet_transfer_journal WHEN EXISTS(SELECT 1 FROM insurance_wallet_journal WHERE transaction_id=NEW.transaction_id) BEGIN SELECT RAISE(ABORT,'wallet journal identity collision'); END;")?;
    Ok(())
}

/// Establish a freshly provisioned sink's history only at world initialization.
pub(crate) fn initialize_insurance_sink(tx: &Transaction<'_>) -> Result<()> {
    let fresh: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM wallets w WHERE w.id=1000113 AND w.balance=0 AND w.allow_negative=0
      AND NOT EXISTS(SELECT 1 FROM character_wallets WHERE wallet_id=w.id)
      AND NOT EXISTS(SELECT 1 FROM wallet_entries WHERE wallet_id=w.id)
      AND NOT EXISTS(SELECT 1 FROM wallet_transfers WHERE source=w.id OR destination=w.id)
      AND NOT EXISTS(SELECT 1 FROM development_wallet_entries WHERE wallet_id=w.id)
      AND NOT EXISTS(SELECT 1 FROM wallet_history_state WHERE wallet_id=w.id))")?.query_row([], |r| r.get(0))?;
    if !fresh {
        return Err(Error::Integrity(
            "insurance sink is not freshly initialized".into(),
        ));
    }
    tx.prepare_cached("INSERT INTO wallet_history_state(wallet_id,valid) VALUES(1000113,1)")?.execute([],
    )?;
    Ok(())
}

/// Post a premium within the caller's transaction, after inserting its issue event.
pub(crate) fn post_insurance_premium(
    tx: &Transaction<'_>,
    profile: &super::CharacterStateSnapshot,
    operation: &str,
    sink_wallet: i64,
    insurer_owner: i64,
    amount_minor: i64,
    occurred_filetime: i64,
    event_id: i64,
) -> Result<i64> {
    let wallet = id(profile.wallet_id)?;
    let character = id(profile.character_id)?;
    let account = id(profile.account_id)?;
    if sink_wallet != 1000113
        || wallet == sink_wallet
        || insurer_owner != 1000113
        || amount_minor <= 0
        || occurred_filetime <= 0
        || event_id <= 0
        || operation.is_empty()
    {
        return Err(Error::Invalid("invalid insurance premium"));
    }
    let event: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM insurance_contract_events ev JOIN insurance_contracts ic ON ic.contract_id=ev.contract_id AND ic.ship_id=ev.ship_id AND ic.owner_id=ev.character_id AND ic.start_filetime=ev.occurred_filetime AND ic.status=0 WHERE ev.event_id=?1 AND ev.event_kind=1 AND ev.character_id=?2 AND ev.occurred_filetime=?3 AND ev.ship_id>0 AND ic.premium_minor=?4)")?.query_row(params![event_id,character,occurred_filetime,amount_minor], |r|r.get(0))?;
    if !event {
        return Err(Error::Integrity("insurance issue event mismatch".into()));
    }
    let origin: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_service_initializations s JOIN character_profiles p ON p.character_id=s.character_id JOIN account_aur_balances a ON a.account_id=?2 JOIN character_wallets cw ON cw.character_id=s.character_id JOIN wallets w ON w.id=cw.wallet_id WHERE s.character_id=?1 AND cw.wallet_id=?3 AND w.balance=?4 AND w.allow_negative=0 AND s.policy_version=1 AND s.initialized_filetime=p.created_filetime AND a.policy_version=1)")?.query_row(params![character,account,wallet,profile.wallet_balance], |r|r.get(0))?;
    if !origin {
        return Err(Error::IncompleteCharacterProfile);
    }
    super::wallet_reads::validate_isk_history(tx, profile)?;
    let sink: Option<(i64,i64,i64,bool)> = tx.prepare_cached("SELECT w.balance,w.allow_negative,h.valid,(EXISTS(SELECT 1 FROM wallet_balance_pending WHERE wallet_id=w.id) OR EXISTS(SELECT 1 FROM wallet_history_permits WHERE wallet_id=w.id)) FROM wallets w JOIN wallet_history_state h ON h.wallet_id=w.id WHERE w.id=?1")?.query_row([sink_wallet], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    let (sink_before, _, _, _) = sink
        .filter(|(balance, allow, valid, pending)| {
            *balance >= 0 && *allow == 0 && *valid == 1 && !*pending
        })
        .ok_or_else(|| Error::Integrity("insurance sink history is not established".into()))?;
    let scale: i64 = tx.prepare_cached("SELECT isk_minor_units_per_unit FROM local_currency_policy WHERE singleton=1")?.query_row([],
        |r| r.get(0),
    )?;
    if scale != 100 {
        return Err(Error::Integrity(
            "wallet denomination not established".into(),
        ));
    }
    let after = profile
        .wallet_balance
        .checked_sub(amount_minor)
        .ok_or(Error::Invalid("wallet overflow"))?;
    let sink_after = sink_before
        .checked_add(amount_minor)
        .ok_or(Error::Invalid("wallet overflow"))?;
    if after < 0 {
        return Err(Error::InsufficientIsk {
            balance_minor: profile.wallet_balance,
            amount_minor,
        });
    }
    if after > (1i64 << 53) - 1 {
        return Err(Error::Invalid("wallet display range"));
    }
    tx.prepare_cached("UPDATE wallets SET balance=?2 WHERE id=?1")?.execute(params![wallet, after],
    )?;
    tx.prepare_cached("UPDATE wallets SET balance=?2 WHERE id=?1")?.execute(params![sink_wallet, sink_after],
    )?;
    tx.prepare_cached("INSERT INTO wallet_transfers(op,source,destination,amount) VALUES(?1,?2,?3,?4)")?.execute(params![operation, wallet, sink_wallet, amount_minor],
    )?;
    tx.prepare_cached("INSERT INTO wallet_entries(op,wallet_id,delta) VALUES(?1,?2,?3),(?1,?4,?5)")?.execute(params![operation, wallet, -amount_minor, sink_wallet, amount_minor],
    )?;
    let journal_id = allocate_journal_id(tx)?;
    tx.prepare_cached("INSERT INTO insurance_wallet_journal VALUES(?1,?2,?3,?4,?5,?6,?7)")?.execute(params![
            journal_id,
            operation,
            wallet,
            event_id,
            insurer_owner,
            profile.wallet_balance,
            after
        ],
    )?;
    super::wallet_reads::validate_isk_history(tx, profile)?;
    Ok(after)
}

/// The real wallet station service fees are paid into. Journal rows name the
/// corporation the fee went to; NPC corporations have no individual wallets.
const SERVICE_SINK: i64 = 1000125;
pub(crate) struct ServicePayment {
    pub(crate) ref_type: i64,
    pub(crate) owner_to: i64,
    pub(crate) reference_id: Option<i64>,
    pub(crate) amount_minor: i64,
    pub(crate) occurred_filetime: i64,
}
pub(crate) fn migrate_service_journal(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE service_wallet_journal(
      transaction_id INTEGER PRIMARY KEY CHECK(transaction_id>0),
      operation TEXT NOT NULL UNIQUE, wallet_id INTEGER NOT NULL,
      ref_type INTEGER NOT NULL CHECK(ref_type>0),
      owner_to INTEGER NOT NULL CHECK(owner_to>0),
      reference_id INTEGER CHECK(reference_id IS NULL OR reference_id>0),
      occurred_filetime INTEGER NOT NULL CHECK(occurred_filetime>0),
      balance_before INTEGER NOT NULL, balance_after INTEGER NOT NULL,
      FOREIGN KEY(operation,wallet_id) REFERENCES wallet_entries(op,wallet_id));
      CREATE INDEX service_wallet_journal_wallet ON service_wallet_journal(wallet_id,transaction_id);
      CREATE TRIGGER service_wallet_journal_no_update BEFORE UPDATE ON service_wallet_journal BEGIN SELECT RAISE(ABORT,'service journal immutable'); END;
      CREATE TRIGGER service_wallet_journal_no_delete BEFORE DELETE ON service_wallet_journal BEGIN SELECT RAISE(ABORT,'service journal immutable'); END;
      CREATE TRIGGER service_journal_finish AFTER INSERT ON service_wallet_journal BEGIN
        INSERT INTO wallet_history_permits VALUES(NEW.wallet_id),(1000125);
        DELETE FROM wallet_balance_pending WHERE wallet_id IN (NEW.wallet_id,1000125);
        DELETE FROM wallet_history_permits WHERE wallet_id IN (NEW.wallet_id,1000125);
      END;
      CREATE TRIGGER service_sink_not_character BEFORE INSERT ON character_wallets WHEN NEW.wallet_id=1000125 BEGIN SELECT RAISE(ABORT,'service sink is not a character wallet'); END;")?;
    Ok(())
}
/// Debit a station service fee inside the caller's transaction.
pub(crate) fn post_service_payment(
    tx: &Transaction<'_>,
    profile: &super::CharacterStateSnapshot,
    payment: ServicePayment,
) -> Result<i64> {
    let wallet = id(profile.wallet_id)?;
    if payment.amount_minor <= 0 || payment.occurred_filetime <= 0 || payment.owner_to <= 0 {
        return Err(Error::Invalid("invalid service payment"));
    }
    super::wallet_reads::validate_isk_history(tx, profile)?;
    tx.prepare_cached("INSERT INTO wallets(id,balance,allow_negative) SELECT ?1,0,0 WHERE NOT EXISTS(SELECT 1 FROM wallets WHERE id=?1)")?.execute([SERVICE_SINK],
    )?;
    tx.prepare_cached("INSERT INTO wallet_history_state(wallet_id,valid) SELECT ?1,1 WHERE NOT EXISTS(SELECT 1 FROM wallet_history_state WHERE wallet_id=?1)")?.execute([SERVICE_SINK],
    )?;
    let sink_before: i64 = tx.prepare_cached("SELECT balance FROM wallets WHERE id=?1")?.query_row([SERVICE_SINK],
        |r| r.get(0),
    )?;
    let after = profile
        .wallet_balance
        .checked_sub(payment.amount_minor)
        .ok_or(Error::Invalid("wallet overflow"))?;
    let sink_after = sink_before
        .checked_add(payment.amount_minor)
        .ok_or(Error::Invalid("wallet overflow"))?;
    if after < 0 {
        return Err(Error::InsufficientIsk {
            balance_minor: profile.wallet_balance,
            amount_minor: payment.amount_minor,
        });
    }
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| Error::Invalid("service randomness unavailable"))?;
    let operation = format!(
        "service:{}",
        nonce
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    tx.prepare_cached("UPDATE wallets SET balance=?2 WHERE id=?1")?.execute(params![wallet, after],
    )?;
    tx.prepare_cached("UPDATE wallets SET balance=?2 WHERE id=?1")?.execute(params![SERVICE_SINK, sink_after],
    )?;
    tx.prepare_cached("INSERT INTO wallet_transfers(op,source,destination,amount) VALUES(?1,?2,?3,?4)")?.execute(params![operation, wallet, SERVICE_SINK, payment.amount_minor],
    )?;
    tx.prepare_cached("INSERT INTO wallet_entries(op,wallet_id,delta) VALUES(?1,?2,?3),(?1,?4,?5)")?.execute(params![
            operation,
            wallet,
            -payment.amount_minor,
            SERVICE_SINK,
            payment.amount_minor
        ],
    )?;
    let journal_id = allocate_journal_id(tx)?;
    tx.prepare_cached("INSERT INTO service_wallet_journal VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")?.execute(params![
            journal_id,
            operation,
            wallet,
            payment.ref_type,
            payment.owner_to,
            payment.reference_id,
            payment.occurred_filetime,
            profile.wallet_balance,
            after
        ],
    )?;
    super::wallet_reads::validate_isk_history(tx, profile)?;
    Ok(after)
}

impl Storage {
    /// Each call is a distinct user-authorized payment; the stock RPC has no retry key.
    /// Prepare must reserve all required balance events before SQL commit.
    pub fn personal_isk_transfer<P, F>(
        &self,
        request: PersonalTransferRequest,
        reason: String,
        prepare: F,
    ) -> Result<P>
    where
        P: Send + 'static,
        F: FnOnce(&PersonalTransfer) -> Result<P> + Send + 'static,
    {
        let account = id(request.account_id)?;
        let sender = id(request.character_id)?;
        let recipient = id(request.recipient_id)?;
        let occurred = id(request.occurred_filetime)?;
        if sender == recipient
            || request.amount_minor <= 0
            || reason.encode_utf16().count() > 40
            || reason.contains('\0')
        {
            return Err(Error::Invalid("invalid personal transfer"));
        }
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let source=characters::snapshot_in_transaction(&tx,account,sender)?;
            if source.context_revision!=request.context_revision || source.delete_prepare_time.is_some_and(|t|t>0) {return Err(Error::Conflict("wallet selected context changed"));}
            let recipient_account:Option<i64>=tx.prepare_cached("SELECT account_id FROM characters WHERE id=?1 AND coalesce(delete_prepare_time,0)=0")?.query_row([recipient],|r|r.get(0)).optional()?;
            let target=characters::snapshot_in_transaction(&tx,recipient_account.ok_or(Error::NotFound)?,recipient)?;
            if target.delete_prepare_time.is_some_and(|t|t>0) {return Err(Error::NotFound);}
            for profile in [&source,&target] {
                let origin:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_service_initializations s JOIN character_profiles p ON p.character_id=s.character_id JOIN account_aur_balances a ON a.account_id=?2 WHERE s.character_id=?1 AND s.policy_version=1 AND s.initialized_filetime=p.created_filetime AND a.policy_version=1)")?.query_row(params![id(profile.character_id)?,id(profile.account_id)?],|r|r.get(0))?;
                if !origin {return Err(Error::IncompleteCharacterProfile);}
            }
            super::wallet_reads::validate_isk_history(&tx,&source)?;
            super::wallet_reads::validate_isk_history(&tx,&target)?;
            let scale:i64=tx.prepare_cached("SELECT isk_minor_units_per_unit FROM local_currency_policy WHERE singleton=1")?.query_row([],|r|r.get(0))?;
            if scale!=100 {return Err(Error::Integrity("wallet denomination not established".into()));}
            let source_after=source.wallet_balance.checked_sub(request.amount_minor).ok_or(Error::Invalid("wallet overflow"))?;
            let target_after=target.wallet_balance.checked_add(request.amount_minor).ok_or(Error::Invalid("wallet overflow"))?;
            if source_after<0 {return Err(Error::InsufficientIsk{balance_minor:source.wallet_balance,amount_minor:request.amount_minor});}
            // The selected client uses IEEE-754 doubles. Both resulting balances
            // must remain exactly representable in canonical minor units.
            if source_after>(1i64<<53)-1 || target_after>(1i64<<53)-1 {return Err(Error::Invalid("wallet display range"));}
            let mut nonce=[0u8;16]; getrandom::fill(&mut nonce).map_err(|_|Error::Invalid("wallet randomness unavailable"))?;
            let operation=format!("isk:{}",nonce.iter().map(|v|format!("{v:02x}")).collect::<String>());
            tx.prepare_cached("UPDATE wallets SET balance=?2 WHERE id=?1")?.execute(params![id(source.wallet_id)?,source_after])?;
            tx.prepare_cached("UPDATE wallets SET balance=?2 WHERE id=?1")?.execute(params![id(target.wallet_id)?,target_after])?;
            tx.prepare_cached("INSERT INTO wallet_transfers(op,source,destination,amount) VALUES(?1,?2,?3,?4)")?.execute(params![operation,id(source.wallet_id)?,id(target.wallet_id)?,request.amount_minor])?;
            tx.prepare_cached("INSERT INTO wallet_entries(op,wallet_id,delta) VALUES(?1,?2,?3),(?1,?4,?5)")?.execute(params![operation,id(source.wallet_id)?,-request.amount_minor,id(target.wallet_id)?,request.amount_minor])?;
            tx.prepare_cached("INSERT INTO wallet_transfer_metadata VALUES(?1,?2,?3,?4,?5)")?.execute(params![operation,sender,recipient,occurred,reason])?;
            for (wallet,before,after) in [(source.wallet_id,source.wallet_balance,source_after),(target.wallet_id,target.wallet_balance,target_after)] {
                let journal_id=allocate_journal_id(&tx)?;
                tx.prepare_cached("INSERT INTO wallet_transfer_journal VALUES(?1,?2,?3,?4,?5)")?.execute(params![journal_id,operation,id(wallet)?,before,after])?;
            }
            super::wallet_reads::validate_isk_history(&tx,&characters::snapshot_in_transaction(&tx,account,sender)?)?;
            super::wallet_reads::validate_isk_history(&tx,&characters::snapshot_in_transaction(&tx,recipient_account.unwrap(),recipient)?)?;
            let posting=PersonalTransfer{operation,sender:request.character_id,recipient:request.recipient_id,amount_minor:request.amount_minor,sender_after:source_after,recipient_after:target_after};
            let reservation=prepare(&posting)?;
            tx.commit()?; Ok(reservation)
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        development_commands::{CommandKind, DevelopmentCommand},
        wallet_reads::{WalletJournalQuery, WalletReadRequest},
    };
    use crucysian_domain::roles::development_game_master;

    #[test]
    fn dated_transfer_is_atomic_and_legacy_history_is_not_fabricated() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&dir.path().join("wallet-transfer.sqlite"))?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            crate::character_services::initialize_account(&tx, 1)?;
            crate::character_services::initialize_account(&tx, 2)?;
            tx.commit()?;
            Ok(())
        })?;
        let alice = db.create_character_transaction(crate::characters::tests::command(
            1,
            "Wallet Sender",
            1,
        ))?;
        let bob = db.create_character_transaction(crate::characters::tests::command(
            2,
            "Wallet Receiver",
            2,
        ))?;
        let grant = |nonce: u8, amount: i64| DevelopmentCommand {
            server_nonce: [nonce; 16],
            account_id: 1,
            character_id: alice.character_id,
            expected_context_revision: 1,
            actor_roles: development_game_master(),
            catalog_generation: 1,
            catalog_manifest_sha256: [0xab; 32],
            effective_filetime: 100 + u64::from(nonce),
            kind: CommandKind::GrantIsk {
                minor_units: amount,
            },
        };
        db.execute_development_command(grant(1, 12345), |_| Ok(()))
            .map_err(|_| Error::Invalid("fixture grant failed"))?;
        let source_id = alice.character_id as i64;
        let target_id = bob.character_id as i64;
        db.call(move |conn| {
            let tx=conn.transaction()?;
            // Reconstruct a pre-v22 wallet in this rollback-only migration test.
            // At that point characters started empty and only the development
            // grant had a dated journal. Keep the actual ledger untouched.
            tx.execute_batch("
                DROP TRIGGER wallet_history_no_delete;
                DELETE FROM wallet_history_state;
                CREATE TEMP VIEW wallets AS
                    SELECT id, balance - 500000 AS balance, allow_negative FROM main.wallets;
                CREATE TEMP VIEW wallet_entries AS
                    SELECT * FROM main.wallet_entries WHERE 0;
                CREATE TEMP TABLE development_wallet_entries AS
                    SELECT server_nonce, wallet_id, delta_minor_units,
                           balance_before - 500000 AS balance_before,
                           balance_after - 500000 AS balance_after
                    FROM main.development_wallet_entries;")?;
            initialize_wallet_history(&tx)?;
            let valid:(i64,i64)=tx.prepare_cached("SELECT (SELECT valid FROM wallet_history_state WHERE wallet_id=?1),(SELECT valid FROM wallet_history_state WHERE wallet_id=?2)")?.query_row(params![source_id,target_id],|r|Ok((r.get(0)?,r.get(1)?)))?;
            assert_eq!(valid,(1,1));
            tx.execute_batch("DELETE FROM wallet_history_state;")?;
            tx.prepare_cached("UPDATE development_wallet_entries SET balance_before=1,balance_after=balance_after+1 WHERE wallet_id=?1")?.execute([source_id])?;
            initialize_wallet_history(&tx)?;
            let malformed:(i64,i64)=tx.prepare_cached("SELECT (SELECT valid FROM wallet_history_state WHERE wallet_id=?1),(SELECT valid FROM wallet_history_state WHERE wallet_id=?2)")?.query_row(params![source_id,target_id],|r|Ok((r.get(0)?,r.get(1)?)))?;
            assert_eq!(malformed,(0,1));tx.rollback()?;Ok(())
        })?;
        let transfer = PersonalTransferRequest {
            account_id: 1,
            character_id: alice.character_id,
            context_revision: 1,
            recipient_id: bob.character_id,
            amount_minor: 2345,
            occurred_filetime: 200,
        };
        let overdraw = PersonalTransferRequest {
            amount_minor: 512_346,
            ..transfer
        };
        assert!(matches!(
            db.personal_isk_transfer(overdraw, "reason".into(), |_| Ok(())),
            Err(Error::InsufficientIsk {
                balance_minor: 512_345,
                amount_minor: 512_346
            })
        ));
        assert!(
            db.personal_isk_transfer::<(), _>(transfer, "reason".into(), |_| Err(Error::Conflict(
                "publication unavailable"
            )))
            .is_err()
        );
        assert_eq!(db.wallet_balance(alice.character_id)?, 512_345);
        assert_eq!(db.wallet_balance(bob.character_id)?, 500_000);
        let result =
            db.personal_isk_transfer(transfer, "reason".into(), |posting| Ok(posting.clone()))?;
        assert_eq!((result.sender_after, result.recipient_after), (510_000, 502_345));
        db.execute_development_command(grant(2, 100), |_| Ok(()))
            .map_err(|_| Error::Invalid("fixture grant failed"))?;
        let query = WalletJournalQuery {
            account_key: 1000,
            before_filetime: None,
            entry_type_id: None,
            transaction_id: None,
            reverse: true,
        };
        let alice_read = WalletReadRequest {
            account_id: 1,
            character_id: alice.character_id,
            expected_context_revision: 1,
        };
        let bob_read = WalletReadRequest {
            account_id: 2,
            character_id: bob.character_id,
            expected_context_revision: 1,
        };
        let alice_journal = db.wallet_read_snapshot(alice_read, Some(query))?;
        let bob_journal = db.wallet_read_snapshot(bob_read, Some(query))?;
        assert_eq!(alice_journal.entries.len(), 4);
        assert_eq!(bob_journal.entries.len(), 2);
        for entry in [&alice_journal.entries[3], &bob_journal.entries[1]] {
            assert_eq!(entry.entry_type_id, 11);
            assert_eq!(entry.delta_minor_units, 500_000);
            assert_eq!(entry.description.as_deref(), Some("Starting funds"));
        }
        assert_eq!(alice_journal.entries[1].entry_type_id, 10);
        assert_eq!(alice_journal.entries[1].delta_minor_units, -2345);
        assert_eq!(bob_journal.entries[0].delta_minor_units, 2345);
        assert_eq!(
            bob_journal.entries[0].description.as_deref(),
            Some("reason")
        );
        assert_ne!(
            alice_journal.entries[1].transaction_id,
            bob_journal.entries[0].transaction_id
        );
        assert!(alice_journal.entries[0].transaction_id > bob_journal.entries[0].transaction_id);
        for nonce in 3..30 {
            db.execute_development_command(grant(nonce, 1), |_| Ok(()))
                .map_err(|_| Error::Invalid("pagination fixture grant failed"))?;
        }
        let first = db.wallet_read_snapshot(alice_read, Some(query))?;
        assert_eq!(first.entries.len(), 25);
        let next = WalletJournalQuery {
            transaction_id: Some(first.entries.last().unwrap().transaction_id),
            ..query
        };
        let second = db.wallet_read_snapshot(alice_read, Some(next))?;
        assert_eq!(second.entries.len(), 6);
        let ids = first
            .entries
            .iter()
            .chain(&second.entries)
            .map(|v| v.transaction_id)
            .collect::<Vec<_>>();
        assert!(ids.windows(2).all(|pair| pair[0] > pair[1]));
        let ascending = WalletJournalQuery {
            reverse: false,
            ..query
        };
        let first_ascending = db.wallet_read_snapshot(alice_read, Some(ascending))?;
        let next_ascending = WalletJournalQuery {
            transaction_id: Some(first_ascending.entries.last().unwrap().transaction_id),
            ..ascending
        };
        let second_ascending = db.wallet_read_snapshot(alice_read, Some(next_ascending))?;
        let ascending_ids = first_ascending
            .entries
            .iter()
            .chain(&second_ascending.entries)
            .map(|entry| entry.transaction_id)
            .collect::<Vec<_>>();
        assert_eq!(ascending_ids, ids.iter().rev().copied().collect::<Vec<_>>());
        assert!(
            db.wallet_read_snapshot(
                bob_read,
                Some(WalletJournalQuery {
                    transaction_id: Some(ids[0]),
                    ..query
                })
            )
            .is_err()
        );
        let donations = db.wallet_read_snapshot(
            alice_read,
            Some(WalletJournalQuery {
                entry_type_id: Some(10),
                ..query
            }),
        )?;
        assert_eq!(donations.entries.len(), 1);
        let dated = db.wallet_read_snapshot(
            alice_read,
            Some(WalletJournalQuery {
                before_filetime: Some(105),
                ..query
            }),
        )?;
        assert_eq!(dated.entries.len(), 5);
        db.call(move |conn| {
            let tx = conn.transaction()?;
            let pending: i64 =
                tx.prepare_cached("SELECT count(*) FROM wallet_balance_pending")?.query_row([], |r| {
                    r.get(0)
                })?;
            assert_eq!(pending, 0);
            assert!(
                tx.prepare_cached("UPDATE wallet_history_state SET valid=0 WHERE wallet_id=?1")?.execute([alice.character_id as i64]
                )
                .is_err()
            );
            assert!(
                tx.prepare_cached("UPDATE wallet_entries SET delta=delta WHERE wallet_id=?1")?.execute([alice.character_id as i64]
                )
                .is_err()
            );
            tx.rollback()?;
            Ok(())
        })?;
        db.transfer(
            "legacy-undated".into(),
            alice.character_id,
            bob.character_id,
            1,
        )?;
        assert!(db.wallet_read_snapshot(alice_read, Some(query)).is_err());
        db.call(move |conn| {
            let tx=conn.transaction()?;
            tx.execute_batch("DROP TRIGGER wallet_pending_delete_guard; DROP TRIGGER wallet_history_no_delete; DELETE FROM wallet_balance_pending; DELETE FROM wallet_history_state;")?;
            initialize_wallet_history(&tx)?;
            let valid:(i64,i64)=tx.prepare_cached("SELECT (SELECT valid FROM wallet_history_state WHERE wallet_id=?1),(SELECT valid FROM wallet_history_state WHERE wallet_id=?2)")?.query_row(params![source_id,target_id],|r|Ok((r.get(0)?,r.get(1)?)))?;
            assert_eq!(valid,(0,0));tx.rollback()?;Ok(())
        })?;
        assert!(
            db.personal_isk_transfer(transfer, "later".into(), |_| Ok(()))
                .is_err()
        );
        Ok(())
    }
}

use super::super::{Error, Result, Storage, characters, id};
use super::{CorporationRoles, sql_u64, text};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

/// Internal authoritative changes. Service adapters supply authenticated owner,
/// revision and effective time; client arguments never supply trusted authority.
pub struct ServiceMutation {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_data_revision: u64,
    pub effective_filetime: u64,
    pub change: CharacterServiceChange,
}
pub enum CharacterServiceChange {
    SetSecurity {
        rating: f64,
    },
    SetBounty {
        minor_units: i64,
    },
    SetShipCustomName {
        name: Option<String>,
    },
    SetTitleAndRoles {
        title: String,
        roles: CorporationRoles,
    },
    DeliverMail {
        sender_id: u64,
        subject: String,
        body: String,
    },
    MarkMailRead {
        message_id: u64,
    },
    AddCalendarEvent {
        starts_filetime: u64,
        ends_filetime: u64,
        visible: bool,
    },
    CancelCalendarEvent {
        event_id: u64,
    },
    AddNotification {
        event_type_id: u32,
        body: String,
    },
    ProcessNotification {
        notification_id: u64,
    },
    AddPetitionMessage {
        body: String,
    },
    AcknowledgePetition {
        message_id: u64,
    },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceMutationResult {
    pub record_id: Option<u64>,
    pub data_revision: u64,
    pub context_revision: u64,
}

impl Storage {
    pub fn apply_character_service_change(
        &self,
        command: ServiceMutation,
    ) -> Result<ServiceMutationResult> {
        let (account, character, expected, at) = (
            id(command.account_id)?,
            id(command.character_id)?,
            id(command.expected_data_revision)?,
            id(command.effective_filetime)?,
        );
        self.call(move|conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.delete_prepare_time.is_some_and(|deadline|deadline>0) || profile.data_revision!=expected as u64 {return Err(Error::Conflict("character service context changed"));}
            let initialized:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_service_initializations WHERE character_id=?1 AND policy_version=1)")?.query_row([character],|r|r.get(0))?;
            if !initialized {return Err(Error::IncompleteCharacterProfile);}
            let mut record_id=None;
            match command.change {
                CharacterServiceChange::SetSecurity{rating}=>{
                    if !rating.is_finite() {return Err(Error::Invalid("security rating is not finite"));}
                    changed(tx.prepare_cached("UPDATE character_security SET rating=?2 WHERE character_id=?1")?.execute(params![character,rating])?)?;
                }
                CharacterServiceChange::SetBounty{minor_units}=>{
                    if minor_units<0 {return Err(Error::Invalid("negative bounty"));}
                    changed(tx.prepare_cached("UPDATE character_bounties SET minor_units=?2 WHERE character_id=?1")?.execute(params![character,minor_units])?)?;
                }
                CharacterServiceChange::SetShipCustomName{name}=>{
                    if let Some(value)=&name {text(value)?;}
                    changed(tx.prepare_cached("UPDATE item_custom_names SET custom_name=?2 WHERE item_id=?1")?.execute(params![id(profile.ship_item_id)?,name])?)?;
                }
                CharacterServiceChange::SetTitleAndRoles{title,roles}=>{
                    text(&title)?;
                    changed(tx.prepare_cached("UPDATE current_corporation_memberships SET title=?2,role_masks=?3 WHERE character_id=?1")?.execute(params![character,title,roles.encode().as_slice()])?)?;
                }
                CharacterServiceChange::DeliverMail{sender_id,subject,body}=>{
                    text(&subject)?;text(&body)?;
                    tx.prepare_cached("INSERT INTO mailbox_messages(character_id,sender_id,subject,body,delivered_filetime,to_characters) VALUES(?1,?2,?3,?4,?5,cast(?1 AS TEXT))")?.execute(params![character,id(sender_id)?,subject,body,at])?;
                    let message=tx.last_insert_rowid();
                    tx.prepare_cached("INSERT INTO mail_deliveries VALUES(?1,?2,0,1,0)")?.execute(params![message,character])?;
                    record_id=Some(message as u64);
                }
                CharacterServiceChange::MarkMailRead{message_id}=>{
                    changed(tx.prepare_cached("UPDATE mail_deliveries SET status=status|1 WHERE message_id=?1 AND character_id=?2 AND deleted=0 AND EXISTS(SELECT 1 FROM mailbox_messages m WHERE m.message_id=mail_deliveries.message_id AND m.delivered_filetime<=?3)")?.execute(params![id(message_id)?,character,at])?)?;
                }
                CharacterServiceChange::AddCalendarEvent{starts_filetime,ends_filetime,visible}=>{
                    if ends_filetime<starts_filetime {return Err(Error::Invalid("calendar event ends before it starts"));}
                    tx.prepare_cached("INSERT INTO calendar_events(character_id,starts_filetime,ends_filetime,visible,cancelled) VALUES(?1,?2,?3,?4,0)")?.execute(params![character,id(starts_filetime)?,id(ends_filetime)?,visible])?;
                    record_id=Some(tx.last_insert_rowid()as u64);
                }
                CharacterServiceChange::CancelCalendarEvent{event_id}=>{
                    changed(tx.prepare_cached("UPDATE calendar_events SET cancelled=1 WHERE event_id=?1 AND character_id=?2")?.execute(params![id(event_id)?,character])?)?;
                }
                CharacterServiceChange::AddNotification{event_type_id,body}=>{
                    if event_type_id==0 {return Err(Error::Invalid("notification type is zero"));}text(&body)?;
                    tx.prepare_cached("INSERT INTO notification_records(character_id,event_type_id,body,created_filetime) VALUES(?1,?2,?3,?4)")?.execute(params![character,event_type_id,body,at])?;
                    record_id=Some(tx.last_insert_rowid()as u64);
                }
                CharacterServiceChange::ProcessNotification{notification_id}=>{
                    changed(tx.prepare_cached("UPDATE notification_records SET processed_filetime=?3 WHERE notification_id=?1 AND character_id=?2 AND created_filetime<=?3")?.execute(params![id(notification_id)?,character,at])?)?;
                }
                CharacterServiceChange::AddPetitionMessage{body}=>{
                    text(&body)?;
                    tx.prepare_cached("INSERT INTO petition_messages(character_id,body,created_filetime) VALUES(?1,?2,?3)")?.execute(params![character,body,at])?;
                    record_id=Some(tx.last_insert_rowid()as u64);
                }
                CharacterServiceChange::AcknowledgePetition{message_id}=>{
                    changed(tx.prepare_cached("UPDATE petition_messages SET acknowledged_filetime=?3 WHERE message_id=?1 AND character_id=?2 AND created_filetime<=?3")?.execute(params![id(message_id)?,character,at])?)?;
                }
            }
            let (data_revision,context_revision)=tx.prepare_cached("SELECT data_revision,context_revision FROM character_runtime WHERE character_id=?1")?.query_row([character],|r|Ok((sql_u64(r,0)?,sql_u64(r,1)?)))?;
            tx.commit()?;
            Ok(ServiceMutationResult{record_id,data_revision,context_revision})
        })
    }

    /// Integer-only local-currency adjustment with durable replay identity.
    pub fn adjust_account_aur(
        &self,
        account_id: u64,
        character_id: u64,
        operation: String,
        delta_minor_units: i64,
        effective_filetime: u64,
    ) -> Result<i64> {
        let account = id(account_id)?;
        let character = id(character_id)?;
        let time = id(effective_filetime)?;
        if operation.is_empty()
            || operation.len() > 256
            || operation.contains('\0')
            || delta_minor_units == 0
        {
            return Err(Error::Invalid("invalid AUR operation"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.delete_prepare_time.is_some_and(|value| value > 0) {
                return Err(Error::Conflict("AUR actor is pending deletion"));
            }
            let (_, balance, replayed) =
                adjust_aur_in_transaction(&tx, account, &operation, delta_minor_units)?;
            if replayed {
                let metadata: Option<(i64,i64,i64)> = tx.prepare_cached("SELECT account_id,character_id,occurred_filetime FROM account_aur_journal_metadata WHERE operation=?1")?.query_row([&operation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
                if metadata != Some((account, character, time)) {
                    return Err(Error::Conflict("AUR replay metadata differs or is unknown"));
                }
            } else {
                tx.prepare_cached("INSERT INTO account_aur_journal_metadata(operation,account_id,character_id,occurred_filetime) VALUES(?1,?2,?3,?4)")?.execute(params![operation,account,character,time])?;
            }
            tx.commit()?;
            Ok(balance)
        })
    }
}
/// One canonical balance and ledger path. Call within the authoritative
/// gameplay transaction; a replay returns its original before/after values.
pub(crate) fn adjust_aur_in_transaction(
    tx: &Transaction<'_>,
    account: i64,
    operation: &str,
    delta: i64,
) -> Result<(i64, i64, bool)> {
    if account <= 0
        || operation.is_empty()
        || operation.len() > 256
        || operation.contains('\0')
        || delta == 0
    {
        return Err(Error::Invalid("invalid AUR operation"));
    }
    super::super::account_profile::read(tx, account)?;
    let old: Option<(i64,i64,i64)> = tx.prepare_cached("SELECT account_id,delta_minor_units,balance_after FROM account_aur_entries WHERE operation=?1")?.query_row([operation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    if let Some((owner, old_delta, after)) = old {
        if owner != account || old_delta != delta {
            return Err(Error::Conflict("AUR operation reused with different input"));
        }
        let before = after
            .checked_sub(delta)
            .filter(|v| *v >= 0)
            .ok_or(Error::Integrity("invalid AUR ledger balance".into()))?;
        return Ok((before, after, true));
    }
    let before: Option<i64> = tx
        .prepare_cached("SELECT minor_units FROM account_aur_balances WHERE account_id=?1")?.query_row([account],
            |r| r.get(0),
        )
        .optional()?;
    let before = before.ok_or(Error::IncompleteAccountProfile)?;
    let after = before
        .checked_add(delta)
        .filter(|value| *value >= 0)
        .ok_or(Error::Conflict(
            "AUR balance overflow or insufficient funds",
        ))?;
    if after > (1_i64 << 53) - 1 {
        return Err(Error::Invalid("AUR balance exceeds exact display range"));
    }
    tx.prepare_cached("UPDATE account_aur_balances SET minor_units=?2 WHERE account_id=?1")?.execute(params![account, after],
    )?;
    tx.prepare_cached("INSERT INTO account_aur_entries VALUES(?1,?2,?3,?4)")?.execute(params![operation, account, delta, after],
    )?;
    Ok((before, after, false))
}
fn changed(rows: usize) -> Result<()> {
    if rows == 1 {
        Ok(())
    } else {
        Err(Error::NotFound)
    }
}

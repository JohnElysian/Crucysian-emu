//! Notifications the universe sends a pilot, rather than another pilot's about contacts:
//! `data` is kept, and sent, as the text the client loads (00812:1207).
use super::{Result, contact_bookmarks::ContactNotification, id};
use rusqlite::{Transaction, params};

pub const SCHEMA: &str = "
CREATE TABLE notification_letters(notification_id INTEGER PRIMARY KEY REFERENCES notification_records(notification_id),
  sender_id INTEGER NOT NULL CHECK(sender_id>0), deleted INTEGER NOT NULL DEFAULT 0 CHECK(deleted IN (0,1)));
CREATE TRIGGER notification_letter_revision AFTER UPDATE ON notification_letters BEGIN
  UPDATE character_runtime SET data_revision=data_revision+1
  WHERE character_id=(SELECT character_id FROM notification_records WHERE notification_id=NEW.notification_id);
END;
";
/// A pilot who keeps this many hears no more until they delete some.
pub(crate) const CAPACITY: i64 = 2048;

pub(crate) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(SCHEMA)?;
    Ok(())
}

/// Leave a pilot a notification. None when they have too many already.
pub(crate) fn write(tx: &Transaction<'_>, character: u64, sender: u64, kind: u32, message: String, created: u64) -> Result<Option<ContactNotification>> {
    let kept: i64 = tx.prepare_cached(
        "SELECT count(*) FROM notification_records n LEFT JOIN contact_notification_metadata m USING(notification_id)
         LEFT JOIN notification_letters l USING(notification_id) WHERE n.character_id=?1 AND coalesce(m.deleted,l.deleted,0)=0",
    )?.query_row([id(character)?], |r| r.get(0))?;
    if kept >= CAPACITY {
        return Ok(None);
    }
    tx.prepare_cached("INSERT INTO notification_records(character_id,event_type_id,body,created_filetime) VALUES(?1,?2,?3,?4)")?
        .execute(params![id(character)?, kind, message, id(created)?])?;
    let notice = tx.last_insert_rowid();
    tx.prepare_cached("INSERT INTO notification_letters(notification_id,sender_id) VALUES(?1,?2)")?.execute(params![notice, id(sender)?])?;
    Ok(Some(ContactNotification { id: notice as u64, sender, receiver: character, kind, created, message, relationship: None, processed: false }))
}

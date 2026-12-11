//! The notepad's owner notes. The target keeps one flat list per pilot and the
//! client gives it structure through label prefixes (00669): `N:` notes, `B:`
//! bookmark notes and `S:` settings split across rows. The server stores text.
use super::{Error, Result, Storage, id};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

/// The client splits settings at 6000 characters and limits a note to 3900.
const MAX_NOTE_CHARS: usize = 6_000;
const MAX_LABEL_CHARS: usize = 512;
const MAX_NOTES_PER_PILOT: i64 = 4_096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerNote {
    pub note_id: u64,
    pub label: String,
    pub note: String,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE owner_notes(
           note_id INTEGER PRIMARY KEY AUTOINCREMENT,
           character_id INTEGER NOT NULL REFERENCES characters(id),
           label TEXT NOT NULL CHECK(length(label) BETWEEN 1 AND 512),
           note TEXT NOT NULL CHECK(length(note)<=6000));
         CREATE INDEX owner_notes_character ON owner_notes(character_id,note_id);",
    )?;
    Ok(())
}
fn owned(tx: &Transaction<'_>, account: i64, character: i64) -> Result<()> {
    let owned: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM characters WHERE id=?1 AND account_id=?2)")?.query_row(params![character, account],
        |row| row.get(0),
    )?;
    if owned { Ok(()) } else { Err(Error::NotFound) }
}
fn check_text(label: &str, note: Option<&str>) -> Result<()> {
    let label_chars = label.chars().count();
    if label_chars == 0
        || label_chars > MAX_LABEL_CHARS
        || note.is_some_and(|note| note.chars().count() > MAX_NOTE_CHARS)
    {
        return Err(Error::Invalid("owner note text bounds"));
    }
    Ok(())
}
impl Storage {
    /// Every note's identity and label, without its text.
    pub fn owner_note_labels(
        &self,
        account_id: u64,
        character_id: u64,
    ) -> Result<Vec<(u64, String)>> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.read(move |conn| {
            let tx = conn.transaction()?;
            owned(&tx, account, character)?;
            let mut statement = tx.prepare_cached("SELECT note_id,label FROM owner_notes WHERE character_id=?1 ORDER BY note_id")?;
            let rows = statement.query_map([character], |row| {
                Ok((row.get::<_, i64>(0)? as u64, row.get::<_, String>(1)?))
            })?;
            let mut notes = Vec::new();
            for row in rows {
                notes.push(row?);
            }
            drop(statement);
            tx.commit()?;
            Ok(notes)
        })
    }

    pub fn owner_note(
        &self,
        account_id: u64,
        character_id: u64,
        note_id: u64,
    ) -> Result<Option<OwnerNote>> {
        let (account, character, note) = (id(account_id)?, id(character_id)?, id(note_id)?);
        self.read(move |conn| {
            let tx = conn.transaction()?;
            owned(&tx, account, character)?;
            let found = tx
                .prepare_cached("SELECT label,note FROM owner_notes WHERE note_id=?1 AND character_id=?2")?.query_row(params![note, character],
                    |row| {
                        Ok(OwnerNote {
                            note_id,
                            label: row.get(0)?,
                            note: row.get(1)?,
                        })
                    },
                )
                .optional()?;
            tx.commit()?;
            Ok(found)
        })
    }

    pub fn add_owner_note(
        &self,
        account_id: u64,
        character_id: u64,
        label: String,
        note: String,
    ) -> Result<u64> {
        let (account, character) = (id(account_id)?, id(character_id)?);
        check_text(&label, Some(&note))?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            owned(&tx, account, character)?;
            let count: i64 = tx.prepare_cached("SELECT COUNT(*) FROM owner_notes WHERE character_id=?1")?.query_row([character],
                |row| row.get(0),
            )?;
            if count >= MAX_NOTES_PER_PILOT {
                return Err(Error::Invalid("too many owner notes"));
            }
            tx.prepare_cached("INSERT INTO owner_notes(character_id,label,note) VALUES(?1,?2,?3)")?.execute(params![character, label, note],
            )?;
            let created = tx.last_insert_rowid() as u64;
            tx.commit()?;
            Ok(created)
        })
    }

    /// The client renames a note with no text argument (00669:647).
    pub fn edit_owner_note(
        &self,
        account_id: u64,
        character_id: u64,
        note_id: u64,
        label: String,
        note: Option<String>,
    ) -> Result<()> {
        let (account, character, identity) = (id(account_id)?, id(character_id)?, id(note_id)?);
        check_text(&label, note.as_deref())?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            owned(&tx, account, character)?;
            let changed = tx.prepare_cached("UPDATE owner_notes SET label=?3,note=COALESCE(?4,note) WHERE note_id=?1 AND character_id=?2")?.execute(params![identity, character, label, note],
            )?;
            if changed != 1 {
                return Err(Error::NotFound);
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn remove_owner_note(
        &self,
        account_id: u64,
        character_id: u64,
        note_id: u64,
    ) -> Result<()> {
        let (account, character, identity) = (id(account_id)?, id(character_id)?, id(note_id)?);
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            owned(&tx, account, character)?;
            // The client also clears the notes it finds unusable, so a note that
            // has already gone is not an error.
            tx.prepare_cached("DELETE FROM owner_notes WHERE note_id=?1 AND character_id=?2")?.execute(params![identity, character],
            )?;
            tx.commit()?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_belong_to_one_pilot_and_rename_keeps_the_text() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&directory.path().join("notes.sqlite"))?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            crate::character_services::initialize_account(&tx, 1)?;
            tx.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); INSERT INTO static_cache_600004 VALUES(3300,3),(3301,3); INSERT INTO static_cache_600002 VALUES(3,16);")?;
            tx.commit()?;
            Ok(())
        })?;
        let first = db
            .create_character_transaction(crate::characters::tests::command(1, "Writer", 1))?
            .character_id;
        let second = db
            .create_character_transaction(crate::characters::tests::command(1, "Other", 2))?
            .character_id;

        let note = db.add_owner_note(1, first, "N:Trade".into(), "<br>".into())?;
        assert_eq!(db.owner_note_labels(1, first)?, vec![(note, "N:Trade".to_owned())]);
        assert!(db.owner_note_labels(1, second)?.is_empty());

        db.edit_owner_note(1, first, note, "N:Trade".into(), Some("buy low".into()))?;
        db.edit_owner_note(1, first, note, "N:Plans".into(), None)?;
        let stored = db.owner_note(1, first, note)?.expect("stored note");
        assert_eq!((stored.label.as_str(), stored.note.as_str()), ("N:Plans", "buy low"));

        // Another pilot cannot read, change or remove it.
        assert!(db.owner_note(1, second, note)?.is_none());
        assert!(matches!(
            db.edit_owner_note(1, second, note, "N:Stolen".into(), None),
            Err(Error::NotFound)
        ));
        db.remove_owner_note(1, second, note)?;
        assert!(db.owner_note(1, first, note)?.is_some());

        // Neither can an account that does not own the pilot.
        assert!(matches!(db.owner_note_labels(2, first), Err(Error::NotFound)));

        assert!(matches!(
            db.add_owner_note(1, first, String::new(), String::new()),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            db.add_owner_note(1, first, "N:Big".into(), "x".repeat(6_001)),
            Err(Error::Invalid(_))
        ));
        db.remove_owner_note(1, first, note)?;
        db.remove_owner_note(1, first, note)?;
        assert!(db.owner_note_labels(1, first)?.is_empty());
        db.shutdown()?;
        Ok(())
    }
}

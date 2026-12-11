//! Durable original client-rendered portrait JPEGs. Pose data remains separate.
use super::{Error, Result, Storage, character_recustomization::PortraitCapture, characters, id};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};

pub const MAX_PORTRAIT_JPEG_BYTES: usize = 1024 * 1024;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortraitAvailability {
    Missing,
    Pending,
    Ready(u64),
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        r#"
      CREATE TABLE character_portrait_images(
        character_id INTEGER PRIMARY KEY REFERENCES character_profiles(character_id),
        jpeg BLOB NOT NULL CHECK(typeof(jpeg)='blob' AND length(jpeg) BETWEEN 4 AND 1048576),
        revision INTEGER NOT NULL CHECK(typeof(revision)='integer' AND revision>0)
      );
    "#,
    )?;
    Ok(())
}

impl Storage {
    /// Capture the server-owned session/stage permit before decoding JPEG bytes.
    pub fn capture_client_portrait_upload(
        &self,
        account_id: u64,
        character_id: u64,
        session_id: u64,
    ) -> Result<PortraitCapture> {
        if session_id == 0 {
            return Err(Error::Invalid("invalid portrait session"));
        }
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.call(move |conn| {
            let tx=conn.transaction()?;
            if characters::owned_character(&tx,account,character)?.delete_prepare_time.is_some_and(|v|v>0) {return Err(Error::NotFound);}
            let state:Option<i64>=tx.prepare_cached("SELECT paperdoll_state FROM character_customization WHERE character_id=?1")?.query_row([character],|r|r.get(0)).optional()?.ok_or(Error::IncompleteCharacterProfile)?;
            let pending:Option<(Vec<u8>,Vec<u8>,Vec<u8>)>=tx.prepare_cached("SELECT operation,fingerprint,session FROM recustomization_pending WHERE character_id=?1 AND account_id=?2")?.query_row(params![character,account],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            let capture=match (state,pending) {
                (Some(0 | 4),Some((operation,fingerprint,session))) if session==session_id.to_le_bytes() => PortraitCapture::Pending{operation,fingerprint,session},
                (Some(0),None) => PortraitCapture::Fresh,
                _ => return Err(Error::Conflict("portrait upload has no matching permit")),
            };
            tx.commit()?; Ok(capture)
        })
    }

    /// The caller must first perform bounded JPEG decoding and dimensions validation.
    /// Ownership and the captured permit are checked in the image write transaction.
    pub fn store_client_portrait(
        &self,
        account_id: u64,
        character_id: u64,
        jpeg: Vec<u8>,
        capture: PortraitCapture,
    ) -> Result<u64> {
        if jpeg.len() < 4
            || jpeg.len() > MAX_PORTRAIT_JPEG_BYTES
            || !jpeg.starts_with(&[0xff, 0xd8])
            || !jpeg.ends_with(&[0xff, 0xd9])
        {
            return Err(Error::Invalid("invalid portrait JPEG envelope"));
        }
        let (account, character) = (id(account_id)?, id(character_id)?);
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let owner=characters::owned_character(&tx,account,character)?;
            if owner.delete_prepare_time.is_some_and(|v|v>0) { return Err(Error::NotFound); }
            let state:Option<i64>=tx.prepare_cached("SELECT paperdoll_state FROM character_customization WHERE character_id=?1")?.query_row([character],|r|r.get(0)).optional()?.ok_or(Error::IncompleteCharacterProfile)?;
            match capture {
                PortraitCapture::Fresh => {
                    let pending:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM recustomization_pending WHERE character_id=?1)")?.query_row([character],|r|r.get(0))?;
                    if state!=Some(0) || pending {return Err(Error::Conflict("portrait permit changed"));}
                    let forced:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM recustomization_forces WHERE character_id=?1)")?.query_row([character],|r|r.get(0))?;
                    if forced {
                        let existing:Option<(i64,Vec<u8>)>=tx.prepare_cached("SELECT revision,jpeg FROM character_portrait_images WHERE character_id=?1")?.query_row([character],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
                        if let Some((revision,bytes))=existing {if bytes==jpeg && revision>0 {tx.commit()?;return Ok(revision as u64);}}
                        return Err(Error::Conflict("completed portrait cannot be replaced by an uncorrelated upload"));
                    }
                }
                PortraitCapture::Pending{operation,fingerprint,session} => {
                    let pending:Option<(Vec<u8>,Vec<u8>,i64)>=tx.prepare_cached("SELECT appearance,portrait,expected_revision FROM recustomization_pending WHERE character_id=?1 AND account_id=?2 AND operation=?3 AND fingerprint=?4 AND session=?5")?.query_row(params![character,account,operation,fingerprint,session],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
                    let (appearance,portrait,revision)=pending.ok_or(Error::Conflict("portrait stage changed"))?;
                    let profile=characters::snapshot_in_transaction(&tx,account,character)?;
                    if !matches!(state,Some(0 | 4)) || profile.data_revision!=revision as u64 {return Err(Error::Conflict("portrait stage became stale"));}
                    let missing:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM recustomization_apparel a WHERE a.character_id=?1 AND NOT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.owner_id=?1 AND i.type_id=a.type_id AND i.quantity>0 AND ((i.location_id=?2 AND m.flag_id=4) OR (i.location_id=?1 AND m.flag_id=3))))")?.query_row(params![character,id(profile.docked_station()?)?],|r|r.get(0))?;
                    if missing {return Err(Error::Conflict("required apparel is no longer available"));}
                    let changed=tx.prepare_cached("UPDATE character_customization SET appearance=?2,portrait=?3,paperdoll_state=0 WHERE character_id=?1 AND paperdoll_state IN (0,4)")?.execute(params![character,appearance,portrait])?;
                    if changed!=1 {return Err(Error::Conflict("portrait stage changed"));}
                    let sha:[u8;32]=Sha256::digest(&jpeg).into();
                    tx.prepare_cached("INSERT INTO recustomization_completions(operation,fingerprint,session,jpeg_sha256) VALUES(?1,?2,?3,?4)")?.execute(params![operation,fingerprint,session,sha.as_slice()])?;
                    tx.prepare_cached("DELETE FROM recustomization_pending WHERE character_id=?1")?.execute([character])?;
                }
            }
            let changed=tx.prepare_cached("INSERT INTO character_portrait_images(character_id,jpeg,revision) VALUES(?1,?2,1) ON CONFLICT(character_id) DO UPDATE SET jpeg=excluded.jpeg,revision=character_portrait_images.revision+1 WHERE character_portrait_images.revision<9223372036854775807")?.execute(params![character,jpeg])?;
            if changed!=1 { return Err(Error::Integrity("portrait revision exhausted".into())); }
            let revision:i64=tx.prepare_cached("SELECT revision FROM character_portrait_images WHERE character_id=?1")?.query_row([character],|r|r.get(0))?;
            if revision<=0 {return Err(Error::Integrity("invalid portrait revision".into()));}
            tx.commit()?;
            Ok(revision as u64)
        })
    }

    /// Public portrait image, addressed solely by character ID. Missing is not fabricated.
    pub fn client_portrait_availability(&self, character_id: u64) -> Result<PortraitAvailability> {
        let character = id(character_id)?;
        self.read(move |conn| {
            let revision: Option<Option<i64>> = conn
                .prepare_cached("SELECT image.revision FROM character_profiles profile LEFT JOIN character_portrait_images image ON image.character_id=profile.character_id WHERE profile.character_id=?1")?.query_row([character],
                    |r| r.get(0),
                )
                .optional()?;
            match revision {
                Some(Some(v)) if v > 0 => Ok(PortraitAvailability::Ready(v as u64)),
                Some(None) => Ok(PortraitAvailability::Pending),
                None => Ok(PortraitAvailability::Missing),
                Some(Some(_)) => Err(Error::Integrity("invalid portrait revision".into())),
            }
        })
    }

    /// The bytes and revision are read together from the same SQLite row.
    pub fn client_portrait(&self, character_id: u64) -> Result<Option<(u64, Vec<u8>)>> {
        let character = id(character_id)?;
        self.read(move |conn| {
            let image: Option<(i64, Vec<u8>)> = conn
                .prepare_cached("SELECT revision,jpeg FROM character_portrait_images WHERE character_id=?1")?.query_row([character],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if image.as_ref().is_some_and(|(revision, b)| {
                *revision <= 0
                    || b.len() < 4
                    || b.len() > MAX_PORTRAIT_JPEG_BYTES
                    || !b.starts_with(&[0xff, 0xd8])
                    || !b.ends_with(&[0xff, 0xd9])
            }) {
                return Err(Error::Integrity(
                    "invalid stored portrait JPEG envelope".into(),
                ));
            }
            Ok(image.map(|(revision, bytes)| (revision as u64, bytes)))
        })
    }
}

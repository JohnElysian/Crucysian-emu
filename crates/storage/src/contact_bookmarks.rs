//! Explicit, sealed initial bookmark and contact authority for local characters.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id, universe};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

#[derive(Clone, Copy)]
pub struct ContactBookmarksRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
}

pub struct ContactBookmarksSnapshot {
    pub profile: CharacterStateSnapshot,
    pub contacts: Vec<Contact>,
    pub blocked: Vec<u64>,
    pub labels: Vec<ContactLabel>,
}
#[derive(Clone, Debug)]
pub struct Contact {
    pub id: u64,
    pub relationship: f64,
    pub watch: bool,
    pub labels: u64,
}
#[derive(Clone, Debug)]
pub struct ContactLabel {
    pub id: u64,
    pub name: String,
    pub color: Option<u32>,
}
#[derive(Clone, Debug)]
pub struct ContactNotification {
    pub id: u64,
    pub sender: u64,
    pub receiver: u64,
    pub kind: u32,
    pub created: u64,
    pub message: String,
    /// The new standing of one about contacts. Without it `message` is the notification's
    /// whole data.
    pub relationship: Option<f64>,
    pub processed: bool,
}
#[derive(Clone, Debug)]
pub struct ContactNotificationRequest {
    pub message: String,
    pub created: u64,
}
#[derive(Clone, Debug)]
pub enum ContactLabelMutation {
    Create {
        name: String,
        key: Vec<u8>,
        color: Option<u32>,
    },
    Edit {
        label: u64,
        name: Option<String>,
        key: Option<Vec<u8>>,
        color: Option<u32>,
    },
    Delete {
        label: u64,
    },
    Assign {
        ids: Vec<u64>,
        label: u64,
        assign: bool,
    },
}
#[derive(Clone, Debug)]
pub enum ContactMutation {
    Add(Contact),
    Edit(Contact),
    EditRelationships(Vec<u64>, f64),
    Delete(Vec<u64>),
    Block(Vec<u64>),
    Unblock(Vec<u64>),
}
pub type ContactFence = std::sync::Arc<dyn Fn() -> Result<Box<dyn Send>> + Send + Sync>;

/// No existing character is silently initialized by this migration.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
        CREATE TABLE character_contact_bookmark_initializations(
            character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
            policy_version INTEGER NOT NULL CHECK(policy_version=1),
            initialized_filetime INTEGER NOT NULL CHECK(initialized_filetime>0)
        );
        CREATE TABLE contact_bookmark_records(
            owner_id INTEGER NOT NULL CHECK(owner_id>0),
            kind INTEGER NOT NULL CHECK(kind IN (1,2,3,4)),
            record_id INTEGER NOT NULL CHECK(record_id>0),
            record BLOB NOT NULL CHECK(length(record) BETWEEN 1 AND 1048576),
            PRIMARY KEY(owner_id,kind,record_id)
        );
        CREATE TRIGGER contact_bookmark_initialization_no_replace BEFORE INSERT ON character_contact_bookmark_initializations
        WHEN EXISTS(SELECT 1 FROM character_contact_bookmark_initializations WHERE character_id=NEW.character_id)
        BEGIN SELECT RAISE(ABORT,'contact and bookmark initialization cannot be replaced'); END;
        CREATE TRIGGER contact_bookmark_initialization_no_update BEFORE UPDATE ON character_contact_bookmark_initializations
        BEGIN SELECT RAISE(ABORT,'contact and bookmark mutations are unsupported'); END;
        CREATE TRIGGER contact_bookmark_initialization_no_delete BEFORE DELETE ON character_contact_bookmark_initializations
        BEGIN SELECT RAISE(ABORT,'contact and bookmark initialization cannot be deleted'); END;
    "#)?;
    Ok(())
}

/// Extend the existing record authority; v21 could not contain any records.
pub(crate) fn migrate_v22(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TRIGGER contact_bookmark_record_insert BEFORE INSERT ON contact_bookmark_records
        WHEN NEW.kind NOT IN (1,2) OR NOT EXISTS(
          SELECT 1 FROM character_contact_bookmark_initializations i WHERE i.character_id=NEW.owner_id)
        BEGIN SELECT RAISE(ABORT,'contact record origin unavailable'); END;
        CREATE TRIGGER contact_bookmark_record_update BEFORE UPDATE ON contact_bookmark_records
        WHEN OLD.kind NOT IN (1,2) OR NEW.owner_id<>OLD.owner_id OR NEW.kind<>OLD.kind OR NEW.record_id<>OLD.record_id
        BEGIN SELECT RAISE(ABORT,'contact record identity immutable'); END;
        CREATE TRIGGER contact_bookmark_record_delete BEFORE DELETE ON contact_bookmark_records
        WHEN OLD.kind NOT IN (1,2)
        BEGIN SELECT RAISE(ABORT,'bookmark mutations unsupported'); END;
        CREATE TRIGGER contact_bookmark_revision_insert AFTER INSERT ON contact_bookmark_records
        BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.owner_id; END;
        CREATE TRIGGER contact_bookmark_revision_update AFTER UPDATE ON contact_bookmark_records
        BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.owner_id; END;
        CREATE TRIGGER contact_bookmark_revision_delete AFTER DELETE ON contact_bookmark_records
        BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=OLD.owner_id; END;
        CREATE TABLE contact_label_records(owner_id INTEGER NOT NULL REFERENCES character_contact_bookmark_initializations(character_id), label_id INTEGER NOT NULL CHECK(label_id>0), name TEXT NOT NULL, name_key BLOB NOT NULL, color INTEGER, PRIMARY KEY(owner_id,label_id), UNIQUE(owner_id,name_key));
        CREATE TRIGGER contact_label_revision_insert AFTER INSERT ON contact_label_records BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.owner_id; END;
        CREATE TRIGGER contact_label_revision_update AFTER UPDATE ON contact_label_records BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.owner_id; END;
        CREATE TRIGGER contact_label_revision_delete AFTER DELETE ON contact_label_records BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=OLD.owner_id; END;
        CREATE TABLE contact_notification_metadata(notification_id INTEGER PRIMARY KEY REFERENCES notification_records(notification_id), sender_id INTEGER NOT NULL REFERENCES characters(id), relationship REAL NOT NULL, deleted INTEGER NOT NULL DEFAULT 0 CHECK(deleted IN (0,1)));
        CREATE TRIGGER contact_notification_identity BEFORE INSERT ON contact_notification_metadata WHEN NOT EXISTS(SELECT 1 FROM notification_records n WHERE n.notification_id=NEW.notification_id AND n.event_type_id IN(89,90) AND n.character_id<>NEW.sender_id) OR NEW.relationship NOT IN(-10,-5,0,5,10) BEGIN SELECT RAISE(ABORT,'invalid contact notification'); END;
        CREATE TRIGGER contact_notification_immutable BEFORE UPDATE ON contact_notification_metadata WHEN NEW.notification_id<>OLD.notification_id OR NEW.sender_id<>OLD.sender_id OR NEW.relationship<>OLD.relationship BEGIN SELECT RAISE(ABORT,'immutable contact notification'); END;
        CREATE TRIGGER contact_notification_revision_update AFTER UPDATE ON contact_notification_metadata BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=(SELECT character_id FROM notification_records WHERE notification_id=NEW.notification_id); END;")?;
    Ok(())
}

fn encode_contact(contact: &Contact) -> Result<Vec<u8>> {
    if ![-10.0, -5.0, 0.0, 5.0, 10.0].contains(&contact.relationship) {
        return Err(Error::Invalid("unsupported contact relationship"));
    }
    if contact.labels > i64::MAX as u64 {
        return Err(Error::Invalid("invalid contact label mask"));
    }
    let mut bytes = vec![1, u8::from(contact.watch)];
    bytes.extend_from_slice(&contact.relationship.to_le_bytes());
    bytes.extend_from_slice(&contact.labels.to_le_bytes());
    Ok(bytes)
}
fn decode_contact(id: u64, bytes: &[u8]) -> Result<Contact> {
    if bytes.len() != 18 || bytes[0] != 1 || bytes[1] > 1 {
        return Err(Error::Integrity("unknown contact record".into()));
    }
    let relationship = f64::from_le_bytes(bytes[2..10].try_into().unwrap());
    let labels = u64::from_le_bytes(bytes[10..18].try_into().unwrap());
    let contact = Contact {
        id,
        relationship,
        watch: bytes[1] == 1,
        labels,
    };
    encode_contact(&contact)?;
    Ok(contact)
}

/// Receiver-owned directional access facts, evaluated in the caller's transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContactAccess {
    Blocked,
    Contact,
    Unknown,
}
pub(crate) fn contact_access(
    tx: &Transaction<'_>,
    receiver: i64,
    sender: i64,
) -> Result<ContactAccess> {
    let origin: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_contact_bookmark_initializations WHERE character_id=?1 AND policy_version=1)")?.query_row([receiver],|r|r.get(0))?;
    if !origin {
        return Err(Error::IncompleteCharacterProfile);
    }
    let mut stmt=tx.prepare_cached("SELECT kind,record FROM contact_bookmark_records WHERE owner_id=?1 AND record_id=?2 AND kind IN (1,2)")?;
    let rows = stmt.query_map(params![receiver, sender], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    let mut contact = false;
    let mut blocked = false;
    for row in rows {
        let (kind, record) = row?;
        match kind {
            1 => {
                decode_contact(sender as u64, &record)?;
                contact = true;
            }
            2 if record == [1] => blocked = true,
            _ => return Err(Error::Integrity("unknown contact record".into())),
        }
    }
    Ok(if blocked {
        ContactAccess::Blocked
    } else if contact {
        ContactAccess::Contact
    } else {
        ContactAccess::Unknown
    })
}

/// Called in the transaction creating a genuinely new character.
pub(super) fn initialize_character(
    tx: &Transaction<'_>,
    character: i64,
    created: i64,
) -> Result<()> {
    if character <= 0 || created <= 0 {
        return Err(Error::Invalid(
            "invalid contact and bookmark creation origin",
        ));
    }
    let valid: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_profiles p JOIN character_service_initializations s ON s.character_id=p.character_id WHERE p.character_id=?1 AND p.created_filetime=?2 AND s.initialized_filetime=?2 AND s.policy_version=1 AND NOT EXISTS(SELECT 1 FROM character_runtime r WHERE r.character_id=p.character_id))")?.query_row(params![character, created], |r| r.get(0))?;
    if !valid {
        return Err(Error::Conflict(
            "contact and bookmark creation origin mismatch",
        ));
    }
    tx.prepare_cached("INSERT INTO character_contact_bookmark_initializations VALUES(?1,1,?2)")?.execute(params![character, created],
    )?;
    Ok(())
}

impl Storage {
    /// Explicit world recovery for characters genuinely created by this server.
    /// Unknown/imported characters are never initialized by migration or reads.
    pub fn initialize_contact_bookmarks(&self) -> Result<usize> {
        self.call(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let covered_through = crate::startup_coverage::covered(&tx, "contact_bookmarks")?;
            universe::require_empty_new_universe(&tx)?;
            let unexplained_records: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM contact_bookmark_records WHERE owner_id>?1 AND kind NOT IN (1,2))")?.query_row([covered_through], |r| r.get(0),
            )?;
            if unexplained_records {
                return Err(Error::Conflict("nonempty contact and bookmark authority"));
            }
            let invalid: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM characters WHERE id>?1) c LEFT JOIN character_creation_receipts cr ON cr.character_id=c.id AND cr.account_id=c.account_id LEFT JOIN character_profiles p ON p.character_id=c.id LEFT JOIN character_service_initializations s ON s.character_id=c.id WHERE cr.character_id IS NULL OR p.character_id IS NULL OR s.character_id IS NULL OR cr.ship_item_id<>p.ship_item_id OR cr.name<>c.name COLLATE NOCASE OR s.initialized_filetime<>p.created_filetime OR s.policy_version<>1)")?.query_row([covered_through], |r| r.get(0))?;
            if invalid { return Err(Error::Conflict("unexplained character in this universe")); }
            let count = tx.prepare_cached("INSERT INTO character_contact_bookmark_initializations SELECT p.character_id,1,p.created_filetime FROM (SELECT * FROM character_profiles WHERE character_id>?1) p JOIN character_creation_receipts cr ON cr.character_id=p.character_id WHERE NOT EXISTS(SELECT 1 FROM character_contact_bookmark_initializations i WHERE i.character_id=p.character_id)")?.execute([covered_through])?;
            crate::startup_coverage::cover_characters(&tx, "contact_bookmarks")?; tx.commit()?;
            Ok(count)
        })
    }

    pub fn contact_bookmarks_snapshot(
        &self,
        request: ContactBookmarksRequest,
    ) -> Result<ContactBookmarksSnapshot> {
        let account = id(request.account_id)?;
        let character = id(request.character_id)?;
        id(request.expected_context_revision)?;
        self.call(move |conn| {
            let tx=conn.transaction()?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=request.expected_context_revision || profile.delete_prepare_time.is_some_and(|v|v>0) {return Err(Error::Conflict("contact and bookmark selected context changed"));}
            universe::require_empty_new_universe(&tx)?;
            let marker: Option<(i64,i64)>=tx.prepare_cached("SELECT policy_version,initialized_filetime FROM character_contact_bookmark_initializations WHERE character_id=?1")?.query_row([character],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            let (version,created)=marker.ok_or(Error::IncompleteCharacterProfile)?;
            if version!=1 || created<=0 || created as u64!=profile.created_filetime {return Err(Error::Integrity("invalid contact and bookmark initialization".into()));}
            let unsupported: bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM contact_bookmark_records WHERE (owner_id=?1 OR owner_id=?2) AND kind NOT IN (1,2))")?.query_row(params![character,id(profile.corporation_id)?],|r|r.get(0))?;
            if unsupported {return Err(Error::Conflict("nonempty bookmark projection unsupported"));}
            let mut contacts = Vec::new();
            let mut blocked = Vec::new();
            {
                let mut stmt = tx.prepare_cached("SELECT kind,record_id,record FROM contact_bookmark_records WHERE owner_id=?1 ORDER BY kind,record_id LIMIT 20001")?;
                let rows = stmt.query_map([character], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,Vec<u8>>(2)?)))?;
                for row in rows {
                    let (kind, target, record) = row?;
                    if target<=0 || contacts.len()+blocked.len()>=20000 { return Err(Error::Integrity("invalid contact records".into())); }
                    match kind {
                        1 => contacts.push(decode_contact(target as u64, &record)?),
                        2 if record==[1] => blocked.push(target as u64),
                        _ => return Err(Error::Integrity("unknown contact record".into())),
                    }
                }
            }
            let mut labels=Vec::new();
            {
                let mut q=tx.prepare_cached("SELECT label_id,name,color FROM contact_label_records WHERE owner_id=?1 ORDER BY label_id LIMIT 64")?;
                let rows=q.query_map([character],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<u32>>(2)?)))?;
                for row in rows { let (id,name,color)=row?; if id<=0 || labels.len()>=63 { return Err(Error::Integrity("invalid contact labels".into())); } labels.push(ContactLabel{id:id as u64,name,color}); }
            }
            tx.commit()?;
            Ok(ContactBookmarksSnapshot{profile,contacts,blocked,labels})
        })
    }
}

impl Storage {
    pub fn mutate_contacts<P, F>(
        &self,
        request: ContactBookmarksRequest,
        mutation: ContactMutation,
        static_targets: Vec<u64>,
        notice: Option<ContactNotificationRequest>,
        prepare: F,
    ) -> Result<P>
    where
        P: Send + 'static,
        F: FnOnce(Option<&ContactNotification>) -> Result<P> + Send + 'static,
    {
        let account = id(request.account_id)?;
        let character = id(request.character_id)?;
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=request.expected_context_revision || profile.delete_prepare_time.is_some_and(|v|v>0) {
                return Err(Error::Conflict("contact selected context changed"));
            }
            let origin: bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_contact_bookmark_initializations WHERE character_id=?1 AND policy_version=1 AND initialized_filetime=?2)")?.query_row(params![character,id(profile.created_filetime)?],|r|r.get(0))?;
            if !origin { return Err(Error::IncompleteCharacterProfile); }
            let static_targets:std::collections::BTreeSet<i64>=static_targets.into_iter().map(id).collect::<Result<_>>()?;
            let notice_target = match &mutation { ContactMutation::Add(c)=>Some((c.id,c.relationship,89u32)), ContactMutation::Edit(c)=>Some((c.id,c.relationship,90u32)), _=>None };
            let (ids,kind,mode,relationship,record)=match mutation {
                ContactMutation::Add(c) => (vec![c.id],1,0,None,Some(encode_contact(&c)?)),
                ContactMutation::Edit(c) => (vec![c.id],1,1,None,Some(encode_contact(&c)?)),
                ContactMutation::EditRelationships(ids,rel) => (ids,1,2,Some(rel),None),
                ContactMutation::Delete(ids) => (ids,1,3,None,None),
                ContactMutation::Block(ids) => (ids,2,0,None,Some(vec![1])),
                ContactMutation::Unblock(ids) => (ids,2,3,None,None),
            };
            if ids.is_empty() || ids.len()>1000 { return Err(Error::Invalid("contact batch size")); }
            if mode==0 {
                let count:i64=tx.prepare_cached("SELECT count(*) FROM contact_bookmark_records WHERE owner_id=?1 AND kind=?2")?.query_row(params![character,kind],|r|r.get(0))?;
                if count + ids.len() as i64 > 1024 { return Err(Error::Conflict("contact capacity exceeded")); }
            }
            let mut unique=std::collections::BTreeSet::new();
            for target in ids {
                let target=id(target)?;
                if target==character || !unique.insert(target) { return Err(Error::Invalid("contact identity")); }
                if mode != 3 && !static_targets.contains(&target) {
                    // The personal address book accepts both kinds of player
                    // organization offered by the picker. Blocks and messages
                    // still require a pilot.
                    let sql = if kind == 1 && notice.is_none() && crucysian_domain::ids::is_player_organisation(target) {
                        "SELECT EXISTS(SELECT 1 FROM player_corporations WHERE corporation_id=?1 AND deleted=0)
                             OR EXISTS(SELECT 1 FROM alliances WHERE alliance_id=?1 AND deleted=0)"
                    } else {
                        "SELECT EXISTS(SELECT 1 FROM characters WHERE id=?1 AND coalesce(delete_prepare_time,0)=0)"
                    };
                    let exists: bool = tx.prepare_cached(sql)?.query_row([target], |r| r.get(0))?;
                    if !exists { return Err(Error::NotFound); }
                }
                if kind==2 && static_targets.contains(&target) { return Err(Error::Invalid("cannot block NPC owner")); }
                match mode {
                    0 => { tx.prepare_cached("INSERT INTO contact_bookmark_records(owner_id,kind,record_id,record) VALUES(?1,?2,?3,?4)")?.execute(params![character,kind,target,record.as_ref().unwrap()])?; },
                    1 => {
                        let old: Vec<u8> = tx.prepare_cached("SELECT record FROM contact_bookmark_records WHERE owner_id=?1 AND kind=1 AND record_id=?2")?.query_row(params![character,target],|r|r.get(0)).optional()?.ok_or(Error::NotFound)?;
                        let previous=decode_contact(target as u64,&old)?;
                        let mut updated=decode_contact(target as u64,record.as_ref().unwrap())?;
                        updated.labels=previous.labels;
                        tx.prepare_cached("UPDATE contact_bookmark_records SET record=?3 WHERE owner_id=?1 AND kind=1 AND record_id=?2")?.execute(params![character,target,encode_contact(&updated)?])?;
                    },
                    2 => { let bytes: Vec<u8>=tx.prepare_cached("SELECT record FROM contact_bookmark_records WHERE owner_id=?1 AND kind=1 AND record_id=?2")?.query_row(params![character,target],|r|r.get(0)).optional()?.ok_or(Error::NotFound)?; let mut c=decode_contact(target as u64,&bytes)?; c.relationship=relationship.unwrap(); tx.prepare_cached("UPDATE contact_bookmark_records SET record=?3 WHERE owner_id=?1 AND kind=1 AND record_id=?2")?.execute(params![character,target,encode_contact(&c)?])?; },
                    _ => { if tx.prepare_cached("DELETE FROM contact_bookmark_records WHERE owner_id=?1 AND kind=?2 AND record_id=?3")?.execute(params![character,kind,target])?!=1 { return Err(Error::NotFound); } },
                }
            }
            let notification=if let Some(notice)=notice {
                let (target,relationship,kind)=notice_target.ok_or(Error::Invalid("notification requires contact add/edit"))?;
                let target=id(target)?;
                if notice.message.encode_utf16().count()>120 || notice.message.contains('\0') || notice.created==0 {return Err(Error::Invalid("invalid contact notification"));}
                match contact_access(&tx,target,character)? {
                    ContactAccess::Blocked=>return Err(Error::Conflict("recipient has blocked sender")),
                    ContactAccess::Unknown=>{let cost:Option<Option<i64>>=tx.prepare_cached("SELECT p.contact_cost FROM characters c JOIN chat_cspa_preferences p ON p.account_id=c.account_id WHERE c.id=?1")?.query_row([target],|r|r.get(0)).optional()?; if cost!=Some(Some(0)) {return Err(Error::Conflict("contact notification charge unavailable"));}},
                    ContactAccess::Contact=>{},
                }
                let (count,unsupported):(i64,bool)=tx.prepare_cached("SELECT count(*),EXISTS(SELECT 1 FROM notification_records n LEFT JOIN contact_notification_metadata m USING(notification_id) LEFT JOIN notification_letters l USING(notification_id) WHERE n.character_id=?1 AND m.notification_id IS NULL AND l.notification_id IS NULL) FROM notification_records n LEFT JOIN contact_notification_metadata m USING(notification_id) LEFT JOIN notification_letters l USING(notification_id) WHERE n.character_id=?1 AND coalesce(m.deleted,l.deleted,0)=0")?.query_row([target],|r|Ok((r.get(0)?,r.get(1)?)))?;
                if unsupported {return Err(Error::Conflict("recipient notification origin unavailable"));}
                if count>=2048 {return Err(Error::Conflict("recipient notification capacity"));}
                tx.prepare_cached("INSERT INTO notification_records(character_id,event_type_id,body,created_filetime) VALUES(?1,?2,?3,?4)")?.execute(params![target,kind,&notice.message,id(notice.created)?])?;
                let notice_id=tx.last_insert_rowid();
                tx.prepare_cached("INSERT INTO contact_notification_metadata(notification_id,sender_id,relationship) VALUES(?1,?2,?3)")?.execute(params![notice_id,character,relationship])?;
                Some(ContactNotification{id:notice_id as u64,sender:character as u64,receiver:target as u64,kind,created:notice.created,message:notice.message,relationship:Some(relationship),processed:false})
            } else {None};
            let publication=prepare(notification.as_ref())?;
            tx.commit()?;
            Ok(publication)
        })
    }
}
impl Storage {
    pub fn mutate_contact_labels(
        &self,
        request: ContactBookmarksRequest,
        change: ContactLabelMutation,
        fence: ContactFence,
    ) -> Result<Option<u64>> {
        let account = id(request.account_id)?;
        let owner = id(request.character_id)?;
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile=characters::snapshot_in_transaction(&tx,account,owner)?;
            if profile.context_revision!=request.expected_context_revision || profile.delete_prepare_time.is_some_and(|v|v>0) { return Err(Error::Conflict("contact selected context changed")); }
            let origin:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_contact_bookmark_initializations WHERE character_id=?1 AND policy_version=1 AND initialized_filetime=?2)")?.query_row(params![owner,id(profile.created_filetime)?],|r|r.get(0))?;
            if !origin { return Err(Error::IncompleteCharacterProfile); }
            let output=match change {
                ContactLabelMutation::Create{name,key,color}=>{
                    validate_label(&name,&key)?;
                    let mut mask=0u64;
                    { let mut q=tx.prepare_cached("SELECT label_id FROM contact_label_records WHERE owner_id=?1")?; let rows=q.query_map([owner],|r|r.get::<_,i64>(0))?; for row in rows { let bit=row?; if bit<=0 { return Err(Error::Integrity("invalid label ID".into())); } mask|=bit as u64; } }
                    let bit=(0..63).map(|n|1u64<<n).find(|bit|mask&bit==0).ok_or(Error::Conflict("contact label limit"))?;
                    tx.prepare_cached("INSERT INTO contact_label_records(owner_id,label_id,name,name_key,color) VALUES(?1,?2,?3,?4,?5)")?.execute(params![owner,id(bit)?,name,key,color])?;
                    Some(bit)
                },
                ContactLabelMutation::Edit{label,name,key,color}=>{
                    let old:Option<(String,Vec<u8>,Option<u32>)>=tx.prepare_cached("SELECT name,name_key,color FROM contact_label_records WHERE owner_id=?1 AND label_id=?2")?.query_row(params![owner,id(label)?],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
                    let (old_name,old_key,old_color)=old.ok_or(Error::NotFound)?;
                    if name.is_some()!=key.is_some() {return Err(Error::Invalid("contact label key"));}
                    let name=name.unwrap_or(old_name); let key=key.unwrap_or(old_key); validate_label(&name,&key)?;
                    tx.prepare_cached("UPDATE contact_label_records SET name=?3,name_key=?4,color=?5 WHERE owner_id=?1 AND label_id=?2")?.execute(params![owner,id(label)?,name,key,color.or(old_color)])?; None
                },
                ContactLabelMutation::Delete{label}=>{
                    if tx.prepare_cached("DELETE FROM contact_label_records WHERE owner_id=?1 AND label_id=?2")?.execute(params![owner,id(label)?])?!=1 {return Err(Error::NotFound);}
                    let mut updates=Vec::new();
                    {let mut q=tx.prepare_cached("SELECT record_id,record FROM contact_bookmark_records WHERE owner_id=?1 AND kind=1")?; let rows=q.query_map([owner],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,Vec<u8>>(1)?)))?; for row in rows {let (target,bytes)=row?; let mut c=decode_contact(target as u64,&bytes)?; if c.labels&label!=0 { c.labels&=!label; updates.push((target,encode_contact(&c)?)); } }}
                    for (target,bytes) in updates {tx.prepare_cached("UPDATE contact_bookmark_records SET record=?3 WHERE owner_id=?1 AND kind=1 AND record_id=?2")?.execute(params![owner,target,bytes])?;} None
                },
                ContactLabelMutation::Assign{ids,label,assign}=>{
                    if ids.is_empty() || ids.len()>1024 {return Err(Error::Invalid("contact label batch"));}
                    let exists:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM contact_label_records WHERE owner_id=?1 AND label_id=?2)")?.query_row(params![owner,id(label)?],|r|r.get(0))?; if !exists {return Err(Error::NotFound);}
                    let mut unique=std::collections::BTreeSet::new();
                    for target in ids {let target=id(target)?; if !unique.insert(target) {return Err(Error::Invalid("duplicate contact"));} let bytes:Vec<u8>=tx.prepare_cached("SELECT record FROM contact_bookmark_records WHERE owner_id=?1 AND kind=1 AND record_id=?2")?.query_row(params![owner,target],|r|r.get(0)).optional()?.ok_or(Error::NotFound)?; let mut c=decode_contact(target as u64,&bytes)?; if assign {c.labels|=label;} else {c.labels&=!label;} tx.prepare_cached("UPDATE contact_bookmark_records SET record=?3 WHERE owner_id=?1 AND kind=1 AND record_id=?2")?.execute(params![owner,target,encode_contact(&c)?])?;} None
                },
            };
            let _lease=fence()?; tx.commit()?; Ok(output)
        })
    }
}
fn validate_label(name: &str, key: &[u8]) -> Result<()> {
    if name.is_empty()
        || name.encode_utf16().count() > 40
        || name.contains('\0')
        || key.is_empty()
        || key.len() > 4096
    {
        return Err(Error::Invalid("invalid contact label"));
    }
    Ok(())
}

/// The client's group of a notification type (`groupTypes`, 00812:142-200).
fn group_of(kind: u32) -> Option<u64> {
    match kind {
        crate::customs::CUSTOMS_NOTICE => Some(4),
        89 | 90 => Some(9),
        _ => None,
    }
}

pub struct ContactNotificationSnapshot {
    pub profile: CharacterStateSnapshot,
    pub entries: Vec<ContactNotification>,
}
#[derive(Clone, Debug)]
pub enum ContactNotificationChange {
    Mark(Vec<u64>),
    MarkAll,
    MarkGroup(u64),
    Delete(Vec<u64>),
    DeleteAll,
    DeleteGroup(u64),
}
impl Storage {
    pub fn contact_notifications(
        &self,
        request: ContactBookmarksRequest,
        group: Option<u64>,
        unread: bool,
    ) -> Result<ContactNotificationSnapshot> {
        let account = id(request.account_id)?;
        let character = id(request.character_id)?;
        self.read(move |conn| {
            let tx=conn.transaction()?; let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=request.expected_context_revision || profile.delete_prepare_time.is_some_and(|v|v>0) {return Err(Error::Conflict("notification selection changed"));}
            let unsupported:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM notification_records n LEFT JOIN contact_notification_metadata m USING(notification_id) LEFT JOIN notification_letters l USING(notification_id) WHERE n.character_id=?1 AND m.notification_id IS NULL AND l.notification_id IS NULL AND (?2=0 OR n.processed_filetime IS NULL))")?.query_row(params![character,unread],|r|r.get(0))?;
            if unsupported {return Err(Error::Conflict("unsupported notification origin"));}
            let mut entries=Vec::new();
            {
                let mut q=tx.prepare_cached("SELECT n.notification_id,n.event_type_id,coalesce(m.sender_id,l.sender_id),n.created_filetime,n.body,m.relationship,n.processed_filetime IS NOT NULL FROM notification_records n LEFT JOIN contact_notification_metadata m USING(notification_id) LEFT JOIN notification_letters l USING(notification_id) WHERE n.character_id=?1 AND coalesce(m.deleted,l.deleted)=0 AND (?2=0 OR n.processed_filetime IS NULL) ORDER BY n.notification_id DESC LIMIT 2049")?;
                let rows=q.query_map(params![character,unread],|r| Ok((r.get::<_,i64>(0)?,r.get::<_,u32>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?,r.get::<_,String>(4)?,r.get::<_,Option<f64>>(5)?,r.get::<_,bool>(6)?)))?;
                for row in rows { let (notice,kind,sender,created,message,relationship,processed)=row?; if notice<=0 || sender<=0 || created<=0 || matches!(kind,89|90)!=relationship.is_some() || entries.len()>=2048 {return Err(Error::Integrity("invalid contact notification".into()));}
                    if group.is_some() && group!=group_of(kind) {continue;}
                    entries.push(ContactNotification{id:notice as u64,sender:sender as u64,receiver:character as u64,kind,created:created as u64,message,relationship,processed}); }
            }
            tx.commit()?; Ok(ContactNotificationSnapshot{profile,entries})
        })
    }
    pub fn mutate_contact_notifications(
        &self,
        request: ContactBookmarksRequest,
        change: ContactNotificationChange,
        now: u64,
        fence: ContactFence,
    ) -> Result<()> {
        let account = id(request.account_id)?;
        let owner = id(request.character_id)?;
        let now = id(now)?;
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?; let profile=characters::snapshot_in_transaction(&tx,account,owner)?;
            if profile.context_revision!=request.expected_context_revision || profile.delete_prepare_time.is_some_and(|v|v>0) {return Err(Error::Conflict("notification selection changed"));}
            let (mark,ids,group)=match change {ContactNotificationChange::Mark(v)=>(true,Some(v),None),ContactNotificationChange::Delete(v)=>(false,Some(v),None),ContactNotificationChange::MarkAll=>(true,None,None),ContactNotificationChange::DeleteAll=>(false,None,None),ContactNotificationChange::MarkGroup(g)=>(true,None,Some(g)),ContactNotificationChange::DeleteGroup(g)=>(false,None,Some(g))};
            if ids.is_none() {
                let unsupported:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM notification_records n LEFT JOIN contact_notification_metadata m USING(notification_id) LEFT JOIN notification_letters l USING(notification_id) WHERE n.character_id=?1 AND m.notification_id IS NULL AND l.notification_id IS NULL)")?.query_row([owner],|r|r.get(0))?;
                if unsupported {return Err(Error::Conflict("unsupported notification origin"));}
            }
            let mut target=Vec::new();
            if let Some(ids)=ids {if ids.is_empty() || ids.len()>1000 {return Err(Error::Invalid("notification batch"));} let mut unique=std::collections::BTreeSet::new(); for value in ids {let value=id(value)?; if !unique.insert(value) {return Err(Error::Invalid("duplicate notification"));} let exists:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM notification_records n LEFT JOIN contact_notification_metadata m USING(notification_id) LEFT JOIN notification_letters l USING(notification_id) WHERE n.notification_id=?1 AND n.character_id=?2 AND coalesce(m.deleted,l.deleted)=0)")?.query_row(params![value,owner],|r|r.get(0))?;if !exists{return Err(Error::NotFound);} target.push(value);} }
            else {
                let unsupported:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM notification_records n LEFT JOIN contact_notification_metadata m USING(notification_id) LEFT JOIN notification_letters l USING(notification_id) WHERE n.character_id=?1 AND m.notification_id IS NULL AND l.notification_id IS NULL)")?.query_row([owner],|r|r.get(0))?;if unsupported{return Err(Error::Conflict("unsupported notification origin"));}
                let mut q=tx.prepare_cached("SELECT n.notification_id,n.event_type_id FROM notification_records n LEFT JOIN contact_notification_metadata m USING(notification_id) LEFT JOIN notification_letters l USING(notification_id) WHERE n.character_id=?1 AND coalesce(m.deleted,l.deleted)=0 ORDER BY n.notification_id LIMIT 10001")?; let rows=q.query_map([owner],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,u32>(1)?)))?;for row in rows {if target.len()>=10000{return Err(Error::Conflict("notification bound"));}let (notice,kind)=row?;if group.is_none() || group==group_of(kind) {target.push(notice);}}
            }
            for notice in target {if mark {tx.prepare_cached("UPDATE notification_records SET processed_filetime=?3 WHERE notification_id=?1 AND character_id=?2 AND processed_filetime IS NULL AND created_filetime<=?3")?.execute(params![notice,owner,now])?;} else if tx.prepare_cached("UPDATE contact_notification_metadata SET deleted=1 WHERE notification_id=?1")?.execute([notice])?==0 {tx.prepare_cached("UPDATE notification_letters SET deleted=1 WHERE notification_id=?1")?.execute([notice])?;}}
            let _lease=fence()?;tx.commit()?;Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::tempdir;

    #[test]
    fn organizations_returned_by_the_picker_are_personal_contacts() -> Result<()> {
        use crate::owner_lookup::OrganizationScope;
        use crucysian_domain::{ids, name_search::NameSearch};
        let pilot = crate::item_moves::tests::Pilot::new()?;
        let (db, actor) = (&pilot.db, pilot.character);
        let creator = pilot.another("Founder", 2)?.character;
        let (corp, alliance) = (ids::FIRST_PLAYER_CORPORATION, ids::FIRST_ALLIANCE);
        db.initialize_new_universe(2)?;
        db.call(move |conn| {
            let tx = conn.transaction()?;
            tx.execute("INSERT INTO player_corporations(corporation_id,name,ticker,description,url,ceo_id,creator_id,station_id,shares,member_limit,allowed_races,tax_rate,is_recruiting,created_filetime)
                VALUES(?1,'河 Pioneers','PIONE','','',?2,?2,6,1000,10,1,0,0,1)", params![corp, creator])?;
            tx.execute("INSERT INTO alliance_profiles VALUES(?1,'HDR')", [alliance])?;
            tx.execute("INSERT INTO alliances(alliance_id,name,executor_corp_id,creator_corp_id,creator_char_id,start_filetime,url,description)
                VALUES(?1,'河 Union',?2,?2,?3,1,'','')", params![alliance, corp, creator])?;
            tx.commit()?;
            Ok(())
        })?;
        db.initialize_name_keys()?;
        let matches = db.search_organizations(NameSearch::parse("河*").unwrap(), 500, OrganizationScope::Both)?;
        assert_eq!(matches.len(), 2);
        let request = ContactBookmarksRequest { account_id: 1, character_id: actor, expected_context_revision: 1 };
        let change = |action| db.mutate_contacts(request, action, vec![], None, |_| Ok(()));
        let contact = |id| Contact { id, relationship: 5.0, watch: false, labels: 0 };
        for (id, _, _) in matches {
            let id = u64::from(id);
            change(ContactMutation::Add(contact(id)))?;
            change(ContactMutation::EditRelationships(vec![id], 10.0))?;
            assert!(matches!(change(ContactMutation::Block(vec![id])), Err(Error::NotFound)));
        }
        let saved = db.contact_bookmarks_snapshot(request)?.contacts;
        assert_eq!(saved.iter().map(|c| (c.id as i64, c.relationship)).collect::<Vec<_>>(), [(corp, 10.0), (alliance, 10.0)]);
        assert!(matches!(change(ContactMutation::Add(contact(alliance as u64 + 1))), Err(Error::NotFound)));
        Ok(())
    }

    #[test]
    fn directional_contacts_blocks_and_failed_fence_are_atomic() -> Result<()> {
        let directory = tempdir()?;
        let db = crate::characters::tests::fixture(&directory.path().join("contacts.sqlite"))?;
        let alice = db.create_character_transaction(crate::characters::tests::command(
            1,
            "Alice Contact",
            1,
        ))?;
        let bob = db.create_character_transaction(crate::characters::tests::command(
            2,
            "Bob Contact",
            2,
        ))?;
        db.call(|conn| { conn.prepare_cached("INSERT INTO universe_initialization(singleton,policy_version,origin_receipt_sha256,origin_backup_sha256,initialized_filetime) VALUES(1,1,?1,?1,1)")?.execute([vec![1u8;32]])?; Ok(()) })?;
        let snapshot = db.character_state_snapshot(2, bob.character_id)?;
        let owner = ContactBookmarksRequest {
            account_id: 2,
            character_id: bob.character_id,
            expected_context_revision: snapshot.context_revision,
        };
        let good: ContactFence = Arc::new(|| Ok(Box::new(())));
        let denied: ContactFence = Arc::new(|| Err(Error::Conflict("selected lease ended")));
        let contact = Contact {
            id: alice.character_id,
            relationship: 5.0,
            watch: false,
            labels: 0,
        };
        assert!(
            db.mutate_contacts(
                owner,
                ContactMutation::Add(contact.clone()),
                vec![],
                None,
                move |_| denied()
            )
            .is_err()
        );
        assert!(db.contact_bookmarks_snapshot(owner)?.contacts.is_empty());
        db.mutate_contacts(owner, ContactMutation::Add(contact), vec![], None, {
            let good = good.clone();
            move |_| good()
        })?;
        let a = alice.character_id as i64;
        let b = bob.character_id as i64;
        db.call(move |conn| {
            let tx = conn.transaction()?;
            assert_eq!(contact_access(&tx, b, a)?, ContactAccess::Contact);
            assert_eq!(contact_access(&tx, a, b)?, ContactAccess::Unknown);
            tx.commit()?;
            Ok(())
        })?;
        let label = db
            .mutate_contact_labels(
                owner,
                ContactLabelMutation::Create {
                    name: "Friends".into(),
                    key: b"friends".to_vec(),
                    color: None,
                },
                good.clone(),
            )?
            .unwrap();
        db.mutate_contact_labels(
            owner,
            ContactLabelMutation::Assign {
                ids: vec![alice.character_id],
                label,
                assign: true,
            },
            good.clone(),
        )?;
        assert_eq!(
            db.contact_bookmarks_snapshot(owner)?.contacts[0].labels,
            label
        );
        db.mutate_contact_labels(owner, ContactLabelMutation::Delete { label }, good.clone())?;
        assert_eq!(db.contact_bookmarks_snapshot(owner)?.contacts[0].labels, 0);
        let alice_snapshot = db.character_state_snapshot(1, alice.character_id)?;
        let sender = ContactBookmarksRequest {
            account_id: 1,
            character_id: alice.character_id,
            expected_context_revision: alice_snapshot.context_revision,
        };
        let target_contact = Contact {
            id: bob.character_id,
            relationship: 5.0,
            watch: false,
            labels: 0,
        };
        let notice = ContactNotificationRequest {
            message: "Hello".into(),
            created: 2,
        };
        assert!(
            db.mutate_contacts::<(), _>(
                sender,
                ContactMutation::Add(target_contact.clone()),
                vec![],
                Some(notice.clone()),
                move |_| Err(Error::Conflict("publication unavailable"))
            )
            .is_err()
        );
        assert!(
            db.contact_notifications(owner, None, true)?
                .entries
                .is_empty()
        );
        let notice_id = db.mutate_contacts(
            sender,
            ContactMutation::Add(target_contact),
            vec![],
            Some(notice),
            |n| Ok(n.unwrap().id),
        )?;
        assert_eq!(
            db.contact_notifications(owner, None, true)?.entries[0].id,
            notice_id
        );
        db.mutate_contact_notifications(
            owner,
            ContactNotificationChange::Mark(vec![notice_id]),
            3,
            good.clone(),
        )?;
        assert!(
            db.contact_notifications(owner, None, true)?
                .entries
                .is_empty()
        );
        db.mutate_contact_notifications(
            owner,
            ContactNotificationChange::Delete(vec![notice_id]),
            4,
            good.clone(),
        )?;
        assert!(
            db.contact_notifications(owner, Some(9), false)?
                .entries
                .is_empty()
        );
        db.mutate_contacts(
            owner,
            ContactMutation::Block(vec![alice.character_id]),
            vec![],
            None,
            {
                let good = good.clone();
                move |_| good()
            },
        )?;
        db.call(move |conn| {
            let tx = conn.transaction()?;
            assert_eq!(contact_access(&tx, b, a)?, ContactAccess::Blocked);
            tx.commit()?;
            Ok(())
        })?;
        db.mutate_contacts(
            owner,
            ContactMutation::Unblock(vec![alice.character_id]),
            vec![],
            None,
            {
                let good = good.clone();
                move |_| good()
            },
        )?;
        db.mutate_contacts(
            owner,
            ContactMutation::Delete(vec![alice.character_id]),
            vec![],
            None,
            move |_| good(),
        )?;
        assert!(db.contact_bookmarks_snapshot(owner)?.contacts.is_empty());
        Ok(())
    }
}

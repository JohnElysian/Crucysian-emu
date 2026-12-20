//! Canonical mail contents and per-recipient inbox state.
use crate::{Error, Result, Storage, characters, id};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::{collections::BTreeSet, sync::Arc};
pub type MailFence = Arc<dyn Fn() -> Result<Box<dyn Send>> + Send + Sync>;
fn fence_live(fence: &MailFence) -> Result<Box<dyn Send>> {
    (fence)()
}

const MAX_MAILBOX: usize = 10_000;
const MAX_BATCH: usize = 100;
const READ: i64 = 1;
const TRASH: i64 = 8;
const INBOX: i64 = 1;
const SENT: i64 = 2;

#[derive(Clone, Debug)]
pub struct MailHeader {
    pub message_id: u64,
    pub sender_id: u64,
    pub to_characters: String,
    pub to_list: Option<u64>,
    pub to_corporation: Option<u64>,
    pub title: String,
    pub sent_date: u64,
    pub status: u32,
    pub labels: u32,
}
#[derive(Clone, Debug)]
pub struct MailLabel {
    pub id: u32,
    pub name: String,
    pub color: Option<u32>,
}
#[derive(Clone, Debug)]
pub struct MailSync {
    pub headers: Vec<MailHeader>,
    pub statuses: Vec<MailStatus>,
    pub data_revision: u64,
}
#[derive(Clone, Debug)]
pub struct MailStatus {
    pub message_id: u64,
    pub status: u32,
    pub labels: u32,
}
#[derive(Clone, Copy, Debug)]
pub struct MailOwner {
    pub account: u64,
    pub character: u64,
    pub context_revision: u64,
}

pub(crate) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TRIGGER service_mailbox_messages_no_replace BEFORE INSERT ON mailbox_messages WHEN EXISTS(SELECT 1 FROM mailbox_messages WHERE message_id=NEW.message_id) BEGIN SELECT RAISE(ABORT,'service authority cannot be replaced'); END;
      CREATE TRIGGER service_mailbox_messages_key_immutable BEFORE UPDATE ON mailbox_messages WHEN NEW.message_id<>OLD.message_id BEGIN SELECT RAISE(ABORT,'service identity is immutable'); END;
      CREATE TRIGGER service_mailbox_messages_owner_immutable BEFORE UPDATE ON mailbox_messages WHEN NEW.character_id<>OLD.character_id BEGIN SELECT RAISE(ABORT,'service owner is immutable'); END;
      CREATE TRIGGER mail_content_immutable BEFORE UPDATE ON mailbox_messages BEGIN SELECT RAISE(ABORT,'mail content is immutable'); END;
      CREATE TRIGGER mail_content_no_delete BEFORE DELETE ON mailbox_messages BEGIN SELECT RAISE(ABORT,'mail content is retained'); END;
      CREATE TABLE mail_deliveries(message_id INTEGER NOT NULL REFERENCES mailbox_messages(message_id),character_id INTEGER NOT NULL REFERENCES character_service_initializations(character_id),status INTEGER NOT NULL CHECK(status BETWEEN 0 AND 63),labels INTEGER NOT NULL CHECK(labels BETWEEN 0 AND 536870911),deleted INTEGER NOT NULL CHECK(deleted IN(0,1)),PRIMARY KEY(message_id,character_id));
      CREATE INDEX mail_deliveries_owner ON mail_deliveries(character_id,deleted,message_id);
      CREATE TABLE mail_labels(character_id INTEGER NOT NULL REFERENCES character_service_initializations(character_id),label_id INTEGER NOT NULL CHECK(label_id BETWEEN 16 AND 268435456),name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 40),color INTEGER,PRIMARY KEY(character_id,label_id),UNIQUE(character_id,name));
      CREATE TABLE mail_welcome_receipts(character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),message_id INTEGER NOT NULL UNIQUE REFERENCES mailbox_messages(message_id),created_filetime INTEGER NOT NULL CHECK(created_filetime>0),policy_version INTEGER NOT NULL CHECK(policy_version=1));
      CREATE TABLE mail_list_origins(character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),origin INTEGER NOT NULL CHECK(origin IN(1,2)),created_filetime INTEGER NOT NULL CHECK(created_filetime>0));
      CREATE TABLE mailing_lists(list_id INTEGER PRIMARY KEY REFERENCES world_ids(id),owner_id INTEGER NOT NULL REFERENCES characters(id),name_key BLOB NOT NULL UNIQUE,display_name TEXT NOT NULL,default_access INTEGER NOT NULL CHECK(default_access IN(0,1)),default_member_access INTEGER NOT NULL CHECK(default_member_access IN(0,1)),mail_cost INTEGER NOT NULL CHECK(mail_cost>=0),deleted INTEGER NOT NULL CHECK(deleted IN(0,1)),created_filetime INTEGER NOT NULL CHECK(created_filetime>0));
      CREATE TABLE mailing_list_members(list_id INTEGER NOT NULL REFERENCES mailing_lists(list_id),character_id INTEGER NOT NULL REFERENCES mail_list_origins(character_id),role INTEGER NOT NULL CHECK(role IN(0,1,2,3)),PRIMARY KEY(list_id,character_id));
      CREATE TABLE mailing_list_access(list_id INTEGER NOT NULL REFERENCES mailing_lists(list_id),entity_id INTEGER NOT NULL CHECK(entity_id>0),access INTEGER NOT NULL CHECK(access IN(0,1)),PRIMARY KEY(list_id,entity_id));
      CREATE INDEX mailing_list_member_owner ON mailing_list_members(character_id,list_id);
      CREATE TRIGGER mailing_list_origin_no_update BEFORE UPDATE ON mail_list_origins BEGIN SELECT RAISE(ABORT,'mail list origin immutable'); END;
      CREATE TRIGGER mailing_list_origin_no_delete BEFORE DELETE ON mail_list_origins BEGIN SELECT RAISE(ABORT,'mail list origin immutable'); END;
      CREATE TRIGGER mailing_list_origin_no_replace BEFORE INSERT ON mail_list_origins WHEN EXISTS(SELECT 1 FROM mail_list_origins WHERE character_id=NEW.character_id) BEGIN SELECT RAISE(ABORT,'mail list origin already exists'); END;
      CREATE TRIGGER mailing_list_update_revision AFTER UPDATE ON mailing_lists BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN(SELECT character_id FROM mailing_list_members WHERE list_id=NEW.list_id); END;
      CREATE TRIGGER mail_welcome_no_update BEFORE UPDATE ON mail_welcome_receipts BEGIN SELECT RAISE(ABORT,'welcome receipt immutable'); END;
      CREATE TRIGGER mail_welcome_no_delete BEFORE DELETE ON mail_welcome_receipts BEGIN SELECT RAISE(ABORT,'welcome receipt immutable'); END;
      CREATE TRIGGER mail_welcome_no_replace BEFORE INSERT ON mail_welcome_receipts WHEN EXISTS(SELECT 1 FROM mail_welcome_receipts WHERE character_id=NEW.character_id OR message_id=NEW.message_id) BEGIN SELECT RAISE(ABORT,'welcome already issued'); END;
      CREATE TRIGGER mail_delivery_owner_no_update BEFORE UPDATE ON mail_deliveries WHEN NEW.message_id<>OLD.message_id OR NEW.character_id<>OLD.character_id BEGIN SELECT RAISE(ABORT,'mail delivery identity immutable'); END;
      CREATE TRIGGER mail_delivery_no_delete BEFORE DELETE ON mail_deliveries BEGIN SELECT RAISE(ABORT,'mail delivery retained'); END;
      CREATE TRIGGER mail_delivery_no_replace BEFORE INSERT ON mail_deliveries WHEN EXISTS(SELECT 1 FROM mail_deliveries WHERE message_id=NEW.message_id AND character_id=NEW.character_id) BEGIN SELECT RAISE(ABORT,'mail delivery exists'); END;
      CREATE TRIGGER mail_delivery_insert_revision AFTER INSERT ON mail_deliveries BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER mail_delivery_update_revision AFTER UPDATE ON mail_deliveries BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER mail_label_insert_revision AFTER INSERT ON mail_labels BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER mail_label_update_revision AFTER UPDATE ON mail_labels BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER mail_label_delete_revision AFTER DELETE ON mail_labels BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=OLD.character_id; END;
    "#)?;
    // The range's end is the exhausted marker.
    let (first, end) = (MAILING_LISTS.start, MAILING_LISTS.end);
    tx.execute_batch(&format!("
      CREATE TABLE mailing_list_sequence(singleton INTEGER PRIMARY KEY CHECK(singleton=1),next_id INTEGER NOT NULL CHECK(next_id BETWEEN {first} AND {end}));
      INSERT INTO mailing_list_sequence VALUES(1,{first});"))?;
    Ok(())
}
use crucysian_domain::ids::MAILING_LISTS;

pub(crate) fn migrate_v22(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE INDEX mail_messages_sender_time ON mailbox_messages(sender_id,delivered_filetime);
      CREATE TABLE mailbox_usage(
        character_id INTEGER PRIMARY KEY REFERENCES character_service_initializations(character_id),
        active_count INTEGER NOT NULL CHECK(typeof(active_count)='integer' AND active_count BETWEEN 0 AND 10000));
    "#)?;
    initialize_mailbox_usage(tx)?;
    tx.execute_batch(r#"
      CREATE TABLE mailbox_usage_permits(character_id INTEGER PRIMARY KEY REFERENCES mailbox_usage(character_id));
      CREATE TRIGGER mailbox_usage_no_replace BEFORE INSERT ON mailbox_usage
        WHEN EXISTS(SELECT 1 FROM mailbox_usage WHERE character_id=NEW.character_id)
        BEGIN SELECT RAISE(ABORT,'mailbox usage identity exists'); END;
      CREATE TRIGGER mailbox_usage_no_delete BEFORE DELETE ON mailbox_usage
        BEGIN SELECT RAISE(ABORT,'mailbox usage retained'); END;
      CREATE TRIGGER mailbox_usage_update_guard BEFORE UPDATE ON mailbox_usage
        WHEN NEW.character_id<>OLD.character_id OR NOT EXISTS(SELECT 1 FROM mailbox_usage_permits WHERE character_id=OLD.character_id)
        BEGIN SELECT RAISE(ABORT,'mailbox usage is delivery-derived'); END;
      CREATE TRIGGER mailbox_usage_initialize AFTER INSERT ON character_service_initializations
        BEGIN INSERT INTO mailbox_usage VALUES(NEW.character_id,0); END;
      CREATE TRIGGER mailbox_usage_delivery_insert AFTER INSERT ON mail_deliveries WHEN NEW.deleted=0
        BEGIN INSERT INTO mailbox_usage_permits VALUES(NEW.character_id);
          UPDATE mailbox_usage SET active_count=active_count+1 WHERE character_id=NEW.character_id;
          SELECT CASE WHEN changes()<>1 THEN RAISE(ABORT,'mailbox usage origin missing') END;
          DELETE FROM mailbox_usage_permits WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER mailbox_usage_delivery_update AFTER UPDATE OF deleted ON mail_deliveries WHEN NEW.deleted<>OLD.deleted
        BEGIN INSERT INTO mailbox_usage_permits VALUES(NEW.character_id);
          UPDATE mailbox_usage SET active_count=active_count+CASE WHEN NEW.deleted=0 THEN 1 ELSE -1 END WHERE character_id=NEW.character_id;
          SELECT CASE WHEN changes()<>1 THEN RAISE(ABORT,'mailbox usage origin missing') END;
          DELETE FROM mailbox_usage_permits WHERE character_id=NEW.character_id; END;
      CREATE TABLE mailing_list_batch_permits(list_id INTEGER PRIMARY KEY REFERENCES mailing_lists(list_id));
      CREATE TABLE mailing_list_batch_affected(list_id INTEGER NOT NULL REFERENCES mailing_list_batch_permits(list_id),character_id INTEGER NOT NULL REFERENCES characters(id),PRIMARY KEY(list_id,character_id));
      CREATE TABLE mailing_list_welcomes(list_id INTEGER PRIMARY KEY REFERENCES mailing_lists(list_id),title TEXT NOT NULL CHECK(length(title)<=150),body TEXT NOT NULL CHECK(length(body)<=10000),author INTEGER NOT NULL REFERENCES characters(id),updated_filetime INTEGER NOT NULL CHECK(updated_filetime>0));
      CREATE TRIGGER mailing_list_member_insert_revision AFTER INSERT ON mailing_list_members WHEN NOT EXISTS(SELECT 1 FROM mailing_list_batch_permits WHERE list_id=NEW.list_id) BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN(SELECT character_id FROM mailing_list_members WHERE list_id=NEW.list_id); END;
      CREATE TRIGGER mailing_list_member_update_revision AFTER UPDATE ON mailing_list_members WHEN NOT EXISTS(SELECT 1 FROM mailing_list_batch_permits WHERE list_id=NEW.list_id) BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN(SELECT character_id FROM mailing_list_members WHERE list_id=NEW.list_id); END;
      CREATE TRIGGER mailing_list_member_delete_revision AFTER DELETE ON mailing_list_members WHEN NOT EXISTS(SELECT 1 FROM mailing_list_batch_permits WHERE list_id=OLD.list_id) BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=OLD.character_id OR character_id IN(SELECT character_id FROM mailing_list_members WHERE list_id=OLD.list_id); END;
      CREATE TRIGGER mailing_list_access_insert_revision AFTER INSERT ON mailing_list_access BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN(SELECT character_id FROM mailing_list_members WHERE list_id=NEW.list_id); END;
      CREATE TRIGGER mailing_list_access_update_revision AFTER UPDATE ON mailing_list_access BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN(SELECT character_id FROM mailing_list_members WHERE list_id=NEW.list_id); END;
      CREATE TRIGGER mailing_list_access_delete_revision AFTER DELETE ON mailing_list_access BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN(SELECT character_id FROM mailing_list_members WHERE list_id=OLD.list_id); END;
      CREATE TRIGGER mailing_list_welcome_insert_revision AFTER INSERT ON mailing_list_welcomes BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN(SELECT character_id FROM mailing_list_members WHERE list_id=NEW.list_id); END;
      CREATE TRIGGER mailing_list_welcome_update_revision AFTER UPDATE ON mailing_list_welcomes BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN(SELECT character_id FROM mailing_list_members WHERE list_id=NEW.list_id); END;
      CREATE TRIGGER mailing_list_welcome_delete_revision AFTER DELETE ON mailing_list_welcomes BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN(SELECT character_id FROM mailing_list_members WHERE list_id=OLD.list_id); END;
    "#)?;
    validate_mailbox_usage(tx)
}

fn initialize_mailbox_usage(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        r#"      INSERT INTO mailbox_usage(character_id,active_count)
        SELECT s.character_id,count(d.message_id) FROM character_service_initializations s
        LEFT JOIN mail_deliveries d ON d.character_id=s.character_id AND d.deleted=0
        GROUP BY s.character_id;"#,
    )?;
    Ok(())
}

/// Reconcile the projection only during initialization or an explicit audit;
/// ordinary delivery admission reads the maintained per-owner count.
fn validate_mailbox_usage(tx: &Transaction<'_>) -> Result<()> {
    let inconsistent: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM mailbox_usage u WHERE u.active_count<>(SELECT count(*) FROM mail_deliveries d WHERE d.character_id=u.character_id AND d.deleted=0)) OR EXISTS(SELECT 1 FROM mail_deliveries d LEFT JOIN mailbox_usage u ON u.character_id=d.character_id WHERE u.character_id IS NULL) OR EXISTS(SELECT 1 FROM mailbox_usage_permits)")?.query_row([], |row| row.get(0),
    )?;
    if inconsistent {
        return Err(Error::Integrity(
            "mailbox usage initialization mismatch".into(),
        ));
    }
    Ok(())
}

/// A transactionally maintained projection of canonical non-deleted deliveries.
fn require_mailbox_capacity(tx: &Transaction<'_>, character: i64) -> Result<()> {
    let count: Option<(i64, bool)> = tx
        .prepare_cached("SELECT u.active_count,EXISTS(SELECT 1 FROM mailbox_usage_permits p WHERE p.character_id=u.character_id) FROM mailbox_usage u WHERE u.character_id=?1")?.query_row([character],
            |row| Ok((row.get(0)?,row.get(1)?)),
        )
        .optional()?;
    let (count, permit) =
        count.ok_or_else(|| Error::Integrity("mailbox usage origin missing".into()))?;
    if permit {
        return Err(Error::Integrity(
            "mailbox usage update is incomplete".into(),
        ));
    }
    if !(0..MAX_MAILBOX as i64).contains(&count) {
        return Err(Error::Conflict("recipient mailbox full"));
    }
    Ok(())
}

pub(crate) fn initialize_character(
    tx: &Transaction<'_>,
    character: i64,
    corp: i64,
    created: i64,
) -> Result<()> {
    let valid:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_profiles p JOIN character_service_initializations s USING(character_id) JOIN current_corporation_memberships c USING(character_id) WHERE p.character_id=?1 AND p.corporation_id=?2 AND c.corporation_id=?2 AND p.created_filetime=?3 AND s.initialized_filetime=?3 AND NOT EXISTS(SELECT 1 FROM character_runtime WHERE character_id=?1))")?.query_row(params![character,corp,created],|r|r.get(0))?;
    if !valid {
        return Err(Error::Invalid(
            "welcome requires genuine character creation",
        ));
    }
    tx.prepare_cached("INSERT INTO mailbox_messages(character_id,sender_id,subject,body,delivered_filetime,to_characters) VALUES(?1,?2,'Welcome to New Eden','Welcome to New Eden. Your character is ready to begin.',?3,cast(?1 AS TEXT))")?.execute(params![character,corp,created])?;
    let message = tx.last_insert_rowid();
    tx.prepare_cached("INSERT INTO mail_deliveries VALUES(?1,?2,32,1,0)")?.execute(params![message, character],
    )?;
    tx.prepare_cached("INSERT INTO mail_welcome_receipts VALUES(?1,?2,?3,1)")?.execute(params![character, message, created],
    )?;
    tx.prepare_cached("INSERT INTO mail_list_origins VALUES(?1,1,?2)")?.execute(params![character, created],
    )?;
    Ok(())
}
fn owner(tx: &Transaction<'_>, who: MailOwner) -> Result<crate::CharacterStateSnapshot> {
    let p = characters::snapshot_in_transaction(tx, id(who.account)?, id(who.character)?)?;
    if p.context_revision != who.context_revision || p.delete_prepare_time.is_some_and(|v| v > 0) {
        return Err(Error::Conflict("mail selected context changed"));
    }
    Ok(p)
}
fn read_u64(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<u64> {
    let n: i64 = r.get(i)?;
    u64::try_from(n).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(i, n))
}
fn read_opt_u64(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Option<u64>> {
    let n: Option<i64> = r.get(i)?;
    n.map(|n| u64::try_from(n).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(i, n)))
        .transpose()
}
fn read_header(r: &rusqlite::Row<'_>) -> rusqlite::Result<MailHeader> {
    Ok(MailHeader {
        message_id: read_u64(r, 0)?,
        sender_id: read_u64(r, 1)?,
        to_characters: r.get(2)?,
        to_list: read_opt_u64(r, 3)?,
        to_corporation: read_opt_u64(r, 4)?,
        title: r.get(5)?,
        sent_date: read_u64(r, 6)?,
        status: r.get(7)?,
        labels: r.get(8)?,
    })
}
fn check_ids(ids: &[u64]) -> Result<()> {
    if ids.is_empty()
        || ids.len() > MAX_BATCH
        || ids.iter().any(|n| *n == 0)
        || ids.iter().copied().collect::<BTreeSet<_>>().len() != ids.len()
    {
        return Err(Error::Invalid("invalid mail ID batch"));
    }
    Ok(())
}
/// Target uiutil.StripTags uses the non-greedy Python regex `<.*?>`, whose
/// dot does not cross a newline. Count narrow Python-2 UTF-16 code units.
fn untagged_units(text: &str) -> usize {
    let mut count = 0usize;
    let mut pending: Option<usize> = None;
    for c in text.chars() {
        match pending {
            Some(_) if c == '>' => pending = None,
            Some(n) if c == '\n' => {
                count += n + 1;
                pending = None;
            }
            Some(n) => pending = Some(n + c.len_utf16()),
            None if c == '<' => pending = Some(1),
            None => count += c.len_utf16(),
        }
    }
    count + pending.unwrap_or(0)
}
fn py27_space(c: char) -> bool {
    matches!(c as u32, 0x09..=0x0d | 0x1c..=0x20 | 0x85 | 0xa0 | 0x1680 | 0x180e | 0x2000..=0x200a | 0x2028 | 0x2029 | 0x202f | 0x205f | 0x3000)
}
impl Storage {
    /// Sync status for the entire owned mailbox, but load headers only for
    /// identities outside the client's cached range.
    pub fn mail_sync(&self, who: MailOwner, first: Option<u64>, last: u64) -> Result<MailSync> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = owner(&tx, who)?;
            let character = id(who.character)?;
            let statuses = {
                let mut q = tx.prepare_cached("SELECT message_id,status,labels FROM mail_deliveries WHERE character_id=?1 AND deleted=0 ORDER BY message_id LIMIT 10001")?;
                let rows = q.query_map([character], |r| Ok(MailStatus {
                    message_id: read_u64(r, 0)?, status: r.get(1)?, labels: r.get(2)?,
                }))?.collect::<std::result::Result<Vec<_>, _>>()?;
                if rows.len() > MAX_MAILBOX { return Err(Error::Conflict("mailbox exceeds supported bound")); }
                rows
            };
            let headers = {
                let mut q = tx.prepare_cached("SELECT m.message_id,m.sender_id,m.to_characters,m.to_list,m.to_corporation,m.subject,m.delivered_filetime,d.status,d.labels FROM mail_deliveries d JOIN mailbox_messages m USING(message_id) WHERE d.character_id=?1 AND d.deleted=0 AND (m.message_id>?2 OR (?3 IS NOT NULL AND m.message_id<?3)) ORDER BY m.message_id LIMIT 10001")?;
                let rows = q.query_map(params![character,i64::try_from(last).map_err(|_| Error::Invalid("invalid last mail ID"))?,first.map(id).transpose()?], read_header)?.collect::<std::result::Result<Vec<_>, _>>()?;
                if rows.len() > MAX_MAILBOX { return Err(Error::Conflict("mailbox exceeds supported bound")); }
                rows
            };
            tx.commit()?;
            Ok(MailSync { headers, statuses, data_revision: profile.data_revision })
        })
    }
    pub fn mail_headers(&self, who: MailOwner, ids: Vec<u64>) -> Result<(Vec<MailHeader>, u64)> {
        check_ids(&ids)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = owner(&tx, who)?;
            let mut headers = Vec::with_capacity(ids.len());
            {
                let mut q = tx.prepare_cached("SELECT m.message_id,m.sender_id,m.to_characters,m.to_list,m.to_corporation,m.subject,m.delivered_filetime,d.status,d.labels FROM mail_deliveries d JOIN mailbox_messages m USING(message_id) WHERE d.character_id=?1 AND d.deleted=0 AND m.message_id=?2")?;
                for message in ids {
                    headers.push(q.query_row(params![id(who.character)?,id(message)?],read_header).optional()?.ok_or(Error::NotFound)?);
                }
            }
            tx.commit()?;
            Ok((headers,profile.data_revision))
        })
    }
    pub fn mail_labels(&self, who: MailOwner) -> Result<(Vec<MailLabel>, u64)> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = owner(&tx, who)?;
            let labels = {
                let mut q = tx.prepare_cached("SELECT label_id,name,color FROM mail_labels WHERE character_id=?1 ORDER BY label_id LIMIT 26")?;
                let rows = q.query_map([id(who.character)?], |r| Ok(MailLabel {id:r.get(0)?,name:r.get(1)?,color:r.get(2)?}))?.collect::<std::result::Result<Vec<_>,_>>()?;
                if rows.len()>25 {return Err(Error::Integrity("mail label bound exceeded".into()));}
                rows
            };
            tx.commit()?;
            Ok((labels,profile.data_revision))
        })
    }
    pub fn mail_body(
        &self,
        who: MailOwner,
        message: u64,
        mark_read: bool,
        now: u64,
        fence: MailFence,
    ) -> Result<String> {
        self.call(move|conn|{
let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
owner(&tx,who)?;
let body:Option<String>=tx.prepare_cached("SELECT m.body FROM mailbox_messages m JOIN mail_deliveries d USING(message_id) WHERE m.message_id=?1 AND d.character_id=?2 AND d.deleted=0")?.query_row(params![id(message)?,id(who.character)?],|r|r.get(0)).optional()?;
let body=body.ok_or(Error::NotFound)?;
if mark_read {
id(now)?;
tx.prepare_cached("UPDATE mail_deliveries SET status=status|1 WHERE message_id=?1 AND character_id=?2 AND deleted=0 AND status&1=0")?.execute(params![id(message)?,id(who.character)?])?;
}
let _permit=fence_live(&fence)?;
tx.commit()?;
Ok(body)}
)
    }
    pub fn change_mail_flags(
        &self,
        who: MailOwner,
        ids: Vec<u64>,
        set: u32,
        clear: u32,
        fence: MailFence,
    ) -> Result<()> {
        check_ids(&ids)?;
        if set & clear != 0 || (set | clear) & !(READ as u32 | TRASH as u32) != 0 {
            return Err(Error::Invalid("invalid mail status mutation"));
        }
        self.call(move|conn|{
let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
owner(&tx,who)?;
for n in ids {
let changed=tx.prepare_cached("UPDATE mail_deliveries SET status=(status|?3)&~?4 WHERE message_id=?1 AND character_id=?2 AND deleted=0")?.execute(params![id(n)?,id(who.character)?,set,clear])?;
if changed!=1{
return Err(Error::NotFound);
}
}
let _permit=fence_live(&fence)?;
tx.commit()?;
Ok(())}
)
    }
    pub fn delete_mail(&self, who: MailOwner, ids: Vec<u64>, fence: MailFence) -> Result<()> {
        check_ids(&ids)?;
        self.call(move|conn|{
let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
owner(&tx,who)?;
for n in ids {
if tx.prepare_cached("UPDATE mail_deliveries SET deleted=1 WHERE message_id=?1 AND character_id=?2 AND deleted=0")?.execute(params![id(n)?,id(who.character)?])?!=1{
return Err(Error::NotFound);
}
}
let _permit=fence_live(&fence)?;
tx.commit()?;
Ok(())}
)
    }
}

#[derive(Clone, Debug)]
pub struct MailSend {
    pub who: MailOwner,
    pub recipients: Vec<u64>,
    pub to_list: Option<u64>,
    pub title: String,
    pub body: String,
    pub reply_to: Option<u64>,
    pub forward_from: Option<u64>,
    pub now: u64,
}
impl Storage {
    pub fn send_mail<P, F>(&self, mut input: MailSend, prepare: F) -> Result<(u64, P)>
    where
        P: Send + 'static,
        F: FnOnce(&MailHeader, &[u64]) -> Result<P> + Send + 'static,
    {
        if (input.recipients.is_empty() && input.to_list.is_none())
            || input.recipients.len() > 50
            || input.title.chars().all(py27_space)
            || input.title.encode_utf16().count() > 150
            || input.body.encode_utf16().count() > 10000
            || untagged_units(&input.body) > 8000
            || input.title.contains('\0')
            || input.body.contains('\0')
        {
            return Err(Error::Invalid("invalid mail content or recipients"));
        }
        input.recipients.sort_unstable();
        if input.recipients.iter().any(|v| *v == 0)
            || input.recipients.windows(2).any(|w| w[0] == w[1])
        {
            return Err(Error::Invalid("invalid mail recipients"));
        }
        id(input.now)?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            owner(&tx, input.who)?;
            let sender = id(input.who.character)?;
            let recent: i64 = tx.prepare_cached("SELECT count(*) FROM mailbox_messages WHERE sender_id=?1 AND delivered_filetime>?2")?.query_row(params![sender, id(input.now.saturating_sub(600_000_000).max(1))?],
                |r| r.get(0),
            )?;
            if recent >= 5 { return Err(Error::Conflict("mail send rate exceeded")); }
            let mut delivered = BTreeSet::new();
            for recipient in &input.recipients {
                let recipient_id = id(*recipient)?;
                let account: Option<i64> = tx.prepare_cached("SELECT c.account_id FROM characters c JOIN character_profiles p ON p.character_id=c.id JOIN character_service_initializations s ON s.character_id=c.id WHERE c.id=?1 AND (c.delete_prepare_time IS NULL OR c.delete_prepare_time=0)")?.query_row([recipient_id], |r| r.get(0),
                ).optional()?;
                let account = account.ok_or(Error::NotFound)?;
                if recipient_id != sender {
                    let access = crate::contact_bookmarks::contact_access(&tx, recipient_id, sender)?;
                    if access == crate::contact_bookmarks::ContactAccess::Blocked {
                        return Err(Error::Conflict("recipient has blocked sender"));
                    }
                    if access == crate::contact_bookmarks::ContactAccess::Contact {
                        delivered.insert(*recipient);
                        continue;
                    }
                    let cost: Option<Option<i64>> = tx.prepare_cached("SELECT contact_cost FROM chat_cspa_preferences WHERE account_id=?1")?.query_row([account], |r| r.get(0),
                    ).optional()?;
                    if cost != Some(Some(0)) { return Err(Error::Conflict("recipient mail contact charge unavailable")); }
                }
                delivered.insert(*recipient);
            }
            if let Some(list_id) = input.to_list {
                list_origin(&tx, sender)?;
                let membership: Option<(u8, i64)> = tx.prepare_cached("SELECT m.role,l.mail_cost FROM mailing_lists l JOIN mailing_list_members m USING(list_id) WHERE l.list_id=?1 AND l.deleted=0 AND m.character_id=?2")?.query_row(params![id(list_id)?,sender], |r| Ok((r.get(0)?,r.get(1)?)),
                ).optional()?;
                let (role, cost) = membership.ok_or(Error::NotFound)?;
                if role == 0 || cost != 0 { return Err(Error::Conflict("mailing list send unavailable")); }
                let mut q = tx.prepare_cached("SELECT m.character_id FROM mailing_list_members m JOIN characters c ON c.id=m.character_id WHERE m.list_id=?1 AND (c.delete_prepare_time IS NULL OR c.delete_prepare_time=0) ORDER BY m.character_id LIMIT 3001")?;
                let members = q.query_map([id(list_id)?], |r| read_u64(r,0))?
                    .collect::<std::result::Result<Vec<_>,_>>()?;
                if members.len() > 3000 { return Err(Error::Conflict("mailing list member bound")); }
                delivered.extend(members);
            }
            delivered.insert(input.who.character);
            for recipient in &delivered {
                require_mailbox_capacity(&tx, id(*recipient)?)?;
            }
            for (source, bit) in [(input.reply_to,2),(input.forward_from,4)] {
                if let Some(source) = source {
                    if tx.prepare_cached("UPDATE mail_deliveries SET status=status|?3 WHERE message_id=?1 AND character_id=?2 AND deleted=0")?.execute(params![id(source)?,sender,bit])? != 1 {
                        return Err(Error::NotFound);
                    }
                }
            }
            let encoded = input.recipients.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
            tx.prepare_cached("INSERT INTO mailbox_messages(character_id,sender_id,subject,body,delivered_filetime,to_characters,to_list) VALUES(?1,?1,?2,?3,?4,?5,?6)")?.execute(params![sender,input.title,input.body,id(input.now)?,encoded,input.to_list.map(id).transpose()?],
            )?;
            let message = tx.last_insert_rowid();
            let delivered = delivered.into_iter().collect::<Vec<_>>();
            for recipient in &delivered {
                let direct = input.recipients.binary_search(recipient).is_ok();
                let labels = (if *recipient == input.who.character { SENT } else { 0 })
                    | (if direct { INBOX } else { 0 });
                let status = if *recipient == input.who.character && !direct && input.to_list.is_none() { READ } else { 0 };
                tx.prepare_cached("INSERT INTO mail_deliveries VALUES(?1,?2,?3,?4,0)")?.execute(params![message,id(*recipient)?,status,labels])?;
            }
            let header = MailHeader {
                message_id:message as u64, sender_id:input.who.character,
                to_characters:encoded, to_list:input.to_list, to_corporation:None,
                title:input.title, sent_date:input.now, status:0, labels:0,
            };
            let publication = prepare(&header, &delivered)?;
            tx.commit()?;
            Ok((message as u64, publication))
        })
    }
    pub fn create_mail_label(
        &self,
        who: MailOwner,
        name: String,
        color: Option<u32>,
        fence: MailFence,
    ) -> Result<u32> {
        if name.is_empty() || name.encode_utf16().count() > 40 || name.contains('\0') {
            return Err(Error::Invalid("invalid mail label"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            owner(&tx, who)?;
            let mut used = 0u32;
            {
                let mut q = tx.prepare_cached("SELECT label_id FROM mail_labels WHERE character_id=?1")?;
                let mut rows = q.query([id(who.character)?])?;
                while let Some(row) = rows.next()? {
                    used |= row.get::<_, u32>(0)?;
                }
            }
            let bit = (4..29)
                .map(|n| 1u32 << n)
                .find(|v| used & v == 0)
                .ok_or(Error::Conflict("mail label limit"))?;
            tx.prepare_cached("INSERT INTO mail_labels VALUES(?1,?2,?3,?4)")?.execute(params![id(who.character)?, bit, name, color],
            )?;
            let _permit = fence_live(&fence)?;
            tx.commit()?;
            Ok(bit)
        })
    }
    pub fn edit_mail_label(
        &self,
        who: MailOwner,
        label: u32,
        name: Option<String>,
        color: Option<u32>,
        fence: MailFence,
    ) -> Result<()> {
        if name
            .as_ref()
            .is_some_and(|n| n.is_empty() || n.encode_utf16().count() > 40 || n.contains('\0'))
        {
            return Err(Error::Invalid("invalid mail label"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            owner(&tx, who)?;
            let found: Option<(String, Option<u32>)> = tx
                .prepare_cached("SELECT name,color FROM mail_labels WHERE character_id=?1 AND label_id=?2")?.query_row(params![id(who.character)?, label],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let (old_name, old_color) = found.ok_or(Error::NotFound)?;
            tx.prepare_cached("UPDATE mail_labels SET name=?3,color=?4 WHERE character_id=?1 AND label_id=?2")?.execute(params![
                    id(who.character)?,
                    label,
                    name.unwrap_or(old_name),
                    color.or(old_color)
                ],
            )?;
            let _permit = fence_live(&fence)?;
            tx.commit()?;
            Ok(())
        })
    }
    pub fn delete_mail_label(&self, who: MailOwner, label: u32, fence: MailFence) -> Result<()> {
        self.call(move|conn|{
let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
owner(&tx,who)?;
if tx.prepare_cached("DELETE FROM mail_labels WHERE character_id=?1 AND label_id=?2")?.execute(params![id(who.character)?,label])?!=1{
return Err(Error::NotFound);
}
tx.prepare_cached("UPDATE mail_deliveries SET labels=labels&~?2 WHERE character_id=?1 AND deleted=0 AND labels&?2<>0")?.execute(params![id(who.character)?,label])?;
let _permit=fence_live(&fence)?;
tx.commit()?;
Ok(())}
)
    }
    pub fn assign_mail_label(
        &self,
        who: MailOwner,
        ids: Vec<u64>,
        label: u32,
        assign: bool,
        fence: MailFence,
    ) -> Result<()> {
        check_ids(&ids)?;
        if label == 0 {
            return Err(Error::Invalid("empty label mask"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            owner(&tx, who)?;
            let mut allowed = 1u32 | 4 | 8;
            {
                let mut q = tx.prepare_cached("SELECT label_id FROM mail_labels WHERE character_id=?1")?;
                let mut rows = q.query([id(who.character)?])?;
                while let Some(row) = rows.next()? { allowed |= row.get::<_,u32>(0)?; }
            }
            if label & !allowed != 0 { return Err(Error::Invalid("unknown mail label mask")); }
            let sql = if assign {
                "UPDATE mail_deliveries SET labels=labels|?3 WHERE message_id=?1 AND character_id=?2 AND deleted=0"
            } else {
                "UPDATE mail_deliveries SET labels=labels&~?3 WHERE message_id=?1 AND character_id=?2 AND deleted=0"
            };
            for n in ids {
                if tx.execute(sql,params![id(n)?,id(who.character)?,label])? != 1 {
                    return Err(Error::NotFound);
                }
            }
            let _permit=fence_live(&fence)?;
            tx.commit()?;
            Ok(())
        })
    }
    pub fn bulk_mail(
        &self,
        who: MailOwner,
        label: Option<u32>,
        list: Option<u64>,
        operation: u8,
        fence: MailFence,
    ) -> Result<()> {
        if !matches!(operation, 1..=5) || (label.is_some() && list.is_some()) {
            return Err(Error::Invalid("invalid bulk mail operation"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            owner(&tx, who)?;
            let list = list.map(id).transpose()?;
            let count:i64 = tx.prepare_cached("SELECT count(*) FROM mail_deliveries WHERE character_id=?1 AND deleted=0 AND (?2 IS NULL OR labels&?2<>0) AND (?3 IS NULL OR message_id IN(SELECT message_id FROM mailbox_messages WHERE to_list=?3))")?.query_row(params![id(who.character)?,label,list], |r|r.get(0),
            )?;
            if count > MAX_MAILBOX as i64 {return Err(Error::Conflict("mailbox exceeds supported bound"));}
            let sql = match operation {
                1 => "UPDATE mail_deliveries SET status=status|1 WHERE character_id=?1 AND deleted=0 AND (?2 IS NULL OR labels&?2<>0) AND (?3 IS NULL OR message_id IN(SELECT message_id FROM mailbox_messages WHERE to_list=?3))",
                2 => "UPDATE mail_deliveries SET status=status&~1 WHERE character_id=?1 AND deleted=0 AND (?2 IS NULL OR labels&?2<>0) AND (?3 IS NULL OR message_id IN(SELECT message_id FROM mailbox_messages WHERE to_list=?3))",
                3 => "UPDATE mail_deliveries SET status=status|8 WHERE character_id=?1 AND deleted=0 AND (?2 IS NULL OR labels&?2<>0) AND (?3 IS NULL OR message_id IN(SELECT message_id FROM mailbox_messages WHERE to_list=?3))",
                4 => "UPDATE mail_deliveries SET status=status&~8 WHERE character_id=?1 AND deleted=0 AND (?2 IS NULL OR labels&?2<>0) AND (?3 IS NULL OR message_id IN(SELECT message_id FROM mailbox_messages WHERE to_list=?3))",
                _ => "UPDATE mail_deliveries SET deleted=1 WHERE character_id=?1 AND deleted=0 AND status&8<>0 AND (?2 IS NULL OR labels&?2<>0) AND (?3 IS NULL OR message_id IN(SELECT message_id FROM mailbox_messages WHERE to_list=?3))",
            };
            tx.execute(sql,params![id(who.character)?,label,list])?;
            let _permit = fence_live(&fence)?;
            tx.commit()?;
            Ok(())
        })
    }
}

#[derive(Clone, Debug)]
pub struct MailingList {
    pub id: u64,
    pub owner: u64,
    pub display_name: String,
    pub name_key: Vec<u8>,
    pub role: u8,
    pub default_access: u8,
    pub default_member_access: u8,
    pub mail_cost: u64,
}
fn list_origin(tx: &Transaction<'_>, character: i64) -> Result<()> {
    let exists: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM mail_list_origins WHERE character_id=?1)")?.query_row([character],
        |r| r.get(0),
    )?;
    if !exists {
        return Err(Error::IncompleteCharacterProfile);
    }
    Ok(())
}
/// Deleted lists keep their membership rows for history. The subscription
/// limit counts the same lists as GetJoinedLists, both for creating and joining.
fn require_subscription_slot(tx: &Transaction<'_>, character: i64) -> Result<()> {
    let count: i64 = tx.prepare_cached(
        "SELECT count(*) FROM mailing_list_members m JOIN mailing_lists l USING(list_id)
         WHERE m.character_id=?1 AND l.deleted=0",
    )?.query_row([character], |r| r.get(0))?;
    if count >= 1000 {
        return Err(Error::Conflict("mailing list subscription bound"));
    }
    Ok(())
}
fn decode_list(r: &rusqlite::Row<'_>) -> rusqlite::Result<MailingList> {
    Ok(MailingList {
        id: read_u64(r, 0)?,
        owner: read_u64(r, 1)?,
        display_name: r.get(2)?,
        name_key: r.get(3)?,
        role: r.get(4)?,
        default_access: r.get(5)?,
        default_member_access: r.get(6)?,
        mail_cost: read_u64(r, 7)?,
    })
}
impl Storage {
    /// Explicit pre-listener recovery only for audited characters created in this local universe.
    pub fn initialize_mail_list_origins(&self) -> Result<usize> {
        self.call(move|conn|{let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let covered_through = crate::startup_coverage::covered(&tx, "mail_list_origins")?;crate::universe::require_empty_new_universe(&tx)?;let missing:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM characters WHERE id>?1) c LEFT JOIN mail_list_origins o ON o.character_id=c.id WHERE o.character_id IS NULL)")?.query_row([covered_through],|r|r.get(0))?;if !missing{crate::startup_coverage::cover_characters(&tx, "mail_list_origins")?; tx.commit()?;return Ok(0);}let existing:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM mailing_lists)")?.query_row([],|r|r.get(0))?;if existing{return Err(Error::Conflict("mail list recovery found existing lists"));}let invalid:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM (SELECT * FROM characters WHERE id>?1) c LEFT JOIN character_creation_receipts r ON r.character_id=c.id AND r.account_id=c.account_id LEFT JOIN character_profiles p ON p.character_id=c.id LEFT JOIN character_service_initializations s ON s.character_id=c.id WHERE r.character_id IS NULL OR p.character_id IS NULL OR s.character_id IS NULL OR r.ship_item_id<>p.ship_item_id OR r.name<>c.name COLLATE NOCASE OR s.initialized_filetime<>p.created_filetime OR s.policy_version<>1)")?.query_row([covered_through],|r|r.get(0))?;if invalid{return Err(Error::Conflict("unexplained mailing list origin"));}let count=tx.prepare_cached("INSERT INTO mail_list_origins SELECT p.character_id,2,p.created_filetime FROM (SELECT * FROM character_profiles WHERE character_id>?1) p WHERE NOT EXISTS(SELECT 1 FROM mail_list_origins o WHERE o.character_id=p.character_id)")?.execute([covered_through])?;crate::startup_coverage::cover_characters(&tx, "mail_list_origins")?; tx.commit()?;Ok(count)})
    }
    pub fn joined_mailing_lists(&self, who: MailOwner) -> Result<(Vec<MailingList>, u64)> {
        self.read(move|conn|{let tx=conn.transaction()?;let profile=owner(&tx,who)?;list_origin(&tx,id(who.character)?)?;let lists={let mut q=tx.prepare_cached("SELECT l.list_id,l.owner_id,l.display_name,l.name_key,m.role,l.default_access,l.default_member_access,l.mail_cost FROM mailing_list_members m JOIN mailing_lists l USING(list_id) WHERE m.character_id=?1 AND l.deleted=0 ORDER BY l.list_id LIMIT 1001")?;let rows=q.query_map([id(who.character)?],decode_list)?.collect::<std::result::Result<Vec<_>,_>>()?;if rows.len()>1000{return Err(Error::Conflict("mailing list subscription bound"));}rows};tx.commit()?;Ok((lists,profile.data_revision))})
    }
    pub fn mailing_list_info(
        &self,
        who: MailOwner,
        list: u64,
    ) -> Result<(Option<MailingList>, u64)> {
        self.read(move|conn|{let tx=conn.transaction()?;let profile=owner(&tx,who)?;list_origin(&tx,id(who.character)?)?;let info=tx.prepare_cached("SELECT l.list_id,l.owner_id,l.display_name,l.name_key,COALESCE(m.role,1),l.default_access,l.default_member_access,l.mail_cost FROM mailing_lists l LEFT JOIN mailing_list_members m ON m.list_id=l.list_id AND m.character_id=?2 WHERE l.list_id=?1 AND l.deleted=0")?.query_row(params![id(list)?,id(who.character)?],decode_list).optional()?;tx.commit()?;Ok((info,profile.data_revision))})
    }
    pub fn create_mailing_list(
        &self,
        who: MailOwner,
        name: String,
        key: Vec<u8>,
        access: u8,
        role: u8,
        cost: u64,
        now: u64,
        fence: MailFence,
    ) -> Result<u64> {
        if name.is_empty()
            || name.encode_utf16().count() > 60
            || key.is_empty()
            || key.len() > 256
            || access > 1
            || role > 1
            || cost != 0
        {
            return Err(Error::Invalid("unsupported mailing list settings"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            owner(&tx, who)?;
            let character = id(who.character)?;
            list_origin(&tx, character)?;
            require_subscription_slot(&tx, character)?;
            let list: i64 = tx.prepare_cached("SELECT next_id FROM mailing_list_sequence WHERE singleton=1")?.query_row([],
                |r| r.get(0),
            )?;
            if list >= MAILING_LISTS.end {
                return Err(Error::Conflict("mail list IDs exhausted"));
            }
            let static_ids = characters::StaticIdCheck::load(&tx)?;
            static_ids.ensure_available(&tx, list)?;
            tx.prepare_cached("INSERT INTO world_ids VALUES(?1,'other_owner')")?.execute([list])?;
            tx.prepare_cached("UPDATE mailing_list_sequence SET next_id=next_id+1 WHERE singleton=1")?.execute([],
            )?;
            tx.prepare_cached("INSERT INTO mailing_lists VALUES(?1,?2,?3,?4,?5,?6,?7,0,?8)")?.execute(params![list, character, key, name, access, role, 0i64, id(now)?],
            )?;
            tx.prepare_cached("INSERT INTO mailing_list_members VALUES(?1,?2,3)")?.execute(params![list, character],
            )?;
            let _permit = fence_live(&fence)?;
            tx.commit()?;
            Ok(list as u64)
        })
    }
    pub fn join_mailing_list<P, F>(
        &self,
        who: MailOwner,
        key: Vec<u8>,
        now: u64,
        prepare: F,
    ) -> Result<(MailingList, P)>
    where
        P: Send + 'static,
        F: FnOnce(Option<&MailHeader>) -> Result<P> + Send + 'static,
    {
        id(now)?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            owner(&tx,who)?;
            let character = id(who.character)?;
            list_origin(&tx,character)?;
            let mut list = tx.prepare_cached("SELECT list_id,owner_id,display_name,name_key,default_member_access,default_access,default_member_access,mail_cost FROM mailing_lists WHERE name_key=?1 AND deleted=0")?.query_row([key], decode_list,
            ).optional()?.ok_or(Error::NotFound)?;
            let previous: Option<u8> = tx.prepare_cached("SELECT role FROM mailing_list_members WHERE list_id=?1 AND character_id=?2")?.query_row(params![id(list.id)?,character], |r|r.get(0),
            ).optional()?;
            let mut welcome = None;
            if let Some(role) = previous {
                list.role = role;
            } else {
                require_subscription_slot(&tx, character)?;
                let access: Option<i64> = tx.prepare_cached("SELECT access FROM mailing_list_access WHERE list_id=?1 AND entity_id=?2")?.query_row(params![id(list.id)?,character], |r|r.get(0),
                ).optional()?;
                if access.unwrap_or(list.default_access as i64) != 1 || list.mail_cost != 0 {
                    return Err(Error::Conflict("mailing list access unavailable"));
                }
                let count:i64 = tx.prepare_cached("SELECT count(*) FROM mailing_list_members WHERE list_id=?1")?.query_row([id(list.id)?],|r|r.get(0))?;
                if count >= 3000 { return Err(Error::Conflict("mailing list full")); }
                tx.prepare_cached("INSERT INTO mailing_list_members VALUES(?1,?2,?3)")?.execute(params![id(list.id)?,character,list.role])?;
                let template:Option<(String,String)> = tx.prepare_cached("SELECT title,body FROM mailing_list_welcomes WHERE list_id=?1")?.query_row([id(list.id)?],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
                if let Some((title,body))=template {
                    if !valid_welcome(&title,&body) {return Err(Error::Integrity("invalid mailing list welcome".into()));}
                    welcome=Some(automated_list_message(&tx,character,list.id,&title,&body,now,&[who.character])?);
                }
            }
            let publication=prepare(welcome.as_ref())?;
            tx.commit()?;
            Ok((list,publication))
        })
    }
    pub fn leave_mailing_list(
        &self,
        who: MailOwner,
        list: u64,
        delete: bool,
        fence: MailFence,
    ) -> Result<()> {
        self.call(move|conn|{let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;owner(&tx,who)?;let character=id(who.character)?;list_origin(&tx,character)?;let role:Option<i64>=tx.prepare_cached("SELECT m.role FROM mailing_list_members m JOIN mailing_lists l USING(list_id) WHERE l.list_id=?1 AND m.character_id=?2 AND l.deleted=0")?.query_row(params![id(list)?,character],|r|r.get(0)).optional()?;let role=role.ok_or(Error::NotFound)?;if delete {if role!=3{return Err(Error::Conflict("only list owner can delete"));}tx.prepare_cached("UPDATE mailing_lists SET deleted=1 WHERE list_id=?1")?.execute([id(list)?])?;}else{if role==3{return Err(Error::Conflict("owner must delete mailing list"));}tx.prepare_cached("DELETE FROM mailing_list_members WHERE list_id=?1 AND character_id=?2")?.execute(params![id(list)?,character])?;}let _permit=fence_live(&fence)?;tx.commit()?;Ok(())})
    }
}

#[derive(Clone, Debug)]
pub struct MailingListSettings {
    pub default_access: u8,
    pub default_member_access: u8,
    pub cost: u64,
    pub access: Vec<(u64, u8)>,
    pub data_revision: u64,
}
fn require_list_admin(tx: &Transaction<'_>, who: MailOwner, list: u64) -> Result<()> {
    let role:Option<i64>=tx.prepare_cached("SELECT m.role FROM mailing_list_members m JOIN mailing_lists l USING(list_id) WHERE m.list_id=?1 AND m.character_id=?2 AND l.deleted=0")?.query_row(params![id(list)?,id(who.character)?],|r|r.get(0)).optional()?;
    if !matches!(role, Some(2 | 3)) {
        return Err(Error::Conflict("mailing list administration denied"));
    }
    Ok(())
}
impl Storage {
    pub fn mailing_list_members(&self, who: MailOwner, list: u64) -> Result<(Vec<(u64, u8)>, u64)> {
        self.read(move|conn|{let tx=conn.transaction()?;let profile=owner(&tx,who)?;require_list_admin(&tx,who,list)?;let members={let mut q=tx.prepare_cached("SELECT character_id,role FROM mailing_list_members WHERE list_id=?1 ORDER BY character_id LIMIT 3001")?;let rows=q.query_map([id(list)?],|r|Ok((read_u64(r,0)?,r.get(1)?)))?.collect::<std::result::Result<Vec<_>,_>>()?;if rows.len()>3000{return Err(Error::Conflict("mailing list member bound"));}rows};tx.commit()?;Ok((members,profile.data_revision))})
    }
    pub fn mailing_list_settings(&self, who: MailOwner, list: u64) -> Result<MailingListSettings> {
        self.read(move|conn|{let tx=conn.transaction()?;let profile=owner(&tx,who)?;require_list_admin(&tx,who,list)?;let (default_access,default_member_access,cost):(u8,u8,i64)=tx.prepare_cached("SELECT default_access,default_member_access,mail_cost FROM mailing_lists WHERE list_id=?1 AND deleted=0")?.query_row([id(list)?],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;let access={let mut q=tx.prepare_cached("SELECT entity_id,access FROM mailing_list_access WHERE list_id=?1 ORDER BY entity_id LIMIT 3001")?;let rows=q.query_map([id(list)?],|r|Ok((read_u64(r,0)?,r.get(1)?)))?.collect::<std::result::Result<Vec<_>,_>>()?;if rows.len()>3000{return Err(Error::Conflict("mailing list access bound"));}rows};if cost<0{return Err(Error::Integrity("invalid mailing list cost".into()));}tx.commit()?;Ok(MailingListSettings{default_access,default_member_access,cost:cost as u64,access,data_revision:profile.data_revision})})
    }
    pub fn set_mailing_list_defaults(
        &self,
        who: MailOwner,
        list: u64,
        access: u8,
        role: u8,
        cost: u64,
        fence: MailFence,
    ) -> Result<()> {
        if access > 1 || role > 1 || cost != 0 {
            return Err(Error::Invalid("unsupported mailing list settings"));
        }
        self.call(move|conn|{let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;owner(&tx,who)?;require_list_admin(&tx,who,list)?;tx.prepare_cached("UPDATE mailing_lists SET default_access=?2,default_member_access=?3,mail_cost=0 WHERE list_id=?1 AND deleted=0")?.execute(params![id(list)?,access,role])?;let _permit=fence_live(&fence)?;tx.commit()?;Ok(())})
    }
    pub fn set_mailing_list_access(
        &self,
        who: MailOwner,
        list: u64,
        entity: u64,
        access: Option<u8>,
        fence: MailFence,
    ) -> Result<()> {
        if access.is_some_and(|x| x > 1) {
            return Err(Error::Invalid("invalid mailing list access"));
        }
        self.call(move|conn|{let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;owner(&tx,who)?;require_list_admin(&tx,who,list)?;let exists:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM characters WHERE id=?1)")?.query_row([id(entity)?],|r|r.get(0))?;if !exists{return Err(Error::Conflict("mailing list entity authority unavailable"));}if let Some(access)=access {let count:i64=tx.prepare_cached("SELECT count(*) FROM mailing_list_access WHERE list_id=?1")?.query_row([id(list)?],|r|r.get(0))?;let prior:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM mailing_list_access WHERE list_id=?1 AND entity_id=?2)")?.query_row(params![id(list)?,id(entity)?],|r|r.get(0))?;if count>=3000&&!prior{return Err(Error::Conflict("mailing list access bound"));}tx.prepare_cached("INSERT INTO mailing_list_access VALUES(?1,?2,?3) ON CONFLICT(list_id,entity_id) DO UPDATE SET access=excluded.access")?.execute(params![id(list)?,id(entity)?,access])?;}else{tx.prepare_cached("DELETE FROM mailing_list_access WHERE list_id=?1 AND entity_id=?2")?.execute(params![id(list)?,id(entity)?])?;}let _permit=fence_live(&fence)?;tx.commit()?;Ok(())})
    }
}
impl Storage {
    /// Mutate up to the target's 1,000-member bound as one transaction. The
    /// temporary batch receipt coalesces list publication invalidation so a
    /// 3,000-member list is not revisited for every changed member.
    pub fn set_mailing_list_members<P, F>(
        &self,
        who: MailOwner,
        list: u64,
        mut members: Vec<u64>,
        operation: u8,
        prepare: F,
    ) -> Result<P>
    where
        P: Send + 'static,
        F: FnOnce(&[u64], u8) -> Result<P> + Send + 'static,
    {
        if members.is_empty()
            || members.len() > 1000
            || operation > 3
            || members.iter().any(|n| *n == 0)
        {
            return Err(Error::Invalid("invalid mailing list member batch"));
        }
        members.sort_unstable();
        if members.windows(2).any(|w| w[0] == w[1]) {
            return Err(Error::Invalid("duplicate mailing list member"));
        }
        self.call(move|conn|{
   let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
   owner(&tx,who)?;require_list_admin(&tx,who,list)?;
   let list_id=id(list)?;
   for member in &members {
    let role:Option<i64>=tx.prepare_cached("SELECT role FROM mailing_list_members WHERE list_id=?1 AND character_id=?2")?.query_row(params![list_id,id(*member)?],|r|r.get(0)).optional()?;
    if role.is_none(){return Err(Error::NotFound);}
    if role==Some(3){return Err(Error::Conflict("mailing list owner role is immutable"));}
   }
   tx.prepare_cached("INSERT INTO mailing_list_batch_permits VALUES(?1)")?.execute([list_id])?;
   for member in &members {
    tx.prepare_cached("INSERT INTO mailing_list_batch_affected VALUES(?1,?2)")?.execute(params![list_id,id(*member)?])?;
    if operation==3 {tx.prepare_cached("DELETE FROM mailing_list_members WHERE list_id=?1 AND character_id=?2")?.execute(params![list_id,id(*member)?])?;}
    else {tx.prepare_cached("UPDATE mailing_list_members SET role=?3 WHERE list_id=?1 AND character_id=?2")?.execute(params![list_id,id(*member)?,operation])?;}
   }
   tx.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN(SELECT character_id FROM mailing_list_members WHERE list_id=?1 UNION SELECT character_id FROM mailing_list_batch_affected WHERE list_id=?1)")?.execute([list_id])?;
   tx.prepare_cached("DELETE FROM mailing_list_batch_affected WHERE list_id=?1")?.execute([list_id])?;
   tx.prepare_cached("DELETE FROM mailing_list_batch_permits WHERE list_id=?1")?.execute([list_id])?;
   let publication=prepare(&members,operation)?;
   tx.commit()?;
   Ok(publication)
  })
    }
}
impl Storage {
    pub fn delete_mailing_list<P, F>(&self, who: MailOwner, list: u64, prepare: F) -> Result<P>
    where
        P: Send + 'static,
        F: FnOnce(&[u64]) -> Result<P> + Send + 'static,
    {
        self.call(move|conn|{
   let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
   owner(&tx,who)?;
   let owns:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM mailing_lists WHERE list_id=?1 AND owner_id=?2 AND deleted=0)")?.query_row(params![id(list)?,id(who.character)?],|r|r.get(0))?;
   if !owns{return Err(Error::Conflict("only mailing list owner can delete"));}
   let members={let mut q=tx.prepare_cached("SELECT character_id FROM mailing_list_members WHERE list_id=?1 ORDER BY character_id LIMIT 3001")?;let rows=q.query_map([id(list)?],|r|read_u64(r,0))?.collect::<std::result::Result<Vec<_>,_>>()?;if rows.len()>3000{return Err(Error::Conflict("mailing list member bound"));}rows};
   if tx.prepare_cached("UPDATE mailing_lists SET deleted=1 WHERE list_id=?1 AND owner_id=?2 AND deleted=0")?.execute(params![id(list)?,id(who.character)?])?!=1{return Err(Error::Conflict("mailing list changed"));}
   let publication=prepare(&members)?;
   tx.commit()?;
   Ok(publication)
  })
    }
}

fn valid_welcome(title: &str, body: &str) -> bool {
    !title.chars().all(py27_space)
        && title.encode_utf16().count() <= 150
        && body.encode_utf16().count() <= 10000
        && untagged_units(body) <= 8000
        && !title.contains('\0')
        && !body.contains('\0')
}
fn automated_list_message(
    tx: &Transaction<'_>,
    owner: i64,
    list: u64,
    title: &str,
    body: &str,
    now: u64,
    targets: &[u64],
) -> Result<MailHeader> {
    if targets.is_empty() || targets.len() > 3000 {
        return Err(Error::Conflict("invalid mailing list delivery bound"));
    }
    for target in targets {
        require_mailbox_capacity(tx, id(*target)?)?;
    }
    tx.prepare_cached("INSERT INTO mailbox_messages(character_id,sender_id,subject,body,delivered_filetime,to_characters,to_list) VALUES(?1,?2,?3,?4,?5,'',?2)")?.execute(params![owner,id(list)?,title,body,id(now)?])?;
    let message = tx.last_insert_rowid();
    for target in targets {
        tx.prepare_cached("INSERT INTO mail_deliveries VALUES(?1,?2,32,0,0)")?.execute(params![message, id(*target)?],
        )?;
    }
    Ok(MailHeader {
        message_id: message as u64,
        sender_id: list,
        to_characters: String::new(),
        to_list: Some(list),
        to_corporation: None,
        title: title.to_owned(),
        sent_date: now,
        status: 32,
        labels: 0,
    })
}
impl Storage {
    pub fn mailing_list_welcome(
        &self,
        who: MailOwner,
        list: u64,
    ) -> Result<(Option<(String, String)>, u64)> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = owner(&tx, who)?;
            require_list_admin(&tx, who, list)?;
            let template = tx
                .prepare_cached("SELECT title,body FROM mailing_list_welcomes WHERE list_id=?1")?.query_row([id(list)?],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            tx.commit()?;
            Ok((template, profile.data_revision))
        })
    }
    pub fn save_mailing_list_welcome<P, F>(
        &self,
        who: MailOwner,
        list: u64,
        template: Option<(String, String)>,
        send_all: bool,
        now: u64,
        prepare: F,
    ) -> Result<P>
    where
        P: Send + 'static,
        F: FnOnce(Option<&MailHeader>, &[u64]) -> Result<P> + Send + 'static,
    {
        if template
            .as_ref()
            .is_some_and(|(title, body)| !valid_welcome(title, body))
            || (template.is_none() && send_all)
        {
            return Err(Error::Invalid("invalid mailing list welcome"));
        }
        id(now)?;
        self.call(move|conn|{
   let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;owner(&tx,who)?;require_list_admin(&tx,who,list)?;
   let mut message=None;let mut targets=Vec::new();
   if let Some((title,body))=template {
    tx.prepare_cached("INSERT INTO mailing_list_welcomes VALUES(?1,?2,?3,?4,?5) ON CONFLICT(list_id) DO UPDATE SET title=excluded.title,body=excluded.body,author=excluded.author,updated_filetime=excluded.updated_filetime")?.execute(params![id(list)?,title,body,id(who.character)?,id(now)?])?;
    if send_all {
     let mut q=tx.prepare_cached("SELECT m.character_id FROM mailing_list_members m JOIN characters c ON c.id=m.character_id WHERE m.list_id=?1 AND (c.delete_prepare_time IS NULL OR c.delete_prepare_time=0) ORDER BY m.character_id LIMIT 3001")?;
     targets=q.query_map([id(list)?],|r|read_u64(r,0))?.collect::<std::result::Result<Vec<_>,_>>()?;
     if targets.len()>3000{return Err(Error::Conflict("mailing list member bound"));}
     message=Some(automated_list_message(&tx,id(who.character)?,list,&title,&body,now,&targets)?);
    }
   }else{tx.prepare_cached("DELETE FROM mailing_list_welcomes WHERE list_id=?1")?.execute([id(list)?])?;}
   let publication=prepare(message.as_ref(),&targets)?;tx.commit()?;Ok(publication)
  })
    }
}
#[cfg(test)]
mod usage_tests {
    use super::*;
    use crate::contact_bookmarks::{Contact, ContactBookmarksRequest, ContactMutation};

    #[test]
    fn deleting_a_list_frees_a_slot_for_both_creation_and_joining() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&dir.path().join("lists.sqlite"))?;
        let pilot = |account, name, nonce| -> Result<_> {
            let p = db.create_character_transaction(crate::characters::tests::command(account, name, nonce))?;
            Ok(MailOwner { account, character: p.character_id, context_revision: 1 })
        };
        let owner = pilot(1, "Mail Sender", 1)?;
        let other = pilot(2, "Mail Receiver", 2)?;
        let key = |s: &str| s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
        let create = |who, s: &str| {
            db.create_mailing_list(who, s.to_owned(), key(s), 1, 1, 0, 99, Arc::new(|| Ok(Box::new(()))))
        };
        create(other, "公開")?;
        let mut last = 0;
        for i in 0..1000 { last = create(owner, &format!("list{i}"))?; }
        let join = || db.join_mailing_list(owner, key("公開"), 101, |_| Ok(()));
        assert!(matches!(join(), Err(Error::Conflict("mailing list subscription bound"))));
        db.delete_mailing_list(owner, last, |_| Ok(()))?;
        assert_eq!(db.joined_mailing_lists(owner)?.0.len(), 999);
        let new = create(owner, "新規")?;
        assert!(matches!(join(), Err(Error::Conflict("mailing list subscription bound"))));
        db.delete_mailing_list(owner, new, |_| Ok(()))?;
        join()?;
        join()?;
        assert_eq!(db.joined_mailing_lists(owner)?.0.len(), 1000);
        Ok(())
    }

    #[test]
    fn mailbox_usage_tracks_committed_deliveries_and_reconciles() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&dir.path().join("mailbox-usage.sqlite"))?;
        let alice = db.create_character_transaction(crate::characters::tests::command(
            1,
            "Mail Sender",
            1,
        ))?;
        let bob = db.create_character_transaction(crate::characters::tests::command(
            2,
            "Mail Receiver",
            2,
        ))?;
        let seed_a = alice.character_id as i64;
        let seed_b = bob.character_id as i64;
        db.call(move |conn| {let tx=conn.transaction()?;tx.execute_batch("DROP TRIGGER mailbox_usage_no_delete; DELETE FROM mailbox_usage;")?;initialize_mailbox_usage(&tx)?;validate_mailbox_usage(&tx)?;
            let counts:(i64,i64)=tx.prepare_cached("SELECT (SELECT active_count FROM mailbox_usage WHERE character_id=?1),(SELECT active_count FROM mailbox_usage WHERE character_id=?2)")?.query_row(params![seed_a,seed_b],|r|Ok((r.get(0)?,r.get(1)?)))?;
            assert_eq!(counts,(1,1));tx.rollback()?;Ok(())})?;
        let contact = Contact {
            id: alice.character_id,
            relationship: 0.0,
            watch: false,
            labels: 0,
        };
        db.mutate_contacts(
            ContactBookmarksRequest {
                account_id: 2,
                character_id: bob.character_id,
                expected_context_revision: 1,
            },
            ContactMutation::Add(contact),
            vec![],
            None,
            |_| Ok(()),
        )?;
        let input = MailSend {
            who: MailOwner {
                account: 1,
                character: alice.character_id,
                context_revision: 1,
            },
            recipients: vec![bob.character_id],
            to_list: None,
            title: "Hello".into(),
            body: "Message".into(),
            reply_to: None,
            forward_from: None,
            now: 200,
        };
        assert!(
            db.send_mail::<(), _>(input.clone(), |_, _| Err(Error::Conflict(
                "publication unavailable"
            )))
            .is_err()
        );
        let a = alice.character_id as i64;
        let b = bob.character_id as i64;
        db.call(move |conn| {let tx=conn.transaction()?; validate_mailbox_usage(&tx)?;let counts:(i64,i64)=tx.prepare_cached("SELECT (SELECT active_count FROM mailbox_usage WHERE character_id=?1),(SELECT active_count FROM mailbox_usage WHERE character_id=?2)")?.query_row(params![a,b],|r|Ok((r.get(0)?,r.get(1)?)))?;assert_eq!(counts,(1,1));tx.commit()?;Ok(())})?;
        let (message, _) = db.send_mail(input, |_, _| Ok(()))?;
        let fence: MailFence = Arc::new(|| Ok(Box::new(())));
        db.delete_mail(
            MailOwner {
                account: 2,
                character: bob.character_id,
                context_revision: 1,
            },
            vec![message],
            fence,
        )?;
        db.call(move |conn| {let tx=conn.transaction()?;validate_mailbox_usage(&tx)?;let counts:(i64,i64)=tx.prepare_cached("SELECT (SELECT active_count FROM mailbox_usage WHERE character_id=?1),(SELECT active_count FROM mailbox_usage WHERE character_id=?2)")?.query_row(params![a,b],|r|Ok((r.get(0)?,r.get(1)?)))?;assert_eq!(counts,(2,1));
            assert!(tx.prepare_cached("UPDATE mailbox_usage SET active_count=0 WHERE character_id=?1")?.execute([a]).is_err());
            tx.execute_batch("DROP TRIGGER mailbox_usage_update_guard")?;
            tx.prepare_cached("UPDATE mailbox_usage SET active_count=0 WHERE character_id=?1")?.execute([a])?;
            assert!(validate_mailbox_usage(&tx).is_err());tx.rollback()?;Ok(())})?;
        Ok(())
    }
}

//! Durable personal/corporation mailing-channel catalog, ACL and subscriptions.
//! Online chat membership and delivery belong to the single-process server owner.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::BTreeMap;

const MAX_CHANNELS: usize = 64;
const MAX_ACL: usize = 64;
const MAX_NAMED_CHANNELS: usize = 192;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE chat_channels(
      channel_id INTEGER PRIMARY KEY CHECK(channel_id BETWEEN 1 AND 2147483647),
      kind TEXT NOT NULL CHECK(kind IN ('personal','corporation','alliance')),
      owner_id INTEGER NOT NULL CHECK(owner_id>0), display_name TEXT NOT NULL CHECK(length(display_name) BETWEEN 1 AND 128),
      created_filetime INTEGER NOT NULL CHECK(created_filetime>0), policy_version INTEGER NOT NULL CHECK(policy_version=1));
      CREATE TABLE chat_subscriptions(character_id INTEGER NOT NULL REFERENCES characters(id),channel_id INTEGER NOT NULL REFERENCES chat_channels(channel_id),
        subscribed INTEGER NOT NULL CHECK(subscribed IN (0,1)),PRIMARY KEY(character_id,channel_id));
      CREATE TABLE chat_acl(channel_id INTEGER NOT NULL REFERENCES chat_channels(channel_id),accessor INTEGER,
        mode INTEGER NOT NULL CHECK(mode IN (-2,-1,1,2,3,7,15)),until_filetime INTEGER,
        original_mode INTEGER NOT NULL CHECK(original_mode IN (-2,-1,1,2,3,7,15)), reason TEXT NOT NULL,admin TEXT NOT NULL,
        CHECK(accessor IS NULL OR accessor>0),CHECK(until_filetime IS NULL OR until_filetime>=0));
      CREATE UNIQUE INDEX chat_acl_accessor ON chat_acl(channel_id,accessor) WHERE accessor IS NOT NULL;
      CREATE UNIQUE INDEX chat_acl_public ON chat_acl(channel_id) WHERE accessor IS NULL;")?;
    Ok(())
}

/// Scoped MOTDs are authored server state; absent rows use the explicit empty
/// default. This migration does not invent historical channel metadata.
pub(super) fn migrate_metadata(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE chat_scoped_motds(
      scope TEXT NOT NULL CHECK(scope IN ('global','corpid','allianceid','warfactionid','solarsystemid2','constellationid','regionid')),
      scope_id INTEGER NOT NULL CHECK(scope_id>=0),
      motd TEXT NOT NULL CHECK(length(motd)<=4000),
      modified_by INTEGER NOT NULL REFERENCES characters(id),
      revision INTEGER NOT NULL CHECK(revision>0),
      PRIMARY KEY(scope,scope_id), CHECK((scope='global' AND scope_id=0) OR (scope<>'global' AND scope_id>0)));")?;
    Ok(())
}

/// Named chat channels have their own durable identity and are not mailing
/// lists. The local high signed-I4 range is an explicit allocation policy.
pub(super) fn migrate_named_channels(tx: &Transaction<'_>) -> Result<()> {
    // The range's end plus one is the exhausted marker.
    let (first, last) = (*NAMED_CHANNELS.start(), *NAMED_CHANNELS.end());
    let exhausted = last + 1;
    tx.execute_batch(&format!("CREATE TABLE chat_named_sequence(singleton INTEGER PRIMARY KEY CHECK(singleton=1),next_id INTEGER NOT NULL CHECK(next_id BETWEEN {first} AND {exhausted}));
      INSERT INTO chat_named_sequence VALUES(1,{first});
      CREATE TABLE chat_named_channels(channel_id INTEGER PRIMARY KEY CHECK(channel_id BETWEEN {first} AND {last}),
        owner_id INTEGER NOT NULL REFERENCES characters(id),display_name TEXT NOT NULL CHECK(length(display_name) BETWEEN 1 AND 128),
        name_key BLOB NOT NULL UNIQUE CHECK(length(name_key) BETWEEN 2 AND 256),motd TEXT NOT NULL DEFAULT '',created_filetime INTEGER NOT NULL CHECK(created_filetime>0));
      CREATE TABLE chat_named_subscriptions(character_id INTEGER NOT NULL REFERENCES characters(id),channel_id INTEGER NOT NULL REFERENCES chat_named_channels(channel_id),subscribed INTEGER NOT NULL CHECK(subscribed IN (0,1)),PRIMARY KEY(character_id,channel_id));
      CREATE TABLE chat_named_acl(channel_id INTEGER NOT NULL REFERENCES chat_named_channels(channel_id),accessor INTEGER,
        mode INTEGER NOT NULL CHECK(mode IN (-2,-1,1,2,3,7,15)),until_filetime INTEGER,
        original_mode INTEGER NOT NULL CHECK(original_mode IN (-2,-1,1,2,3,7,15)),reason TEXT NOT NULL,admin TEXT NOT NULL,
        CHECK(accessor IS NULL OR accessor>0),CHECK(until_filetime IS NULL OR until_filetime>=0));
      CREATE UNIQUE INDEX chat_named_acl_accessor ON chat_named_acl(channel_id,accessor) WHERE accessor IS NOT NULL;
      CREATE UNIQUE INDEX chat_named_acl_public ON chat_named_acl(channel_id) WHERE accessor IS NULL;
      CREATE TABLE chat_cspa_preferences(account_id INTEGER PRIMARY KEY REFERENCES account_profiles(account_id),contact_cost INTEGER CHECK(contact_cost BETWEEN 0 AND 1000000),revision INTEGER NOT NULL CHECK(revision>0),origin TEXT NOT NULL CHECK(origin='account-default-v1'));"))?;
    Ok(())
}
use crucysian_domain::ids::NAMED_CHANNELS;

/// Explicit v1 initialization for a newly committed character, never a migration
/// backfill. Repeated corporation initialization verifies its existing identity.
pub(super) fn initialize_character(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    corporation: i64,
    created: i64,
) -> Result<()> {
    let owned: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM characters WHERE id=?1 AND account_id=?2)")?.query_row(params![character, account],
        |r| r.get(0),
    )?;
    if !owned
        || character <= 0
        || corporation <= 0
        || character > i32::MAX as i64
        || corporation > i32::MAX as i64
        || created <= 0
    {
        return Err(Error::Invalid("invalid new character chat identity"));
    }
    for (channel, kind, owner, name) in [
        (character, "personal", character, "Personal mail"),
        (corporation, "corporation", corporation, "Corporation mail"),
    ] {
        let inserted=tx.prepare_cached("INSERT INTO chat_channels(channel_id,kind,owner_id,display_name,created_filetime,policy_version) VALUES(?1,?2,?3,?4,?5,1) ON CONFLICT(channel_id) DO NOTHING")?.execute(params![channel,kind,owner,name,created])?;
        let matches: bool = tx.prepare_cached("SELECT kind=?2 AND owner_id=?3 AND policy_version=1 FROM chat_channels WHERE channel_id=?1")?.query_row(params![channel,kind,owner],|r|r.get(0))?;
        if !matches {
            return Err(Error::Conflict("chat channel identity collision"));
        }
        let any: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM chat_acl WHERE channel_id=?1)")?.query_row([channel],
            |r| r.get(0),
        )?;
        if !any {
            if inserted != 1 {
                return Err(Error::IncompleteCharacterProfile);
            }
            tx.prepare_cached("INSERT INTO chat_acl VALUES(?1,?2,?3,NULL,?3,'',''),(?1,NULL,-2,NULL,-2,'','')")?.execute(params![channel, owner, if kind == "personal" { 15 } else { 3 }],
            )?;
        }
        tx.prepare_cached("INSERT INTO chat_subscriptions VALUES(?1,?2,1)")?.execute(params![character, channel],
        )?;
    }
    Ok(())
}

/// Part of every corporation membership change: the pilot's catalog holds exactly
/// one corporation channel, their current one. A corporation's channel is created
/// the first time anyone joins it, with the same ACL a starting corporation gets.
pub(super) fn move_corporation_channel(
    tx: &Transaction<'_>,
    character: i64,
    from: i64,
    to: i64,
    now: i64,
) -> Result<()> {
    if character <= 0 || from <= 0 || to <= 0 || to > i32::MAX as i64 || from == to || now <= 0 {
        return Err(Error::Invalid("invalid corporation chat move"));
    }
    // Every corporation subscription goes, not only `from`'s: the catalog may hold one
    // corporation channel only, and it must be the destination.
    tx.prepare_cached("DELETE FROM chat_subscriptions WHERE character_id=?1
         AND channel_id IN(SELECT c.channel_id FROM chat_channels c WHERE c.kind='corporation')")?.execute([character],
    )?;
    let inserted = tx.prepare_cached("INSERT INTO chat_channels(channel_id,kind,owner_id,display_name,created_filetime,policy_version)
         VALUES(?1,'corporation',?1,'Corporation mail',?2,1) ON CONFLICT(channel_id) DO NOTHING")?.execute(params![to, now],
    )?;
    let matches: bool = tx.prepare_cached("SELECT kind='corporation' AND owner_id=?1 AND policy_version=1 FROM chat_channels WHERE channel_id=?1")?.query_row([to],
        |r| r.get(0),
    )?;
    if !matches {
        return Err(Error::Conflict("chat channel identity collision"));
    }
    if inserted == 1 {
        tx.prepare_cached("INSERT INTO chat_acl VALUES(?1,?1,3,NULL,3,'',''),(?1,NULL,-2,NULL,-2,'','')")?.execute([to],
        )?;
    }
    tx.prepare_cached("INSERT INTO chat_subscriptions VALUES(?1,?2,1)
         ON CONFLICT(character_id,channel_id) DO UPDATE SET subscribed=1")?.execute(params![character, to],
    )?;
    Ok(())
}

/// An alliance's mail channel, which its pilots' clients join on login (00340:399). Its
/// members are whoever belongs to the alliance now, so it needs no subscription rows
/// unless a pilot chooses otherwise; the catalog adds it for them.
pub(super) fn create_alliance_channel(tx: &Transaction<'_>, alliance: i64, now: i64) -> Result<()> {
    if alliance <= 0 || alliance > i32::MAX as i64 || now <= 0 {
        return Err(Error::Invalid("invalid alliance chat identity"));
    }
    tx.prepare_cached("INSERT INTO chat_channels(channel_id,kind,owner_id,display_name,created_filetime,policy_version)
         VALUES(?1,'alliance',?1,'Alliance mail',?2,1)")?.execute(params![alliance, now],
    )?;
    tx.prepare_cached("INSERT INTO chat_acl VALUES(?1,?1,3,NULL,3,'',''),(?1,NULL,-2,NULL,-2,'','')")?.execute([alliance],
    )?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatAcl {
    pub accessor: Option<u64>,
    pub mode: i32,
    pub until_filetime: Option<u64>,
    pub original_mode: i32,
    pub reason: String,
    pub admin: String,
}
#[derive(Clone, Debug)]
pub struct ChatChannel {
    pub id: u64,
    pub owner_id: u64,
    pub display_name: String,
    pub personal: bool,
    pub mailing_list: bool,
    pub temporary: bool,
    pub motd: String,
    pub name_key: Option<Vec<u8>>,
    pub known: bool,
    pub subscribed: bool,
    pub acl: Vec<ChatAcl>,
}
pub struct ChatSnapshot {
    pub profile: CharacterStateSnapshot,
    pub corporation_roles: u64,
    pub alliance_id: Option<u64>,
    pub war_faction_id: Option<u64>,
    pub channels: Vec<ChatChannel>,
    pub scoped_motds: BTreeMap<(String, u64), String>,
}
pub struct NamedChatPatch {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context: u64,
    pub channel_id: u64,
    pub expected_name: String,
    pub expected_motd: String,
    pub name: Option<(String, Vec<u8>)>,
    pub motd: Option<String>,
    pub administrator: bool,
}
pub struct NamedChatCreate {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context: u64,
    pub expected_id: u64,
    pub name: String,
    pub name_key: Vec<u8>,
    pub created: u64,
}
pub struct ScopedChatMotd {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub scope: String,
    pub scope_id: u64,
    pub motd: String,
    pub administrator: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatContactCost {
    pub cost: Option<u64>,
    pub revision: u64,
}
/// One admitted invitation's directional contact and account-cost decision.
/// Later preference changes apply to subsequent invitations.
pub struct ChatInvitePolicy {
    pub access: super::contact_bookmarks::ContactAccess,
    pub cost: Option<u64>,
    pub revision: u64,
}
pub struct NamedChatAclChange {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context: u64,
    pub channel_id: u64,
    pub accessor: Option<u64>,
    pub expected: Option<ChatAcl>,
    pub replacement: Option<ChatAcl>,
    pub administrator: bool,
}

/// Authority carried by a single-use invite when the recipient joins.
pub struct NamedChatInviteGrant {
    pub inviter_account: u64,
    pub inviter_character: u64,
    pub inviter_context: u64,
    pub administrator: bool,
    pub channel_id: u64,
    pub expected_acl: Vec<ChatAcl>,
    pub replacement: ChatAcl,
    /// Atomically claim the still-live exact-session permit before commit.
    pub claim: Box<dyn FnOnce() -> bool + Send>,
}
pub struct ChatInviteClaim {
    pub target_account: u64,
    pub target_character: u64,
    pub target_context: u64,
    pub inviter_account: u64,
    pub inviter_character: u64,
    pub inviter_context: u64,
    pub claim: Box<dyn FnOnce() -> bool + Send>,
}

fn named_operator(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    channel: i64,
    administrator: bool,
) -> Result<i64> {
    let character = id(profile.character_id)?;
    let owner: i64 = tx
        .prepare_cached("SELECT owner_id FROM chat_named_channels WHERE channel_id=?1")?.query_row([channel],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(Error::NotFound)?;
    if !administrator && owner != character {
        let membership = super::character_services::membership_in_transaction(tx, character)?;
        let corporation = id(profile.corporation_id)?;
        let alliance = membership.affiliation.alliance_id.map(id).transpose()?;
        let now = id(crucysian_domain::clock::filetime_now()
            .map_err(|_| Error::Invalid("clock unavailable"))?)?;
        let mut query = tx.prepare_cached("SELECT accessor,mode,until_filetime FROM chat_named_acl WHERE channel_id=?1")?;
        let mut rows = query.query([channel])?;
        let mut personal = None;
        let mut group: Option<i32> = None;
        let mut public = -1;
        while let Some(row) = rows.next()? {
            let accessor: Option<i64> = row.get(0)?;
            let mode: i32 = row.get(1)?;
            let until: Option<i64> = row.get(2)?;
            if until.is_some_and(|n| n > 0 && n < now) {
                continue;
            }
            match accessor {
                Some(id) if id == character => personal = Some(mode),
                Some(id) if id == corporation || Some(id) == alliance => {
                    group = Some(group.map_or(mode, |m| m.min(mode)))
                }
                None => public = mode,
                _ => {}
            }
        }
        if personal.or(group).unwrap_or(public) < 7 {
            return Err(Error::Conflict("named chat operator permission denied"));
        }
    }
    Ok(owner)
}
fn known_named_accessor(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    accessor: i64,
) -> Result<bool> {
    let member =
        super::character_services::membership_in_transaction(tx, id(profile.character_id)?)?;
    if accessor == id(profile.corporation_id)?
        || member.affiliation.alliance_id.map(id).transpose()? == Some(accessor)
    {
        return Ok(true);
    }
    Ok(tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM characters WHERE id=?1)")?.query_row([accessor],
        |r| r.get(0),
    )?)
}
/// One channel's access list: named accessors in order, then the public entry.
/// `chat_acl`'s two indexes are partial (accessor set, accessor NULL), so each half
/// names its own condition and is found by key; one `WHERE channel_id=?1` could use
/// neither and read every channel's list (8,000 rows at 4,000 pilots).
/// The pilot's chat catalog after `changes` (and an invite's grant or claim), in
/// the caller's transaction.
fn chat_snapshot_in(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
    revision: i64,
    changes: Vec<(i64, bool)>,
    grant: Option<NamedChatInviteGrant>,
    access: Option<ChatInviteClaim>,
) -> Result<ChatSnapshot> {
    // The caller's IDs as asked for (all checked positive).
    let (account_id, character_id, expected_context_revision) =
        (account as u64, character as u64, revision as u64);
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            let membership=super::character_services::membership_in_transaction(&tx,character)?;
            if profile.context_revision!=revision as u64 || profile.delete_prepare_time.is_some_and(|n|n>0) {return Err(Error::Conflict("selected chat context changed"));}
            if let Some(access)=access {
                if access.target_account!=account_id || access.target_character!=character_id || access.target_context!=expected_context_revision {return Err(Error::Invalid("invite target mismatch"));}
                let inviter=characters::snapshot_in_transaction(&tx,id(access.inviter_account)?,id(access.inviter_character)?)?;
                if inviter.context_revision!=access.inviter_context || inviter.delete_prepare_time.is_some_and(|n|n>0) {return Err(Error::Conflict("invite issuer context changed"));}
                if super::contact_bookmarks::contact_access(&tx,character,id(access.inviter_character)?)?==super::contact_bookmarks::ContactAccess::Blocked {return Err(Error::Conflict("invite sender blocked"));}
                if !(access.claim)() {return Err(Error::Conflict("invite permit expired"));}
            }
            if let Some(grant)=grant {
                let channel=id(grant.channel_id)?;
                let inviter=characters::snapshot_in_transaction(&tx,id(grant.inviter_account)?,id(grant.inviter_character)?)?;
                if inviter.context_revision!=grant.inviter_context || inviter.delete_prepare_time.is_some_and(|n|n>0) {return Err(Error::Conflict("invite issuer context changed"));}
                if super::contact_bookmarks::contact_access(&tx,character,id(grant.inviter_character)?)?==super::contact_bookmarks::ContactAccess::Blocked {return Err(Error::Conflict("invite sender blocked"));}
                if !changes.iter().any(|(id,on)|*id==channel&&*on) || grant.replacement.accessor!=Some(character as u64) || grant.replacement.mode!=3 || grant.replacement.original_mode!=3 || grant.replacement.until_filetime.is_some() || !grant.replacement.reason.is_empty() || grant.replacement.admin!=inviter.name {return Err(Error::Invalid("invalid accepted invite"));}
                let owner=named_operator(&tx,&inviter,channel,grant.administrator)?;
                if owner==character {return Err(Error::Conflict("cannot replace creator ACL"));}
                let mut query=tx.prepare_cached("SELECT accessor,mode,until_filetime,original_mode,reason,admin FROM chat_named_acl WHERE channel_id=?1 ORDER BY accessor IS NULL,accessor LIMIT 65")?;
                let entries=query.query_map([channel],|r| {
                    let accessor:Option<i64>=r.get(0)?; let until:Option<i64>=r.get(2)?;
                    Ok(ChatAcl{accessor:accessor.map(|n|n as u64),mode:r.get(1)?,until_filetime:until.map(|n|n as u64),original_mode:r.get(3)?,reason:r.get(4)?,admin:r.get(5)?})
                })?;
                let actual=entries.collect::<std::result::Result<Vec<_>,_>>()?;
                drop(query);
                if actual!=grant.expected_acl {return Err(Error::Conflict("named chat ACL changed"));}
                let previous=actual.iter().find(|entry|entry.accessor==Some(character as u64));
                if !grant.administrator && owner!=id(grant.inviter_character)? && previous.is_some_and(|a|a.mode>=7) {return Err(Error::Conflict("only creator can change operator ACL"));}
                if previous.is_none() && actual.len()>=MAX_ACL {return Err(Error::Conflict("named chat ACL full"));}
                tx.prepare_cached("DELETE FROM chat_named_acl WHERE channel_id=?1 AND accessor=?2")?.execute(params![channel,character])?;
                tx.prepare_cached("INSERT INTO chat_named_acl VALUES(?1,?2,3,NULL,3,'',?3)")?.execute(params![channel,character,grant.replacement.admin])?;
                if !(grant.claim)() {return Err(Error::Conflict("invite permit expired"));}
            }
            let alliance=membership.affiliation.alliance_id.map(id).transpose()?;
            for (channel,on) in changes {
                if Some(channel)==alliance {
                    tx.prepare_cached("INSERT INTO chat_subscriptions VALUES(?1,?2,?3) ON CONFLICT(character_id,channel_id) DO UPDATE SET subscribed=excluded.subscribed")?.execute(params![character,channel,on])?;
                    continue;
                }
                let updated=tx.prepare_cached("UPDATE chat_subscriptions SET subscribed=?3 WHERE character_id=?1 AND channel_id=?2 AND EXISTS(SELECT 1 FROM chat_channels c WHERE c.channel_id=?2 AND ((c.kind='personal' AND c.owner_id=?1) OR (c.kind='corporation' AND c.owner_id=?4)))")?.execute(params![character,channel,on,profile.corporation_id as i64])?;
                if updated!=1 {
                    let exists:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM chat_named_channels WHERE channel_id=?1)")?.query_row([channel],|r|r.get(0))?;
                    if exists {
                        tx.prepare_cached("INSERT INTO chat_named_subscriptions(character_id,channel_id,subscribed) VALUES(?1,?2,?3) ON CONFLICT(character_id,channel_id) DO UPDATE SET subscribed=excluded.subscribed")?.execute(params![character,channel,on])?;
                    } else {
                        // The client leaves its old corporation's channel after the move has
                        // already dropped that subscription: turning it off changes nothing.
                        let catalog:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM chat_channels WHERE channel_id=?1)")?.query_row([channel],|r|r.get(0))?;
                        if on || !catalog {return Err(Error::NotFound);}
                    }
                }
            }
            let mut channels=Vec::new();
            {
                // An old alliance's row can outlive membership: only the current one counts.
                // The pilot's own subscriptions, then the current alliance's channel: each
                // half is found by key. As one OR over a join it read every channel in
                // the universe (0.4 ms per call at 4,000 pilots, on every login four times).
                let mut statement=tx.prepare_cached("SELECT c.channel_id,c.kind,c.owner_id,c.display_name,s.subscribed,c.policy_version FROM chat_subscriptions s JOIN chat_channels c ON c.channel_id=s.channel_id WHERE s.character_id=?1 AND c.kind<>'alliance' UNION ALL SELECT c.channel_id,c.kind,c.owner_id,c.display_name,COALESCE(s.subscribed,1),c.policy_version FROM chat_channels c LEFT JOIN chat_subscriptions s ON s.channel_id=c.channel_id AND s.character_id=?1 WHERE c.kind='alliance' AND c.channel_id=?2 ORDER BY 1 LIMIT 65")?;
                let mut rows=statement.query(params![character,alliance])?;
                while let Some(row)=rows.next()? {
                    if channels.len()==MAX_CHANNELS {return Err(Error::Integrity("chat catalog limit exceeded".into()));}
                    let channel:i64=row.get(0)?; let kind:String=row.get(1)?; let owner:i64=row.get(2)?;
                    let name:String=row.get(3)?; let subscribed:i64=row.get(4)?; let version:i64=row.get(5)?;
                    if !(1..=i32::MAX as i64).contains(&channel) || owner<=0 || name.is_empty() || name.len()>512 || version!=1 || !(0..=1).contains(&subscribed) || !((kind=="personal"&&owner==character)||(kind=="corporation"&&owner==profile.corporation_id as i64)||(kind=="alliance"&&Some(owner)==alliance)) {return Err(Error::Integrity("invalid owned chat catalog".into()));}
                    let mut acl=Vec::new();
                    let mut query=tx.prepare_cached(CHANNEL_ACL)?;
                    let mut entries=query.query([channel])?;
                    while let Some(entry)=entries.next()? {
                        if acl.len()==MAX_ACL {return Err(Error::Integrity("chat ACL limit exceeded".into()));}
                        let accessor:Option<i64>=entry.get(0)?; let mode:i32=entry.get(1)?; let until:Option<i64>=entry.get(2)?;
                        let original_mode:i32=entry.get(3)?; let reason:String=entry.get(4)?; let admin:String=entry.get(5)?;
                        if accessor.is_some_and(|n|n<=0)||until.is_some_and(|n|n<0)||![-2,-1,1,2,3,7,15].contains(&mode)||![-2,-1,1,2,3,7,15].contains(&original_mode)||reason.len()>4096||admin.len()>1024 {return Err(Error::Integrity("invalid chat ACL".into()));}
                        acl.push(ChatAcl{accessor:accessor.map(|n|n as u64),mode,until_filetime:until.map(|n|n as u64),original_mode,reason,admin});
                    }
                    if acl.is_empty(){return Err(Error::IncompleteCharacterProfile);}
                    channels.push(ChatChannel{id:channel as u64,owner_id:owner as u64,display_name:name,personal:kind=="personal",mailing_list:true,temporary:false,motd:String::new(),name_key:None,known:true,subscribed:subscribed==1,acl});
                }
            }
            if !channels.iter().any(|c|c.id==character as u64&&c.personal) || !channels.iter().any(|c|c.id==profile.corporation_id&&!c.personal){return Err(Error::IncompleteCharacterProfile);}
            {
                let mut statement=tx.prepare_cached("SELECT c.channel_id,c.owner_id,c.display_name,c.name_key,c.motd,s.subscribed FROM chat_named_channels c LEFT JOIN chat_named_subscriptions s ON s.channel_id=c.channel_id AND s.character_id=?1 ORDER BY c.channel_id LIMIT 193")?;
                let mut rows=statement.query([character])?;
                let mut named_count=0usize;
                while let Some(row)=rows.next()? {
                    named_count+=1;
                    if named_count>MAX_NAMED_CHANNELS {return Err(Error::Integrity("named chat catalog limit exceeded".into()));}
                    let channel:i64=row.get(0)?;let owner:i64=row.get(1)?;let name:String=row.get(2)?;let key:Vec<u8>=row.get(3)?;let motd:String=row.get(4)?;let subscribed:Option<i64>=row.get(5)?;
                    if !NAMED_CHANNELS.contains(&channel)||owner<=0||name.is_empty()||name.len()>512||key.is_empty()||key.len()>256||motd.len()>16000||motd.chars().count()>4000||motd.contains('\0')||subscribed.is_some_and(|n|!(0..=1).contains(&n)) {return Err(Error::Integrity("invalid named chat catalog".into()));}
                    let mut acl=Vec::new();let mut query=tx.prepare_cached("SELECT accessor,mode,until_filetime,original_mode,reason,admin FROM chat_named_acl WHERE channel_id=?1 ORDER BY accessor IS NULL,accessor LIMIT 65")?;
                    let mut entries=query.query([channel])?;
                    while let Some(entry)=entries.next()? {
                        if acl.len()==MAX_ACL {return Err(Error::Integrity("chat ACL limit exceeded".into()));}
                        let accessor:Option<i64>=entry.get(0)?;let mode:i32=entry.get(1)?;let until:Option<i64>=entry.get(2)?;let original_mode:i32=entry.get(3)?;let reason:String=entry.get(4)?;let admin:String=entry.get(5)?;
                        if accessor.is_some_and(|n|n<=0)||until.is_some_and(|n|n<0)||![-2,-1,1,2,3,7,15].contains(&mode)||![-2,-1,1,2,3,7,15].contains(&original_mode)||reason.len()>4096||admin.len()>1024{return Err(Error::Integrity("invalid named chat ACL".into()));}
                        acl.push(ChatAcl{accessor:accessor.map(|n|n as u64),mode,until_filetime:until.map(|n|n as u64),original_mode,reason,admin});
                    }
                    if !acl.iter().any(|a|a.accessor==Some(owner as u64) && a.mode==15) {return Err(Error::IncompleteCharacterProfile);}
                    channels.push(ChatChannel{id:channel as u64,owner_id:owner as u64,display_name:name,personal:false,mailing_list:false,temporary:false,motd,name_key:Some(key),known:subscribed.is_some(),subscribed:subscribed==Some(1),acl});
                }
            }
            let mut scoped_motds=BTreeMap::new();
            let mut scopes=vec![("global",0),("corpid",profile.corporation_id),("solarsystemid2",profile.solar_system_id),("constellationid",profile.constellation_id),("regionid",profile.region_id)];
            scopes.extend(membership.affiliation.alliance_id.map(|n|("allianceid",n)));
            scopes.extend(membership.affiliation.war_faction_id.map(|n|("warfactionid",n)));
            for (scope, scope_id) in scopes {
                let key=if scope_id==0 {0} else {id(scope_id)?};
                let motd:Option<String>=tx.prepare_cached("SELECT motd FROM chat_scoped_motds WHERE scope=?1 AND scope_id=?2")?.query_row(params![scope,key],|r|r.get(0)).optional()?;
                if let Some(value)=motd {if value.len()>16000 || value.chars().count()>4000 || value.contains('\0') {return Err(Error::Integrity("invalid channel MOTD".into()));} scoped_motds.insert((scope.to_owned(),scope_id),value);}
            }
            Ok(ChatSnapshot{profile,channels,corporation_roles:membership.roles.roles,alliance_id:membership.affiliation.alliance_id,war_faction_id:membership.affiliation.war_faction_id,scoped_motds})
}
const CHANNEL_ACL: &str = "SELECT accessor,mode,until_filetime,original_mode,reason,admin FROM (SELECT accessor,mode,until_filetime,original_mode,reason,admin,0 AS public FROM chat_acl WHERE channel_id=?1 AND accessor IS NOT NULL UNION ALL SELECT accessor,mode,until_filetime,original_mode,reason,admin,1 FROM chat_acl WHERE channel_id=?1 AND accessor IS NULL) ORDER BY public,accessor LIMIT 65";
impl Storage {
    /// An account's contact cost starts at the client's default, no charge, the first
    /// time one of its pilots is selected; the player may change it after.
    pub fn initialize_chat_contact_cost(&self, account_id: u64) -> Result<bool> {
        let account = id(account_id)?;
        // Written once, the first time; every later selection only finds it there
        // (or the account unknown), which a reader can tell without the writer.
        let settled: bool = self.read(move |conn| {
            Ok(conn.prepare_cached("SELECT NOT EXISTS(SELECT 1 FROM account_profiles WHERE account_id=?1) OR EXISTS(SELECT 1 FROM chat_cspa_preferences WHERE account_id=?1)")?
                .query_row([account], |r| r.get(0))?)
        })?;
        if settled {
            return Ok(false);
        }
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let known:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM account_profiles WHERE account_id=?1)")?.query_row([account],|r|r.get(0))?;
            if !known {tx.commit()?;return Ok(false);}
            let changed=tx.prepare_cached("INSERT INTO chat_cspa_preferences(account_id,contact_cost,revision,origin) VALUES(?1,0,1,'account-default-v1') ON CONFLICT(account_id) DO NOTHING")?.execute([account])?;
            tx.commit()?;Ok(changed==1)
        })
    }
    pub fn chat_contact_cost(&self, account_id: u64) -> Result<ChatContactCost> {
        let account = id(account_id)?;
        self.read(move |conn| {
            let row:Option<(Option<i64>,i64,String)>=conn.prepare_cached("SELECT contact_cost,revision,origin FROM chat_cspa_preferences WHERE account_id=?1")?.query_row([account],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            let (cost,revision,origin)=row.ok_or(Error::IncompleteCharacterProfile)?;
            if cost.is_some_and(|n|!(0..=1_000_000).contains(&n)) || revision<=0 || origin!="account-default-v1" {return Err(Error::Integrity("invalid chat contact policy".into()));}
            Ok(ChatContactCost{cost:cost.map(|n|n as u64),revision:revision as u64})
        })
    }
    pub fn set_chat_contact_cost(&self, account_id: u64, cost: Option<u64>) -> Result<()> {
        if cost.is_some_and(|n| n > 1_000_000) {
            return Err(Error::Invalid("invalid chat contact cost"));
        }
        let account = id(account_id)?;
        let cost = cost.map(super::sqlite_integer).transpose()?;
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed=tx.prepare_cached("UPDATE chat_cspa_preferences SET contact_cost=?2,revision=revision+1 WHERE account_id=?1 AND revision<9223372036854775807")?.execute(params![account,cost])?;
            if changed!=1 {return Err(Error::IncompleteCharacterProfile);}
            tx.commit()?;Ok(())
        })
    }
    /// Read the recipient's real persisted contact cost. Unknown origins or accounts
    /// without a preference remain unavailable.
    pub fn chat_invite_policy(
        &self,
        sender_account: u64,
        sender_character: u64,
        expected_context: u64,
        recipient_character: u64,
    ) -> Result<ChatInvitePolicy> {
        let sender = id(sender_account)?;
        let character = id(sender_character)?;
        let context = id(expected_context)?;
        let recipient = id(recipient_character)?;
        self.read(move |conn| {
            let tx=conn.transaction()?;
            let profile=characters::snapshot_in_transaction(&tx,sender,character)?;
            if profile.context_revision!=context as u64 || profile.delete_prepare_time.is_some_and(|n|n>0) {
                return Err(Error::Conflict("selected chat context changed"));
            }
            let row:Option<(Option<i64>,i64,String)>=tx.prepare_cached("SELECT p.contact_cost,p.revision,p.origin FROM characters c JOIN chat_cspa_preferences p ON p.account_id=c.account_id WHERE c.id=?1 AND coalesce(c.delete_prepare_time,0)=0")?.query_row(params![recipient],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
            let (cost,revision,origin)=row.ok_or(Error::IncompleteCharacterProfile)?;
            if cost.is_some_and(|n|!(0..=1_000_000).contains(&n)) || revision<=0 || origin!="account-default-v1" {return Err(Error::Integrity("invalid chat contact policy".into()));}
            let access=super::contact_bookmarks::contact_access(&tx,recipient,character)?;
            tx.commit()?;
            Ok(ChatInvitePolicy{access,cost:cost.map(|n|n as u64),revision:revision as u64})
        })
    }
    /// Forget only this character's remembered named-channel entry. The
    /// channel itself and other users' subscriptions remain authoritative.
    pub fn forget_named_chat_channel(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context: u64,
        channel_id: u64,
    ) -> Result<()> {
        let (account, character, context, channel) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context)?,
            id(channel_id)?,
        );
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != context as u64
                || profile.delete_prepare_time.is_some_and(|n| n > 0)
            {
                return Err(Error::Conflict("selected chat context changed"));
            }
            let owner: Option<i64> = tx
                .prepare_cached("SELECT owner_id FROM chat_named_channels WHERE channel_id=?1")?.query_row([channel],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(owner) = owner else {
                return Err(Error::NotFound);
            };
            if owner == character {
                return Err(Error::Conflict("creator cannot forget own channel"));
            }
            tx.prepare_cached("DELETE FROM chat_named_subscriptions WHERE character_id=?1 AND channel_id=?2")?.execute(params![character, channel],
            )?;
            tx.commit()?;
            Ok(())
        })
    }
    pub fn known_chat_accessor(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context: u64,
        accessor: u64,
    ) -> Result<bool> {
        let (account, character, context, accessor) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context)?,
            id(accessor)?,
        );
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != context as u64
                || profile.delete_prepare_time.is_some_and(|n| n > 0)
            {
                return Err(Error::Conflict("selected chat context changed"));
            }
            let known = known_named_accessor(&tx, &profile, accessor)?;
            tx.commit()?;
            Ok(known)
        })
    }
    /// ACL compare-and-swap keeps the prepared event and stored rule identical.
    pub fn change_named_chat_acl(&self, change: NamedChatAclChange) -> Result<()> {
        let (account, character, context, channel) = (
            id(change.account_id)?,
            id(change.character_id)?,
            id(change.expected_context)?,
            id(change.channel_id)?,
        );
        let accessor = change.accessor.map(id).transpose()?;
        if let Some(entry) = &change.replacement
            && (entry.accessor != change.accessor
                || ![-2, 1, 2, 3, 7].contains(&entry.mode)
                || ![-2, -1, 1, 2, 3, 7, 15].contains(&entry.original_mode)
                || entry.reason.encode_utf16().count() > 255
                || entry.reason.contains('\0')
                || entry.admin.len() > 1024
                || entry.until_filetime == Some(0))
        {
            return Err(Error::Invalid("invalid named chat ACL"));
        }
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=context as u64 || profile.delete_prepare_time.is_some_and(|n|n>0) {return Err(Error::Conflict("selected chat context changed"));}
            let owner=named_operator(&tx,&profile,channel,change.administrator)?;
            if accessor==Some(owner) {return Err(Error::Conflict("cannot change creator ACL"));}
            if let Some(accessor)=accessor && !known_named_accessor(&tx,&profile,accessor)? {return Err(Error::NotFound);}
            let current:Option<ChatAcl>=tx.prepare_cached("SELECT accessor,mode,until_filetime,original_mode,reason,admin FROM chat_named_acl WHERE channel_id=?1 AND accessor IS ?2")?.query_row(params![channel,accessor],|r|{
                let accessor:Option<i64>=r.get(0)?;let until:Option<i64>=r.get(2)?;
                Ok(ChatAcl{accessor:accessor.map(|n|n as u64),mode:r.get(1)?,until_filetime:until.map(|n|n as u64),original_mode:r.get(3)?,reason:r.get(4)?,admin:r.get(5)?})
            }).optional()?;
            if current!=change.expected {return Err(Error::Conflict("named chat ACL changed"));}
            if !change.administrator && owner!=character && (current.as_ref().is_some_and(|a|a.mode>=7) || change.replacement.as_ref().is_some_and(|a|a.mode>=7)) {return Err(Error::Conflict("only creator can change operator ACL"));}
            if current.is_some() {tx.prepare_cached("DELETE FROM chat_named_acl WHERE channel_id=?1 AND accessor IS ?2")?.execute(params![channel,accessor])?;}
            if let Some(entry)=change.replacement {
                let count:i64=tx.prepare_cached("SELECT count(*) FROM chat_named_acl WHERE channel_id=?1")?.query_row([channel],|r|r.get(0))?;
                if count<0 || count as usize>=MAX_ACL {return Err(Error::Conflict("named chat ACL full"));}
                tx.prepare_cached("INSERT INTO chat_named_acl VALUES(?1,?2,?3,?4,?5,?6,?7)")?.execute(params![channel,accessor,entry.mode,entry.until_filetime.map(id).transpose()?,entry.original_mode,entry.reason,entry.admin])?;
            }
            tx.commit()?;Ok(())
        })
    }
    /// Name and MOTD are one atomic metadata transition, with both old values
    /// checked to reject stale prepared publications.
    pub fn patch_named_chat_channel(&self, patch: NamedChatPatch) -> Result<()> {
        if let Some((name, key)) = &patch.name
            && (name.is_empty()
                || name.len() > 512
                || name.chars().count() > 128
                || name.contains('\0')
                || key.is_empty()
                || key.len() > 256
                || !key.len().is_multiple_of(2))
        {
            return Err(Error::Invalid("invalid named chat identity"));
        }
        if let Some(motd) = &patch.motd
            && (motd.len() > 16000 || motd.chars().count() > 4000 || motd.contains('\0'))
        {
            return Err(Error::Invalid("invalid channel MOTD"));
        }
        let (account, character, context, channel) = (
            id(patch.account_id)?,
            id(patch.character_id)?,
            id(patch.expected_context)?,
            id(patch.channel_id)?,
        );
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=context as u64 || profile.delete_prepare_time.is_some_and(|n|n>0) {return Err(Error::Conflict("selected chat context changed"));}
            named_operator(&tx,&profile,channel,patch.administrator)?;
            let (old_name,old_motd):(String,String)=tx.prepare_cached("SELECT display_name,motd FROM chat_named_channels WHERE channel_id=?1")?.query_row([channel],|r|Ok((r.get(0)?,r.get(1)?)))?;
            if old_name!=patch.expected_name || old_motd!=patch.expected_motd {return Err(Error::Conflict("named chat metadata changed"));}
            if let Some((name,key))=patch.name {tx.prepare_cached("UPDATE chat_named_channels SET display_name=?2,name_key=?3 WHERE channel_id=?1")?.execute(params![channel,name,key])?;}
            if let Some(motd)=patch.motd {tx.prepare_cached("UPDATE chat_named_channels SET motd=?2 WHERE channel_id=?1")?.execute(params![channel,motd])?;}
            tx.commit()?;Ok(())
        })
    }

    /// Destroy a named channel and all its persisted subscriptions and ACLs.
    /// The caller reserves notifications before entering this transaction.
    pub fn destroy_named_chat_channel(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context: u64,
        channel_id: u64,
        expected_owner: u64,
        administrator: bool,
    ) -> Result<()> {
        let (account, character, context, channel, owner) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context)?,
            id(channel_id)?,
            id(expected_owner)?,
        );
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != context as u64
                || profile.delete_prepare_time.is_some_and(|n| n > 0)
            {
                return Err(Error::Conflict("selected chat context changed"));
            }
            if !administrator && owner != character {
                return Err(Error::Conflict("named chat creator permission denied"));
            }
            let actual: Option<i64> = tx
                .prepare_cached("SELECT owner_id FROM chat_named_channels WHERE channel_id=?1")?.query_row([channel],
                    |r| r.get(0),
                )
                .optional()?;
            if actual != Some(owner) {
                return Err(Error::Conflict("named chat owner changed"));
            }
            tx.prepare_cached("DELETE FROM chat_named_subscriptions WHERE channel_id=?1")?.execute([channel],
            )?;
            tx.prepare_cached("DELETE FROM chat_named_acl WHERE channel_id=?1")?.execute([channel])?;
            if tx.prepare_cached("DELETE FROM chat_named_channels WHERE channel_id=?1 AND owner_id=?2")?.execute(params![channel, owner],
            )? != 1
            {
                return Err(Error::Conflict("named chat disappeared"));
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Read a candidate under the ordered chat authority. Creation performs a
    /// same-transaction sequence comparison; the candidate is not reserved.
    pub fn next_named_chat_channel(&self) -> Result<u64> {
        self.read(|conn| {
            let value: i64 = conn.prepare_cached("SELECT next_id FROM chat_named_sequence WHERE singleton=1")?.query_row([],
                |r| r.get(0),
            )?;
            if !NAMED_CHANNELS.contains(&value) {
                return Err(Error::Conflict("named chat IDs exhausted"));
            }
            Ok(value as u64)
        })
    }

    /// Allocate an ID for a live-only temporary channel. The monotonic ID is
    /// durable even though the channel and its membership are not.
    pub fn allocate_temporary_chat_channel(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context: u64,
        expected_id: u64,
    ) -> Result<()> {
        let (account, character, context, channel) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context)?,
            id(expected_id)?,
        );
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=context as u64 || profile.delete_prepare_time.is_some_and(|n|n>0) {return Err(Error::Conflict("selected chat context changed"));}
            let collision:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM chat_channels WHERE channel_id=?1)")?.query_row([channel],|r|r.get(0))?;
            if collision {return Err(Error::Conflict("temporary chat identity collision"));}
            if tx.prepare_cached("UPDATE chat_named_sequence SET next_id=next_id+1 WHERE singleton=1 AND next_id=?1 AND next_id<=2147483647")?.execute([channel])?!=1 {return Err(Error::Conflict("temporary chat allocation changed"));}
            tx.commit()?;Ok(())
        })
    }

    /// Create a non-temporary named channel and the owner's actual subscription
    /// atomically. The caller must reserve the complete live fanout first.
    pub fn create_named_chat_channel(&self, request: NamedChatCreate) -> Result<()> {
        let NamedChatCreate {
            account_id,
            character_id,
            expected_context,
            expected_id,
            name,
            name_key,
            created,
        } = request;
        if name.is_empty()
            || name.len() > 512
            || name.chars().count() > 128
            || name.contains('\0')
            || name_key.is_empty()
            || name_key.len() > 256
            || !name_key.len().is_multiple_of(2)
            || created == 0
        {
            return Err(Error::Invalid("invalid named chat identity"));
        }
        let (account, character, context, channel, created) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context)?,
            id(expected_id)?,
            id(created)?,
        );
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=context as u64 || profile.delete_prepare_time.is_some_and(|n|n>0) {return Err(Error::Conflict("selected chat context changed"));}
            let count:i64=tx.prepare_cached("SELECT count(*) FROM chat_named_channels")?.query_row([],|r|r.get(0))?;
            if count<0 || count as usize>=MAX_NAMED_CHANNELS {return Err(Error::Conflict("named chat catalog full"));}
            let collision:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM chat_channels WHERE channel_id=?1)")?.query_row([channel],|r|r.get(0))?;
            if collision {return Err(Error::Conflict("named chat identity collision"));}
            if tx.prepare_cached("UPDATE chat_named_sequence SET next_id=next_id+1 WHERE singleton=1 AND next_id=?1 AND next_id<=2147483647")?.execute([channel])?!=1 {return Err(Error::Conflict("named chat allocation changed"));}
            tx.prepare_cached("INSERT INTO chat_named_channels(channel_id,owner_id,display_name,name_key,created_filetime) VALUES(?1,?2,?3,?4,?5)")?.execute(params![channel,character,name,name_key,created])?;
            tx.prepare_cached("INSERT INTO chat_named_acl VALUES(?1,?2,15,NULL,15,'',''),(?1,NULL,3,NULL,3,'','')")?.execute(params![channel,character])?;
            tx.prepare_cached("INSERT INTO chat_named_subscriptions VALUES(?1,?2,1)")?.execute(params![character,channel])?;
            tx.commit()?;Ok(())
        })
    }

    /// A consistent selected-owned read, optionally applying actual bounded
    /// subscription changes in the same transaction. Empty changes perform no
    /// initialization and do not manufacture missing catalog authority.
    pub fn chat_snapshot_docked(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
        changes: Vec<(u64, bool)>,
    ) -> Result<ChatSnapshot> {
        self.chat_snapshot_with_invite(
            account_id,
            character_id,
            expected_context_revision,
            changes,
            None,
        )
    }

    pub fn chat_snapshot_with_invite(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
        changes: Vec<(u64, bool)>,
        grant: Option<NamedChatInviteGrant>,
    ) -> Result<ChatSnapshot> {
        self.chat_snapshot_with_permit(
            account_id,
            character_id,
            expected_context_revision,
            changes,
            grant,
            None,
        )
    }

    pub fn chat_snapshot_with_permit(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
        changes: Vec<(u64, bool)>,
        grant: Option<NamedChatInviteGrant>,
        access: Option<ChatInviteClaim>,
    ) -> Result<ChatSnapshot> {
        if grant.is_some() && access.is_some() {
            return Err(Error::Invalid("duplicate invite claims"));
        }
        let (account, character, revision) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context_revision)?,
        );
        if changes.len() > MAX_CHANNELS {
            return Err(Error::Invalid("too many chat subscription changes"));
        }
        let changes = changes
            .into_iter()
            .map(|(channel, on)| Ok((id(channel)?, on)))
            .collect::<Result<Vec<_>>>()?;
        // Nothing to change (every login's channel join): only reads, so a reader
        // serves it and the writer's queue never sees it. It read on the writer, four
        // times per login: 3.6 of a login's 4.9 writer ms in a 10,000-pilot storm.
        if changes.is_empty() && grant.is_none() && access.is_none() {
            return self.read(move |conn| {
                let tx = conn.transaction()?;
                let snapshot = chat_snapshot_in(&tx, account, character, revision, Vec::new(), None, None)?;
                tx.commit()?;
                Ok(snapshot)
            });
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let snapshot = chat_snapshot_in(&tx, account, character, revision, changes, grant, access)?;
            tx.commit()?;
            Ok(snapshot)
        })
    }

    /// The session's administrator flag is derived from authenticated roles by
    /// the caller. Corporation permission is rechecked from persisted roles in
    /// the same transaction as the write.
    pub fn set_scoped_chat_motd(&self, request: ScopedChatMotd) -> Result<bool> {
        let ScopedChatMotd {
            account_id,
            character_id,
            expected_context_revision,
            scope,
            scope_id,
            motd,
            administrator,
        } = request;
        if motd.len() > 16000 || motd.chars().count() > 4000 || motd.contains('\0') {
            return Err(Error::Invalid("invalid channel MOTD"));
        }
        let (account, character, revision) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context_revision)?,
        );
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            let membership=super::character_services::membership_in_transaction(&tx,character)?;
            if profile.context_revision!=revision as u64 || profile.delete_prepare_time.is_some_and(|v|v>0) {return Err(Error::Conflict("selected chat context changed"));}
            let valid=match scope.as_str() {"global"=>scope_id==0,"corpid"=>scope_id==profile.corporation_id,"solarsystemid2"=>scope_id==profile.solar_system_id,"constellationid"=>scope_id==profile.constellation_id,"regionid"=>scope_id==profile.region_id,_=>false};
            const CORP_ROLE_CHAT_MANAGER:u64=36_028_797_018_963_968;
            if !valid || !(administrator || (scope=="corpid" && membership.roles.roles & CORP_ROLE_CHAT_MANAGER != 0)) {return Err(Error::Conflict("channel MOTD permission denied"));}
            let key=if scope_id==0 {0} else {id(scope_id)?};
            let existing:Option<String>=tx.prepare_cached("SELECT motd FROM chat_scoped_motds WHERE scope=?1 AND scope_id=?2")?.query_row(params![scope,key],|r|r.get(0)).optional()?;
            if existing.as_deref().unwrap_or("")==motd {tx.commit()?;return Ok(false);}
            let changed=tx.prepare_cached("INSERT INTO chat_scoped_motds(scope,scope_id,motd,modified_by,revision) VALUES(?1,?2,?3,?4,1) ON CONFLICT(scope,scope_id) DO UPDATE SET motd=excluded.motd,modified_by=excluded.modified_by,revision=chat_scoped_motds.revision+1 WHERE chat_scoped_motds.revision<9223372036854775807")?.execute(params![scope,key,motd,character])?;
            if changed!=1 {return Err(Error::Integrity("chat MOTD revision exhausted".into()));}
            tx.commit()?;Ok(true)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    #[test]
    fn development_contact_cost_is_explicit_durable_and_never_reset() -> Result<()> {
        use crate::contact_bookmarks::{
            Contact, ContactAccess, ContactBookmarksRequest, ContactMutation,
        };
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("cspa.sqlite");
        let db = fixture(&path)?;
        let dev = db.lookup_or_create_development_account("Cspa Dev".into())?;
        assert!(db.chat_contact_cost(dev.id).is_err());
        assert!(db.initialize_chat_contact_cost(dev.id)?);
        assert_eq!(db.chat_contact_cost(dev.id)?.cost, Some(0));
        let alice = db.create_character_transaction(command(dev.id, "Invite Alice", 81))?;
        let bob = db.create_character_transaction(command(dev.id, "Invite Bob", 82))?;
        db.call(|conn| {
            conn.prepare_cached("INSERT INTO universe_initialization(singleton,policy_version,origin_receipt_sha256,origin_backup_sha256,initialized_filetime) VALUES(1,1,?1,?1,1)")?.execute([vec![1u8;32]])?;
            Ok(())
        })?;
        let a = db.character_state_snapshot(dev.id, alice.character_id)?;
        let b = db.character_state_snapshot(dev.id, bob.character_id)?;
        let recipient = ContactBookmarksRequest {
            account_id: dev.id,
            character_id: bob.character_id,
            expected_context_revision: b.context_revision,
        };
        let decision = || {
            db.chat_invite_policy(
                dev.id,
                alice.character_id,
                a.context_revision,
                bob.character_id,
            )
        };
        let admitted = decision()?;
        assert_eq!(admitted.access, ContactAccess::Unknown);
        assert_eq!(admitted.cost, Some(0));
        db.set_chat_contact_cost(dev.id, Some(37))?;
        assert_eq!(admitted.cost, Some(0));
        assert_eq!(decision()?.cost, Some(37));
        db.mutate_contacts(
            recipient,
            ContactMutation::Add(Contact {
                id: alice.character_id,
                relationship: 5.0,
                watch: false,
                labels: 0,
            }),
            vec![],
            None,
            |_| Ok(Box::new(())),
        )?;
        assert_eq!(decision()?.access, ContactAccess::Contact);
        db.mutate_contacts(
            recipient,
            ContactMutation::Block(vec![alice.character_id]),
            vec![],
            None,
            |_| Ok(Box::new(())),
        )?;
        assert_eq!(decision()?.access, ContactAccess::Blocked);
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let claimed = std::sync::Arc::clone(&called);
        assert!(
            db.chat_snapshot_with_permit(
                dev.id,
                bob.character_id,
                b.context_revision,
                vec![],
                None,
                Some(ChatInviteClaim {
                    target_account: dev.id,
                    target_character: bob.character_id,
                    target_context: b.context_revision,
                    inviter_account: dev.id,
                    inviter_character: alice.character_id,
                    inviter_context: a.context_revision,
                    claim: Box::new(move || {
                        claimed.store(true, std::sync::atomic::Ordering::Release);
                        true
                    }),
                })
            )
            .is_err()
        );
        assert!(!called.load(std::sync::atomic::Ordering::Acquire));
        assert!(
            db.chat_invite_policy(
                dev.id,
                alice.character_id,
                a.context_revision + 1,
                bob.character_id
            )
            .is_err()
        );
        assert!(!db.initialize_chat_contact_cost(dev.id)?);
        assert_eq!(db.chat_contact_cost(dev.id)?.cost, Some(37));
        db.set_chat_contact_cost(dev.id, None)?;
        db.shutdown()?;
        let reopened = Storage::open(&path, 8)?;
        assert_eq!(reopened.chat_contact_cost(dev.id)?.cost, None);
        assert!(!reopened.initialize_chat_contact_cost(1)?);
        assert!(reopened.chat_contact_cost(1).is_err());
        reopened.shutdown()?;
        Ok(())
    }
    #[test]
    fn named_channels_are_durable_owned_and_atomic() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("named-chat.sqlite");
        let db = fixture(&path)?;
        let alice = db.create_character_transaction(command(1, "Chat Alice", 81))?;
        let bob = db.create_character_transaction(command(1, "Chat Bob", 82))?;
        let a = db.character_state_snapshot(1, alice.character_id)?;
        let b = db.character_state_snapshot(1, bob.character_id)?;
        let channel = db.next_named_chat_channel()?;
        db.create_named_chat_channel(NamedChatCreate {
            account_id: 1,
            character_id: alice.character_id,
            expected_context: a.context_revision,
            expected_id: channel,
            name: "Fleet Friends".into(),
            name_key: vec![1, 0, 2, 0],
            created: 123,
        })?;
        let next = db.next_named_chat_channel()?;
        assert!(
            db.create_named_chat_channel(NamedChatCreate {
                account_id: 1,
                character_id: bob.character_id,
                expected_context: b.context_revision,
                expected_id: next,
                name: "Duplicate".into(),
                name_key: vec![1, 0, 2, 0],
                created: 124
            })
            .is_err()
        );
        assert_eq!(db.next_named_chat_channel()?, next);
        let listener = ChatAcl {
            accessor: Some(bob.character_id),
            mode: 1,
            until_filetime: None,
            original_mode: 1,
            reason: "quiet".into(),
            admin: "Chat Alice".into(),
        };
        let acl = |expected, replacement| NamedChatAclChange {
            account_id: 1,
            character_id: alice.character_id,
            expected_context: a.context_revision,
            channel_id: channel,
            accessor: Some(bob.character_id),
            expected,
            replacement,
            administrator: false,
        };
        db.change_named_chat_acl(acl(None, Some(listener.clone())))?;
        assert!(db.change_named_chat_acl(acl(None, None)).is_err());
        let bob_view = db.chat_snapshot_docked(1, bob.character_id, b.context_revision, vec![])?;
        assert!(
            bob_view
                .channels
                .iter()
                .find(|c| c.id == channel)
                .unwrap()
                .acl
                .contains(&listener)
        );
        db.change_named_chat_acl(acl(Some(listener), None))?;
        let before = db.chat_snapshot_docked(1, bob.character_id, b.context_revision, vec![])?;
        let expected_acl = before
            .channels
            .iter()
            .find(|c| c.id == channel)
            .unwrap()
            .acl
            .clone();
        let accepted = ChatAcl {
            accessor: Some(bob.character_id),
            mode: 3,
            until_filetime: None,
            original_mode: 3,
            reason: String::new(),
            admin: a.name.clone(),
        };
        let grant = |expected_acl: Vec<ChatAcl>, claim: bool| NamedChatInviteGrant {
            inviter_account: 1,
            inviter_character: alice.character_id,
            inviter_context: a.context_revision,
            administrator: false,
            channel_id: channel,
            expected_acl,
            replacement: accepted.clone(),
            claim: Box::new(move || claim),
        };
        assert!(
            db.chat_snapshot_with_invite(
                1,
                bob.character_id,
                b.context_revision,
                vec![(channel, true)],
                Some(grant(expected_acl.clone(), false))
            )
            .is_err()
        );
        let rolled_back =
            db.chat_snapshot_docked(1, bob.character_id, b.context_revision, vec![])?;
        let named = rolled_back
            .channels
            .iter()
            .find(|c| c.id == channel)
            .unwrap();
        assert_eq!(named.acl, expected_acl);
        assert!(!named.known);
        assert!(
            db.chat_snapshot_with_invite(
                1,
                bob.character_id,
                b.context_revision,
                vec![(channel, true)],
                Some(grant(vec![], true))
            )
            .is_err()
        );
        let joined = db.chat_snapshot_with_invite(
            1,
            bob.character_id,
            b.context_revision,
            vec![(channel, true)],
            Some(grant(expected_acl, true)),
        )?;
        let named = joined.channels.iter().find(|c| c.id == channel).unwrap();
        assert!(named.subscribed && named.acl.contains(&accepted));
        db.call(|conn| { conn.prepare_cached("INSERT INTO universe_initialization(singleton,policy_version,origin_receipt_sha256,origin_backup_sha256,initialized_filetime) VALUES(1,1,?1,?1,1)")?.execute([vec![1u8;32]])?; Ok(()) })?;
        db.mutate_contacts(
            crate::contact_bookmarks::ContactBookmarksRequest {
                account_id: 1,
                character_id: bob.character_id,
                expected_context_revision: b.context_revision,
            },
            crate::contact_bookmarks::ContactMutation::Block(vec![alice.character_id]),
            vec![],
            None,
            |_| Ok(Box::new(())),
        )?;
        let claim = ChatInviteClaim {
            target_account: 1,
            target_character: bob.character_id,
            target_context: b.context_revision,
            inviter_account: 1,
            inviter_character: alice.character_id,
            inviter_context: a.context_revision,
            claim: Box::new(|| true),
        };
        assert!(
            db.chat_snapshot_with_permit(
                1,
                bob.character_id,
                b.context_revision,
                vec![(channel, false)],
                None,
                Some(claim)
            )
            .is_err()
        );
        let retained = db.chat_snapshot_docked(1, bob.character_id, b.context_revision, vec![])?;
        let named = retained.channels.iter().find(|c| c.id == channel).unwrap();
        assert!(named.subscribed && named.acl.contains(&accepted));
        let patch = |character_id, context, name: &str, motd: &str| NamedChatPatch {
            account_id: 1,
            character_id,
            expected_context: context,
            channel_id: channel,
            expected_name: "Fleet Friends".into(),
            expected_motd: String::new(),
            name: Some((name.into(), vec![3, 0, 4, 0])),
            motd: Some(motd.into()),
            administrator: false,
        };
        assert!(
            db.patch_named_chat_channel(patch(
                bob.character_id,
                b.context_revision,
                "Renamed",
                "Welcome"
            ))
            .is_err()
        );
        db.patch_named_chat_channel(patch(
            alice.character_id,
            a.context_revision,
            "Renamed",
            "Welcome",
        ))?;
        assert!(
            db.patch_named_chat_channel(patch(
                alice.character_id,
                a.context_revision,
                "Stale",
                "Wrong"
            ))
            .is_err()
        );
        db.chat_snapshot_docked(
            1,
            bob.character_id,
            b.context_revision,
            vec![(channel, true)],
        )?;
        let snapshot = db.chat_snapshot_docked(1, bob.character_id, b.context_revision, vec![])?;
        let named = snapshot
            .channels
            .iter()
            .find(|c| c.id == channel)
            .expect("named channel");
        assert!(!named.mailing_list && named.known && named.subscribed);
        assert_eq!((&*named.display_name, &*named.motd), ("Renamed", "Welcome"));
        db.chat_snapshot_docked(
            1,
            bob.character_id,
            b.context_revision,
            vec![(channel, false)],
        )?;
        db.forget_named_chat_channel(1, bob.character_id, b.context_revision, channel)?;
        assert!(
            !db.chat_snapshot_docked(1, bob.character_id, b.context_revision, vec![])?
                .channels
                .iter()
                .find(|c| c.id == channel)
                .unwrap()
                .known
        );
        db.chat_snapshot_docked(
            1,
            bob.character_id,
            b.context_revision,
            vec![(channel, true)],
        )?;
        assert!(
            db.destroy_named_chat_channel(
                1,
                bob.character_id,
                b.context_revision,
                channel,
                alice.character_id,
                false
            )
            .is_err()
        );
        db.shutdown()?;
        let db = Storage::open(&path, 8)?;
        assert!(
            db.chat_snapshot_docked(1, bob.character_id, b.context_revision, vec![])?
                .channels
                .iter()
                .any(|c| c.id == channel && c.subscribed)
        );
        db.destroy_named_chat_channel(
            1,
            alice.character_id,
            a.context_revision,
            channel,
            alice.character_id,
            false,
        )?;
        assert!(
            db.chat_snapshot_docked(1, bob.character_id, b.context_revision, vec![])?
                .channels
                .iter()
                .all(|c| c.id != channel)
        );
        assert_eq!(db.next_named_chat_channel()?, next);
        db.shutdown()?;
        Ok(())
    }
    #[test]
    fn scoped_motd_is_owned_context_checked_and_durable() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("chat-motd.sqlite");
        let db = fixture(&path)?;
        let made = db.create_character_transaction(command(1, "Chat Motd", 71))?;
        let profile = db.character_state_snapshot(1, made.character_id)?;
        let set = |account, scope_id, administrator| {
            db.set_scoped_chat_motd(ScopedChatMotd {
                account_id: account,
                character_id: made.character_id,
                expected_context_revision: profile.context_revision,
                scope: "solarsystemid2".into(),
                scope_id,
                motd: "Pilot notice".into(),
                administrator,
            })
        };
        assert!(set(2, profile.solar_system_id, true).is_err());
        assert!(set(1, profile.solar_system_id, false).is_err());
        assert!(set(1, profile.solar_system_id + 1, true).is_err());
        assert!(set(1, profile.solar_system_id, true)?);
        assert!(!set(1, profile.solar_system_id, true)?);
        db.shutdown()?;
        let reopened = Storage::open(&path, 8)?;
        let snapshot = reopened.chat_snapshot_docked(
            1,
            made.character_id,
            profile.context_revision,
            vec![],
        )?;
        assert_eq!(
            snapshot
                .scoped_motds
                .get(&("solarsystemid2".to_owned(), profile.solar_system_id))
                .map(String::as_str),
            Some("Pilot notice")
        );
        assert!(
            !snapshot
                .scoped_motds
                .contains_key(&("corpid".to_owned(), profile.corporation_id))
        );
        reopened.shutdown()?;
        Ok(())
    }
    #[test]
    fn catalog_subscription_acl_are_owned_durable_and_not_legacy_defaults() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("chat.sqlite");
        let db = fixture(&path)?;
        let created = db.create_character_transaction(command(1, "Chat Pilot", 1))?;
        let initial = db.chat_snapshot_docked(1, created.character_id, 1, vec![])?;
        assert_eq!(initial.channels.len(), 2);
        assert!(
            initial
                .channels
                .iter()
                .all(|c| c.subscribed && c.acl.len() == 2)
        );
        assert!(matches!(
            db.chat_snapshot_docked(2, created.character_id, 1, vec![]),
            Err(Error::NotFound)
        ));
        assert!(
            db.chat_snapshot_docked(1, created.character_id, 2, vec![])
                .is_err()
        );
        assert!(
            db.chat_snapshot_docked(1, created.character_id, 1, vec![(123, false)])
                .is_err()
        );
        db.chat_snapshot_docked(
            1,
            created.character_id,
            1,
            vec![(created.character_id, false)],
        )?;
        db.shutdown()?;
        let db = Storage::open(&path, 8)?;
        let restored = db.chat_snapshot_docked(1, created.character_id, 1, vec![])?;
        assert!(
            !restored
                .channels
                .iter()
                .find(|c| c.personal)
                .unwrap()
                .subscribed
        );
        db.call(move |conn| {
            conn.prepare_cached("DELETE FROM chat_subscriptions WHERE character_id=?1")?.execute([created.character_id as i64],
            )?;
            Ok(())
        })?;
        assert!(matches!(
            db.chat_snapshot_docked(1, created.character_id, 1, vec![]),
            Err(Error::IncompleteCharacterProfile)
        ));
        db.shutdown()?;
        Ok(())
    }
}

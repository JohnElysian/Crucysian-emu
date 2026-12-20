//! Small docked records with no domain of their own: bookmarks, petitions, and each
//! ship's configuration.
use super::{Error, Result, Storage};
use rusqlite::{OptionalExtension, Transaction, params};

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "
      CREATE TABLE owner_bookmark_folders(
        folder_id INTEGER PRIMARY KEY AUTOINCREMENT,
        owner_id INTEGER NOT NULL, creator_id INTEGER NOT NULL,
        folder_name TEXT NOT NULL);
      CREATE INDEX owner_bookmark_folders_owner ON owner_bookmark_folders(owner_id);
      CREATE TABLE owner_bookmarks(
        bookmark_id INTEGER PRIMARY KEY AUTOINCREMENT,
        owner_id INTEGER NOT NULL, creator_id INTEGER NOT NULL,
        item_id INTEGER, type_id INTEGER NOT NULL,
        memo TEXT NOT NULL, note TEXT NOT NULL,
        created_filetime INTEGER NOT NULL,
        x REAL NOT NULL, y REAL NOT NULL, z REAL NOT NULL,
        location_id INTEGER NOT NULL,
        folder_id INTEGER);
      CREATE INDEX owner_bookmarks_owner ON owner_bookmarks(owner_id);
      CREATE TABLE petitions(
        petition_id INTEGER PRIMARY KEY AUTOINCREMENT,
        petitioner_id INTEGER NOT NULL,
        category_id INTEGER NOT NULL,
        subject TEXT NOT NULL, petition TEXT NOT NULL,
        chat_log TEXT, combat_log TEXT,
        create_filetime INTEGER NOT NULL, touch_filetime INTEGER NOT NULL,
        claimed_by INTEGER,
        updated INTEGER NOT NULL DEFAULT 0,
        closed INTEGER NOT NULL DEFAULT 0,
        deleted INTEGER NOT NULL DEFAULT 0,
        response_rating INTEGER, helpfulness_rating INTEGER, attitude_rating INTEGER,
        rating_comment TEXT, rating_filetime INTEGER);
      CREATE INDEX petitions_petitioner ON petitions(petitioner_id);
      CREATE TABLE petition_chat(
        message_id INTEGER PRIMARY KEY AUTOINCREMENT,
        petition_id INTEGER NOT NULL REFERENCES petitions(petition_id),
        sender_id INTEGER,
        text TEXT NOT NULL,
        sent_filetime INTEGER NOT NULL,
        comment INTEGER NOT NULL DEFAULT 0,
        read_filetime INTEGER);
      CREATE INDEX petition_chat_petition ON petition_chat(petition_id);
      CREATE TABLE petition_events(
        event_row INTEGER PRIMARY KEY AUTOINCREMENT,
        petition_id INTEGER NOT NULL REFERENCES petitions(petition_id),
        event_id INTEGER NOT NULL,
        character_id INTEGER NOT NULL,
        event_filetime INTEGER NOT NULL);",
    )?;
    Ok(())
}

/// What a bookmark points at: the client names an item, and the server answers where.
pub struct BookmarkPlace {
    pub item_id: i64,
    pub type_id: i64,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub location_id: i64,
}
pub struct NewBookmark {
    pub owner: i64,
    pub creator: i64,
    pub item: i64,
    /// Where `item` is when it is not one of the map's own bodies.
    pub spot: Option<BookmarkPlace>,
    pub memo: String,
    pub note: String,
    pub folder: Option<i64>,
    pub now: i64,
}
pub struct PetitionDraft {
    pub character: i64,
    pub subject: String,
    pub petition: String,
    pub category: i64,
    pub chat_log: Option<String>,
    pub combat_log: Option<String>,
    pub now: i64,
}
// Which event a petition's history records, in the order `GetEvents` lists them.
pub const PETITION_CREATED: i64 = 1;
pub const PETITION_CLAIMED: i64 = 2;
pub const PETITION_UNCLAIMED: i64 = 3;
pub const PETITION_ESCALATED: i64 = 4;
pub const PETITION_CLOSED: i64 = 5;
pub const PETITION_CANCELLED: i64 = 6;

/// Another member can remove a shared folder after the picker opened.
/// Resolve it in the same transaction that assigns the bookmark.
fn require_folder(tx: &Transaction<'_>, owner: i64, folder: Option<i64>) -> Result<()> {
    let Some(folder) = folder else { return Ok(()) };
    let exists: bool = tx.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM owner_bookmark_folders WHERE folder_id=?1 AND owner_id=?2)",
    )?.query_row(params![folder, owner], |r| r.get(0))?;
    if !exists { return Err(Error::NotFound); }
    Ok(())
}

fn place_of(tx: &Transaction<'_>, item: i64) -> Result<BookmarkPlace> {
    let station: Option<(i64, f64, f64, f64, i64)> = tx
        .prepare_cached("SELECT typeID,x,y,z,solarSystemID FROM static_npcStations WHERE stationID=?1")?.query_row([item],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    if let Some((type_id, x, y, z, location_id)) = station {
        return Ok(BookmarkPlace {
            item_id: item,
            type_id,
            x,
            y,
            z,
            location_id,
        });
    }
    let celestial: Option<(i64, f64, f64, f64, i64)> = tx
        .prepare_cached("SELECT typeID,x,y,z,solarSystemID FROM static_celestials WHERE celestialID=?1")?.query_row([item],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let (type_id, x, y, z, location_id) = celestial.ok_or(Error::NotFound)?;
    Ok(BookmarkPlace {
        item_id: item,
        type_id,
        x,
        y,
        z,
        location_id,
    })
}

impl Storage {
    fn record_edit<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let out = work(&tx)?;
            tx.commit()?;
            Ok(out)
        })
    }
    pub fn add_bookmark(&self, new: NewBookmark) -> Result<(i64, BookmarkPlace)> {
        use super::text_limits::{BOOKMARK_MEMO, BOOKMARK_NOTE};
        super::fits(&new.memo, BOOKMARK_MEMO, "bookmark label too long")?;
        super::fits(&new.note, BOOKMARK_NOTE, "bookmark note too long")?;
        self.record_edit(move |tx| {
            require_folder(tx, new.owner, new.folder)?;
            let place = match new.spot {
                Some(spot) => spot,
                None => place_of(tx, new.item)?,
            };
            tx.prepare_cached("INSERT INTO owner_bookmarks(owner_id,creator_id,item_id,type_id,memo,note,created_filetime,x,y,z,location_id,folder_id) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)")?.execute(params![new.owner, new.creator, place.item_id, place.type_id, new.memo, new.note, new.now, place.x, place.y, place.z, place.location_id, new.folder],
            )?;
            Ok((tx.last_insert_rowid(), place))
        })
    }
    /// Where a bookmark of one of `owners` is.
    pub fn bookmark_place(&self, bookmark: i64, owners: [u64; 2]) -> Result<Option<BookmarkPlace>> {
        self.read(move |conn| {
            Ok(conn.prepare_cached("SELECT item_id,type_id,x,y,z,location_id FROM owner_bookmarks WHERE bookmark_id=?1 AND owner_id IN(?2,?3)")?
                .query_row(params![bookmark, super::id(owners[0])?, super::id(owners[1])?], |r| {
                    Ok(BookmarkPlace { item_id: r.get(0)?, type_id: r.get(1)?, x: r.get(2)?, y: r.get(3)?, z: r.get(4)?, location_id: r.get(5)? })
                })
                .optional()?)
        })
    }
    /// Remove bookmarks of one owner; a non-moderator only removes their own. Answers
    /// the ones that went.
    pub fn delete_bookmarks(
        &self,
        owner: i64,
        ids: Vec<i64>,
        only_creator: Option<i64>,
    ) -> Result<Vec<i64>> {
        self.record_edit(move |tx| {
            let mut gone = Vec::with_capacity(ids.len());
            for bookmark in ids {
                let changed = tx.prepare_cached("DELETE FROM owner_bookmarks WHERE bookmark_id=?1 AND owner_id=?2 AND (?3 IS NULL OR creator_id=?3)")?.execute(params![bookmark, owner, only_creator],
                )?;
                if changed > 0 {
                    gone.push(bookmark);
                }
            }
            Ok(gone)
        })
    }
    pub fn update_bookmark(
        &self,
        bookmark: i64,
        owner: i64,
        memo: String,
        note: String,
        folder: Option<i64>,
    ) -> Result<()> {
        use super::text_limits::{BOOKMARK_MEMO, BOOKMARK_NOTE};
        super::fits(&memo, BOOKMARK_MEMO, "bookmark label too long")?;
        super::fits(&note, BOOKMARK_NOTE, "bookmark note too long")?;
        self.record_edit(move |tx| {
            require_folder(tx, owner, folder)?;
            let changed = tx.prepare_cached("UPDATE owner_bookmarks SET memo=?3,note=?4,folder_id=?5 WHERE bookmark_id=?1 AND owner_id=?2")?.execute(params![bookmark, owner, memo, note, folder],
            )?;
            if changed == 0 {
                return Err(Error::NotFound);
            }
            Ok(())
        })
    }
    pub fn create_bookmark_folder(&self, owner: i64, creator: i64, name: String) -> Result<i64> {
        super::fits(&name, super::text_limits::BOOKMARK_FOLDER, "bookmark folder name too long")?;
        self.record_edit(move |tx| {
            tx.prepare_cached("INSERT INTO owner_bookmark_folders(owner_id,creator_id,folder_name) VALUES(?1,?2,?3)")?.execute(params![owner, creator, name],
            )?;
            Ok(tx.last_insert_rowid())
        })
    }
    pub fn rename_bookmark_folder(&self, owner: i64, folder: i64, name: String) -> Result<bool> {
        super::fits(&name, super::text_limits::BOOKMARK_FOLDER, "bookmark folder name too long")?;
        self.record_edit(move |tx| {
            Ok(tx.prepare_cached("UPDATE owner_bookmark_folders SET folder_name=?3 WHERE folder_id=?1 AND owner_id=?2")?.execute(params![folder, owner, name],
            )? > 0)
        })
    }
    /// Empty a folder of the listed bookmarks and remove it if nothing is left.
    pub fn delete_bookmark_folder(
        &self,
        owner: i64,
        folder: i64,
        listed: Option<Vec<i64>>,
        only_creator: Option<i64>,
    ) -> Result<(bool, Vec<i64>)> {
        self.record_edit(move |tx| {
            let in_folder: Vec<i64> = {
                let mut q = tx.prepare_cached("SELECT bookmark_id FROM owner_bookmarks WHERE owner_id=?1 AND folder_id=?2 AND (?3 IS NULL OR creator_id=?3)")?;
                let rows = q.query_map(params![owner, folder, only_creator], |r| r.get(0))?;
                rows.collect::<std::result::Result<_, _>>()?
            };
            let chosen: Vec<i64> = match listed {
                Some(listed) => in_folder.into_iter().filter(|id| listed.contains(id)).collect(),
                None => in_folder,
            };
            for bookmark in &chosen {
                tx.prepare_cached("DELETE FROM owner_bookmarks WHERE bookmark_id=?1")?.execute([bookmark])?;
            }
            let left: i64 = tx.prepare_cached("SELECT count(*) FROM owner_bookmarks WHERE owner_id=?1 AND folder_id=?2")?.query_row(params![owner, folder],
                |r| r.get(0),
            )?;
            let gone = left == 0
                && tx.prepare_cached("DELETE FROM owner_bookmark_folders WHERE folder_id=?1 AND owner_id=?2")?.execute(params![folder, owner],
                )? > 0;
            Ok((gone, chosen))
        })
    }
    pub fn move_bookmarks_to_folder(
        &self,
        owner: i64,
        folder: Option<i64>,
        ids: Vec<i64>,
    ) -> Result<Vec<i64>> {
        self.record_edit(move |tx| {
            require_folder(tx, owner, folder)?;
            let mut moved = Vec::with_capacity(ids.len());
            for bookmark in ids {
                if tx.prepare_cached("UPDATE owner_bookmarks SET folder_id=?3 WHERE bookmark_id=?1 AND owner_id=?2")?.execute(params![bookmark, owner, folder],
                )? > 0
                {
                    moved.push(bookmark);
                }
            }
            Ok(moved)
        })
    }
    /// Copy bookmarks another owner holds into this owner's folder, answering the new IDs.
    pub fn copy_bookmarks(
        &self,
        owner: i64,
        creator: i64,
        folder: Option<i64>,
        ids: Vec<i64>,
        visible_to: [i64; 2],
        now: i64,
    ) -> Result<Vec<i64>> {
        self.record_edit(move |tx| {
            require_folder(tx, owner, folder)?;
            let mut created = Vec::with_capacity(ids.len());
            for bookmark in ids {
                let changed = tx.prepare_cached("INSERT INTO owner_bookmarks(owner_id,creator_id,item_id,type_id,memo,note,created_filetime,x,y,z,location_id,folder_id)
                     SELECT ?1,?2,item_id,type_id,memo,note,?3,x,y,z,location_id,?4 FROM owner_bookmarks WHERE bookmark_id=?5 AND owner_id IN (?6,?7)")?.execute(params![owner, creator, now, folder, bookmark, visible_to[0], visible_to[1]],
                )?;
                if changed > 0 {
                    created.push(tx.last_insert_rowid());
                }
            }
            Ok(created)
        })
    }
    pub fn create_petition(&self, draft: PetitionDraft) -> Result<i64> {
        use super::text_limits::{PETITION_SUBJECT, PETITION_TEXT};
        super::fits(&draft.subject, PETITION_SUBJECT, "petition subject too long")?;
        super::fits(&draft.petition, PETITION_TEXT, "petition too long")?;
        self.record_edit(move |tx| {
            tx.prepare_cached("INSERT INTO petitions(petitioner_id,category_id,subject,petition,chat_log,combat_log,create_filetime,touch_filetime) VALUES(?1,?2,?3,?4,?5,?6,?7,?7)")?.execute(params![draft.character, draft.category, draft.subject, draft.petition, draft.chat_log, draft.combat_log, draft.now],
            )?;
            let petition = tx.last_insert_rowid();
            tx.prepare_cached("INSERT INTO petition_events(petition_id,event_id,character_id,event_filetime) VALUES(?1,?2,?3,?4)")?.execute(params![petition, PETITION_CREATED, draft.character, draft.now],
            )?;
            Ok(petition)
        })
    }
    /// A line of a petition's conversation. Answers the message and who else to tell.
    pub fn add_petition_message(
        &self,
        petition: i64,
        sender: i64,
        text: String,
        comment: bool,
        now: i64,
    ) -> Result<(i64, i64, Option<i64>)> {
        super::fits(&text, super::text_limits::PETITION_TEXT, "petition message too long")?;
        self.record_edit(move |tx| {
            let (petitioner, claimed, closed): (i64, Option<i64>, i64) = tx
                .prepare_cached("SELECT petitioner_id,claimed_by,closed FROM petitions WHERE petition_id=?1")?.query_row([petition],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .ok_or(Error::NotFound)?;
            if closed != 0 {
                return Err(Error::Refused("PetitionClosed"));
            }
            tx.prepare_cached("INSERT INTO petition_chat(petition_id,sender_id,text,sent_filetime,comment) VALUES(?1,?2,?3,?4,?5)")?.execute(params![petition, sender, text, now, i64::from(comment)],
            )?;
            let message = tx.last_insert_rowid();
            tx.prepare_cached("UPDATE petitions SET touch_filetime=?2,updated=?3 WHERE petition_id=?1")?.execute(params![petition, now, i64::from(sender != petitioner)],
            )?;
            Ok((message, petitioner, claimed))
        })
    }
    pub fn mark_petition_message_read(&self, character: i64, message: i64, now: i64) -> Result<()> {
        self.record_edit(move |tx| {
            tx.prepare_cached("UPDATE petition_chat SET read_filetime=?3 WHERE message_id=?1 AND read_filetime IS NULL
                 AND petition_id IN (SELECT petition_id FROM petitions WHERE petitioner_id=?2)")?.execute(params![message, character, now],
            )?;
            Ok(())
        })
    }
    /// Change a petition's state: answers its petitioner.
    pub fn set_petition_state(
        &self,
        petition: i64,
        actor: i64,
        event: i64,
        owner_only: bool,
        now: i64,
    ) -> Result<i64> {
        self.record_edit(move |tx| {
            let petitioner: i64 = tx
                .prepare_cached("SELECT petitioner_id FROM petitions WHERE petition_id=?1")?.query_row([petition], |r| r.get(0))
                .optional()?
                .ok_or(Error::NotFound)?;
            if owner_only && petitioner != actor {
                return Err(Error::NotFound);
            }
            let sql = match event {
                PETITION_CLAIMED => "UPDATE petitions SET claimed_by=?2,touch_filetime=?3 WHERE petition_id=?1",
                PETITION_UNCLAIMED => "UPDATE petitions SET claimed_by=NULL,touch_filetime=?3,updated=0 WHERE petition_id=?1 AND ?2>0",
                PETITION_CLOSED | PETITION_CANCELLED => "UPDATE petitions SET closed=1,touch_filetime=?3 WHERE petition_id=?1 AND ?2>0",
                PETITION_ESCALATED => "UPDATE petitions SET touch_filetime=?3 WHERE petition_id=?1 AND ?2>0",
                _ => return Err(Error::Invalid("petition event")),
            };
            tx.execute(sql, params![petition, actor, now])?;
            tx.prepare_cached("INSERT INTO petition_events(petition_id,event_id,character_id,event_filetime) VALUES(?1,?2,?3,?4)")?.execute(params![petition, event, actor, now],
            )?;
            Ok(petitioner)
        })
    }
    pub fn delete_petition(&self, petition: i64, character: i64) -> Result<()> {
        self.record_edit(move |tx| {
            let changed = tx.prepare_cached("UPDATE petitions SET deleted=1 WHERE petition_id=?1 AND petitioner_id=?2 AND closed=1")?.execute(params![petition, character],
            )?;
            if changed == 0 {
                return Err(Error::NotFound);
            }
            Ok(())
        })
    }
    pub fn rate_petition(
        &self,
        petition: i64,
        character: i64,
        ratings: [i64; 3],
        comment: String,
        now: i64,
    ) -> Result<()> {
        self.record_edit(move |tx| {
            tx.prepare_cached("UPDATE petitions SET response_rating=?3,helpfulness_rating=?4,attitude_rating=?5,rating_comment=?6,rating_filetime=?7 WHERE petition_id=?1 AND petitioner_id=?2")?.execute(params![petition, character, ratings[0], ratings[1], ratings[2], comment, now],
            )?;
            Ok(())
        })
    }
    /// Swap Concord loyalty points for another corporation's, at the given numerator and
    /// denominator. Answers the Concord balance left and the corporation's new one.
    pub fn exchange_concord_loyalty(
        &self,
        character: i64,
        corporation: i64,
        amount: i64,
        concord: i64,
    ) -> Result<(i64, i64)> {
        self.record_edit(move |tx| {
            let rate: Option<(i64,i64)> = tx.query_row(
                &format!("SELECT numerator,denominator FROM ({}) WHERE corporationID=?1",queries::CONCORD_EXCHANGE_RATES),
                [corporation],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            let Some(rate)=rate else { return Err(Error::Invalid("loyalty exchange destination")); };
            if amount <= 0 || concord!=1_000_125 {
                return Err(Error::Invalid("loyalty exchange amount or destination"));
            }
            let held: i64 = tx
                .prepare_cached("SELECT amount FROM character_loyalty_points WHERE character_id=?1 AND corporation_id=?2")?.query_row(params![character, concord],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            if held < amount {
                return Err(Error::Refused("ConcordLPInsufficient"));
            }
            tx.prepare_cached("UPDATE character_loyalty_points SET amount=amount-?3 WHERE character_id=?1 AND corporation_id=?2")?.execute(params![character, concord, amount],
            )?;
            let bought = amount.checked_mul(rate.0).and_then(|value| value.checked_div(rate.1))
                .ok_or(Error::Invalid("loyalty exchange overflow"))?;
            let previous: i64 = tx.prepare_cached("SELECT amount FROM character_loyalty_points WHERE character_id=?1 AND corporation_id=?2")?.query_row(params![character,corporation], |r| r.get(0)).optional()?.unwrap_or(0);
            previous.checked_add(bought).ok_or(Error::Invalid("loyalty balance overflow"))?;
            tx.prepare_cached("INSERT INTO character_loyalty_points VALUES(?1,?2,?3) ON CONFLICT(character_id,corporation_id) DO UPDATE SET amount=amount+excluded.amount")?.execute(params![character, corporation, bought],
            )?;
            let total: i64 = tx.prepare_cached("SELECT amount FROM character_loyalty_points WHERE character_id=?1 AND corporation_id=?2")?.query_row(params![character, corporation],
                |r| r.get(0),
            )?;
            Ok((held - amount, total))
        })
    }
}

/// One statement per read. Column order matches the server's wire column lists.
pub mod queries {
    // Historical model: empire conversion loses20%; independent LP loses60%.
    // The exact full Crucible rate table remains a documented reconstruction.
    // Pirate corporations, militia issuers and CONCORD are never destinations.
    pub const CONCORD_EXCHANGE_RATES: &str = "SELECT corporationID,CASE WHEN factionID IN(500009,500014,500015,500016,500018) THEN 2 ELSE 4 END AS numerator,5 AS denominator FROM static_cache_2800006 WHERE deleted=0 AND corporationID<>1000125 AND factionID IN(500001,500002,500003,500004,500007,500008,500009,500013,500014,500015,500016,500018) AND corporationID NOT IN(1000179,1000180,1000181,1000182)";
    pub const BOOKMARKS: &str = "SELECT bookmark_id,owner_id,item_id,type_id,memo,created_filetime,x,y,z,location_id,note,folder_id,creator_id FROM owner_bookmarks WHERE owner_id=?1";
    pub const BOOKMARK: &str = "SELECT bookmark_id,owner_id,item_id,type_id,memo,created_filetime,x,y,z,location_id,note,folder_id,creator_id FROM owner_bookmarks WHERE bookmark_id=?1";
    pub const BOOKMARK_FOLDERS: &str = "SELECT folder_id,owner_id,folder_name,creator_id FROM owner_bookmark_folders WHERE owner_id=?1";
    pub const PETITION_COLUMNS_MINE: &str = "SELECT petition_id,petitioner_id,category_id,create_filetime,touch_filetime,subject,petition,claimed_by,updated,closed,deleted,response_rating,helpfulness_rating,attitude_rating,rating_filetime FROM petitions WHERE petitioner_id=?1 AND deleted=0 ORDER BY petition_id DESC";
    pub const PETITIONS_QUEUE: &str = "SELECT petition_id,petitioner_id,category_id,create_filetime,touch_filetime,subject,petition,claimed_by,updated,closed,deleted,response_rating,helpfulness_rating,attitude_rating,rating_filetime FROM petitions WHERE deleted=0 AND closed=0 AND claimed_by IS NULL AND ?1>0 ORDER BY petition_id";
    pub const PETITIONS_CLAIMED: &str = "SELECT petition_id,petitioner_id,category_id,create_filetime,touch_filetime,subject,petition,claimed_by,updated,closed,deleted,response_rating,helpfulness_rating,attitude_rating,rating_filetime FROM petitions WHERE deleted=0 AND closed=0 AND claimed_by=?1 ORDER BY petition_id";
    pub const PETITION_MESSAGES: &str = "SELECT sender_id,text,message_id,sent_filetime,comment FROM petition_chat WHERE petition_id=?1 ORDER BY message_id";
    pub const PETITION_UNREAD: &str = "SELECT c.petition_id,c.text,c.message_id FROM petition_chat c JOIN petitions p ON p.petition_id=c.petition_id WHERE p.petitioner_id=?1 AND c.sender_id<>?1 AND c.comment=0 AND c.read_filetime IS NULL ORDER BY c.message_id";
    pub const PETITION_LOG: &str = "SELECT e.event_filetime,e.character_id,c.name,e.event_id FROM petition_events e LEFT JOIN characters c ON c.id=e.character_id WHERE e.petition_id=?1 ORDER BY e.event_row";
    pub const ACCOUNT_CHARACTERS: &str = "SELECT id,name FROM characters WHERE account_id=?1";
    pub const PRIVATE_INFO: &str = "SELECT character_id,gender_id,race_id,bloodline_id,created_filetime FROM character_profiles WHERE character_id=?1";
    pub const STATION_COUNTS: &str =
        "SELECT solarSystemID,COUNT(*) FROM static_npcStations GROUP BY solarSystemID";
    pub const MAP_OFFICES: &str = "SELECT l.station_id,l.corporation_id FROM station_office_leases l JOIN static_npcStations s ON s.stationID=l.station_id WHERE s.solarSystemID=?1";
    pub const STATIONS_IN_REGION: &str =
        "SELECT n.stationID,n.stationName,n.x,n.y,n.z FROM static_cache_2209987 n
        JOIN static_cache_1400011 s ON s.solarSystemID=n.solarSystemID
        JOIN static_cache_1400010 c ON c.constellationID=s.constellationID WHERE c.regionID=?1";
    pub const SYSTEMS_OF_CONSTELLATION: &str = "SELECT s.solarSystemID,(SELECT COUNT(*) FROM static_npcStations n WHERE n.solarSystemID=s.solarSystemID) FROM static_cache_1400011 s WHERE s.constellationID=?1";
    pub const CONSTELLATIONS_OF_REGION: &str = "SELECT c.constellationID,(SELECT COUNT(*) FROM static_npcStations n JOIN static_cache_1400011 s ON s.solarSystemID=n.solarSystemID WHERE s.constellationID=c.constellationID) FROM static_cache_1400010 c WHERE c.regionID=?1";
    pub const ALL_REGIONS: &str = "SELECT r.regionID,0 FROM static_cache_1400009 r";
    // The public name reader supplies a bounded CTE of requested IDs.
    pub const CORP_TICKER: &str = "SELECT corporationID,tickerName,shape1,shape2,shape3,color1,color2,color3 FROM static_cache_2809992 WHERE corporationID IN (SELECT id FROM wanted)
        UNION ALL SELECT corporation_id,ticker,shape1,shape2,shape3,color1,color2,color3 FROM player_corporations WHERE corporation_id IN (SELECT id FROM wanted)
        ORDER BY 1";
    pub const ALLIANCE_SHORT: &str =
        "SELECT alliance_id,short_name FROM alliance_profiles WHERE alliance_id IN (SELECT id FROM wanted) ORDER BY alliance_id";
    pub const MEMBERS_OF_CORPORATION: &str =
        "SELECT character_id FROM current_corporation_memberships WHERE corporation_id=?1";
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_moves::tests::Pilot;

    #[test]
    fn every_bookmark_write_requires_a_current_folder_of_the_destination_owner() -> Result<()> {
        let p = Pilot::new()?;
        let me = p.character as i64;
        let db = &p.db;
        let folder = db.create_bookmark_folder(me, me, "目的地".into())?;
        let other = db.create_bookmark_folder(1_000_044, me, "共用".into())?;
        let add = |folder| db.add_bookmark(NewBookmark {
            owner: me, creator: me, item: 7,
            spot: Some(BookmarkPlace { item_id: 7, type_id: 5, x: 1.0e9, y: -2.5, z: 3.0e11, location_id: 7 }),
            memo: "帰還".into(), note: String::new(), folder, now: 100,
        });
        let (mark, _) = add(Some(folder))?;
        assert_eq!(db.move_bookmarks_to_folder(me, None, vec![mark])?, [mark]);
        assert_eq!(db.delete_bookmark_folder(me, folder, None, None)?, (true, vec![]));
        for missing in [Some(folder), Some(other)] {
            assert!(matches!(add(missing), Err(Error::NotFound)));
            assert!(matches!(db.update_bookmark(mark, me, "変更".into(), String::new(), missing), Err(Error::NotFound)));
            assert!(matches!(db.copy_bookmarks(me, me, missing, vec![mark], [me, 1_000_044], 101), Err(Error::NotFound)));
            assert!(matches!(db.move_bookmarks_to_folder(me, missing, vec![mark]), Err(Error::NotFound)));
        }
        let marks = db.read_rows(queries::BOOKMARKS, vec![me.into()])?;
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0][4], rusqlite::types::Value::Text("帰還".into()));
        assert_eq!(marks[0][11], rusqlite::types::Value::Null);
        Ok(())
    }

    #[test]
    fn a_bookmark_leads_its_owner_back_to_the_spot_and_nobody_else() -> Result<()> {
        let p = Pilot::new()?;
        let me = p.character as i64;
        let spot = || BookmarkPlace { item_id: 7, type_id: 5, x: 1.0e9, y: -2.5, z: 3.0e11, location_id: 7 };
        let mark = |owner: i64| {
            p.db.add_bookmark(NewBookmark {
                owner, creator: me, item: 7, spot: Some(spot()), memo: "Safe".into(), note: String::new(), folder: None, now: 100,
            })
        };
        let (mine, _) = mark(me)?;
        let (shared, _) = mark(1_000_044)?;
        let place = |bookmark, owners| Ok::<_, crate::Error>(p.db.bookmark_place(bookmark, owners)?.map(|place| (place.x, place.y, place.z, place.item_id, place.location_id)));
        let there = Some((1.0e9, -2.5, 3.0e11, 7, 7));
        assert_eq!((place(mine, [p.character, 1_000_044])?, place(shared, [p.character, 1_000_044])?), (there, there));
        assert_eq!((place(mine, [99, 98])?, place(shared, [p.character, 98])?), (None, None));
        Ok(())
    }
}

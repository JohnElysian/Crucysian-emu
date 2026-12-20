//! The pilot's capsule. Leave Ship is "bring out the capsule": the client then
//! boards it through the same `ActivateShip` every other ship uses (00090:298-300).
//!
//! While the pilot sits in it the capsule stands in the station hangar (flag 4).
//! The client's station view only learns its active ship by finding it in the
//! hangar list, which lists flag 4 alone (00299:980-988, 00504:23-31); its capsule
//! branch then shows an empty hangar and records the capsule as active
//! (00628:244-247). A capsule hidden from that list left the old hull showing and
//! made boarding that hull again do nothing (TryActivateShip returns when the ship
//! is still "active", 00090:265; 10 Nov 2026). Once the pilot boards another ship
//! the capsule is put away again, with no flag (00109:1147), so the hangar never
//! lists it.
use super::{Error, Result, Storage, characters, id, inventory::InventoryItem};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

/// Target `deftypeCapsule`.
pub const CAPSULE_TYPE: u64 = 670;
pub const HANGAR_FLAG: u32 = 4;
pub(crate) const NO_FLAG: u32 = 0;

/// Called only as part of a capsule docking transaction. The pilot stays in
/// the capsule. The new ship is a normal hangar item and must be boarded.
pub(super) fn replace_rookie_ship(
    tx: &rusqlite::Transaction<'_>,
    character: i64,
    capsule: i64,
    station: i64,
    now: i64,
) -> Result<()> {
    // The immutable creation profile identifies this pilot's own racial ship.
    // A packaged or untrained hull still counts. Other pilots' ships, ships in
    // other stations and unrelated hangar items do not.
    let starter: Option<i64> = tx.prepare_cached(
        "SELECT p.ship_type_id FROM character_profiles p
         JOIN static_cache_600004 t ON t.typeID=p.ship_type_id AND t.groupID=237
         JOIN static_cache_600002 g ON g.groupID=t.groupID AND g.categoryID=6
         WHERE p.character_id=?1
           AND EXISTS(SELECT 1 FROM static_npcStations WHERE stationID=?2 AND isConquerable=0)
           AND NOT EXISTS(SELECT 1 FROM items WHERE location_id=?3)
           AND NOT EXISTS(
             SELECT 1 FROM items i
             JOIN item_metadata m ON m.item_id=i.id AND m.flag_id=?4
             JOIN static_cache_600004 t ON t.typeID=i.type_id
             JOIN static_cache_600002 g ON g.groupID=t.groupID AND g.categoryID=6
             WHERE i.owner_id=?1 AND i.location_id=?2 AND i.type_id<>?5
               AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones x WHERE x.item_id=i.id)
               AND NOT EXISTS(SELECT 1 FROM item_destructions d WHERE d.item_id=i.id))",
    )?.query_row(params![character, station, capsule, HANGAR_FLAG, CAPSULE_TYPE], |r| r.get(0))
        .optional()?;
    let Some(starter) = starter else { return Ok(()) };
    let Some(modules) = super::fitting::rookie_fit(id_u64(starter)?) else { return Ok(()) };
    let ids = characters::StaticIdCheck::load(tx)?;
    let ship = characters::allocate_skill_item(tx, &ids)?;
    tx.prepare_cached("INSERT INTO items(id,type_id,owner_id,location_id,quantity) VALUES(?1,?2,?3,?4,1)")?
        .execute(params![ship, starter, character, station])?;
    tx.prepare_cached("INSERT INTO item_metadata(item_id,flag_id,encoded_singleton) VALUES(?1,?2,1)")?
        .execute(params![ship, HANGAR_FLAG])?;
    tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([ship])?;
    tx.prepare_cached("INSERT INTO docked_ship_initializations VALUES(?1,?2,1,NULL,1,1,1,0.0,0.0,0,0)")?
        .execute(params![ship, character])?;
    super::fitting::initialize_rookie_fit(tx, &ids, character, ship, modules, now)
}

/// The capsule Leave Ship brought out, as it now stands in the hangar.
pub struct DockedCapsule {
    pub item: InventoryItem,
    /// What changed for the client's inventory.
    pub placement: CapsulePlacement,
}
pub enum CapsulePlacement {
    /// The pilot already sat in it.
    Unchanged,
    /// A new capsule.
    Created,
    /// Brought from another place, where it stood with this flag.
    Moved { location: u64, flag: u32 },
    /// Already in this station, put away with this flag.
    Shown { flag: u32 },
}

/// Where an assembled hull a pilot can sit in may stand.
pub(crate) fn boardable_place(type_id: u64, flag: u32) -> bool {
    flag == HANGAR_FLAG || (flag == NO_FLAG && type_id == CAPSULE_TYPE)
}
/// Where the pilot's active ship may be: a boardable place in its station when
/// docked, or directly in its solar system (no flag) when in space.
pub(crate) fn active_ship_place(profile: &super::CharacterStateSnapshot, type_id: u64, flag: u32) -> bool {
    if profile.is_in_space() {
        flag == u32::from(super::space::FLAG_IN_SPACE)
    } else {
        boardable_place(type_id, flag)
    }
}

impl Storage {
    /// The capsule for this pilot in this station, created or brought here if
    /// needed. A pilot already in a capsule simply gets that capsule back.
    pub fn docked_capsule(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
        station_id: u64,
    ) -> Result<DockedCapsule> {
        let (account, character, station) =
            (id(account_id)?, id(character_id)?, id(station_id)?);
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != expected_context_revision
                || profile.station_id != Some(station_id)
                || profile.delete_prepare_time.is_some_and(|time| time > 0)
            {
                return Err(Error::Conflict("capsule context changed"));
            }
            if profile.ship_type_id == CAPSULE_TYPE {
                let item = capsule_row(&tx, character, profile.ship_item_id as i64, station)?;
                tx.commit()?;
                return Ok(DockedCapsule { item, placement: CapsulePlacement::Unchanged });
            }
            // Prefer one already here. Any other place it stands is one the pilot
            // left without it, and it travels with them.
            let existing: Option<(i64, i64, i64)> = tx
                .prepare_cached("SELECT i.id,i.location_id,m.flag_id FROM items i JOIN item_metadata m ON m.item_id=i.id
                     WHERE i.owner_id=?1 AND i.type_id=?2 AND i.quantity=1 AND m.encoded_singleton=1
                     AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones t WHERE t.item_id=i.id)
                     AND NOT EXISTS(SELECT 1 FROM items child WHERE child.location_id=i.id)
                     ORDER BY i.location_id=?3 DESC,i.id LIMIT 1")?.query_row(params![character, CAPSULE_TYPE as i64, station],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let (capsule, placement) = match existing {
                Some((capsule, location, flag)) => {
                    let flag = u32::try_from(flag).map_err(|_| Error::Integrity("invalid capsule flag".into()))?;
                    if location != station {
                        tx.prepare_cached("UPDATE items SET location_id=?2 WHERE id=?1")?.execute(params![capsule, station],
                        )?;
                        tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,1)")?.execute(params![capsule, HANGAR_FLAG],
                        )?;
                        (capsule, CapsulePlacement::Moved { location: id_u64(location)?, flag })
                    } else if flag != HANGAR_FLAG {
                        tx.prepare_cached("UPDATE item_metadata SET flag_id=?2 WHERE item_id=?1")?.execute(params![capsule, HANGAR_FLAG],
                        )?;
                        (capsule, CapsulePlacement::Shown { flag })
                    } else {
                        (capsule, CapsulePlacement::Unchanged)
                    }
                }
                None => {
                    let check = characters::StaticIdCheck::load(&tx)?;
                    let capsule = characters::allocate_skill_item(&tx, &check)?;
                    tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,1)")?.execute(params![capsule, CAPSULE_TYPE as i64, character, station],
                    )?;
                    tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,1)")?.execute(params![capsule, HANGAR_FLAG],
                    )?;
                    tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([capsule])?;
                    (capsule, CapsulePlacement::Created)
                }
            };
            let known: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM docked_ship_initializations WHERE ship_id=?1)")?.query_row([capsule],
                |row| row.get(0),
            )?;
            if !known {
                tx.prepare_cached("INSERT INTO docked_ship_initializations VALUES(?1,?2,1,NULL,1,1,1,0.0,0.0,0,0)")?.execute(params![capsule, character],
                )?;
            }
            tx.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([character],
            )?;
            let item = capsule_row(&tx, character, capsule, station)?;
            tx.commit()?;
            Ok(DockedCapsule { item, placement })
        })
    }
}
fn id_u64(value: i64) -> Result<u64> {
    u64::try_from(value).map_err(|_| Error::Integrity("invalid capsule place".into()))
}
/// The capsule's row as it stands in the station.
pub(crate) fn capsule_row(
    tx: &rusqlite::Transaction<'_>,
    character: i64,
    capsule: i64,
    station: i64,
) -> Result<InventoryItem> {
    let mut query = tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3")?;
    let mut rows = query.query(params![capsule, character, station])?;
    let row = rows.next()?.ok_or(Error::IncompleteCharacterProfile)?;
    super::inventory::decode_item(row, character as u64, station as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_capsule_follows_its_pilot_into_the_hangar() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&directory.path().join("capsule.sqlite"))?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            crate::character_services::initialize_account(&tx, 1)?;
            tx.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); INSERT INTO static_cache_600004 VALUES(3300,3),(3301,3),(670,29); INSERT INTO static_cache_600002 VALUES(3,16),(29,6);")?;
            tx.commit()?;
            Ok(())
        })?;
        let created =
            db.create_character_transaction(crate::characters::tests::command(1, "Pod", 1))?;
        let character = created.character_id;

        let brought = db.docked_capsule(1, character, 1, 6)?;
        assert!(matches!(brought.placement, CapsulePlacement::Created));
        assert_eq!(brought.item.flag_id, HANGAR_FLAG);
        let capsule = brought.item.item.id;
        let place = |item: u64| -> Result<(i64, i64, i64, i64)> {
            db.call(move |conn| {
                Ok(conn.prepare_cached("SELECT i.type_id,i.location_id,m.flag_id,m.encoded_singleton FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1")?.query_row([item as i64],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?)
            })
        };
        // In the hangar, where the client's station view finds its active ship.
        assert_eq!(place(capsule)?, (670, 6, 4, 1));
        // Asking again finds the same capsule, already out.
        let again = db.docked_capsule(1, character, 1, 6)?;
        assert_eq!(again.item.item.id, capsule);
        assert!(matches!(again.placement, CapsulePlacement::Unchanged));
        assert!(boardable_place(CAPSULE_TYPE, 0));
        assert!(!boardable_place(587, 0));
        assert!(boardable_place(587, 4));

        // A stale selected context changes nothing.
        assert!(matches!(
            db.docked_capsule(1, character, 2, 6),
            Err(Error::Conflict(_))
        ));
        db.shutdown()?;
        Ok(())
    }
}

//! Selected docked item-location identities. Coordinates and type names belong
//! to the retained static catalog; this reads only actual item/name authority.
use super::{CharacterStateSnapshot, Error, Result, Storage, characters, id, inventory};
use rusqlite::types::ValueRef;
use std::collections::BTreeSet;

pub const MAX_LOCATION_LOOKUP: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockedItemLocation {
    pub item: inventory::InventoryItem,
    /// None is explicitly initialized unnamed; a missing row fails the read.
    pub custom_name: Option<String>,
}
pub struct DockedItemLocations {
    pub profile: CharacterStateSnapshot,
    pub items: Vec<DockedItemLocation>,
}
impl Storage {
    /// One owned transaction, scoped to requested assembled items the pilot can
    /// reach. Anything else is absent from the answer, exactly like a missing ID,
    /// so an answer discloses nothing about another pilot's items.
    pub fn docked_item_locations(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
        requested: Vec<u64>,
    ) -> Result<DockedItemLocations> {
        let (account, character, revision) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context_revision)?,
        );
        if requested.len() > MAX_LOCATION_LOOKUP {
            return Err(Error::Invalid("location lookup bounds"));
        }
        let requested = requested
            .into_iter()
            .map(id)
            .collect::<Result<BTreeSet<_>>>()?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != revision as u64
                || profile.delete_prepare_time.is_some_and(|n| n > 0)
            {
                return Err(Error::Conflict("location lookup selected context changed"));
            }
            let mut items = Vec::with_capacity(requested.len());
            {
                let mut statement = tx.prepare_cached(
                    "SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton,
                    i.owner_id,i.location_id,n.item_id,n.custom_name,w.kind
                    FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id
                    LEFT JOIN item_custom_names n ON n.item_id=i.id
                    LEFT JOIN world_ids w ON w.id=i.id WHERE i.id=?1",
                )?;
                for item in requested {
                    let mut rows = statement.query([item])?;
                    let Some(row) = rows.next()? else { continue };
                    let owner: i64 = row.get(5)?;
                    let location: i64 = row.get(6)?;
                    // The hangar, or the hold of the pilot's own ship in that hangar; in
                    // space the ship's own location is the solar system.
                    let reachable = location == profile.ship_location_id as i64
                        || tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE id=?1 AND owner_id=?2 AND location_id=?3)")?.query_row(rusqlite::params![location, character, profile.ship_location_id as i64],
                            |parent| parent.get::<_, bool>(0),
                        )?;
                    if owner != character || !reachable {
                        continue;
                    }
                    let item = inventory::decode_item(row, character as u64, location as u64)?;
                    // Only assembled items carry a location name. The client may
                    // ask about others, such as a hull it last saw assembled.
                    if item.encoded_singleton != 1 || item.item.quantity != 1 {
                        continue;
                    }
                    let name_id: Option<i64> = row.get(7)?;
                    if name_id != Some(item.item.id as i64) {
                        return Err(Error::IncompleteCharacterProfile);
                    }
                    let custom_name = match row.get_ref(8)? {
                        ValueRef::Null => None,
                        ValueRef::Text(bytes) if bytes.len() <= 4096 && !bytes.contains(&0) => {
                            Some(
                                std::str::from_utf8(bytes)
                                    .map_err(|_| {
                                        Error::Integrity("invalid custom item name".into())
                                    })?
                                    .to_owned(),
                            )
                        }
                        _ => return Err(Error::Integrity("invalid custom item name".into())),
                    };
                    if !matches!(row.get_ref(9)?, ValueRef::Text(b"item")) {
                        return Err(Error::Integrity(
                            "location item world identity missing".into(),
                        ));
                    }
                    items.push(DockedItemLocation { item, custom_name });
                }
            }
            tx.commit()?;
            Ok(DockedItemLocations { profile, items })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn selected_owned_item_names_are_known_not_character_facades_or_legacy_defaults() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("locations.sqlite");
        let db = crate::characters::tests::fixture(&path)?;
        let one = db.create_character_transaction(crate::characters::tests::command(
            1,
            "Location One",
            1,
        ))?;
        let two = db.create_character_transaction(crate::characters::tests::command(
            2,
            "Location Two",
            2,
        ))?;
        let unnamed = db.docked_item_locations(
            1,
            one.character_id,
            1,
            vec![one.character_id, one.ship_item_id, one.ship_item_id, 123],
        )?;
        assert_eq!(unnamed.items.len(), 1);
        assert_eq!(unnamed.items[0].item.item.id, one.ship_item_id);
        assert_eq!(unnamed.items[0].custom_name, None);
        // Another pilot's ship looks exactly like an ID that does not exist.
        assert!(
            db.docked_item_locations(1, one.character_id, 1, vec![two.ship_item_id])?
                .items
                .is_empty()
        );
        assert!(
            db.docked_item_locations(2, one.character_id, 1, vec![one.ship_item_id])
                .is_err()
        );
        assert!(
            db.docked_item_locations(1, one.character_id, 2, vec![one.ship_item_id])
                .is_err()
        );
        assert!(
            db.docked_item_locations(1, one.character_id, 1, vec![0])
                .is_err()
        );
        assert!(
            db.docked_item_locations(1, one.character_id, 1, vec![u64::MAX])
                .is_err()
        );
        assert!(
            db.docked_item_locations(1, one.character_id, 1, vec![1; MAX_LOCATION_LOOKUP + 1])
                .is_err()
        );
        let conn = Connection::open(&path)?;
        crate::character_publication::register_unfenced(&conn)?;
        conn.prepare_cached("UPDATE item_custom_names SET custom_name='Actual 🚀 Hull' WHERE item_id=?1")?.execute([one.ship_item_id as i64],
        )?;
        let named = db.docked_item_locations(1, one.character_id, 1, vec![one.ship_item_id])?;
        assert_eq!(
            named.items[0].custom_name.as_deref(),
            Some("Actual 🚀 Hull")
        );
        assert!(named.profile.data_revision > unnamed.profile.data_revision);
        conn.prepare_cached("DELETE FROM item_custom_names WHERE item_id=?1")?.execute([one.ship_item_id as i64],
        )?;
        assert!(matches!(
            db.docked_item_locations(1, one.character_id, 1, vec![one.ship_item_id]),
            Err(Error::IncompleteCharacterProfile)
        ));
        conn.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([one.ship_item_id as i64],
        )?;
        conn.prepare_cached("UPDATE character_runtime SET context_revision=context_revision+1 WHERE character_id=?1")?.execute([one.character_id as i64])?;
        assert!(
            db.docked_item_locations(1, one.character_id, 1, vec![one.ship_item_id])
                .is_err()
        );
        assert!(
            db.docked_item_locations(1, one.character_id, 2, vec![])?
                .items
                .is_empty()
        );
        drop(conn);
        db.shutdown()?;
        Ok(())
    }
}

//! Read-only owned ship manifests for local developer inspection.
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters, id,
    inventory::{self, InventoryItem},
};
use rusqlite::{OptionalExtension, params};

pub struct DeveloperShipManifest {
    pub profile: CharacterStateSnapshot,
    pub ship: InventoryItem,
    pub contents: Vec<InventoryItem>,
}
impl Storage {
    pub fn developer_ship_manifest(
        &self,
        account_id: u64,
        character_id: u64,
        context_revision: u64,
        ship_id: u64,
    ) -> Result<DeveloperShipManifest> {
        let (account, character, revision, ship) = (
            id(account_id)?,
            id(character_id)?,
            id(context_revision)?,
            id(ship_id)?,
        );
        self.read(move |conn| {
            let tx=conn.transaction()?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=revision as u64 || profile.delete_prepare_time.is_some_and(|v|v>0) {return Err(Error::Conflict("developer ship context changed"));}
            let station=id(profile.docked_station()?)?;
            let item=tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3 AND i.quantity=1 AND m.flag_id=4 AND m.encoded_singleton=1")?.query_row(params![ship,character,station],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?,r.get::<_,i64>(4)?))).optional()?.ok_or(Error::NotFound)?;
            let item=InventoryItem { item:super::Item { id:item.0 as u64,type_id:item.1 as u64,owner_id:character as u64,location_id:station as u64,quantity:item.2 as u64 },flag_id:item.3 as u32,encoded_singleton:item.4 as u64 };
            item.wire_quantity()?;
            let (contents, more)=inventory::read_inventory(&tx,account,character,ship,0,4096)?;
            if more {return Err(Error::Conflict("developer ship manifest exceeds bounds"));}
            tx.commit()?;
            Ok(DeveloperShipManifest {profile,ship:item,contents})
        })
    }
}

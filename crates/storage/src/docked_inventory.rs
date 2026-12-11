//! Owned containers read against one current docked authority snapshot.
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters, id,
    inventory::{self, InventoryItem},
};
use rusqlite::{OptionalExtension, params};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockedContainer {
    Hangar,
    Character,
    /// A ship or cargo container the pilot can reach from this station.
    Item(u64),
}
/// A corporation holds far more than one pilot, and its members share the listing.
const MAX_CORPORATE_ITEMS: usize = 200_000;
pub struct DockedInventorySnapshot {
    pub profile: CharacterStateSnapshot,
    /// The listed container's own row, or the active ship for the others.
    pub ship: InventoryItem,
    pub items: Vec<InventoryItem>,
}
impl Storage {
    pub fn selected_inventory_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
        container: DockedContainer,
        max_items: usize,
    ) -> Result<DockedInventorySnapshot> {
        let (account, character, revision) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context_revision)?,
        );
        if max_items == 0 {
            return Err(Error::Invalid("inventory snapshot limit"));
        }
        self.read(move|conn| {
            let tx=conn.transaction()?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=revision as u64 || profile.delete_prepare_time.is_some_and(|n|n>0) {
                return Err(Error::Conflict("selected inventory context changed"));
            }
            let mut owner=character;
            let mut visible=None;
            let anchor=match container {
                DockedContainer::Item(item)=>{
                    let item=id(item)?;
                    if let Some(view)=super::item_moves::office_view(&tx,&profile,item)? {
                        owner=view.corporation;
                        visible=Some(view.flags);
                    } else {
                        owner=super::item_moves::require_reachable(&tx,&profile,item)?;
                    }
                    item
                }
                _=>profile.ship_item_id as i64,
            };
            let ship=tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton,i.location_id FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1")?.query_row([anchor],|row|{
                Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?,row.get::<_,Option<i64>>(3)?,row.get::<_,Option<i64>>(4)?,row.get::<_,i64>(5)?))
            }).optional()?.ok_or(Error::IncompleteCharacterProfile)?;
            let (Some(flag),Some(singleton))=(ship.3,ship.4) else{return Err(Error::IncompleteCharacterProfile);};
            let ship=InventoryItem{item:super::Item{id:ship.0 as u64,type_id:ship.1 as u64,owner_id:owner as u64,location_id:ship.5 as u64,quantity:ship.2 as u64},flag_id:u32::try_from(flag).map_err(|_|Error::Invalid("invalid ship flag"))?,encoded_singleton:u64::try_from(singleton).map_err(|_|Error::Invalid("invalid ship singleton"))?};
            ship.wire_quantity()?;
            if container==DockedContainer::Character {
                let known:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM docked_ship_initializations WHERE character_id=?1 AND ship_id=?2 AND policy_version=1)")?.query_row(params![character,profile.ship_item_id as i64],|r|r.get(0))?;
                if !known{return Err(Error::IncompleteCharacterProfile);}
            }
            let location=match container {DockedContainer::Hangar=>profile.docked_station()?,DockedContainer::Character=>profile.character_id,DockedContainer::Item(item)=>item};
            let (mut items,more)=if owner==character {
                inventory::read_inventory(&tx,account,character,location as i64,0,max_items)?
            } else {
                inventory::read_location(&tx,owner,location as i64,0,MAX_CORPORATE_ITEMS)?
            };
            if more{return Err(Error::Conflict("inventory snapshot exceeds limit"));}
            if let Some(flags)=visible {
                items.retain(|item|flags.contains(&i64::from(item.flag_id)));
            }
            tx.commit()?;
            Ok(DockedInventorySnapshot{profile,ship,items})
        })
    }

}

/// Target `util.IsStation`.
pub const MIN_STATION: i64 = crucysian_domain::ids::STATIONS.start;
pub const MAX_STATION: i64 = crucysian_domain::ids::STATIONS.end;

//! Assembling packaged ships and repackaging assembled items in personal station
//! hangars. Each bounded chunk is one writer turn, and its notification is
//! reserved before commit, so a failed reservation leaves that chunk unchanged.
use super::{Error, Result, Storage, characters, dogma, id, insurance, inventory::InventoryItem, module_repair};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::BTreeSet;

/// Items per writer turn, so large selections cannot stall other players.
pub const PACKAGING_CHUNK_ITEMS: usize = 32;
const HANGAR_FLAG: i64 = 4;
const SHIP_CATEGORY: i64 = 6;
// Target const.repackableCategorys and const.repackableGroups (01750:3600).
const REPACKABLE_CATEGORIES: [i64; 6] = [6, 7, 18, 23, 32, 40];
const REPACKABLE_GROUPS: [i64; 6] = [12, 332, 340, 361, 448, 649];
/// Target cfg.__containergroups__ that hold player items.
const CONTAINER_GROUPS: [i64; 4] = [12, 340, 448, 649];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Assembly {
    Ship,
    Container,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PackagingRejection {
    #[error("only ships can be assembled")]
    NotAShip,
    #[error("only cargo containers can be assembled this way")]
    NotAContainer,
    #[error("only your own ships can be assembled")]
    NotOwnedShip,
    #[error("ships are assembled in a station hangar")]
    ShipNotInHangar,
    #[error("this item type cannot be repackaged")]
    NotRepackable,
    #[error("this item cannot be repackaged from its location")]
    RepackageLocation,
    #[error("damaged items cannot be repackaged")]
    Damaged,
}

#[derive(Clone, Copy, Debug)]
pub struct PackagingRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub station_id: u64,
    pub now_filetime: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RepackageItem {
    pub station_id: u64,
    pub item_id: u64,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackagingReceipt {
    /// Items whose singleton state changed in place, as they now are.
    pub changed: Vec<InventoryItem>,
    /// Assembled hulls split from a packaged stack.
    pub created: Vec<InventoryItem>,
    /// Packaged stacks a hull was split from, with their previous quantity.
    pub reduced: Vec<(InventoryItem, u64)>,
}
pub struct PackagingCommit<P> {
    pub receipt: PackagingReceipt,
    pub publication: P,
}

struct ItemFacts {
    type_id: i64,
    owner: i64,
    location: i64,
    quantity: i64,
    flag: Option<i64>,
    singleton: Option<i64>,
    group: i64,
    category: i64,
}

fn facts(tx: &Transaction<'_>, item: i64) -> Result<ItemFacts> {
    tx.prepare_cached("SELECT i.type_id,i.owner_id,i.location_id,i.quantity,m.flag_id,m.encoded_singleton,t.groupID,g.categoryID FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id JOIN static_cache_600004 t ON t.typeID=i.type_id JOIN static_cache_600002 g ON g.groupID=t.groupID WHERE i.id=?1 AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones x WHERE x.item_id=i.id)")?.query_row([item],|r|Ok(ItemFacts{type_id:r.get(0)?,owner:r.get(1)?,location:r.get(2)?,quantity:r.get(3)?,flag:r.get(4)?,singleton:r.get(5)?,group:r.get(6)?,category:r.get(7)?})).optional()?.ok_or(Error::NotFound)
}

fn validate_request(tx: &Transaction<'_>, request: PackagingRequest) -> Result<()> {
    let profile = characters::snapshot_in_transaction(
        tx,
        id(request.account_id)?,
        id(request.character_id)?,
    )?;
    if profile.context_revision != request.expected_context_revision
        || profile.station_id != Some(request.station_id)
        || profile.delete_prepare_time.is_some_and(|time| time > 0)
    {
        return Err(Error::Conflict("packaging selected context changed"));
    }
    id(request.now_filetime)?;
    Ok(())
}

fn row(
    request: PackagingRequest,
    item_id: u64,
    type_id: i64,
    location_id: u64,
    quantity: u64,
    encoded_singleton: u64,
) -> InventoryItem {
    InventoryItem {
        item: crate::Item {
            id: item_id,
            type_id: type_id as u64,
            owner_id: request.character_id,
            location_id,
            quantity,
        },
        flag_id: HANGAR_FLAG as u32,
        encoded_singleton,
    }
}

fn assemble(
    tx: &Transaction<'_>,
    request: PackagingRequest,
    items: &BTreeSet<u64>,
    assembly: Assembly,
) -> Result<PackagingReceipt> {
    validate_request(tx, request)?;
    let (character, station) = (id(request.character_id)?, id(request.station_id)?);
    let mut receipt = PackagingReceipt::default();
    let mut static_ids = None;
    for &item_id in items {
        let item = id(item_id)?;
        let facts = facts(tx, item)?;
        match assembly {
            Assembly::Ship if facts.category != SHIP_CATEGORY => {
                return Err(PackagingRejection::NotAShip.into());
            }
            Assembly::Container if !CONTAINER_GROUPS.contains(&facts.group) => {
                return Err(PackagingRejection::NotAContainer.into());
            }
            _ => {}
        }
        if facts.owner != character {
            return Err(PackagingRejection::NotOwnedShip.into());
        }
        if facts.location != station || facts.flag != Some(HANGAR_FLAG) {
            return Err(PackagingRejection::ShipNotInHangar.into());
        }
        if facts.singleton != Some(0) {
            return Err(Error::Invalid("ship is already assembled"));
        }
        if facts.quantity == 1 {
            tx.prepare_cached("UPDATE item_metadata SET encoded_singleton=1 WHERE item_id=?1")?.execute([item],
            )?;
            // A single purchased or built hull keeps its stack ID. Character
            // selection needs an explicit name record even if it has no name.
            if assembly == Assembly::Ship {
                tx.prepare_cached(
                    "INSERT INTO item_custom_names(item_id,custom_name)
                     SELECT ?1,NULL WHERE NOT EXISTS(
                        SELECT 1 FROM item_custom_names WHERE item_id=?1)",
                )?
                .execute([item])?;
            }
            receipt.changed.push(row(
                request,
                item_id,
                facts.type_id,
                request.station_id,
                1,
                1,
            ));
            continue;
        }
        // One hull leaves the stack. Reuse the single world-ID allocator.
        if static_ids.is_none() {
            static_ids = Some(characters::StaticIdCheck::load(tx)?);
        }
        let new_id = characters::allocate_skill_item(
            tx,
            static_ids.as_ref().expect("static ID check was loaded"),
        )?;
        tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,1)")?.execute(params![new_id, facts.type_id, character, station],
        )?;
        tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,4,1)")?.execute([new_id])?;
        tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([new_id])?;
        // Changing a quantity invalidates metadata, so restore its known facts.
        tx.prepare_cached("UPDATE items SET quantity=quantity-1 WHERE id=?1")?.execute([item])?;
        tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,4,0)")?.execute([item])?;
        receipt.created.push(row(
            request,
            new_id as u64,
            facts.type_id,
            request.station_id,
            1,
            1,
        ));
        receipt.reduced.push((
            row(
                request,
                item_id,
                facts.type_id,
                request.station_id,
                (facts.quantity - 1) as u64,
                0,
            ),
            facts.quantity as u64,
        ));
    }
    if assembly == Assembly::Ship {
        // A purchased or manufactured stack has no per-hull condition. Only
        // the actual assembled item gets one. Preserve all previous state
        // when reassembling an existing hull, including its charge history.
        for hull in receipt.changed.iter().chain(&receipt.created) {
            let ship = id(hull.item.id)?;
            if dogma::ship_condition_in_transaction(tx, character, ship)?.is_none() {
                tx.prepare_cached(
                    "INSERT INTO docked_ship_initializations
                     VALUES(?1,?2,1,NULL,1,1,1,0.0,0.0,0,0)",
                )?
                .execute(params![ship, character])?;
            }
        }
    }
    bump_revision(tx, character)?;
    Ok(receipt)
}

fn repackage(
    tx: &Transaction<'_>,
    request: PackagingRequest,
    items: &BTreeSet<RepackageItem>,
) -> Result<PackagingReceipt> {
    validate_request(tx, request)?;
    let character = id(request.character_id)?;
    let mut receipt = PackagingReceipt::default();
    for target in items {
        let item = id(target.item_id)?;
        let facts = facts(tx, item)?;
        if !REPACKABLE_CATEGORIES.contains(&facts.category)
            && !REPACKABLE_GROUPS.contains(&facts.group)
        {
            return Err(PackagingRejection::NotRepackable.into());
        }
        if facts.owner != character
            || facts.location != id(target.station_id)?
            || facts.flag != Some(HANGAR_FLAG)
        {
            return Err(PackagingRejection::RepackageLocation.into());
        }
        // An already packaged item is the state this request asked for.
        if facts.singleton == Some(0) {
            continue;
        }
        let occupied: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM character_runtime WHERE active_ship_id=?1) OR EXISTS(SELECT 1 FROM items WHERE location_id=?1)")?.query_row([item],|r|r.get(0))?;
        if occupied {
            return Err(PackagingRejection::RepackageLocation.into());
        }
        if facts.category == SHIP_CATEGORY
            && dogma::ship_condition_in_transaction(tx, character, item)?
                .is_some_and(|condition| condition.hull_damage != 0.0 || condition.armor_damage != 0.0)
        {
            return Err(PackagingRejection::Damaged.into());
        }
        if module_repair::loose_damage(tx, item)? > 0.0 {
            return Err(PackagingRejection::Damaged.into());
        }
        insurance::invalidate_for_item_lifecycle(
            tx,
            target.item_id,
            request.character_id,
            request.now_filetime,
        )?;
        tx.prepare_cached("UPDATE item_metadata SET encoded_singleton=0 WHERE item_id=?1")?.execute([item],
        )?;
        tx.prepare_cached("UPDATE item_custom_names SET custom_name=NULL WHERE item_id=?1 AND custom_name IS NOT NULL")?.execute([item],
        )?;
        receipt.changed.push(row(
            request,
            target.item_id,
            facts.type_id,
            target.station_id,
            facts.quantity as u64,
            0,
        ));
    }
    if !receipt.changed.is_empty() {
        bump_revision(tx, character)?;
    }
    Ok(receipt)
}

fn bump_revision(tx: &Transaction<'_>, character: i64) -> Result<()> {
    tx.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([character],
    )?;
    Ok(())
}

fn bounded<T: Ord>(items: Vec<T>) -> Result<BTreeSet<T>> {
    if items.is_empty() || items.len() > PACKAGING_CHUNK_ITEMS {
        return Err(Error::Invalid("invalid packaging chunk size"));
    }
    Ok(items.into_iter().collect())
}

impl Storage {
    pub fn assemble_personal_ships<P, F>(
        &self,
        request: PackagingRequest,
        items: Vec<u64>,
        prepare: F,
    ) -> Result<PackagingCommit<P>>
    where
        P: Send + 'static,
        F: FnOnce(&PackagingReceipt) -> Result<P> + Send + 'static,
    {
        self.assemble_personal(request, items, Assembly::Ship, prepare)
    }
    pub fn assemble_personal_containers<P, F>(
        &self,
        request: PackagingRequest,
        items: Vec<u64>,
        prepare: F,
    ) -> Result<PackagingCommit<P>>
    where
        P: Send + 'static,
        F: FnOnce(&PackagingReceipt) -> Result<P> + Send + 'static,
    {
        self.assemble_personal(request, items, Assembly::Container, prepare)
    }
    fn assemble_personal<P, F>(
        &self,
        request: PackagingRequest,
        items: Vec<u64>,
        assembly: Assembly,
        prepare: F,
    ) -> Result<PackagingCommit<P>>
    where
        P: Send + 'static,
        F: FnOnce(&PackagingReceipt) -> Result<P> + Send + 'static,
    {
        let items = bounded(items)?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let receipt = assemble(&tx, request, &items, assembly)?;
            let publication = prepare(&receipt)?;
            tx.commit()?;
            Ok(PackagingCommit {
                receipt,
                publication,
            })
        })
    }
    pub fn repackage_personal_items<P, F>(
        &self,
        request: PackagingRequest,
        items: Vec<RepackageItem>,
        prepare: F,
    ) -> Result<PackagingCommit<P>>
    where
        P: Send + 'static,
        F: FnOnce(&PackagingReceipt) -> Result<P> + Send + 'static,
    {
        let items = bounded(items)?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let receipt = repackage(&tx, request, &items)?;
            let publication = prepare(&receipt)?;
            tx.commit()?;
            Ok(PackagingCommit {
                receipt,
                publication,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::development_commands::{CommandKind, DevelopmentCommand, ItemGrant};
    use crucysian_domain::roles::development_game_master;

    fn grant(db: &Storage, character: u64, nonce: u8, quantity: u32, assembled: bool) -> Result<u64> {
        let issued = db
            .execute_development_command(
                DevelopmentCommand {
                    server_nonce: [nonce; 16],
                    account_id: 1,
                    character_id: character,
                    expected_context_revision: 1,
                    actor_roles: development_game_master(),
                    catalog_generation: 1,
                    catalog_manifest_sha256: [0xab; 32],
                    effective_filetime: 10,
                    kind: CommandKind::GrantItems {
                        items: vec![ItemGrant {
                            type_id: 10,
                            quantity,
                            assembled,
                        }],
                    },
                },
                |_| Ok(()),
            )
            .map_err(|_| Error::Invalid("test grant failed"))?;
        Ok(issued.receipt.new_items[0].item.id)
    }

    #[test]
    fn assembly_and_repackaging_keep_one_authority_and_roll_back_atomically() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&directory.path().join("packaging.sqlite"))?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            crate::character_services::initialize_account(&tx, 1)?;
            tx.execute_batch("CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER); CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER); INSERT INTO static_cache_600004 VALUES(10,1),(20,2),(3300,3),(3301,3); INSERT INTO static_cache_600002 VALUES(1,6),(2,8),(3,16);")?;
            tx.commit()?;
            Ok(())
        })?;
        let created =
            db.create_character_transaction(crate::characters::tests::command(1, "Packer", 1))?;
        let character = created.character_id;
        let request = PackagingRequest {
            account_id: 1,
            character_id: character,
            expected_context_revision: 1,
            station_id: 6,
            now_filetime: 100,
        };

        // A failed reservation changes nothing.
        let packaged = grant(&db, character, 1, 1, false)?;
        assert!(matches!(
            db.assemble_personal_ships(request, vec![packaged], |_| Err::<(), _>(
                Error::Conflict("test publication")
            )),
            Err(Error::Conflict("test publication"))
        ));
        let singleton = |item: u64| {
            db.call(move |conn| {
                Ok(conn.prepare_cached("SELECT encoded_singleton FROM item_metadata WHERE item_id=?1")?.query_row([item as i64],
                    |r| r.get::<_, i64>(0),
                )?)
            })
        };
        let condition = |item: u64| {
            db.read(|conn| {
                let tx = conn.transaction()?;
                dogma::ship_condition_in_transaction(&tx, id(character)?, id(item)?)
            })
        };
        let pristine = Some(dogma::RookieShipCondition::pristine());
        assert_eq!(singleton(packaged)?, 0);
        assert_eq!(condition(packaged)?, None);

        // Assemble in place, then a second request is an honest refusal.
        let commit = db.assemble_personal_ships(request, vec![packaged], |_| Ok(()))?;
        assert_eq!(commit.receipt.changed.len(), 1);
        assert_eq!(commit.receipt.changed[0].encoded_singleton, 1);
        assert_eq!(singleton(packaged)?, 1);
        assert_eq!(condition(packaged)?, pristine);
        assert!(matches!(
            db.assemble_personal_ships(request, vec![packaged], |_| Ok(())),
            Err(Error::Invalid(_))
        ));

        // A stack keeps its identity and gives up one new assembled hull.
        let stack = grant(&db, character, 2, 3, false)?;
        let commit = db.assemble_personal_ships(request, vec![stack], |_| Ok(()))?;
        assert_eq!(commit.receipt.created.len(), 1);
        assert_ne!(commit.receipt.created[0].item.id, stack);
        assert_eq!(commit.receipt.reduced[0].0.item.quantity, 2);
        assert_eq!(commit.receipt.reduced[0].1, 3);
        assert_eq!(singleton(stack)?, 0);
        assert_eq!(singleton(commit.receipt.created[0].item.id)?, 1);
        assert_eq!(condition(stack)?, None);
        assert_eq!(condition(commit.receipt.created[0].item.id)?, pristine);

        // Only ships assemble, and only repackable types repackage.
        let charge = db
            .execute_development_command(
                DevelopmentCommand {
                    server_nonce: [3; 16],
                    account_id: 1,
                    character_id: character,
                    expected_context_revision: 1,
                    actor_roles: development_game_master(),
                    catalog_generation: 1,
                    catalog_manifest_sha256: [0xab; 32],
                    effective_filetime: 10,
                    kind: CommandKind::GrantItems {
                        items: vec![ItemGrant {
                            type_id: 20,
                            quantity: 1,
                            assembled: false,
                        }],
                    },
                },
                |_| Ok(()),
            )
            .map_err(|_| Error::Invalid("test grant failed"))?
            .receipt
            .new_items[0]
            .item
            .id;
        assert!(matches!(
            db.assemble_personal_ships(request, vec![charge], |_| Ok(())),
            Err(Error::PackagingRejected(PackagingRejection::NotAShip))
        ));
        let item = |item_id: u64| RepackageItem {
            station_id: 6,
            item_id,
        };
        assert!(matches!(
            db.repackage_personal_items(request, vec![item(charge)], |_| Ok(())),
            Err(Error::PackagingRejected(PackagingRejection::NotRepackable))
        ));

        // The active ship stays assembled; an idle hull repackages and a repeat
        // of that request has nothing left to do.
        assert!(matches!(
            db.repackage_personal_items(request, vec![item(created.ship_item_id)], |_| Ok(())),
            Err(Error::PackagingRejected(
                PackagingRejection::RepackageLocation
            ))
        ));
        let commit = db.repackage_personal_items(request, vec![item(packaged)], |_| Ok(()))?;
        assert_eq!(commit.receipt.changed[0].encoded_singleton, 0);
        assert_eq!(singleton(packaged)?, 0);
        let commit = db.repackage_personal_items(request, vec![item(packaged)], |_| Ok(()))?;
        assert!(commit.receipt.changed.is_empty());
        db.assemble_personal_ships(request, vec![packaged], |_| Ok(()))?;
        assert_eq!(condition(packaged)?, pristine);
        db.shutdown()?;
        Ok(())
    }
}

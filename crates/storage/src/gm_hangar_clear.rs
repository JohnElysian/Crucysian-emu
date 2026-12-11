//! `/shipclear` and `/itemclear`: a game master empties one of their hangars in
//! the station they are docked in. The ship hangar is the hangar's ship-category
//! items; the item hangar is everything else there. Each item goes, with everything
//! inside it, through the general destruction journal (`gm_clear`), a bounded
//! number per writer turn. The boarded ship is never chosen. The capsule put away
//! while the pilot flies another ship has no hangar flag, so it is never chosen
//! either.
use super::{
    Error, Result, Storage, destruction::{self, DestructionKind}, id, inventory::InventoryItem,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

/// Hangar items destroyed per writer turn, each with its contents.
pub const CLEAR_CHUNK_ITEMS: usize = 16;
/// The most items one turn destroys, contents included.
const CLEAR_CHUNK_LIMIT: usize = 2048;
/// Target `const.categoryShip` (01750:166).
const SHIP_CATEGORY: i64 = 6;
/// Target `const.flagHangar`.
const HANGAR_FLAG: i64 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hangar {
    Ships,
    Items,
}

#[derive(Clone, Copy, Debug)]
pub struct HangarClear {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub hangar: Hangar,
    /// Names this clear's journal operations, one per turn.
    pub operation: [u8; 16],
    pub turn: u32,
    pub at_sim: i64,
    pub now_filetime: u64,
}

#[derive(Debug)]
pub struct ClearedTurn {
    pub station_id: u64,
    /// The hangar rows this turn removed, in their terminal custody, for the
    /// client's removal notice.
    pub removed: Vec<InventoryItem>,
    /// Every item this turn destroyed, contents included.
    pub destroyed: usize,
    /// Whether the hangar still holds items of this kind.
    pub more: bool,
}

impl Storage {
    /// Destroy the next hangar items of this kind. `prepare` reserves the removal
    /// notice before the turn commits; it is not called for an empty turn.
    pub fn clear_hangar_turn<P, F>(&self, request: HangarClear, prepare: F) -> Result<(ClearedTurn, Option<P>)>
    where
        P: Send + 'static,
        F: FnOnce(&ClearedTurn) -> Result<P> + Send + 'static,
    {
        if request.at_sim <= 0 || request.now_filetime == 0 {
            return Err(Error::Invalid("invalid hangar clear"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let turn = clear_turn(&tx, &request)?;
            let publication = if turn.removed.is_empty() { None } else { Some(prepare(&turn)?) };
            tx.commit()?;
            Ok((turn, publication))
        })
    }
}

fn clear_turn(tx: &Transaction<'_>, request: &HangarClear) -> Result<ClearedTurn> {
    let account = id(request.account_id)?;
    let character = id(request.character_id)?;
    let runtime: Option<(Option<i64>, i64, i64)> = tx
        .prepare_cached(
            "SELECT r.station_id,r.active_ship_id,r.context_revision FROM character_runtime r
             JOIN characters c ON c.id=r.character_id
             WHERE r.character_id=?1 AND c.account_id=?2 AND r.context_valid=1",
        )?
        .query_row(params![character, account], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((station, boarded, context)) = runtime else {
        return Err(Error::NotFound);
    };
    if context != id(request.expected_context_revision)? {
        return Err(Error::Conflict("hangar clear selection changed"));
    }
    let station = station.ok_or(Error::Invalid("hangar clear needs a docked pilot"))?;
    let ships = request.hangar == Hangar::Ships;
    let mut chosen = tx
        .prepare_cached(
            "SELECT i.id FROM items i JOIN item_metadata m ON m.item_id=i.id
             JOIN static_cache_600004 t ON t.typeID=i.type_id
             JOIN static_cache_600002 g ON g.groupID=t.groupID
             WHERE i.owner_id=?1 AND i.location_id=?2 AND m.flag_id=?3 AND i.id<>?4
               AND (g.categoryID=?5)=?6
             ORDER BY i.id LIMIT ?7",
        )?
        .query_map(
            params![character, station, HANGAR_FLAG, boarded, SHIP_CATEGORY, ships, CLEAR_CHUNK_ITEMS as i64 + 1],
            |r| r.get::<_, i64>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut more = chosen.len() > CLEAR_CHUNK_ITEMS;
    chosen.truncate(CLEAR_CHUNK_ITEMS);

    // Each item's tree, children before containers, and within a container its
    // charges and cargo before the modules whose slots they share (a module's
    // state row goes only from an empty slot).
    let mut order = Vec::new();
    let mut tops = Vec::new();
    let mut tree = tx.prepare_cached(
        "WITH RECURSIVE tree(id,depth) AS (
           SELECT ?1,0 UNION ALL SELECT i.id,t.depth+1 FROM items i JOIN tree t ON i.location_id=t.id)
         SELECT tree.id,EXISTS(SELECT 1 FROM fitted_module_states s WHERE s.module_id=tree.id)
         FROM tree ORDER BY tree.depth DESC, 2, tree.id",
    )?;
    for (index, &top) in chosen.iter().enumerate() {
        let items = tree
            .query_map([top], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, bool>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !order.is_empty() && order.len() + items.len() > CLEAR_CHUNK_LIMIT {
            more |= index < chosen.len();
            break;
        }
        tops.push(top as u64);
        order.extend(items);
    }
    if order.is_empty() {
        return Ok(ClearedTurn { station_id: station as u64, removed: Vec::new(), destroyed: 0, more: false });
    }
    let operation = format!(
        "gm_clear:{}:{}",
        request.operation.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        request.turn
    );
    destruction::open_destruction(
        tx, &operation, DestructionKind::GmClear, Some(request.character_id), None, request.at_sim, order.len(),
    )?;
    for &top in &tops {
        // A hull's weapon groups go before its modules (`fitted_state_banked_delete`).
        tx.prepare_cached("DELETE FROM weapon_bank_members WHERE ship_id=?1")?.execute([id(top)?])?;
        crate::insurance::invalidate_for_item_lifecycle(tx, top, request.character_id, request.now_filetime)?;
    }
    let mut removed = Vec::with_capacity(tops.len());
    for (ordinal, (item, _)) in order.iter().enumerate() {
        let row = destruction::destroy_item(tx, &operation, ordinal, *item)?;
        if tops.contains(item) {
            removed.push(row);
        }
    }
    Ok(ClearedTurn { station_id: station as u64, removed, destroyed: order.len(), more })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_moves::{MoveTarget, tests::Pilot};

    fn clear(pilot: &Pilot, hangar: Hangar, turn: u32) -> Result<ClearedTurn> {
        let request = HangarClear {
            account_id: 1,
            character_id: pilot.character,
            expected_context_revision: 1,
            hangar,
            operation: [7; 16],
            turn,
            at_sim: 100,
            now_filetime: 100,
        };
        Ok(pilot.db.clear_hangar_turn(request, |_| Ok(()))?.0)
    }

    #[test]
    fn each_clear_takes_only_its_hangar_with_contents_and_never_the_boarded_ship() -> Result<()> {
        let pilot = Pilot::new()?;
        let ship = pilot.grant(1, 10, 1, true)?;
        let cargo = pilot.grant(2, 20, 5, false)?;
        pilot.move_to(MoveTarget::Item { item_id: ship, flag: None, capacity: None }, cargo, None)?;
        let module = pilot.grant(3, 30, 1, true)?;

        let ships = clear(&pilot, Hangar::Ships, 0)?;
        assert_eq!(ships.removed.iter().map(|row| row.item.id).collect::<Vec<_>>(), [ship]);
        assert_eq!((ships.destroyed, ships.more), (2, false));
        assert_eq!(pilot.row(ship)?, (10, 1, 147));
        assert_eq!(pilot.row(cargo)?, (10, 5, 147));
        assert_eq!(pilot.row(pilot.ship)?.2, 4);
        assert_eq!(pilot.row(module)?.2, 4);

        let items = clear(&pilot, Hangar::Items, 1)?;
        assert_eq!(items.removed.iter().map(|row| row.item.id).collect::<Vec<_>>(), [module]);
        assert_eq!(pilot.row(module)?, (10, 1, 147));
        assert_eq!(pilot.row(pilot.ship)?.2, 4);
        let empty = clear(&pilot, Hangar::Ships, 2)?;
        assert!(empty.removed.is_empty() && !empty.more);
        Ok(())
    }
}

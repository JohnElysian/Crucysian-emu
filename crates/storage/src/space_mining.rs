//! Persistent belt depletion and the inventory write for a completed mining cycle.
use super::{
    Error, Item, Result, Storage, characters, id, inventory::InventoryItem, item_moves,
    sqlite_integer,
};
use crucysian_domain::{flags, ids};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

/// Schema 41. Only mined rocks occupy rows. A new belt generation supersedes depletion
/// from the previous one. The system owner supplies the layout from the stock belt markers.
pub const SCHEMA: &str = r#"
    CREATE TABLE space_asteroid_depletion (
        asteroid_id INTEGER PRIMARY KEY,
        solar_system_id INTEGER NOT NULL CHECK(solar_system_id > 0),
        generation INTEGER NOT NULL CHECK(generation >= 0),
        mined INTEGER NOT NULL CHECK(mined > 0)
    );
    CREATE INDEX space_asteroid_depletion_system
        ON space_asteroid_depletion(solar_system_id,generation);
"#;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(SCHEMA)?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct MineRequest {
    pub character: u64,
    pub ship: u64,
    pub system: u64,
    pub context: u64,
    pub asteroid: u64,
    pub generation: i64,
    pub ore_type: u32,
    pub initial_units: u64,
    pub yield_volume: f64,
    pub hold_flag: u32,
    pub hold_capacity: f64,
}

#[derive(Clone, Debug)]
pub struct MineResult {
    pub remaining: u64,
    pub cargo: Option<InventoryItem>,
    pub previous_quantity: u64,
    pub hold_full: bool,
    pub unit_volume: f64,
    pub free_volume: f64,
}

impl Storage {
    pub fn belt_depletion(&self, system: u64, generation: i64) -> Result<Vec<(u64, u64)>> {
        let system = id(system)?;
        self.read(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT asteroid_id,mined FROM space_asteroid_depletion
                 WHERE solar_system_id=?1 AND generation=?2"
            )?;
            let rows = stmt.query_map(params![system, generation], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Credit only the units that are still in the rock and fit in the ship. The depletion
    /// and the inventory change commit together on the same writer as all cargo movement.
    pub fn mine_asteroid(&self, request: MineRequest) -> Result<MineResult> {
        let asteroid = id(request.asteroid)?;
        if !ids::is_belt_asteroid(asteroid)
            || request.generation < 0
            || !(1..=i32::MAX as u64).contains(&request.initial_units)
            || !request.yield_volume.is_finite()
            || request.yield_volume < 0.0
            || !request.hold_capacity.is_finite()
            || request.hold_capacity < 0.0
            || !matches!(request.hold_flag, flags::CARGO | flags::SPECIALIZED_ORE_HOLD)
        {
            return Err(Error::Invalid("invalid asteroid extraction"));
        }
        let character = id(request.character)?;
        let ship = id(request.ship)?;
        let system = id(request.system)?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !flies(&tx, character, ship, system, request.context)? {
                return Err(Error::Conflict("mining ship changed"));
            }
            let ore = i64::from(request.ore_type);
            let unit_volume: f64 = tx.prepare_cached(
                "SELECT t.volume FROM static_cache_600004 t JOIN static_cache_600002 g ON g.groupID=t.groupID
                 WHERE t.typeID=?1 AND g.categoryID=?2 AND t.published<>0"
            )?.query_row(params![ore, item_moves::ASTEROID_CATEGORY], |r| r.get(0)).optional()?.ok_or(Error::NotFound)?;
            if !unit_volume.is_finite() || unit_volume <= 0.0 {
                return Err(Error::Invalid("invalid ore volume"));
            }
            let old = tx.prepare_cached(
                "SELECT generation,mined,solar_system_id FROM space_asteroid_depletion WHERE asteroid_id=?1"
            )?.query_row([asteroid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, u64>(1)?, r.get::<_, i64>(2)?))).optional()?;
            let mined = match old {
                Some((generation, _, previous_system)) if generation > request.generation || previous_system != system => {
                    return Err(Error::Conflict("asteroid generation changed"));
                }
                Some((generation, mined, _)) if generation == request.generation => mined,
                _ => 0,
            };
            let remaining = request.initial_units.saturating_sub(mined);
            let yielded = whole_units(request.yield_volume, unit_volume);
            let available = remaining.min(yielded);
            let flag = i64::from(request.hold_flag);
            let used = item_moves::used_volume_at(&tx, ship, flag)?;
            let free = (request.hold_capacity - used).max(0.0);
            let fit = item_moves::units_that_fit(free, unit_volume);
            let amount = available.min(fit);
            let hold_full = fit <= amount;
            let free_volume = (free - amount as f64 * unit_volume).max(0.0);
            if amount == 0 {
                return Ok(MineResult { remaining, cargo: None, previous_quantity: 0, hold_full, unit_volume, free_volume });
            }

            let (cargo, previous_quantity) = put_in_hold(&tx, (character, ship), request.ore_type, request.hold_flag, amount)?;
            tx.prepare_cached(
                "INSERT INTO space_asteroid_depletion VALUES(?1,?2,?3,?4)
                 ON CONFLICT(asteroid_id) DO UPDATE SET generation=excluded.generation,mined=excluded.mined"
            )?.execute(params![asteroid, system, request.generation, (mined + amount) as i64])?;
            item_moves::bump_revision(&tx, character)?;
            tx.commit()?;
            Ok(MineResult {
                remaining: remaining - amount,
                previous_quantity,
                cargo: Some(cargo),
                hold_full,
                unit_volume,
                free_volume,
            })
        })
    }
}

/// Whether the pilot still flies the ship they did.
pub(crate) fn flies(tx: &Transaction<'_>, character: i64, ship: i64, system: i64, context: u64) -> Result<bool> {
    let context = sqlite_integer(context)?;
    Ok(tx.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM character_runtime
         WHERE character_id=?1 AND active_ship_id=?2 AND solar_system_id=?3
           AND context_revision=?4 AND station_id IS NULL AND context_valid=1)"
    )?.query_row(params![character, ship, system, context], |r| r.get(0))?)
}

/// Add units of a type to a ship's hold: the stack they are in, and how many it held
/// before.
pub(crate) fn put_in_hold(tx: &Transaction<'_>, (character, ship): (i64, i64), type_id: u32, hold: u32, amount: u64) -> Result<(InventoryItem, u64)> {
    let flag = i64::from(hold);
    let stack = tx.prepare_cached(
        "SELECT i.id,i.quantity FROM items i JOIN item_metadata m ON i.id=m.item_id
         WHERE i.owner_id=?1 AND i.location_id=?2 AND i.type_id=?3 AND m.flag_id=?4
           AND m.encoded_singleton=0 AND i.quantity <= 2147483647-?5
         ORDER BY i.id LIMIT 1"
    )?.query_row(params![character, ship, type_id, flag, amount as i64], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, u64>(1)?))
    }).optional()?;
    let (item, previous) = if let Some((item, quantity)) = stack {
        tx.prepare_cached("UPDATE items SET quantity=?2 WHERE id=?1")?
            .execute(params![item, (quantity + amount) as i64])?;
        item_moves::restore_metadata(tx, item, flag, 0)?;
        (item, quantity)
    } else {
        let allocation = characters::StaticIdCheck::load(tx)?;
        let item = characters::allocate_skill_item(tx, &allocation)?;
        tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?
            .execute(params![item, type_id, character, ship, amount as i64])?;
        item_moves::restore_metadata(tx, item, flag, 0)?;
        tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([item])?;
        (item, 0)
    };
    let stored = InventoryItem {
        item: Item {
            id: item as u64,
            type_id: u64::from(type_id),
            owner_id: character as u64,
            location_id: ship as u64,
            quantity: previous + amount,
        },
        flag_id: hold,
        encoded_singleton: 0,
    };
    Ok((stored, previous))
}

fn whole_units(volume: f64, unit_volume: f64) -> u64 {
    let units = volume / unit_volume;
    // Ore volumes are decimal, so an exact fit may be a float just below an integer.
    (units + 8.0 * f64::EPSILON * units).floor() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_moves::tests::Pilot;

    #[test]
    fn the_last_decimal_unit_fits_after_a_partial_mining_cycle() -> Result<()> {
        let miner = Pilot::new()?;
        crate::space::tests::static_map(&miner.db)?;
        miner.db.call(|conn| {
            conn.execute_batch(
                "ALTER TABLE static_cache_600004 ADD COLUMN published INTEGER DEFAULT 1;
                 INSERT INTO static_cache_600002 VALUES(462,25);
                 INSERT INTO static_cache_600004 VALUES(1230,462,0.1,0.0,1);",
            )?;
            Ok(())
        })?;
        let session = miner.undock(1)?;
        let request = MineRequest {
            character: miner.character, ship: miner.ship, system: 7, context: session.expected_context_revision,
            asteroid: ids::belt_asteroid_id(40_009_256, 0).unwrap() as u64,
            generation: 11, ore_type: 1230, initial_units: 60_000, yield_volume: 4_999.9,
            hold_flag: flags::SPECIALIZED_ORE_HOLD, hold_capacity: 5_000.0,
        };
        let first = miner.db.mine_asteroid(request)?;
        assert_eq!(first.cargo.unwrap().item.quantity, 49_999);
        assert!(!first.hold_full);
        let last = miner.db.mine_asteroid(MineRequest { yield_volume: 1.0, ..request })?;
        assert_eq!(last.cargo.unwrap().item.quantity, 50_000);
        assert!(last.hold_full);
        assert!(miner.db.mine_asteroid(request)?.cargo.is_none());
        assert_eq!(miner.db.belt_depletion(7, 11)?, [(request.asteroid, 50_000)]);
        assert_eq!(item_moves::units_that_fit(0.099_999, 0.1), 0);
        Ok(())
    }

    #[test]
    fn extraction_shares_ore_between_pilots_and_commits_only_what_fits() -> Result<()> {
        let miner = Pilot::new()?;
        let other = miner.another("Second Miner", 9)?;
        crate::space::tests::static_map(&miner.db)?;
        miner.db.call(|conn| {
            conn.execute_batch(
                "ALTER TABLE static_cache_600004 ADD COLUMN published INTEGER DEFAULT 1;
                 INSERT INTO static_cache_600002 VALUES(462,25);
                 INSERT INTO static_cache_600004 VALUES(1230,462,0.1,0.0,1);",
            )?;
            Ok(())
        })?;
        let session = miner.undock(1)?;
        let other_session = other.undock(2)?;
        let request = MineRequest {
            character: miner.character,
            ship: miner.ship,
            system: 7,
            context: session.expected_context_revision,
            asteroid: ids::belt_asteroid_id(40_009_256, 0).unwrap() as u64,
            generation: 11,
            ore_type: 1230,
            initial_units: 5,
            yield_volume: 0.3,
            hold_flag: flags::SPECIALIZED_ORE_HOLD,
            hold_capacity: 0.3,
        };
        let first = miner.db.mine_asteroid(request)?;
        let item = first.cargo.unwrap().item;
        assert_eq!((item.quantity, first.remaining, first.hold_full), (3, 2, true));
        assert_eq!(miner.row(item.id)?, (miner.ship as i64, 3, i64::from(request.hold_flag)));
        assert!(miner.db.mine_asteroid(request)?.cargo.is_none());
        assert_eq!(miner.db.belt_depletion(7, 11)?, [(request.asteroid, 3)]);

        let rival = MineRequest { character: other.character, ship: other.ship, context: other_session.expected_context_revision, ..request };
        assert!(matches!(other.db.mine_asteroid(MineRequest { context: 0, ..rival }), Err(Error::Conflict(_))));
        let last = other.db.mine_asteroid(rival)?;
        assert_eq!((last.cargo.unwrap().item.quantity, last.remaining), (2, 0));
        assert_eq!(miner.db.belt_depletion(7, 11)?, [(request.asteroid, 5)]);
        assert!(miner.db.belt_depletion(7, 12)?.is_empty());
        Ok(())
    }
}

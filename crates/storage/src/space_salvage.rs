//! The writes of a successful salvage: its materials into the pilot's hold, and what
//! the wreck still held into a cargo container that takes its place.
use super::{Error, Result, Storage, characters, id, inventory::InventoryItem, item_moves, space_cargo, space_mining};
use crucysian_domain::flags;
use rusqlite::{TransactionBehavior, params};
use space_cargo::{ContainerKind, JETCAN_LIFETIME, JETCAN_TYPE, SpaceContainer};

/// How the client knows a blueprint copy: its `singleton`, and, below zero, its
/// quantity.
const BLUEPRINT_COPY: i64 = 2;

#[derive(Clone, Debug)]
pub struct SalvageRequest {
    pub character: u64,
    pub ship: u64,
    pub system: u64,
    pub context: u64,
    pub at_sim: i64,
    /// Every wreck with loot has a durable item ID. Only empty, transient
    /// targets have no storage row.
    pub wreck: Option<u64>,
    pub position: [f64; 3],
    pub hold_capacity: f64,
    /// Each type and how many.
    pub materials: Vec<(u32, u32)>,
}
#[derive(Clone, Debug)]
pub enum SalvageOutcome {
    Salvaged {
        /// Each stack of materials, with how many it held before.
        gained: Vec<(InventoryItem, u64)>,
        /// Some of them did not fit.
        overloaded: bool,
        can: Option<SpaceContainer>,
    },
    /// The wreck holds more than a cargo container does, in cubic metres.
    TooMuchLoot { volume: f64, most: f64 },
}

impl Storage {
    pub fn salvage_wreck(&self, request: SalvageRequest) -> Result<SalvageOutcome> {
        let (character, ship, system) = (id(request.character)?, id(request.ship)?, id(request.system)?);
        let at_sim = request.at_sim;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !space_mining::flies(&tx, character, ship, system, request.context)? {
                return Err(Error::Conflict("salvaging ship changed"));
            }
            let can = match request.wreck {
                None => None,
                Some(wreck) => {
                    let standing = space_cargo::live(&tx, system, id(wreck)?, at_sim)?;
                    if standing.kind != ContainerKind::Wreck {
                        return Err(Error::NotFound);
                    }
                    match empty_into_can(&tx, system, standing, request.position, at_sim)? {
                        Ok(can) => can,
                        Err((volume, most)) => return Ok(SalvageOutcome::TooMuchLoot { volume, most }),
                    }
                }
            };
            let mut free = request.hold_capacity - item_moves::used_volume_at(&tx, ship, i64::from(flags::CARGO))?;
            let (mut gained, mut overloaded) = (Vec::new(), false);
            for &(type_id, quantity) in &request.materials {
                let unit: f64 = tx.prepare_cached("SELECT volume FROM static_cache_600004 WHERE typeID=?1")?
                    .query_row([type_id], |row| row.get(0))?;
                let fit = item_moves::units_that_fit(free, unit).min(u64::from(quantity));
                overloaded |= fit < u64::from(quantity);
                if fit > 0 {
                    free -= fit as f64 * unit;
                    gained.push(space_mining::put_in_hold(&tx, (character, ship), type_id, flags::CARGO, fit)?);
                }
            }
            if !gained.is_empty() {
                item_moves::bump_revision(&tx, character)?;
            }
            if let Some(wreck) = request.wreck {
                space_cargo::retire_salvaged_wreck(&tx, id(wreck)?, system, at_sim)?;
            }
            tx.commit()?;
            Ok(SalvageOutcome::Salvaged { gained, overloaded, can })
        })
    }

    /// What a ship carries: each stack's type and how many.
    pub fn ship_cargo(&self, ship: u64) -> Result<Vec<[i64; 2]>> {
        let ship = id(ship)?;
        self.read(move |conn| {
            let mut query = conn.prepare_cached(
                "SELECT i.type_id,i.quantity,m.encoded_singleton FROM items i JOIN item_metadata m ON m.item_id=i.id
                 WHERE i.location_id=?1 AND m.flag_id=?2 ORDER BY i.type_id",
            )?;
            let rows = query.query_map(params![ship, flags::CARGO], |row| {
                let copy = row.get::<_, i64>(2)? == BLUEPRINT_COPY;
                Ok([row.get(0)?, if copy { -BLUEPRINT_COPY } else { row.get(1)? }])
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// A container was left at another place in its system.
    pub fn move_space_container(&self, container: u64, system: u64, position: [f64; 3]) -> Result<()> {
        let (container, system) = (id(container)?, id(system)?);
        let [x, y, z] = super::space::finite(position)?;
        self.call(move |conn| {
            conn.prepare_cached("UPDATE space_positions SET x=?3,y=?4,z=?5 WHERE item_id=?1 AND solar_system_id=?2")?
                .execute(params![container, system, x, y, z])?;
            Ok(())
        })
    }
}

/// Move what a wreck holds into a new cargo container at its place: that container, if
/// it held anything; its volume and what a container holds, if that is too much.
#[allow(clippy::type_complexity)]
fn empty_into_can(
    tx: &rusqlite::Transaction<'_>,
    system: i64,
    wreck: SpaceContainer,
    position: [f64; 3],
    at_sim: i64,
) -> Result<std::result::Result<Option<SpaceContainer>, (f64, f64)>> {
    let from = id(wreck.item_id)?;
    // This is one same-owner replacement, not a sequence of pilot loot moves.
    // Its bound is the number of stacks a loss can leave in a wreck.
    let held = tx.prepare_cached("SELECT i.id,m.flag_id,m.encoded_singleton FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.location_id=?1 ORDER BY i.id LIMIT ?2")?
        .query_map(params![from, super::combat::MAX_LOST_ITEMS as i64 + 1], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if held.len() > super::combat::MAX_LOST_ITEMS {
        return Err(Error::Integrity("wreck exceeds the ship-loss item bound".into()));
    }
    if held.is_empty() {
        return Ok(Ok(None));
    }
    let most: f64 = tx.prepare_cached("SELECT capacity FROM static_cache_600004 WHERE typeID=?1")?
        .query_row([JETCAN_TYPE as i64], |row| row.get(0))?;
    let mut volume = 0.0;
    for flag in held.iter().map(|(_, flag, _)| *flag).collect::<std::collections::BTreeSet<_>>() {
        volume += item_moves::used_volume_at(tx, from, flag)?;
    }
    if volume > most + item_moves::SPACE_MARGIN {
        return Ok(Err((volume, most)));
    }
    let can = characters::allocate_skill_item(tx, &characters::StaticIdCheck::load(tx)?)?;
    super::combat::place_in_space(tx, can, JETCAN_TYPE, id(wreck.owner)?, system, super::space::finite(position)?)?;
    let standing = space_cargo::insert_container(tx, system, SpaceContainer {
        item_id: can as u64,
        type_id: JETCAN_TYPE as u32,
        kind: ContainerKind::Jetcan,
        launcher: None,
        emptied: false,
        created_sim: at_sim,
        expires_sim: at_sim.saturating_add(JETCAN_LIFETIME),
        ..wreck
    })?;
    let mut move_item = tx.prepare_cached("UPDATE items SET location_id=?2 WHERE id=?1")?;
    for (item, _, singleton) in held {
        move_item.execute(params![item, can])?;
        item_moves::restore_metadata(tx, item, 0, singleton)?;
    }
    Ok(Ok(Some(standing)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_moves::{MoveTarget, tests::{AMMO, Pilot, WRECK}};
    use space_cargo::{JettisonInto, JettisonPlan};

    const AT: i64 = 1_000_000_000;

    #[test]
    fn a_salvaged_wreck_leaves_its_loot_in_a_can_and_its_materials_in_the_hold() -> Result<()> {
        let p = Pilot::new()?;
        let loot = p.grant(1, AMMO, 10, false)?;
        p.move_to(MoveTarget::Item { item_id: p.ship, flag: None, capacity: None }, loot, None)?;
        crate::space::tests::static_map(&p.db)?;
        let space = crate::item_moves::MoveRequest { at_sim_time: AT, ..p.undock(1)? };
        let plan = JettisonPlan { items: vec![loot], into: JettisonInto::NewCan { position: [1.0e10, -2.5e9, 3.0e8] } };
        let thrown = p.db.commit_jettison(space, plan, |_| Ok(()))?.receipt.jettisoned.ok_or(Error::NotFound)?;
        let request = SalvageRequest {
            character: p.character,
            ship: p.ship,
            system: 7,
            context: space.expected_context_revision,
            at_sim: AT,
            wreck: Some(thrown.item_id),
            position: [1.0e10, -2.5e9, 3.0e8],
            hold_capacity: 5.0,
            materials: vec![(AMMO as u32, 3), (3300, 1_000)],
        };
        assert!(matches!(p.db.salvage_wreck(request.clone()), Err(Error::NotFound)), "a can is no wreck");
        let wreck = p.db.reserve_item_ids(1)?[0];
        p.db.call(move |c| {
            let tx = c.transaction()?;
            super::super::combat::place_in_space(&tx, wreck as i64, WRECK, thrown.owner as i64, 7, [1.0e10, -2.5e9, 3.0e8])?;
            space_cargo::insert_container(&tx, 7, SpaceContainer { item_id: wreck, kind: ContainerKind::Wreck, ..thrown })?;
            item_moves::set_stack(&tx, loot as i64, wreck as i64, 10, 0, 0)?;
            tx.commit()?;
            Ok(())
        })?;
        let request = SalvageRequest { wreck: Some(wreck), ..request };
        let SalvageOutcome::Salvaged { gained, overloaded, can } = p.db.salvage_wreck(request.clone())? else { panic!("too much loot") };
        let can = can.ok_or(Error::NotFound)?;
        assert_eq!(gained.iter().map(|(item, before)| (item.item.type_id, item.item.quantity, *before)).collect::<Vec<_>>(), [(AMMO, 3, 0), (3300, 200, 0)]);
        assert!(overloaded, "what did not fit is lost");
        assert_eq!((p.row(loot)?.0, can.kind), (can.item_id as i64, ContainerKind::Jetcan));
        assert_eq!(p.db.ship_cargo(p.ship)?, [[AMMO as i64, 3], [3300, 200]]);
        assert!(p.db.salvage_wreck(request).is_err(), "only once");

        p.db.move_space_container(can.item_id, 7, [5.0, 6.0, 7.0])?;
        let x: f64 = p.db.call(move |c| Ok(c.query_row("SELECT x FROM space_positions WHERE item_id=?1", [can.item_id as i64], |r| r.get(0))?))?;
        assert_eq!(x, 5.0);
        Ok(())
    }
}

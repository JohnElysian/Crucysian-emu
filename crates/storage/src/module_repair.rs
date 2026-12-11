//! Heat damage to modules that are in no slot, and the repair paste a pilot uses on
//! fitted ones in space.
use super::{Error, Item, Result, Storage, destruction::{self, DestructionKind}, id, inventory::InventoryItem, item_moves::{self, MoveReceipt, RelocatedItem}, space_mining};
use crucysian_domain::flags;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

/// Schema 43. A fitted module's damage is in its `fitted_module_states` row, and moves
/// here as it leaves its slot.
pub const SCHEMA: &str = "
    CREATE TABLE module_damage(
        item_id INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
        damage REAL NOT NULL CHECK(damage>0));
    CREATE TRIGGER module_damage_kept AFTER DELETE ON fitted_module_states WHEN OLD.damage>0
        BEGIN INSERT OR REPLACE INTO module_damage VALUES(OLD.module_id,OLD.damage); END;
";

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(SCHEMA)?;
    Ok(())
}

/// The damage of a module that is in no slot.
pub(crate) fn loose_damage(tx: &Transaction<'_>, item: i64) -> Result<f64> {
    let damage = tx.prepare_cached("SELECT damage FROM module_damage WHERE item_id=?1")?.query_row([item], |r| r.get(0)).optional()?;
    Ok(damage.unwrap_or(0.0))
}

#[derive(Clone, Copy, Debug)]
pub struct ModuleRepair {
    pub character: u64,
    pub ship: u64,
    pub system: u64,
    pub context: u64,
    pub module: u64,
    /// What is left of the module's damage.
    pub damage: f64,
    pub paste: u32,
    pub units: u64,
    pub at_sim: i64,
}

impl Storage {
    pub fn module_damage(&self, item: u64) -> Result<f64> {
        let item = id(item)?;
        self.read(move |conn| {
            let tx = conn.transaction()?;
            loose_damage(&tx, item)
        })
    }

    /// How many units of a type a ship's cargo hold has.
    pub fn units_in_cargo(&self, character: u64, ship: u64, type_id: u32) -> Result<u64> {
        let (character, ship) = (id(character)?, id(ship)?);
        self.read(move |conn| {
            Ok(conn.prepare_cached(
                "SELECT coalesce(sum(i.quantity),0) FROM items i JOIN item_metadata m ON m.item_id=i.id
                 WHERE i.location_id=?1 AND i.owner_id=?2 AND i.type_id=?3 AND m.flag_id=?4"
            )?.query_row(params![ship, character, type_id, flags::CARGO], |r| r.get(0))?)
        })
    }

    /// Repair a fitted module with paste from the cargo hold, all in one write.
    pub fn repair_module(&self, repair: ModuleRepair) -> Result<MoveReceipt> {
        if repair.units == 0 || !repair.damage.is_finite() || repair.damage < 0.0 {
            return Err(Error::Invalid("invalid module repair"));
        }
        let (character, ship, system, module) = (id(repair.character)?, id(repair.ship)?, id(repair.system)?, id(repair.module)?);
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !space_mining::flies(&tx, character, ship, system, repair.context)? {
                return Err(Error::Conflict("repairing ship changed"));
            }
            let receipt = spend(&tx, repair, character, ship)?;
            let repaired = tx.prepare_cached("UPDATE fitted_module_states SET damage=?3,revision=revision+1 WHERE module_id=?1 AND ship_id=?2")?
                .execute(params![module, ship, repair.damage])?;
            if repaired != 1 {
                return Err(Error::Conflict("repaired module changed"));
            }
            tx.commit()?;
            Ok(receipt)
        })
    }
}

fn spend(tx: &Transaction<'_>, repair: ModuleRepair, character: i64, ship: i64) -> Result<MoveReceipt> {
    let stacks = tx.prepare_cached(
        "SELECT i.id,i.quantity FROM items i JOIN item_metadata m ON m.item_id=i.id
         WHERE i.location_id=?1 AND i.owner_id=?2 AND i.type_id=?3 AND m.flag_id=?4 ORDER BY i.id"
    )?.query_map(params![ship, character, repair.paste, flags::CARGO], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, u64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut receipt = MoveReceipt::default();
    let mut left = repair.units;
    for (item, quantity) in stacks {
        if left == 0 { break; }
        let taken = left.min(quantity);
        left -= taken;
        if taken < quantity {
            let kept = quantity - taken;
            item_moves::set_stack(tx, item, ship, kept as i64, i64::from(flags::CARGO), 0)?;
            let item = Item { id: item as u64, type_id: u64::from(repair.paste), owner_id: repair.character, location_id: repair.ship, quantity: kept };
            receipt.resized.push((InventoryItem { item, flag_id: flags::CARGO, encoded_singleton: 0 }, quantity));
        } else {
            let operation = format!("module_repair_{item}");
            destruction::open_destruction(tx, &operation, DestructionKind::AmmunitionSpent, Some(repair.character), Some(repair.system), repair.at_sim, 1)?;
            receipt.retired.push(RelocatedItem {
                item: destruction::destroy_item(tx, &operation, 0, item as u64)?,
                from_location: repair.ship,
                from_flag: flags::CARGO,
                from_owner: repair.character,
            });
        }
    }
    if left > 0 {
        return Err(Error::Conflict("repair paste gone"));
    }
    item_moves::bump_revision(tx, character)?;
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::combat_checkpoint::{Checkpoint, CombatState, ModuleWear};
    use crate::fitting::{FitStep, UnfitPlace, tests::{AMMO, HIGH, LASER, Pilot, pilot_passive}};

    fn fitted_damage(p: &Pilot, module: u64) -> Result<f64> {
        p.db.call(move |c| Ok(c.query_row("SELECT damage FROM fitted_module_states WHERE module_id=?1", [module as i64], |r| r.get(0))?))
    }

    #[test]
    fn heat_damage_stays_with_a_module_in_and_out_of_its_slot() -> Result<()> {
        let p = Pilot::new()?;
        let stack = p.grant(1, LASER as u32, 2)?;
        let passives = vec![pilot_passive(p.character)];
        let module = p.commit(vec![FitStep::Fit { item_id: stack, source_id: 6, flag: HIGH }], passives.clone())?.created[0].1;
        p.sql("UPDATE fitted_module_states SET damage=15.0,revision=revision+1 WHERE module_id=?1", vec![module as i64])?;
        p.commit(vec![FitStep::Unfit { item_id: module, to: UnfitPlace::Hangar }], passives.clone())?;
        assert_eq!(p.db.module_damage(module)?, 15.0);
        p.commit(vec![FitStep::Fit { item_id: module, source_id: 6, flag: HIGH }], passives)?;
        assert_eq!((fitted_damage(&p, module)?, p.db.module_damage(module)?), (15.0, 0.0));
        Ok(())
    }

    #[test]
    fn paste_in_the_hold_mends_a_module_in_space() -> Result<()> {
        let p = Pilot::new()?;
        let module = p.grant(1, LASER as u32, 1)?;
        let passives = vec![pilot_passive(p.character)];
        p.commit(vec![FitStep::Fit { item_id: module, source_id: 6, flag: HIGH }], passives)?;
        let paste = [p.grant(2, AMMO as u32, 4)?, p.grant(3, AMMO as u32, 4)?];
        for stack in paste {
            p.sql("UPDATE items SET location_id=?2 WHERE id=?1", vec![stack as i64, p.ship as i64])?;
            p.db.call(move |c| {
                let tx = c.transaction()?;
                item_moves::restore_metadata(&tx, stack as i64, i64::from(flags::CARGO), 0)?;
                tx.commit()?;
                Ok(())
            })?;
        }
        crate::space::tests::static_map(&p.db)?;
        let docked = p.db.character_state_snapshot(1, p.character)?;
        let space = crate::space::tests::commit(&p.db, &docked, crate::space::tests::undock(6), 1)?;
        let sample = Checkpoint {
            character: p.character, ship: p.ship, context: space.context_revision, system: 7, at: 300, sequence: 1, position: [0.0; 3],
            state: Some(CombatState {
                capacitor: 10.0, shield: 0.0, armor_damage: 0.0, hull_damage: 0.0, slots: vec![],
                modules: vec![ModuleWear { module, damage: 20.0 }],
            }),
            aggression: vec![],
        };
        p.db.save_combat_checkpoints(vec![sample])?;
        assert_eq!(fitted_damage(&p, module)?, 20.0);

        assert_eq!(p.db.units_in_cargo(p.character, p.ship, AMMO as u32)?, 8);
        let repair = ModuleRepair {
            character: p.character, ship: p.ship, system: 7, context: space.context_revision, module,
            damage: 8.0, paste: AMMO as u32, units: 6, at_sim: 400,
        };
        assert!(matches!(p.db.repair_module(ModuleRepair { units: 9, ..repair }), Err(Error::Conflict(_))));
        assert!(matches!(p.db.repair_module(ModuleRepair { context: 1, ..repair }), Err(Error::Conflict(_))));
        assert_eq!(fitted_damage(&p, module)?, 20.0);
        let receipt = p.db.repair_module(repair)?;
        assert_eq!((receipt.resized.len(), receipt.retired.len()), (1, 1));
        assert_eq!(fitted_damage(&p, module)?, 8.0);
        assert_eq!(p.db.units_in_cargo(p.character, p.ship, AMMO as u32)?, 2);
        Ok(())
    }
}

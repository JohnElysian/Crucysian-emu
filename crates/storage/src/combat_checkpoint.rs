//! The system owner's combat and position samples. A writer accepts each only
//! for the ship's current space context and in its simulation order.
use super::item_moves::RelocatedItem;
use super::{
    Error, Result, Storage,
    destruction::{self, DestructionKind},
    dogma::charges,
    id, space,
};
use crucysian_domain::flags;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

const MAX_CHARGES_PER_SHIP: usize = 64;
pub const MAX_CHECKPOINT_BATCH: usize = 32;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        r#"
      CREATE TABLE space_combat_checkpoints(
        ship_id INTEGER PRIMARY KEY REFERENCES items(id),
        context_revision INTEGER NOT NULL CHECK(context_revision>0),
        sampled_at INTEGER NOT NULL CHECK(sampled_at>0),
        sequence INTEGER NOT NULL CHECK(sequence>0));
    "#,
    )?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Checkpoint {
    pub character: u64,
    pub ship: u64,
    pub context: u64,
    pub system: u64,
    pub at: i64,
    pub sequence: u64,
    pub position: [f64; 3],
    pub state: Option<CombatState>,
    pub aggression: Vec<super::aggression::Aggression>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CombatState {
    pub capacitor: f64,
    pub shield: f64,
    pub armor_damage: f64,
    pub hull_damage: f64,
    pub slots: Vec<SlotUse>,
    pub modules: Vec<ModuleWear>,
}

/// A fitted module's heat damage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModuleWear {
    pub module: u64,
    pub damage: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlotUse {
    pub item: u64,
    pub flag: u32,
    pub value: ChargeUse,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ChargeUse {
    Ammunition { remaining: u64 },
    Crystal { damage: f64, worn_out: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckpointPurpose {
    Periodic,
    Relocation,
    /// The capsule boarding plan verifies the original passive set, then
    /// replaces it in this same transaction. It must see the pre-loss keys.
    Loss,
}

impl Storage {
    pub fn save_combat_checkpoints(&self, samples: Vec<Checkpoint>) -> Result<Vec<RelocatedItem>> {
        if samples.len() > MAX_CHECKPOINT_BATCH {
            return Err(Error::Invalid("too many combat checkpoints"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut crystals = Vec::new();
            for sample in &samples {
                persist_checkpoint(&tx, sample, CheckpointPurpose::Periodic, &mut crystals)?;
            }
            tx.commit()?;
            Ok(crystals)
        })
    }
}

/// Used directly by a dock, jump or loss transaction before the old context
/// changes. Opportunistic checkpoints must also save the position.
pub(crate) fn persist_checkpoint(
    tx: &Transaction<'_>,
    sample: &Checkpoint,
    purpose: CheckpointPurpose,
    crystals: &mut Vec<RelocatedItem>,
) -> Result<bool> {
    let (ship, character, system, context, sequence) = (
        id(sample.ship)?,
        id(sample.character)?,
        id(sample.system)?,
        id(sample.context)?,
        id(sample.sequence)?,
    );
    let position = space::finite(sample.position)?;
    // A relocation atomically advances the context in this same transaction.
    // Validate the outgoing sequence against the last committed sample, but
    // don't dirty its page just to leave a marker for a retired context.
    // The active ship and context predicates reject every delayed departure
    // sample once the new context commits, even on a jump straight back.
    let accepted = if purpose == CheckpointPurpose::Relocation {
        tx.prepare_cached(
            "SELECT EXISTS(
                SELECT 1 FROM character_runtime r
                WHERE r.character_id=?5 AND r.active_ship_id=?1 AND r.context_revision=?2
                  AND r.context_valid=1 AND r.station_id IS NULL AND r.solar_system_id=?6
                  AND ?2>0 AND ?3>0 AND ?4>0
                  AND NOT EXISTS (
                     SELECT 1 FROM space_combat_checkpoints c WHERE c.ship_id=?1
                       AND (c.context_revision,c.sampled_at,c.sequence) >= (?2,?3,?4)))",
        )?.query_row(params![ship, context, sample.at, sequence, character, system], |row| row.get::<_, usize>(0))?
    } else {
        tx.prepare_cached(
        "INSERT INTO space_combat_checkpoints(ship_id,context_revision,sampled_at,sequence)
         SELECT ?1,?2,?3,?4 FROM character_runtime r WHERE r.character_id=?5 AND r.active_ship_id=?1
           AND r.context_revision=?2 AND r.context_valid=1 AND r.station_id IS NULL AND r.solar_system_id=?6
         ON CONFLICT(ship_id) DO UPDATE SET context_revision=excluded.context_revision,
           sampled_at=excluded.sampled_at,sequence=excluded.sequence
         WHERE (excluded.context_revision,excluded.sampled_at,excluded.sequence) > (context_revision,sampled_at,sequence)",
        )?.execute(params![ship, context, sample.at, sequence, character, system])?
    };
    if accepted == 0 {
        return Ok(false);
    }
    super::aggression::persist(tx, character, sample.at, &sample.aggression)?;
    if purpose == CheckpointPurpose::Periodic {
        space::save_position_in_transaction(tx, ship, system, position)?;
    }
    let Some(state) = &sample.state else {
        return Ok(true);
    };
    if state.slots.len() > MAX_CHARGES_PER_SHIP
        || state.modules.len() > MAX_CHARGES_PER_SHIP
        || state.modules.iter().any(|wear| !wear.damage.is_finite() || wear.damage < 0.0)
        || [
            state.capacitor,
            state.shield,
            state.hull_damage,
            state.armor_damage,
        ]
        .into_iter()
        .any(|n| !n.is_finite() || n < 0.0)
    {
        return Err(Error::Invalid("invalid combat condition"));
    }
    tx.prepare_cached(
        "UPDATE docked_ship_initializations SET hull_damage=?3,armor_damage=?4
        WHERE ship_id=?1 AND character_id=?2 AND (hull_damage<>?3 OR armor_damage<>?4)",
    )?
    .execute(params![
        ship,
        character,
        state.hull_damage,
        state.armor_damage
    ])?;
    // The passive parameters already in storage stay authoritative. Refit may
    // have written a newer capacitor sample on the same clock.
    for (attribute, value) in [(18, state.capacitor), (264, state.shield)] {
        tx.prepare_cached("UPDATE docked_ship_charges SET value=min(capacity,?4),sampled_at=?5,revision=revision+1
            WHERE ship_id=?1 AND character_id=?2 AND charge_attribute=?3 AND sampled_at<?5")?
            .execute(params![ship, character, attribute, value, sample.at])?;
    }
    charges::advance_clock(tx, sample.at)?;
    // A charge that moved out of its slot meanwhile belongs to its new plan.
    // The fitting service flushes while the system holds its cycles, so older
    // samples cannot remove ammunition that a later reload added to the stack.
    for slot in &state.slots {
        if let Some(crystal) = persist_slot(tx, sample, *slot, ship, character, system, purpose)? {
            crystals.push(crystal);
        }
    }
    for wear in &state.modules {
        tx.prepare_cached("UPDATE fitted_module_states SET damage=?3,revision=revision+1 WHERE module_id=?1 AND ship_id=?2 AND damage<>?3")?
            .execute(params![id(wear.module)?, ship, wear.damage])?;
    }
    Ok(true)
}

fn persist_slot(
    tx: &Transaction<'_>,
    sample: &Checkpoint,
    slot: SlotUse,
    ship: i64,
    character: i64,
    system: i64,
    purpose: CheckpointPurpose,
) -> Result<Option<RelocatedItem>> {
    if !flags::is_fitted(slot.flag) {
        return Err(Error::Invalid("invalid spent charge slot"));
    }
    let item = id(slot.item)?;
    let stored: Option<(i64, bool)> = tx.prepare_cached("SELECT i.quantity,m.encoded_singleton FROM items i JOIN item_metadata m ON m.item_id=i.id
        WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3 AND m.flag_id=?4
        AND NOT EXISTS (SELECT 1 FROM fitted_module_states WHERE module_id=i.id)")?
        .query_row(params![item, character, ship, slot.flag], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
    let Some((quantity, single)) = stored else {
        return Ok(None);
    };
    let terminal = match slot.value {
        ChargeUse::Ammunition { remaining } => {
            if single {
                return Err(Error::Invalid("ammunition is not a stack"));
            }
            if remaining > 0 {
                let remaining = id(remaining)?;
                if remaining < quantity {
                    super::item_moves::set_stack(tx, item, ship, remaining, i64::from(slot.flag), 0)?;
                    tx.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?
                        .execute([character])?;
                }
                return Ok(None);
            }
            DestructionKind::AmmunitionSpent
        }
        ChargeUse::Crystal { damage, worn_out } => {
            if !single || !damage.is_finite() || damage <= 0.0 {
                return Err(Error::Invalid("invalid crystal wear"));
            }
            let historical_owner: Option<i64> = tx
                .prepare_cached("SELECT character_id FROM crystal_damage WHERE item_id=?1")?
                .query_row([item], |row| row.get(0))
                .optional()?;
            let updated = tx.prepare_cached("INSERT INTO crystal_damage VALUES(?1,?2,?3,1)
                ON CONFLICT(item_id) DO UPDATE SET damage=excluded.damage,revision=revision+1 WHERE damage<excluded.damage")?
                .execute(params![item, character, damage])?;
            if updated != 0 && historical_owner.is_some_and(|owner| owner != character) {
                tx.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([character])?;
            }
            if !worn_out {
                return Ok(None);
            }
            DestructionKind::CrystalDestroyed
        }
    };
    let operation = format!("{}_{item}", terminal.name());
    destruction::open_destruction(
        tx,
        &operation,
        terminal,
        Some(character as u64),
        Some(system as u64),
        sample.at,
        1,
    )?;
    let item = destruction::destroy_item(tx, &operation, 0, slot.item)?;
    if purpose != CheckpointPurpose::Loss {
        retire_slot_effects(tx, character, id(slot.item)?)?;
    }
    Ok(single.then_some(RelocatedItem {
        item,
        from_location: sample.ship,
        from_flag: slot.flag,
        from_owner: sample.character,
    }))
}

/// A terminal slot item cannot project effects into the next world snapshot.
/// Keep all surviving start times and reject an already inconsistent count.
fn retire_slot_effects(tx: &Transaction<'_>, character: i64, item: i64) -> Result<()> {
    let removed = tx
        .prepare_cached("DELETE FROM dogma_passive_effects WHERE character_id=?1 AND item_id=?2")?
        .execute(params![character, item])?;
    if removed == 0 {
        return Ok(());
    }
    let updated = tx.prepare_cached(
        "UPDATE dogma_passive_state SET active_count=active_count-?2,revision=revision+1
         WHERE character_id=?1 AND active_count=?2+(
             SELECT count(*) FROM dogma_passive_effects WHERE character_id=?1)",
    )?.execute(params![character, removed])?;
    if updated != 1 {
        return Err(Error::Integrity("inconsistent passive count at slot retirement".into()));
    }
    Ok(())
}

/// Earlier checkpoints could leave passive keys on a terminal slot item.
/// Run under the exclusive writer at open, before loading any pilot. Require
/// both the immutable single-item receipt and its matching terminal custody.
pub(super) fn reconcile_spent_slots(conn: &mut rusqlite::Connection) -> Result<()> {
    use crate::inventory_trash::{JUNKYARD_LOCATION, TRASHED_FLAG};
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let spent = {
        let mut query = tx.prepare(
            "SELECT o.character_id,d.item_id
             FROM item_destruction_operations o
             JOIN item_destructions d ON d.operation=o.operation AND d.ordinal=0
             JOIN items i ON i.id=d.item_id AND i.owner_id=o.character_id
             JOIN item_metadata m ON m.item_id=d.item_id
             WHERE o.kind IN ('ammunition_spent','crystal_destroyed') AND o.item_count=1
             AND o.operation=(o.kind || '_' || d.item_id)
             AND i.location_id=?1 AND m.flag_id=?2
             AND EXISTS (SELECT 1 FROM dogma_passive_effects p
                         WHERE p.character_id=o.character_id AND p.item_id=d.item_id)",
        )?;
        query.query_map(params![JUNKYARD_LOCATION, TRASHED_FLAG], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (character, item) in spent {
        retire_slot_effects(&tx, character, item)?;
    }
    tx.commit()?;
    Ok(())
}

//! Turning PLEX and Aurum tokens from the hangar into AUR at the target's fixed
//! rates (01750:3632-3633). The stacks and the credit change in one transaction,
//! and a consumed stack keeps its identity in terminal custody.
use super::{
    Error, Result, Storage, characters, id,
    character_services::AUR_MINOR_UNITS_PER_UNIT,
    inventory::InventoryItem,
    inventory_trash,
    item_moves::{MOVE_CHUNK_ITEMS, MoveRejection, MoveRequest, RelocatedItem, set_stack},
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

const HANGAR_FLAG: i64 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AurumSource {
    Plex,
    Token,
}
impl AurumSource {
    fn type_id(self) -> i64 {
        match self {
            Self::Plex => 29_668,
            Self::Token => 2_833,
        }
    }
    fn aur_per_unit(self) -> i64 {
        match self {
            Self::Plex => 3_500,
            Self::Token => 1_000,
        }
    }
    /// Target `refPlexConversion` and `refAurumTokenConversion`.
    fn reference(self) -> i64 {
        match self {
            Self::Plex => 108,
            Self::Token => 111,
        }
    }
}
#[derive(Default)]
pub struct AurumReceipt {
    pub resized: Vec<(InventoryItem, u64)>,
    pub retired: Vec<RelocatedItem>,
    pub units: u64,
    pub balance_after: i64,
}
pub struct AurumCommit<P> {
    pub receipt: AurumReceipt,
    pub reservation: P,
}


impl Storage {
    /// One writer turn over at most a chunk of stacks. `units` says how much of
    /// `quantity` this turn consumed, so the caller can continue with the rest.
    pub fn convert_to_aurum<P, F>(
        &self,
        request: MoveRequest,
        source: AurumSource,
        stacks: Vec<u64>,
        quantity: u64,
        prepare: F,
    ) -> Result<AurumCommit<P>>
    where
        P: Send + 'static,
        F: FnOnce(&AurumReceipt) -> Result<P> + Send + 'static,
    {
        if stacks.is_empty() || stacks.len() > MOVE_CHUNK_ITEMS || quantity == 0 {
            return Err(Error::Invalid("invalid AUR conversion"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (account, character, station) = (
                id(request.account_id)?,
                id(request.character_id)?,
                id(request.station_id.ok_or(Error::NotDocked)?)?,
            );
            let profile = characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != request.expected_context_revision
                || profile.station_id != request.station_id
            {
                return Err(Error::Conflict("AUR conversion context changed"));
            }
            let mut receipt = AurumReceipt::default();
            let mut remaining = i64::try_from(quantity).map_err(|_| MoveRejection::SplitQuantity)?;
            let mut first = None;
            for stack in stacks {
                if remaining == 0 {
                    break;
                }
                let item = id(stack)?;
                let row: Option<(i64, i64, i64, i64, i64)> = tx
                    .prepare_cached("SELECT i.type_id,i.owner_id,i.location_id,i.quantity,m.flag_id FROM items i
                         JOIN item_metadata m ON m.item_id=i.id
                         WHERE i.id=?1 AND m.encoded_singleton=0
                         AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones t WHERE t.item_id=i.id)")?.query_row([item],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional()?;
                let (type_id, owner, location, held, flag) = row.ok_or(Error::NotFound)?;
                if owner != character {
                    return Err(Error::NotFound);
                }
                if type_id != source.type_id() || location != station || flag != HANGAR_FLAG {
                    return Err(super::item_moves::changed(&tx, false, item, station));
                }
                let taken = held.min(remaining);
                first.get_or_insert((item, held));
                remaining -= taken;
                receipt.units += taken as u64;
                let row = |quantity: i64, location: u64, flag: u32| InventoryItem {
                    item: crate::Item {
                        id: stack,
                        type_id: type_id as u64,
                        owner_id: request.character_id,
                        location_id: location,
                        quantity: quantity as u64,
                    },
                    flag_id: flag,
                    encoded_singleton: 0,
                };
                if taken == held {
                    let retired = inventory_trash::retire_consumed_stack(
                        &tx,
                        &profile,
                        stack,
                        request.now_filetime,
                    )?;
                    receipt.retired.push(RelocatedItem {
                        item: retired,
                        from_location: request.station_id.ok_or(Error::NotDocked)?,
                        from_flag: HANGAR_FLAG as u32,
                        from_owner: request.character_id,
                    });
                } else {
                    set_stack(&tx, item, station, held - taken, HANGAR_FLAG, 0)?;
                    receipt.resized.push((
                        row(held - taken, request.station_id.ok_or(Error::NotDocked)?, HANGAR_FLAG as u32),
                        held as u64,
                    ));
                }
            }
            let (first_item, first_held) = first.ok_or(Error::Invalid("invalid AUR conversion"))?;
            let delta = i64::try_from(receipt.units)
                .ok()
                .and_then(|units| units.checked_mul(source.aur_per_unit()))
                .and_then(|aur| aur.checked_mul(i64::from(AUR_MINOR_UNITS_PER_UNIT)))
                .ok_or(Error::Invalid("AUR conversion overflow"))?;
            // A stack's quantity only falls, so this names exactly one conversion.
            let operation = format!(
                "aurum-conversion:{character}:{first_item}:{first_held}:{}",
                request.now_filetime
            );
            let (_, after, replayed) = crate::character_services::adjust_aur_in_transaction(
                &tx, account, &operation, delta,
            )?;
            if replayed {
                return Err(Error::Conflict("AUR conversion already applied"));
            }
            tx.prepare_cached("INSERT INTO account_aur_journal_metadata(operation,account_id,character_id,occurred_filetime,ref_type) VALUES(?1,?2,?3,?4,?5)")?.execute(params![operation, account, character, id(request.now_filetime)?, source.reference()],
            )?;
            receipt.balance_after = after;
            let reservation = prepare(&receipt)?;
            tx.commit()?;
            Ok(AurumCommit {
                receipt,
                reservation,
            })
        })
    }
}

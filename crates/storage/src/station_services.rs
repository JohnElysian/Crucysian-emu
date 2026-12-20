//! Station service state: clone contracts, placed bounties and loyalty balances.
//! Every charge posts through the shared ledger in the same transaction as its
//! effect, and its balance event is reserved before that transaction commits.
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters, dogma, id,
    inventory::InventoryItem, module_repair, wallet_ledger,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

/// Target const.costCloneContract, in ISK cents.
pub const CLONE_CONTRACT_MINOR: i64 = 5600 * 100;
/// Target MIN_BOUNTY_AMOUNT (00292:6), in ISK cents.
pub const MIN_BOUNTY_MINOR: i64 = 5000 * 100;
const CLONE_GROUP: i64 = 23;
const CONCORD: i64 = 1000125;
// Target const.refCloneActivation, refBounty, refPaymentToLPStore and refCloneTransfer.
const REF_CLONE_ACTIVATION: i64 = 8;
const REF_BOUNTY: i64 = 16;
const REF_LP_STORE: i64 = 26;
const REF_CLONE_TRANSFER: i64 = 52;
/// Target const.refRepairBill.
const REF_REPAIR_BILL: i64 = 15;
/// Target const.stationServiceRepairFacilities.
const REPAIR_SERVICE: i64 = 4096;
/// Static base prices are stored in 1/10000 ISK.
const BASE_PRICE_PER_ISK: f64 = 10_000.0;
const HANGAR_FLAG: i64 = 4;
/// Target const.stationServiceLoyaltyPointStore.
const LP_STORE_SERVICE: i64 = 16_777_216;
pub(crate) const MAX_LOYALTY_POINTS: i64 = (1 << 53) - 1;

pub const MAX_REPAIR_ITEMS: usize = 1024;

#[derive(Clone, Copy, Debug)]
pub struct StationServiceRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub station_id: u64,
    pub now_filetime: u64,
}
pub struct ServiceCharge<P> {
    pub balance_minor: i64,
    pub reservation: P,
}
#[derive(Clone, Copy, Debug)]
pub struct RepairableItem {
    /// What the pilot asked about: the item itself, or the ship it is fitted to.
    pub asked: u64,
    pub item_id: u64,
    pub type_id: u32,
    pub hull_damage: f64,
    pub armor_damage: f64,
    /// The type's base price in ISK (0 when it has none).
    pub base_price: f64,
}
/// One ship's repair as it was quoted: its stored damage then, and what one unit
/// of that damage costs in ISK cents.
#[derive(Clone, Copy, Debug)]
pub struct RepairLine {
    pub item_id: u64,
    pub hull_damage: f64,
    pub armor_damage: f64,
    pub minor_per_unit: f64,
}
/// A ship's damage before and after its repair: (hull, armor).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShipRepair {
    pub item_id: u64,
    /// The ship it is fitted to, for a module on one.
    pub ship: Option<u64>,
    pub before: (f64, f64),
    pub after: (f64, f64),
}
impl ShipRepair {
    pub fn fitted_to(&self, ship: u64) -> bool {
        self.ship == Some(ship)
    }
}
pub struct RepairCommit<P> {
    pub repaired: Vec<ShipRepair>,
    pub charged_minor: i64,
    /// The balance event's reservation, when anything was charged.
    pub reservation: Option<P>,
}
pub struct RepairSnapshot {
    pub profile: CharacterStateSnapshot,
    pub items: Vec<RepairableItem>,
}
pub struct LoyaltySnapshot {
    pub profile: CharacterStateSnapshot,
    pub balances: Vec<(u64, i64)>,
}
#[derive(Clone, Copy, Debug)]
pub struct LoyaltyOffer {
    pub type_id: u32,
    pub quantity: u32,
    pub lp_cost: i64,
    pub isk_minor: i64,
}
pub struct LoyaltyPurchase {
    pub item: InventoryItem,
    pub balance_minor: i64,
}
pub struct LoyaltyPurchaseCommit<P> {
    pub purchase: LoyaltyPurchase,
    pub reservation: P,
}

/// What the repair shop can mend, and its damage.
enum Repairable {
    Ship { hull: f64, armor: f64 },
    Fitted { ship: i64, damage: f64 },
    Loose(f64),
}
impl Repairable {
    fn damage(&self) -> (f64, f64) {
        match *self {
            Self::Ship { hull, armor } => (hull, armor),
            Self::Fitted { damage, .. } | Self::Loose(damage) => (damage, 0.0),
        }
    }
}
/// An assembled item in the pilot's hangar, or a module fitted to a ship there: its
/// type and damage.
fn repairable(tx: &Transaction<'_>, character: i64, station: i64, item: i64) -> Result<Option<(i64, Repairable)>> {
    const HELD: &str = "SELECT i.type_id FROM items i JOIN item_metadata m ON m.item_id=i.id
        WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3 AND m.flag_id=?4 AND m.encoded_singleton<>0";
    let held = |item: i64| -> Result<Option<i64>> {
        Ok(tx.prepare_cached(HELD)?.query_row(params![item, character, station, HANGAR_FLAG], |row| row.get(0)).optional()?)
    };
    let fitted: Option<(i64, f64, i64)> = tx
        .prepare_cached("SELECT s.ship_id,s.damage,i.type_id FROM fitted_module_states s JOIN items i ON i.id=s.module_id WHERE s.module_id=?1")?
        .query_row([item], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .optional()?;
    if let Some((ship, damage, type_id)) = fitted {
        return Ok(held(ship)?.map(|_| (type_id, Repairable::Fitted { ship, damage })));
    }
    let Some(type_id) = held(item)? else { return Ok(None) };
    let state = match dogma::ship_condition_in_transaction(tx, character, item)? {
        Some(condition) => Repairable::Ship { hull: condition.hull_damage, armor: condition.armor_damage },
        None => Repairable::Loose(module_repair::loose_damage(tx, item)?),
    };
    Ok(Some((type_id, state)))
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE character_loyalty_points(
          character_id INTEGER NOT NULL REFERENCES characters(id),
          corporation_id INTEGER NOT NULL CHECK(typeof(corporation_id)='integer' AND corporation_id>0),
          amount INTEGER NOT NULL CHECK(typeof(amount)='integer' AND amount>=0),
          PRIMARY KEY(character_id,corporation_id)) WITHOUT ROWID;",
    )?;
    Ok(())
}

fn context(tx: &Transaction<'_>, request: StationServiceRequest) -> Result<CharacterStateSnapshot> {
    let profile = characters::snapshot_in_transaction(
        tx,
        id(request.account_id)?,
        id(request.character_id)?,
    )?;
    if profile.context_revision != request.expected_context_revision
        || profile.station_id != Some(request.station_id)
        || profile.delete_prepare_time.is_some_and(|time| time > 0)
    {
        return Err(Error::Conflict("station service context changed"));
    }
    Ok(profile)
}

fn station_owner(tx: &Transaction<'_>, station: i64) -> Result<i64> {
    tx.prepare_cached("SELECT ownerID FROM static_npcStations WHERE stationID=?1")?.query_row([station],
        |row| row.get(0),
    )
    .optional()?
    .ok_or(Error::NotFound)
}

impl Storage {
    /// A contract can only be moved to the station the pilot is docked in.
    pub fn set_home_station<P, F>(
        &self,
        request: StationServiceRequest,
        home_station_id: u64,
        prepare: F,
    ) -> Result<ServiceCharge<P>>
    where
        P: Send + 'static,
        F: FnOnce(i64) -> Result<P> + Send + 'static,
    {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = context(&tx, request)?;
            if profile.station_id != Some(home_station_id) {
                return Err(Error::Invalid("clone contract requires the current station"));
            }
            let character = id(request.character_id)?;
            let home = id(home_station_id)?;
            let current: i64 = tx
                .prepare_cached("SELECT home_station_id FROM character_medical_state WHERE character_id=?1")?.query_row([character],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(Error::IncompleteCharacterProfile)?;
            if current == home {
                return Err(Error::Invalid("clone contract is already at this station"));
            }
            let balance_minor = wallet_ledger::post_service_payment(
                &tx,
                &profile,
                wallet_ledger::ServicePayment {
                    ref_type: REF_CLONE_TRANSFER,
                    owner_to: station_owner(&tx, home)?,
                    reference_id: Some(home),
                    amount_minor: CLONE_CONTRACT_MINOR,
                    occurred_filetime: id(request.now_filetime)?,
                },
            )?;
            tx.prepare_cached("UPDATE character_medical_state SET home_station_id=?2 WHERE character_id=?1")?.execute(params![character, home],
            )?;
            let reservation = prepare(balance_minor)?;
            tx.commit()?;
            Ok(ServiceCharge {
                balance_minor,
                reservation,
            })
        })
    }

    /// Clone grades only move up. The static row stores currency in 1/10000 ISK.
    pub fn upgrade_clone_type<P, F>(
        &self,
        request: StationServiceRequest,
        clone_type_id: u32,
        prepare: F,
    ) -> Result<ServiceCharge<P>>
    where
        P: Send + 'static,
        F: FnOnce(i64) -> Result<P> + Send + 'static,
    {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = context(&tx, request)?;
            let character = id(request.character_id)?;
            let price = |type_id: i64| -> Result<Option<i64>> {
                Ok(tx
                    .prepare_cached("SELECT basePrice FROM static_cache_600004 WHERE typeID=?1 AND groupID=?2")?.query_row(params![type_id, CLONE_GROUP],
                        |row| row.get(0),
                    )
                    .optional()?)
            };
            let current: i64 = tx
                .prepare_cached("SELECT clone_type_id FROM character_medical_state WHERE character_id=?1")?.query_row([character],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(Error::IncompleteCharacterProfile)?;
            let new_price =
                price(i64::from(clone_type_id))?.ok_or(Error::Invalid("not a clone type"))?;
            let current_price = price(current)?
                .ok_or_else(|| Error::Integrity("current clone type is not a clone".into()))?;
            if new_price <= current_price {
                return Err(Error::Invalid("clone grade must improve"));
            }
            let balance_minor = wallet_ledger::post_service_payment(
                &tx,
                &profile,
                wallet_ledger::ServicePayment {
                    ref_type: REF_CLONE_ACTIVATION,
                    owner_to: station_owner(&tx, id(request.station_id)?)?,
                    reference_id: Some(i64::from(clone_type_id)),
                    amount_minor: new_price / 100,
                    occurred_filetime: id(request.now_filetime)?,
                },
            )?;
            tx.prepare_cached("UPDATE character_medical_state SET clone_type_id=?2 WHERE character_id=?1")?.execute(params![character, clone_type_id],
            )?;
            let reservation = prepare(balance_minor)?;
            tx.commit()?;
            Ok(ServiceCharge {
                balance_minor,
                reservation,
            })
        })
    }

    pub fn add_character_bounty<P, F>(
        &self,
        request: StationServiceRequest,
        target_character_id: u64,
        amount_minor: i64,
        prepare: F,
    ) -> Result<ServiceCharge<P>>
    where
        P: Send + 'static,
        F: FnOnce(i64) -> Result<P> + Send + 'static,
    {
        if amount_minor < MIN_BOUNTY_MINOR {
            return Err(Error::Invalid("bounty is below the minimum"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = context(&tx, request)?;
            let target = id(target_character_id)?;
            let current: i64 = tx
                .prepare_cached("SELECT minor_units FROM character_bounties WHERE character_id=?1")?.query_row([target],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(Error::NotFound)?;
            let total = current
                .checked_add(amount_minor)
                .filter(|total| *total <= (1i64 << 53) - 1)
                .ok_or(Error::Invalid("bounty display range"))?;
            let balance_minor = wallet_ledger::post_service_payment(
                &tx,
                &profile,
                wallet_ledger::ServicePayment {
                    ref_type: REF_BOUNTY,
                    owner_to: CONCORD,
                    reference_id: Some(target),
                    amount_minor,
                    occurred_filetime: id(request.now_filetime)?,
                },
            )?;
            tx.prepare_cached("UPDATE character_bounties SET minor_units=?2 WHERE character_id=?1")?.execute(params![target, total],
            )?;
            tx.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([id(request.character_id)?],
            )?;
            let reservation = prepare(balance_minor)?;
            tx.commit()?;
            Ok(ServiceCharge {
                balance_minor,
                reservation,
            })
        })
    }

    /// Spend LP and ISK and deliver the reward to the station hangar, all in one
    /// transaction. The store is the docked station's own, as in the stock window.
    pub fn take_loyalty_offer<P, F>(
        &self,
        request: StationServiceRequest,
        corporation_id: u64,
        offer: LoyaltyOffer,
        prepare: F,
    ) -> Result<LoyaltyPurchaseCommit<P>>
    where
        P: Send + 'static,
        F: FnOnce(&LoyaltyPurchase) -> Result<P> + Send + 'static,
    {
        if offer.quantity == 0 || offer.lp_cost < 0 || offer.isk_minor < 0 {
            return Err(Error::Invalid("invalid loyalty offer"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = context(&tx, request)?;
            let (character, station) = (id(request.character_id)?, id(request.station_id)?);
            let corporation = id(corporation_id)?;
            let store: Option<i64> = tx
                .prepare_cached("SELECT s.ownerID FROM static_npcStations s JOIN static_cache_2209999 o ON o.operationID=s.operationID
                     WHERE s.stationID=?1 AND (o.serviceMask & ?2)<>0")?.query_row(params![station, LP_STORE_SERVICE],
                    |row| row.get(0),
                )
                .optional()?;
            if store != Some(corporation) {
                return Err(Error::Invalid("this station has no store for that corporation"));
            }
            let points: i64 = tx
                .prepare_cached("SELECT amount FROM character_loyalty_points WHERE character_id=?1 AND corporation_id=?2")?.query_row(params![character, corporation],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(0);
            if points < offer.lp_cost {
                return Err(Error::Invalid("not enough loyalty points"));
            }
            if offer.lp_cost > 0 {
                tx.prepare_cached("UPDATE character_loyalty_points SET amount=amount-?3 WHERE character_id=?1 AND corporation_id=?2")?.execute(params![character, corporation, offer.lp_cost],
                )?;
            }
            let balance_minor = if offer.isk_minor > 0 {
                wallet_ledger::post_service_payment(
                    &tx,
                    &profile,
                    wallet_ledger::ServicePayment {
                        ref_type: REF_LP_STORE,
                        owner_to: corporation,
                        reference_id: Some(i64::from(offer.type_id)),
                        amount_minor: offer.isk_minor,
                        occurred_filetime: id(request.now_filetime)?,
                    },
                )?
            } else {
                profile.wallet_balance
            };
            let check = characters::StaticIdCheck::load(&tx)?;
            let item_id = characters::allocate_skill_item(&tx, &check)?;
            tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?.execute(params![item_id, offer.type_id, character, station, offer.quantity],
            )?;
            tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,0)")?.execute(params![item_id, HANGAR_FLAG],
            )?;
            tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([item_id])?;
            // A store-bought hull is pristine, so it can be assembled and boarded.
            let is_ship: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM static_cache_600004 t JOIN static_cache_600002 g ON g.groupID=t.groupID WHERE t.typeID=?1 AND g.categoryID=6)")?.query_row([offer.type_id],
                |row| row.get(0),
            )?;
            if is_ship {
                tx.prepare_cached("INSERT INTO docked_ship_initializations VALUES(?1,?2,1,NULL,1,1,1,0.0,0.0,0,0)")?.execute(params![item_id, character],
                )?;
            }
            tx.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([character],
            )?;
            let purchase = LoyaltyPurchase {
                item: InventoryItem {
                    item: crate::Item {
                        id: item_id as u64,
                        type_id: u64::from(offer.type_id),
                        owner_id: request.character_id,
                        location_id: request.station_id,
                        quantity: u64::from(offer.quantity),
                    },
                    flag_id: HANGAR_FLAG as u32,
                    encoded_singleton: 0,
                },
                balance_minor,
            };
            let reservation = prepare(&purchase)?;
            tx.commit()?;
            Ok(LoyaltyPurchaseCommit {
                purchase,
                reservation,
            })
        })
    }

    /// `/lp`: add points with the docked station's owner, the corporation whose
    /// store this station runs. Returns that corporation and the new balance.
    pub fn grant_loyalty_points<P, F>(
        &self,
        request: StationServiceRequest,
        amount: i64,
        prepare: F,
    ) -> Result<(u64, i64, P)>
    where
        P: Send + 'static,
        F: FnOnce(u64) -> Result<P> + Send + 'static,
    {
        if amount <= 0 || amount > MAX_LOYALTY_POINTS {
            return Err(Error::Invalid("invalid loyalty point amount"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            context(&tx, request)?;
            let character = id(request.character_id)?;
            let corporation = station_owner(&tx, id(request.station_id)?)?;
            let current: i64 = tx
                .prepare_cached("SELECT amount FROM character_loyalty_points WHERE character_id=?1 AND corporation_id=?2")?.query_row(params![character, corporation],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(0);
            let total = current
                .checked_add(amount)
                .filter(|total| *total <= MAX_LOYALTY_POINTS)
                .ok_or(Error::Invalid("loyalty point balance range"))?;
            tx.prepare_cached("INSERT INTO character_loyalty_points VALUES(?1,?2,?3)
                 ON CONFLICT(character_id,corporation_id) DO UPDATE SET amount=excluded.amount")?.execute(params![character, corporation, total],
            )?;
            tx.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([character],
            )?;
            let reservation = prepare(corporation as u64)?;
            tx.commit()?;
            Ok((corporation as u64, total, reservation))
        })
    }

    /// Requested items the pilot can bring to this station's repair shop.
    pub fn repairable_items_snapshot(
        &self,
        request: StationServiceRequest,
        items: Vec<u64>,
    ) -> Result<RepairSnapshot> {
        if items.len() > MAX_REPAIR_ITEMS {
            return Err(Error::Invalid("too many items to quote"));
        }
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = context(&tx, request)?;
            let character = id(request.character_id)?;
            let station = id(request.station_id)?;
            let mut found = Vec::with_capacity(items.len());
            let mut wanted = Vec::with_capacity(items.len());
            for asked in items {
                wanted.push((asked, asked));
                let mut fitted = tx.prepare_cached("SELECT module_id FROM fitted_module_states WHERE ship_id=?1 AND damage>0 ORDER BY module_id")?;
                for module in fitted.query_map([id(asked)?], |row| row.get::<_, i64>(0))? {
                    wanted.push((asked, module? as u64));
                }
            }
            for (asked, item) in wanted {
                let (type_id, state) = repairable(&tx, character, station, id(item)?)?.ok_or(Error::NotFound)?;
                let (hull_damage, armor_damage) = state.damage();
                let base_price: Option<f64> = tx
                    .prepare_cached("SELECT basePrice FROM static_cache_600004 WHERE typeID=?1")?
                    .query_row([type_id], |row| row.get(0))
                    .optional()?
                    .flatten();
                found.push(RepairableItem {
                    asked,
                    item_id: item,
                    type_id: u32::try_from(type_id)
                        .map_err(|_| Error::Integrity("item type exceeds target range".into()))?,
                    hull_damage,
                    armor_damage,
                    base_price: base_price.filter(|p| p.is_finite() && *p > 0.0).map_or(0.0, |p| p / BASE_PRICE_PER_ISK),
                });
            }
            tx.commit()?;
            Ok(RepairSnapshot {
                profile,
                items: found,
            })
        })
    }

    /// The station repair shop (`RepairItems`): in one transaction, each quoted
    /// ship's damage is checked unchanged, the pilot pays `paid_minor` (at most the
    /// total, to the station's owner) and every ship is repaired by the share of
    /// the total paid, hull and armor alike. Nothing is charged or changed when
    /// nothing is damaged or nothing is paid.
    pub fn repair_ships<P, F>(
        &self,
        request: StationServiceRequest,
        lines: Vec<RepairLine>,
        paid_minor: i64,
        prepare: F,
    ) -> Result<RepairCommit<P>>
    where
        P: Send + 'static,
        F: FnOnce(i64) -> Result<P> + Send + 'static,
    {
        if lines.len() > MAX_REPAIR_ITEMS || paid_minor < 0 {
            return Err(Error::Invalid("repair request out of range"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = context(&tx, request)?;
            let (character, station) = (id(request.character_id)?, id(request.station_id)?);
            let shop: bool = tx
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM static_npcStations s JOIN static_cache_2209999 o ON o.operationID=s.operationID
                     WHERE s.stationID=?1 AND (o.serviceMask & ?2)<>0)")?
                .query_row(params![station, REPAIR_SERVICE], |row| row.get(0))?;
            if !shop {
                return Err(Error::Invalid("this station has no repair facilities"));
            }
            let mut damaged = Vec::with_capacity(lines.len());
            let mut total = 0.0;
            for line in &lines {
                let (_, state) = repairable(&tx, character, station, id(line.item_id)?)?.ok_or(Error::NotFound)?;
                let (hull, armor) = state.damage();
                if hull != line.hull_damage || armor != line.armor_damage {
                    return Err(Error::Conflict("repair quote changed"));
                }
                if !line.minor_per_unit.is_finite() || line.minor_per_unit < 0.0 {
                    return Err(Error::Invalid("repair price out of range"));
                }
                if hull + armor > 0.0 {
                    total += (hull + armor) * line.minor_per_unit;
                    damaged.push((line.item_id, state));
                }
            }
            let due = total.ceil() as i64;
            let charged = paid_minor.min(due);
            let share = if due == 0 { 1.0 } else { charged as f64 / due as f64 };
            if damaged.is_empty() || share <= 0.0 {
                return Ok(RepairCommit { repaired: Vec::new(), charged_minor: 0, reservation: None });
            }
            let mut repaired = Vec::with_capacity(damaged.len());
            for (item_id, state) in damaged {
                let item = id(item_id)?;
                let (hull, armor) = state.damage();
                let after = if share >= 1.0 { (0.0, 0.0) } else { (hull * (1.0 - share), armor * (1.0 - share)) };
                match state {
                    Repairable::Ship { .. } => tx
                        .prepare_cached("UPDATE docked_ship_initializations SET hull_damage=?3,armor_damage=?4 WHERE character_id=?1 AND ship_id=?2")?
                        .execute(params![character, item, after.0, after.1])?,
                    Repairable::Fitted { .. } => tx
                        .prepare_cached("UPDATE fitted_module_states SET damage=?2,revision=revision+1 WHERE module_id=?1")?
                        .execute(params![item, after.0])?,
                    Repairable::Loose(_) if after.0 > 0.0 => {
                        tx.prepare_cached("UPDATE module_damage SET damage=?2 WHERE item_id=?1")?.execute(params![item, after.0])?
                    }
                    Repairable::Loose(_) => tx.prepare_cached("DELETE FROM module_damage WHERE item_id=?1")?.execute([item])?,
                };
                let ship = match state { Repairable::Fitted { ship, .. } => Some(ship as u64), _ => None };
                repaired.push(ShipRepair { item_id, ship, before: (hull, armor), after });
            }
            let reservation = if charged > 0 {
                let balance_minor = wallet_ledger::post_service_payment(
                    &tx,
                    &profile,
                    wallet_ledger::ServicePayment {
                        ref_type: REF_REPAIR_BILL,
                        owner_to: station_owner(&tx, station)?,
                        reference_id: Some(station),
                        amount_minor: charged,
                        occurred_filetime: id(request.now_filetime)?,
                    },
                )?;
                Some(prepare(balance_minor)?)
            } else {
                None
            };
            tx.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([character])?;
            tx.commit()?;
            Ok(RepairCommit { repaired, charged_minor: charged, reservation })
        })
    }

    pub fn loyalty_snapshot(
        &self,
        request: StationServiceRequest,
        corporation_id: Option<u64>,
    ) -> Result<LoyaltySnapshot> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = characters::snapshot_in_transaction(
                &tx,
                id(request.account_id)?,
                id(request.character_id)?,
            )?;
            if profile.context_revision != request.expected_context_revision {
                return Err(Error::Conflict("loyalty context changed"));
            }
            let character = id(request.character_id)?;
            let corporation = corporation_id.map(id).transpose()?;
            let balances = {
                let mut statement = tx.prepare_cached("SELECT corporation_id,amount FROM character_loyalty_points
                     WHERE character_id=?1 AND (?2 IS NULL OR corporation_id=?2)
                     ORDER BY corporation_id")?;
                let rows = statement.query_map(params![character, corporation], |row| {
                    Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)?))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            tx.commit()?;
            Ok(LoyaltySnapshot { profile, balances })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    use tempfile::tempdir;

    #[test]
    fn repair_snapshot_refuses_items_outside_the_pilots_hangar() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("services.sqlite"))?;
        let created = db.create_character_transaction(command(1, "Service Pilot", 1))?;
        let profile = db.character_state_snapshot(1, created.character_id)?;
        let request = StationServiceRequest {
            account_id: 1,
            character_id: created.character_id,
            expected_context_revision: profile.context_revision,
            station_id: profile.docked_station()?,
            now_filetime: 1,
        };
        assert!(matches!(
            db.repairable_items_snapshot(request, vec![800_000_099]),
            Err(Error::NotFound)
        ));
        assert!(matches!(
            db.repairable_items_snapshot(request, vec![1; MAX_REPAIR_ITEMS + 1]),
            Err(Error::Invalid(_))
        ));
        assert!(db.loyalty_snapshot(request, None)?.balances.is_empty());
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn a_repair_checks_its_quote_and_its_price_before_it_repairs() -> Result<()> {
        let dir = tempdir()?;
        let db = fixture(&dir.path().join("repair.sqlite"))?;
        let created = db.create_character_transaction(command(1, "Repair Pilot", 1))?;
        let profile = db.character_state_snapshot(1, created.character_id)?;
        let (character, ship, station) = (created.character_id as i64, profile.ship_item_id as i64, profile.docked_station()? as i64);
        db.call(move |conn| {
            conn.execute_batch(&format!(
                "CREATE TABLE static_npcStations(stationID INTEGER,operationID INTEGER,ownerID INTEGER);
                 CREATE TABLE static_cache_2209999(operationID INTEGER,serviceMask INTEGER);
                 CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER,basePrice INTEGER);
                 INSERT INTO static_npcStations VALUES({station},1,1000035);
                 INSERT INTO static_cache_2209999 VALUES(1,{REPAIR_SERVICE});
                 UPDATE docked_ship_initializations SET hull_damage=100.0,armor_damage=50.0 WHERE ship_id={ship} AND character_id={character};"
            ))?;
            Ok(())
        })?;
        let request = StationServiceRequest {
            account_id: 1,
            character_id: created.character_id,
            expected_context_revision: profile.context_revision,
            station_id: station as u64,
            now_filetime: 1,
        };
        let line = |hull: f64, minor_per_unit: f64| RepairLine { item_id: ship as u64, hull_damage: hull, armor_damage: 50.0, minor_per_unit };
        let prepare = |_: i64| -> Result<()> { Ok(()) };
        // A stale quote and a pilot who cannot pay change nothing.
        assert!(matches!(db.repair_ships(request, vec![line(90.0, 0.0)], 0, prepare), Err(Error::Conflict(_))));
        assert!(matches!(db.repair_ships(request, vec![line(100.0, 4_000.0)], 600_000, prepare), Err(Error::InsufficientIsk { .. })));
        // Nothing paid for a priced repair: nothing happens.
        let none = db.repair_ships(request, vec![line(100.0, 10.0)], 0, prepare)?;
        assert!(none.repaired.is_empty() && none.reservation.is_none());
        // A free repair (no base price) repairs hull and armor and charges nothing.
        let free = db.repair_ships(request, vec![line(100.0, 0.0)], 0, prepare)?;
        assert_eq!(free.repaired, vec![ShipRepair { item_id: ship as u64, ship: None, before: (100.0, 50.0), after: (0.0, 0.0) }]);
        assert_eq!((free.charged_minor, free.reservation.is_none()), (0, true));
        let quote = db.repairable_items_snapshot(request, vec![ship as u64])?;
        assert_eq!((quote.items[0].hull_damage, quote.items[0].armor_damage), (0.0, 0.0));
        db.shutdown()?;
        Ok(())
    }
}

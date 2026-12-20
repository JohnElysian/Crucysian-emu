//! Moving, merging and splitting a pilot's stacks, docked or in space. Each bounded
//! chunk is one writer turn, and its notification is reserved before commit, so
//! one pilot's large selection cannot hold the writer away from anyone else. In
//! space the pilot reaches its own hull and, within loot range, the jetcans and
//! wrecks the system has just confirmed (`space_cargo.rs`).
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters, id, inventory::InventoryItem,
    space_cargo::{self, ContainerKind, LootPermit},
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::BTreeMap;

/// Stacks per writer turn. Measured on the working universe (5,518 stacks between an
/// office and a hangar): about 60 us a stack, so a full chunk holds the writer under
/// 10 ms and any other pilot's change waits at most that long behind a mass move.
pub const MOVE_CHUNK_ITEMS: usize = 128;
/// Stacks per writer turn in space, where a take changes owner and a crossing of a
/// hull or can also writes audit rows. Measured (`loot_all_timing`,
/// 4 Dec 2026): about 45 us a stack over about 0.9 ms of fixed work. 24 stacks had a
/// median near 2 ms but reached 2.6-2.9 ms at their slowest on an idle machine, over
/// the 2.5 ms writer bar; 16 keeps the slowest turn under it.
pub const SPACE_CUSTODY_CHUNK_ITEMS: usize = 16;
const MAX_STACK_SCAN: i64 = 10_000;
const MAX_STACK: i64 = i32::MAX as i64;
// Target const.flagNone, flagHangar and flagCargo.
const NO_FLAG: i64 = 0;
const HANGAR_FLAG: i64 = 4;
const CARGO_FLAG: i64 = crucysian_domain::flags::CARGO as i64;
const DRONE_BAY_FLAG: i64 = crucysian_domain::flags::DRONE_BAY as i64;
const ORE_HOLD_FLAG: i64 = crucysian_domain::flags::SPECIALIZED_ORE_HOLD as i64;
const SHIP_CATEGORY: i64 = 6;
/// Target `const.categoryDrone` (01750:154): only drones go in a drone bay
/// (`ItemCannotBeInDroneBay`; the client filters drops the same way, 00765:103-118).
const DRONE_CATEGORY: i64 = 18;
/// Target `const.categoryAsteroid` (01750:144): ore and ice, all an ore hold takes.
pub const ASTEROID_CATEGORY: i64 = 25;
/// Target `const.attributeCapacity` and `attributeDroneCapacity` (01750:1185, 1310):
/// a hull's cargo and drone bay volumes.
pub const CARGO_CAPACITY_ATTRIBUTE: u32 = 38;
pub const DRONE_CAPACITY_ATTRIBUTE: u32 = 283;
/// Target `const.attributeSpecialOreHoldCapacity` (01750:1679): a hull's ore hold volume.
pub const ORE_HOLD_CAPACITY_ATTRIBUTE: u32 = 1556;
// Target const.corpRoleHangarCanQuery1 and corpRoleHangarCanTake1; the rest follow.
const ROLE_HANGAR_QUERY_1: i64 = 1_048_576;
const ROLE_HANGAR_TAKE_1: i64 = 8192;
/// Target cfg.__containergroups__ that hold player items.
const CONTAINER_GROUPS: [i64; 4] = [12, 340, 448, 649];
/// Target const.typeBHMegaCargoShip keeps its real volume when packaged.
const BH_MEGA_CARGO_SHIP: i64 = 11019;
pub(super) const SPACE_MARGIN: f64 = 1e-7;
/// The client limits names to 100 characters, or 20 for a ship (00803:5774-5777).
const MAX_LABEL_CHARS: usize = 100;

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub enum MoveRejection {
    #[error("the active ship cannot be moved")]
    ActiveShip,
    #[error("an item cannot be placed inside itself")]
    InsideItself,
    #[error("assembled ships do not fit in cargo")]
    AssembledShip,
    /// `CargoContainerUnsuitableForItem {groupName}`: the item's group.
    #[error("this container cannot hold that item")]
    ContainerUnsuitable { group: u32 },
    #[error("the item is not a usable container")]
    NotAContainer,
    /// `ContainerAddFailedItemChanged {item, container}`: both `{[item]x.name}`
    /// tokens, the item's type and the container's (see `changed`).
    #[error("the item changed before it could move")]
    ItemChanged { item: u32, container: u32 },
    /// `ContainerAddFailedMergeeChanged {item, container}`, the same way.
    #[error("the destination stack changed")]
    MergeeChanged { item: u32, container: u32 },
    /// A flag the destination does not have (the client never sends one).
    #[error("the destination has no such flag")]
    UnknownFlag,
    #[error("only drones go in a drone bay")]
    NotADrone,
    #[error("only raw ore and ice go in an ore hold")]
    NotOre,
    /// Nothing is put into a wreck (refused with fixed text).
    #[error("a wreck takes nothing in")]
    IntoWreck,
    /// An in-space container destroyed or gone from the system:
    /// `CargoContainerNotFound {item}` names its type.
    #[error("the container is gone")]
    ContainerGone { type_id: u32 },
    /// `ShpJettisonPending {eta}`: the pilot's last jettison was too recent; the
    /// next is allowed this many simulation ticks (100 ns) from now
    /// (`space_cargo::JETTISON_INTERVAL`).
    #[error("jettison is cooling down")]
    JettisonPending { remaining: i64 },
    /// `CannotJettisonItem {typeID}`: only the pilot's own items in its active
    /// ship's cargo hold go out, and never plastic wrap (00803:291, 327, 609-610).
    #[error("the item cannot be jettisoned")]
    CannotJettison { type_id: u32 },
    #[error("singleton items cannot be merged")]
    SingletonMerge,
    #[error("only packaged hangar stacks can be split")]
    SplitNotInHangar,
    #[error("invalid split quantity")]
    SplitQuantity,
    /// A fitting slot is reached only through a fitting change (`fitting.rs`).
    #[error("fitting slots change only through fitting")]
    FittingSlot,
    /// Not enough room in `flag` of `location`: the drone bay's refusal is its own
    /// message (`NotEnoughDroneBaySpace`), any other hold's `NotEnoughCargoSpace`.
    #[error("not enough cargo space")]
    NotEnoughSpace {
        volume: f64,
        available: f64,
        capacity: f64,
        location: u64,
        flag: u32,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct MoveRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    /// The pilot's station, or None in space (where only its ship's holds are reached).
    pub station_id: Option<u64>,
    pub now_filetime: u64,
    /// Simulation time of the move: a merged stack's destruction is journaled at it.
    pub at_sim_time: i64,
    /// In space: the containers the pilot's system has just confirmed within loot
    /// range for this request (0 = none). Storage reaches no other in-space
    /// container; the range is the system's to check, existence and custody
    /// storage's.
    pub reached: [u64; 2],
    /// The active hull's evaluated cargo capacity, for a take that passes through
    /// the cargo on its way elsewhere; None: the type's.
    pub cargo_capacity: Option<f64>,
}
impl MoveRequest {
    fn reaches(&self, item: i64) -> bool {
        item > 0 && self.reached.contains(&(item as u64))
    }
}
/// What a move did to an in-space container, told to its system
/// and to the law once the move has committed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpaceCustody {
    pub container: u64,
    pub kind: ContainerKind,
    /// How the pilot took from it; None when nothing was taken out.
    pub permit: Option<LootPermit>,
    /// A wreck this move left empty (it stays, `isEmpty`).
    pub emptied: bool,
    /// That wreck's expiry, shortened to its type's empty life.
    pub expires_sim: Option<i64>,
    /// A jetcan this move left empty: destroyed with it, in the same transaction.
    pub destroyed: bool,
}
#[derive(Clone, Copy, Debug)]
pub enum MoveTarget {
    Hangar,
    Item {
        item_id: u64,
        flag: Option<u32>,
        /// The hull's evaluated capacity. Without it, the type's own applies.
        capacity: Option<f64>,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ItemMove {
    pub item_id: u64,
    pub source_id: u64,
    pub quantity: Option<u64>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ItemMerge {
    pub source_id: u64,
    pub destination_id: u64,
    pub quantity: u64,
}
#[derive(Clone, Debug)]
pub struct RelocatedItem {
    pub item: InventoryItem,
    pub from_location: u64,
    pub from_flag: u32,
    pub from_owner: u64,
}
#[derive(Default)]
pub struct MoveReceipt {
    pub moved: Vec<RelocatedItem>,
    pub created: Vec<InventoryItem>,
    pub resized: Vec<(InventoryItem, u64)>,
    pub retired: Vec<RelocatedItem>,
    /// The other members of a corporation whose hangar this touched: their windows
    /// show it too, so they hear of it once the move has committed.
    pub peers: Vec<u64>,
    /// A trade this move took something out of, and who is in it.
    pub trade_reset: Option<(i64, [i64; 2])>,
    /// The in-space containers this move took from or put into (at most two).
    pub space: Vec<SpaceCustody>,
    /// The can a jettison just created, for its system to show.
    pub jettisoned: Option<space_cargo::SpaceContainer>,
}
impl MoveReceipt {
    fn note_space(&mut self, container: i64, kind: ContainerKind, permit: Option<LootPermit>) {
        let container = container as u64;
        match self.space.iter_mut().find(|c| c.container == container) {
            Some(custody) => custody.permit = space_cargo::merge_permits(custody.permit, permit),
            None => self.space.push(SpaceCustody { container, kind, permit, emptied: false, expires_sim: None, destroyed: false }),
        }
    }
}
pub struct MoveCommit<P> {
    pub receipt: MoveReceipt,
    pub reservation: P,
}

/// Target cfg.__containerVolumes__ for packaged hulls (00682:503).
fn packaged_ship_volume(group: i64) -> Option<f64> {
    Some(match group {
        29 | 31 | 1022 => 500.0,
        25 | 237 | 324 | 830 | 831 | 834 | 893 => 2_500.0,
        463 | 543 => 3_750.0,
        420 | 541 => 5_000.0,
        26 | 358 | 832 | 833 | 894 | 906 | 963 => 10_000.0,
        419 | 540 => 15_000.0,
        28 | 380 => 20_000.0,
        27 | 381 | 898 | 900 => 50_000.0,
        941 => 500_000.0,
        485 | 513 | 547 | 659 | 883 | 902 => 1_000_000.0,
        30 => 10_000_000.0,
        _ => return None,
    })
}
pub(crate) fn unit_volume(type_id: i64, group: i64, category: i64, singleton: i64, volume: f64) -> f64 {
    if category == SHIP_CATEGORY && singleton == 0 && type_id != BH_MEGA_CARGO_SHIP {
        packaged_ship_volume(group).unwrap_or(volume)
    } else {
        volume
    }
}

/// Courier wraps occupy the volume of their contents (360229, 00682:314).
pub(crate) fn item_unit_volume(
    tx: &Transaction<'_>,
    item: i64,
    type_id: i64,
    group: i64,
    category: i64,
    singleton: i64,
    volume: f64,
) -> rusqlite::Result<f64> {
    if type_id == PLASTIC_WRAP_TYPE {
        let recorded = tx
            .prepare_cached("SELECT volume FROM player_contracts WHERE crate_id=?1")?
            .query_row([item], |r| r.get(0))
            .optional()?;
        if let Some(recorded) = recorded {
            return Ok(recorded);
        }
    }
    Ok(unit_volume(type_id, group, category, singleton, volume))
}

struct Stack {
    type_id: i64,
    owner: i64,
    location: i64,
    quantity: i64,
    flag: i64,
    singleton: i64,
    group: i64,
    category: i64,
    volume: f64,
    capacity: f64,
}
impl Stack {
    fn is_container_group(&self) -> bool {
        CONTAINER_GROUPS.contains(&self.group)
    }
    fn row(&self, item: u64, location: u64, flag: i64, quantity: i64) -> InventoryItem {
        InventoryItem {
            item: crate::Item {
                id: item,
                type_id: self.type_id as u64,
                owner_id: self.owner as u64,
                location_id: location,
                quantity: quantity as u64,
            },
            flag_id: flag as u32,
            encoded_singleton: self.singleton as u64,
        }
    }
}
fn read_stack(tx: &Transaction<'_>, item: i64) -> Result<Stack> {
    let row = tx
        .prepare_cached(
            "SELECT i.type_id,i.owner_id,i.location_id,i.quantity,m.flag_id,m.encoded_singleton,t.groupID,g.categoryID,t.volume,t.capacity
             FROM items i JOIN item_metadata m ON m.item_id=i.id
             JOIN static_cache_600004 t ON t.typeID=i.type_id JOIN static_cache_600002 g ON g.groupID=t.groupID
             WHERE i.id=?1 AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones x WHERE x.item_id=i.id) AND NOT EXISTS(SELECT 1 FROM item_destructions d WHERE d.item_id=i.id)",
        )?
        .query_row([item], |r| {
            let (type_id, singleton, group, category) = (r.get(0)?, r.get(5)?, r.get(6)?, r.get(7)?);
            Ok(Stack {
                type_id,
                owner: r.get(1)?,
                location: r.get(2)?,
                quantity: r.get(3)?,
                flag: r.get(4)?,
                singleton,
                group,
                category,
                volume: item_unit_volume(tx, item, type_id, group, category, singleton, r.get(8)?)?,
                capacity: r.get(9)?,
            })
        })
        .optional()?;
    row.ok_or(Error::NotFound)
}
pub(crate) fn context(tx: &Transaction<'_>, request: MoveRequest) -> Result<CharacterStateSnapshot> {
    let profile = characters::snapshot_in_transaction(
        tx,
        id(request.account_id)?,
        id(request.character_id)?,
    )?;
    if profile.context_revision != request.expected_context_revision
        || profile.station_id != request.station_id
        || profile.delete_prepare_time.is_some_and(|time| time > 0)
    {
        return Err(Error::Conflict("item move context changed"));
    }
    Ok(profile)
}
/// An office or its folder, seen by a member of its corporation standing in its station.
#[derive(Clone, Copy)]
struct Office {
    corporation: i64,
    roles: i64,
    folder: bool,
}
/// The offices one move transaction has looked up, by location: a chunk's stacks share
/// their source, so the office and the mover's roles there are read once, not per stack.
#[derive(Default)]
struct OfficeCache(Vec<(i64, Option<Office>)>);

/// Prepared facts live for one immediate move transaction, never across commits.
/// Allocation ranges are loaded lazily; every new ID still checks current
/// sequences, world reservations and actual static collisions.
struct MoveResources {
    request: MoveRequest,
    offices: OfficeCache,
    allocation: Option<characters::StaticIdCheck>,
    /// Names this transaction's audit rows, drawn on first use.
    audit: Option<String>,
    /// The audit rows of this transaction, written together by `finish`.
    audited: Vec<AuditRow>,
    /// Audit custody crossings as a jettison rather than a stow.
    jettison: bool,
    /// The in-space containers this transaction has found standing: a chunk's
    /// stacks share their container, so its row is read once, not per stack.
    standing: Vec<space_cargo::SpaceContainer>,
}
impl MoveResources {
    fn new(request: MoveRequest) -> Self {
        Self {
            request,
            offices: OfficeCache::default(),
            allocation: None,
            audit: None,
            audited: Vec::new(),
            jettison: false,
            standing: Vec::new(),
        }
    }
    /// `space_cargo::live` for a container this request reached, read once per
    /// transaction (nothing else changes it before the transaction settles).
    fn standing(&mut self, tx: &Transaction<'_>, system: i64, container: i64) -> Result<space_cargo::SpaceContainer> {
        if let Some(found) = self.standing.iter().find(|found| found.item_id == container as u64) {
            return Ok(*found);
        }
        let found = space_cargo::live(tx, system, container, self.request.at_sim_time)?;
        self.standing.push(found);
        Ok(found)
    }
    /// Write the transaction's audit rows: two statements for the whole chunk
    /// instead of two per stack.
    fn finish(&mut self, tx: &Transaction<'_>) -> Result<()> {
        if self.audited.is_empty() {
            return Ok(());
        }
        let mut rows = String::from("[");
        for (ordinal, row) in self.audited.drain(..).enumerate() {
            let AuditRow { op, item, from_owner, from_location, to_owner, to_location, type_id, quantity, singleton, from_flag, to_flag } = row;
            if ordinal > 0 {
                rows.push(',');
            }
            // `op` is `<kind>_<hex>_<n>`: nothing in it needs escaping.
            rows.push_str(&format!(
                "[\"{op}\",{item},{from_owner},{from_location},{to_owner},{to_location},{type_id},{quantity},{singleton},{from_flag},{to_flag}]"
            ));
        }
        rows.push(']');
        tx.prepare_cached("INSERT INTO item_moves SELECT value->>0,value->>1,value->>2,value->>3,value->>4,value->>5 FROM json_each(?1)")?
            .execute([&rows])?;
        tx.prepare_cached("INSERT INTO item_move_metadata SELECT value->>0,value->>6,value->>7,value->>8,value->>9,value->>10 FROM json_each(?1)")?
            .execute([&rows])?;
        Ok(())
    }
}
/// One `item_moves` row and its metadata, held until the transaction's `finish`.
struct AuditRow {
    op: String,
    item: i64,
    from_owner: i64,
    from_location: i64,
    to_owner: i64,
    to_location: i64,
    type_id: i64,
    quantity: i64,
    singleton: i64,
    from_flag: i64,
    to_flag: i64,
}
impl OfficeCache {
    fn at(
        &mut self,
        tx: &Transaction<'_>,
        profile: &CharacterStateSnapshot,
        location: i64,
    ) -> Result<Option<Office>> {
        if let Some((_, office)) = self.0.iter().find(|(seen, _)| *seen == location) {
            return Ok(*office);
        }
        let office = office_at(tx, profile, location)?;
        self.0.push((location, office));
        Ok(office)
    }
}
/// Target `rolesByFlag` (00632:152): which division a hangar flag is, from zero.
fn division_of(flag: i64) -> Option<u32> {
    match flag {
        HANGAR_FLAG => Some(0),
        116..=121 => Some((flag - 115) as u32),
        _ => None,
    }
}
impl Office {
    fn can_query(&self, flag: i64) -> bool {
        division_of(flag).is_some_and(|d| self.roles & (ROLE_HANGAR_QUERY_1 << d) != 0)
    }
    fn can_take(&self, flag: i64) -> bool {
        division_of(flag).is_some_and(|d| self.roles & (ROLE_HANGAR_TAKE_1 << d) != 0)
    }
}
fn office_at(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    item: i64,
) -> Result<Option<Office>> {
    // A station's folder holds every corporation's office there: the caller sees their own.
    let own = id(profile.corporation_id)?;
    let found: Option<(i64, i64, i64)> = tx
        .prepare_cached("SELECT corporation_id,station_id,office_id FROM station_office_leases WHERE (office_id=?1 OR office_folder_id=?1) AND corporation_id=?2")?.query_row(params![item, own],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((corporation, station, office)) = found else {
        let another: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM station_office_leases WHERE office_id=?1 OR office_folder_id=?1)")?.query_row([item],
            |r| r.get(0),
        )?;
        return if another { Err(Error::NotFound) } else { Ok(None) };
    };
    if station != id(profile.docked_station()?)? {
        return Err(Error::NotFound);
    }
    Ok(Some(Office {
        corporation,
        roles: super::player_corporations::local_roles(tx, id(profile.character_id)?, station)?,
        folder: office != item,
    }))
}
/// What a pilot may list of an office: its owner, and the flags their roles show them.
pub(crate) struct OfficeView {
    pub(crate) corporation: i64,
    pub(crate) flags: Vec<i64>,
}
pub(crate) fn office_view(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    item: i64,
) -> Result<Option<OfficeView>> {
    Ok(office_at(tx, profile, item)?.map(|office| OfficeView {
        corporation: office.corporation,
        flags: if office.folder {
            vec![NO_FLAG]
        } else {
            [HANGAR_FLAG, 116, 117, 118, 119, 120, 121]
                .into_iter()
                .filter(|flag| office.can_query(*flag))
                .collect()
        },
    }))
}
/// An assembled ship or cargo container the pilot can reach from this station:
/// in the hangar, inside the cargo of an owned ship in the hangar, or in an office
/// division their roles open. In space: its own active ship and the containers in
/// its holds (an in-space container is reached only through the system's range
/// check, `MoveRequest::reached`, or listed through `require_reachable`).
fn reachable_container(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    item: i64,
) -> Result<Stack> {
    let character = id(profile.character_id)?;
    let container = read_stack(tx, item)?;
    let Some(station) = profile.station_id else {
        // In space the pilot reaches its own active ship and the containers in its
        // holds, nothing else.
        let ship = id(profile.ship_item_id)?;
        if container.owner != character
            || !(item == ship || container.location == ship)
        {
            return Err(Error::NotFound);
        }
        if container.singleton == 0
            || !(container.category == SHIP_CATEGORY || container.is_container_group())
        {
            return Err(MoveRejection::NotAContainer.into());
        }
        return Ok(container);
    };
    let station = id(station)?;
    let corporate = container.owner != character
        && container.owner == id(profile.corporation_id)?
        && container.location != station;
    if container.owner != character && !corporate {
        return Err(Error::NotFound);
    }
    if container.singleton == 0
        || !(container.category == SHIP_CATEGORY || container.is_container_group())
    {
        return Err(MoveRejection::NotAContainer.into());
    }
    if container.location != station {
        if let Some(office) = office_at(tx, profile, container.location)? {
            if !office.can_query(container.flag) {
                return Err(Error::Refused("CrpAccessDenied"));
            }
            return Ok(container);
        }
        let parent = read_stack(tx, container.location)?;
        if parent.owner != container.owner
            || parent.location != station
            || parent.category != SHIP_CATEGORY
        {
            return Err(Error::NotFound);
        }
    }
    Ok(container)
}
struct Place {
    location: i64,
    flag: i64,
    capacity: Option<f64>,
    container: Option<i64>,
    is_ship: bool,
    /// Who ends up owning what lands here.
    owner: i64,
    office: Option<i64>,
    /// An in-space container this place is.
    space: Option<ContainerKind>,
}
impl Place {
    fn is_cargo_of(&self, ship: i64) -> bool {
        self.location == ship && self.flag == CARGO_FLAG
    }
}
/// The type of an item or a station, as a refusal names its container.
fn type_of(tx: &Transaction<'_>, item: i64) -> Result<i64> {
    tx.prepare_cached("SELECT type_id FROM items WHERE id=?1 UNION ALL SELECT typeID FROM static_npcStations WHERE stationID=?1 LIMIT 1")?
        .query_row([item], |r| r.get(0))
        .optional()?
        .ok_or(Error::NotFound)
}
/// `ContainerAddFailedItemChanged` (`...MergeeChanged` with `mergee`) for this item
/// and the container it was to go into: both tokens are `{[item]x.name}`, a type
/// (sent with their parameters). A type that cannot
/// be read is 0, and the refusal then names nothing.
pub(crate) fn changed(tx: &Transaction<'_>, mergee: bool, item: i64, container: i64) -> Error {
    let type_or_zero = |of: i64| type_of(tx, of).ok().and_then(|t| u32::try_from(t).ok()).unwrap_or(0);
    let (item, container) = (type_or_zero(item), type_or_zero(container));
    if mergee {
        MoveRejection::MergeeChanged { item, container }.into()
    } else {
        MoveRejection::ItemChanged { item, container }.into()
    }
}
/// A type's dogma attribute as the static data gives it: the type's own value, else
/// the attribute's default.
pub(crate) fn type_attribute(tx: &Transaction<'_>, type_id: i64, attribute: u32) -> Result<f64> {
    Ok(tx
        .prepare_cached("SELECT coalesce((SELECT value FROM static_cache_800006 WHERE typeID=?1 AND attributeID=?2),
             (SELECT defaultValue FROM static_cache_800004 WHERE attributeID=?2),0.0)")?
        .query_row(params![type_id, attribute], |r| r.get(0))?)
}
fn resolve_place(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    target: MoveTarget,
    request: &MoveRequest,
) -> Result<Place> {
    match target {
        MoveTarget::Hangar => {
            let station = id(profile.docked_station()?)?;
            Ok(Place {
                location: station,
                flag: HANGAR_FLAG,
                capacity: None,
                container: None,
                is_ship: false,
                owner: id(profile.character_id)?,
                office: None,
                space: None,
            })
        }
        MoveTarget::Item {
            item_id,
            flag,
            capacity,
        } => {
            let item = id(item_id)?;
            if let Some(office) = office_at(tx, profile, item)? {
                if office.folder {
                    return Err(MoveRejection::NotAContainer.into());
                }
                let flag = flag.map_or(HANGAR_FLAG, i64::from);
                if division_of(flag).is_none() {
                    return Err(MoveRejection::UnknownFlag.into());
                }
                return Ok(Place {
                    location: item,
                    flag,
                    capacity: None,
                    container: Some(item),
                    is_ship: false,
                    owner: office.corporation,
                    office: Some(office.corporation),
                    space: None,
                });
            }
            if profile.is_in_space() && request.reaches(item) {
                // A jetcan within loot range: anyone may put into it, and what goes
                // in becomes its owner's (`Place.owner`).
                let found = space_cargo::live(tx, id(profile.solar_system_id)?, item, request.at_sim_time)?;
                if found.kind == ContainerKind::Wreck {
                    return Err(MoveRejection::IntoWreck.into());
                }
                let can = read_stack(tx, item)?;
                return Ok(Place {
                    location: item,
                    flag: NO_FLAG,
                    capacity: Some(capacity.unwrap_or(can.capacity)),
                    container: Some(item),
                    is_ship: false,
                    owner: can.owner,
                    office: None,
                    space: Some(found.kind),
                });
            }
            let container = reachable_container(tx, profile, item)?;
            let is_ship = container.category == SHIP_CATEGORY;
            let active = item_id == profile.ship_item_id;
            let (flag, capacity) = if !is_ship {
                (NO_FLAG, capacity.unwrap_or(container.capacity))
            } else if matches!(flag, None | Some(crucysian_domain::flags::CARGO)) {
                let evaluated = if active { capacity.or(request.cargo_capacity) } else { capacity };
                (CARGO_FLAG, evaluated.unwrap_or(container.capacity))
            } else if active && flag == Some(crucysian_domain::flags::DRONE_BAY) {
                let bay = match capacity {
                    Some(capacity) => capacity,
                    None => type_attribute(tx, container.type_id, DRONE_CAPACITY_ATTRIBUTE)?,
                };
                (DRONE_BAY_FLAG, bay)
            } else if flag == Some(crucysian_domain::flags::SPECIALIZED_ORE_HOLD) {
                let bay = match capacity {
                    Some(capacity) => capacity,
                    None => type_attribute(tx, container.type_id, ORE_HOLD_CAPACITY_ATTRIBUTE)?,
                };
                if bay <= 0.0 {
                    return Err(MoveRejection::UnknownFlag.into());
                }
                (ORE_HOLD_FLAG, bay)
            } else {
                return Err(MoveRejection::FittingSlot.into());
            };
            Ok(Place {
                location: item,
                flag,
                capacity: Some(capacity),
                container: Some(item),
                is_ship,
                owner: container.owner,
                office: None,
                space: None,
            })
        }
    }
}
fn used_volume(tx: &Transaction<'_>, place: &Place) -> Result<f64> {
    if place.capacity.is_none() {
        return Ok(0.0);
    }
    used_volume_at(tx, place.location, place.flag)
}

pub(crate) fn used_volume_at(tx: &Transaction<'_>, location: i64, flag: i64) -> Result<f64> {
    let mut statement = tx.prepare_cached("SELECT i.type_id,i.quantity,m.encoded_singleton,t.groupID,g.categoryID,t.volume,i.id
         FROM items i JOIN item_metadata m ON m.item_id=i.id
         JOIN static_cache_600004 t ON t.typeID=i.type_id JOIN static_cache_600002 g ON g.groupID=t.groupID
         WHERE i.location_id=?1 AND m.flag_id=?2")?;
    let rows = statement.query_map(params![location, flag], |r| {
        let (type_id, quantity, singleton, group, category, volume): (
            i64,
            i64,
            i64,
            i64,
            i64,
            f64,
        ) = (
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
        );
        Ok(
            item_unit_volume(tx, r.get(6)?, type_id, group, category, singleton, volume)?
                * quantity as f64,
        )
    })?;
    let mut used = 0.0;
    for row in rows {
        used += row?;
    }
    Ok(used)
}
/// Allow the same volume margin as a manual move. Subtracting a nearly full
/// hold from its capacity can lose more precision than the free volume carries.
pub(crate) fn units_that_fit(available: f64, unit: f64) -> u64 {
    if unit == 0.0 { return u64::MAX; }
    if available <= 0.0 { return 0; }
    ((available + SPACE_MARGIN) / unit).floor() as u64
}

fn reserve_space(place: &Place, used: &mut f64, volume: f64) -> Result<()> {
    if let Some(capacity) = place.capacity {
        let available = capacity - *used;
        if volume > available + SPACE_MARGIN {
            return Err(MoveRejection::NotEnoughSpace {
                volume,
                available: available.max(0.0),
                capacity,
                location: place.location as u64,
                flag: place.flag as u32,
            }
            .into());
        }
        *used += volume;
    }
    Ok(())
}
/// Whether `volume` more fits in this hold of `location` under `capacity` (the
/// hull's evaluated capacity); the same check every move into a hold makes.
pub(crate) fn check_hold_space(
    tx: &Transaction<'_>,
    location: i64,
    flag: i64,
    capacity: f64,
    volume: f64,
) -> Result<()> {
    let place = Place {
        location,
        flag,
        capacity: Some(capacity),
        container: Some(location),
        is_ship: true,
        owner: 0,
        office: None,
        space: None,
    };
    let mut used = used_volume(tx, &place)?;
    reserve_space(&place, &mut used, volume)
}
/// Changing a location or quantity invalidates metadata; restore its known facts.
pub(crate) fn set_stack(
    tx: &Transaction<'_>,
    item: i64,
    location: i64,
    quantity: i64,
    flag: i64,
    singleton: i64,
) -> Result<()> {
    tx.prepare_cached("UPDATE items SET location_id=?2,quantity=?3 WHERE id=?1")?
        .execute(params![item, location, quantity])?;
    restore_metadata(tx, item, flag, singleton)
}
/// Write an item's metadata back after an items write invalidated it.
pub(crate) fn restore_metadata(tx: &Transaction<'_>, item: i64, flag: i64, singleton: i64) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO item_metadata VALUES(?1,?2,?3) ON CONFLICT(item_id) DO UPDATE SET flag_id=excluded.flag_id,encoded_singleton=excluded.encoded_singleton",
    )?
    .execute(params![item, flag, singleton])?;
    Ok(())
}
/// Put a stack somewhere else without touching its size.
pub(crate) fn set_stack_keeping_quantity(
    tx: &Transaction<'_>,
    item: i64,
    location: i64,
    flag: i64,
    singleton: i64,
) -> Result<()> {
    let quantity: i64 = tx.prepare_cached("SELECT quantity FROM items WHERE id=?1")?.query_row([item], |r| r.get(0))?;
    set_stack(tx, item, location, quantity, flag, singleton)
}
pub(crate) fn bump_revision(tx: &Transaction<'_>, character: i64) -> Result<()> {
    tx.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([character],
    )?;
    Ok(())
}
fn new_stack(
    tx: &Transaction<'_>,
    source_id: i64,
    source: &Stack,
    place: &Place,
    quantity: i64,
    resources: &mut MoveResources,
) -> Result<InventoryItem> {
    if resources.allocation.is_none() {
        resources.allocation = Some(characters::StaticIdCheck::load(tx)?);
        crate::mark("static id ranges");
    }
    let check = resources.allocation.as_ref().expect("loaded allocation ranges");
    let item = characters::allocate_skill_item(tx, check)?;
    crate::mark("allocate item id");
    tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?.execute(params![item, source.type_id, place.owner, place.location, quantity],
    )?;
    tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,0)")?.execute(params![item, place.flag],
    )?;
    tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([item])?;
    // Only mission commodities can carry parcel provenance. Splitting an
    // accepted shipment preserves it on both halves.
    if source.category == 17 {
        tx.prepare_cached("INSERT INTO courier_parcels(item_id,assignment)
            SELECT ?1,assignment FROM courier_parcels WHERE item_id=?2")?.execute(params![item,source_id])?;
    }
    let mut row = source.row(item as u64, place.location as u64, place.flag, quantity);
    row.item.owner_id = place.owner as u64;
    Ok(row)
}
/// Whether this pilot may take the stack from where it stands. Anything in an office
/// needs the role of its division; the rest must be their own, or in a container they
/// could open anyway. `withdrawal` is how many units leave the source, or
/// `None` for a merge inside one container.
fn may_take(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    stack: &Stack,
    item: i64,
    withdrawal: Option<u64>,
    resources: &mut MoveResources,
    receipt: &mut MoveReceipt,
) -> Result<()> {
    let character = id(profile.character_id)?;
    let Some(station) = profile.station_id else {
        // In space: the pilot takes its own items from its active
        // ship or a container in its holds, and anything in a jetcan or wreck the
        // system has just confirmed in range. Taking is never refused for want of
        // loot rights: the client asks the pilot, and the permit records what it
        // means.
        let ship = id(profile.ship_item_id)?;
        if stack.location != ship && resources.request.reaches(stack.location) {
            let found = resources.standing(tx, id(profile.solar_system_id)?, stack.location)?;
            let permit =
                withdrawal.map(|_| found.permit(profile.character_id, profile.corporation_id));
            receipt.note_space(stack.location, found.kind, permit);
            return Ok(());
        }
        if stack.owner != character {
            return Err(Error::NotFound);
        }
        if stack.location != ship {
            reachable_container(tx, profile, stack.location)?;
        }
        return Ok(());
    };
    let offices = &mut resources.offices;
    let station = id(station)?;
    if stack.location != station
        && let Some(units) = withdrawal
        && let Some((container, traders)) = super::trades::withdrawn_from(
            tx,
            stack.location,
            item,
            character,
            stack.owner,
            units == stack.quantity as u64,
        )?
    {
        let partner = if traders[0] == character { traders[1] } else { traders[0] };
        receipt.peers.push(partner as u64);
        receipt.trade_reset = Some((container, traders));
        return Ok(());
    }
    if stack.location != station
        && let Some(office) = offices.at(tx, profile, stack.location)?
    {
        if !office.can_take(stack.flag) {
            return Err(Error::Refused("CrpAccessDenied"));
        }
        note_peers(tx, office.corporation, character, receipt)?;
        return Ok(());
    }
    if stack.owner != character
        && !(stack.owner == id(profile.corporation_id)? && stack.location != station)
    {
        return Err(Error::NotFound);
    }
    if stack.location != station {
        reachable_container(tx, profile, stack.location)?;
    }
    Ok(())
}
fn note_peers(
    tx: &Transaction<'_>,
    corporation: i64,
    character: i64,
    receipt: &mut MoveReceipt,
) -> Result<()> {
    if !receipt.peers.is_empty() {
        return Ok(());
    }
    let mut statement = tx.prepare_cached(
        "SELECT character_id FROM current_corporation_memberships WHERE corporation_id=?1 AND character_id<>?2",
    )?;
    let rows = statement.query_map(params![corporation, character], |r| r.get::<_, i64>(0))?;
    for row in rows {
        receipt.peers.push(row? as u64);
    }
    Ok(())
}
/// `change_owner` for a caller that has only the item's ID.
pub(crate) fn hand_over(tx: &Transaction<'_>, item: i64, owner: i64) -> Result<()> {
    let stack = read_stack(tx, item)?;
    change_owner(tx, &stack, item, owner)
}
/// Hand a stack to a new owner, and everything inside it with it.
fn change_owner(tx: &Transaction<'_>, stack: &Stack, item: i64, owner: i64) -> Result<()> {
    if stack.owner == owner {
        return Ok(());
    }
    may_change_hands(tx, stack, item)?;
    give_away(tx, vec![item], stack.singleton != 0, owner)
}
/// An insured ship changes hands only through its insurance. Only an assembled
/// hull is ever insured (the `insurance_ship_repackage_*` triggers keep it so):
/// any other stack needs no lookup.
fn may_change_hands(tx: &Transaction<'_>, stack: &Stack, item: i64) -> Result<()> {
    if stack.category != SHIP_CATEGORY || stack.singleton == 0 {
        return Ok(());
    }
    let insured: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM insurance_contracts WHERE ship_id=?1 AND status=0)")?
        .query_row([item], |r| r.get(0))?;
    if insured {
        return Err(MoveRejection::AssembledShip.into());
    }
    Ok(())
}
/// Give these items to `owner`, and with `contents`, everything inside them, keeping
/// each one's metadata (an owner change invalidates it; its facts have not changed).
fn give_away(tx: &Transaction<'_>, mut pending: Vec<i64>, contents: bool, owner: i64) -> Result<()> {
    let mut seen = 0;
    while let Some(next) = pending.get(seen).copied() {
        seen += 1;
        let facts: Option<(i64, i64)> = tx
            .prepare_cached("SELECT flag_id,encoded_singleton FROM item_metadata WHERE item_id=?1")?
            .query_row([next], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        tx.prepare_cached("UPDATE items SET owner_id=?2 WHERE id=?1")?
            .execute(params![next, owner])?;
        if let Some((flag, singleton)) = facts {
            restore_metadata(tx, next, flag, singleton)?;
        }
        if contents {
            pending.extend(children_of(tx, next)?);
        }
    }
    Ok(())
}
fn children_of(tx: &Transaction<'_>, item: i64) -> Result<Vec<i64>> {
    let mut children = tx.prepare_cached("SELECT id FROM items WHERE location_id=?1")?;
    let rows = children.query_map([item], |r| r.get::<_, i64>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}
fn move_stack(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    place: &Place,
    used: &mut f64,
    request: ItemMove,
    resources: &mut MoveResources,
    receipt: &mut MoveReceipt,
) -> Result<()> {
    let item = id(request.item_id)?;
    let stack = read_stack(tx, item)?;
    if stack.location != id(request.source_id)? {
        return Err(changed(tx, false, item, place.location));
    }
    let units = request.quantity.unwrap_or(stack.quantity as u64);
    may_take(tx, profile, &stack, item, Some(units), resources, receipt)?;
    if crucysian_domain::flags::is_fitted(stack.flag as u32) {
        return Err(MoveRejection::FittingSlot.into());
    }
    if let Some(corporation) = place.office {
        note_peers(tx, corporation, id(profile.character_id)?, receipt)?;
    }
    crate::mark("read and may take");
    let ship = id(profile.ship_item_id)?;
    let from_space = profile.is_in_space() && stack.location != ship && resources.request.reaches(stack.location);
    if from_space && !place.is_cargo_of(ship) {
        return through_cargo(tx, profile, place, used, request, resources, receipt);
    }
    if request.item_id == profile.ship_item_id {
        return Err(MoveRejection::ActiveShip.into());
    }
    if place.container == Some(item) {
        return Err(MoveRejection::InsideItself.into());
    }
    let quantity = i64::try_from(units).map_err(|_| changed(tx, false, item, place.location))?;
    if quantity <= 0 || quantity > stack.quantity {
        return Err(changed(tx, false, item, place.location));
    }
    let same_place = stack.location == place.location && stack.flag == place.flag;
    if same_place && quantity == stack.quantity {
        return Ok(());
    }
    if place.office.is_none() && place.container.is_some() && stack.singleton != 0 {
        if stack.category == SHIP_CATEGORY {
            return Err(MoveRejection::AssembledShip.into());
        }
        if !place.is_ship && stack.is_container_group() {
            return Err(MoveRejection::ContainerUnsuitable { group: stack.group as u32 }.into());
        }
    }
    if place.flag == DRONE_BAY_FLAG && place.is_ship && stack.category != DRONE_CATEGORY {
        return Err(MoveRejection::NotADrone.into());
    }
    if place.flag == ORE_HOLD_FLAG && place.is_ship && stack.category != ASTEROID_CATEGORY {
        return Err(MoveRejection::NotOre.into());
    }
    if !same_place {
        reserve_space(place, used, stack.volume * quantity as f64)?;
    }
    if let Some(kind) = place.space {
        receipt.note_space(place.location, kind, None);
    }
    let crossing = from_space || place.space.is_some();
    if quantity == stack.quantity {
        // One write moves the whole stack, owner, place and size together: every write of
        // an item re-runs its triggers. A container's contents then follow its new owner.
        let handed = stack.owner != place.owner;
        if handed {
            may_change_hands(tx, &stack, item)?;
        }
        if handed || stack.location != place.location {
            tx.prepare_cached("UPDATE items SET owner_id=?2,location_id=?3,quantity=?4 WHERE id=?1")?
                .execute(params![item, place.owner, place.location, quantity])?;
            restore_metadata(tx, item, place.flag, stack.singleton)?;
        } else {
            // Another hold of the same hull (cargo and drone bay): only the flag
            // changes, and the item's metadata stays valid.
            tx.prepare_cached("UPDATE item_metadata SET flag_id=?2 WHERE item_id=?1")?
                .execute(params![item, place.flag])?;
        }
        if handed && stack.singleton != 0 {
            give_away(tx, children_of(tx, item)?, true, place.owner)?;
        }
        let mut row = stack.row(
            request.item_id,
            place.location as u64,
            place.flag,
            quantity,
        );
        row.item.owner_id = place.owner as u64;
        receipt.moved.push(RelocatedItem {
            item: row,
            from_location: stack.location as u64,
            from_flag: stack.flag as u32,
            from_owner: stack.owner as u64,
        });
    } else {
        let remaining = stack.quantity - quantity;
        set_stack(tx, item, stack.location, remaining, stack.flag, 0)?;
        receipt.resized.push((
            stack.row(
                request.item_id,
                stack.location as u64,
                stack.flag,
                remaining,
            ),
            stack.quantity as u64,
        ));
        let created = new_stack(tx, item, &stack, place, quantity, resources)?;
        if crossing {
            audit(resources, from_space, &stack, created.item.id as i64, place, quantity)?;
        }
        receipt.created.push(created);
        return Ok(());
    }
    if crossing {
        audit(resources, from_space, &stack, item, place, quantity)?;
    }
    Ok(())
}
/// A take from an in-space container to anywhere but the cargo goes through the
/// cargo (`ItemMoveGoesThroughFullCargoHold`, 00138:191-195;
/// a reconstruction of the server's mechanics): two legs of this same move in one
/// transaction, the cargo's room checked on the first. The client sees one change,
/// from the container straight to where the stack ends.
fn through_cargo(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    place: &Place,
    used: &mut f64,
    request: ItemMove,
    resources: &mut MoveResources,
    receipt: &mut MoveReceipt,
) -> Result<()> {
    let cargo_target = MoveTarget::Item { item_id: profile.ship_item_id, flag: None, capacity: None };
    let cargo = resolve_place(tx, profile, cargo_target, &resources.request)?;
    let mut cargo_used = used_volume(tx, &cargo)?;
    let mut leg = MoveReceipt::default();
    move_stack(tx, profile, &cargo, &mut cargo_used, request, resources, &mut leg)?;
    let carried = leg.moved.first().map(|m| m.item.item.id)
        .or_else(|| leg.created.first().map(|c| c.item.id))
        .ok_or_else(|| Error::Integrity("a take through the cargo moved nothing".into()))?;
    let mut onward = MoveReceipt::default();
    let onward_move = ItemMove { item_id: carried, source_id: profile.ship_item_id, quantity: None };
    move_stack(tx, profile, place, used, onward_move, resources, &mut onward)?;
    let arrived = onward.moved.pop().ok_or_else(|| Error::Integrity("a take through the cargo stopped in it".into()))?.item;
    match leg.moved.pop() {
        Some(mut taken) => {
            taken.item = arrived;
            receipt.moved.push(taken);
        }
        None => {
            receipt.resized.append(&mut leg.resized);
            receipt.created.push(arrived);
        }
    }
    for custody in leg.space.into_iter().chain(onward.space) {
        receipt.note_space(custody.container as i64, custody.kind, custody.permit);
    }
    Ok(())
}
/// The `item_moves` audit of a stack crossing an in-space container's boundary:
/// taken out (`loot`), put in (`stow`) or jettisoned.
/// Every row of one transaction shares one random name; `finish` writes them.
fn audit(
    resources: &mut MoveResources,
    taken: bool,
    stack: &Stack,
    item: i64,
    place: &Place,
    quantity: i64,
) -> Result<()> {
    let kind = match (taken, resources.jettison) {
        (true, _) => "loot",
        (false, true) => "jettison",
        (false, false) => "stow",
    };
    if resources.audit.is_none() {
        let mut nonce = [0_u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| Error::Invalid("audit randomness unavailable"))?;
        resources.audit = Some(nonce.iter().map(|b| format!("{b:02x}")).collect());
    }
    let nonce = resources.audit.as_deref().expect("audit name drawn");
    let op = format!("{kind}_{nonce}_{}", resources.audited.len());
    resources.audited.push(AuditRow {
        op,
        item,
        from_owner: stack.owner,
        from_location: stack.location,
        to_owner: place.owner,
        to_location: place.location,
        type_id: stack.type_id,
        quantity,
        singleton: stack.singleton,
        from_flag: stack.flag,
        to_flag: place.flag,
    });
    Ok(())
}
#[allow(clippy::too_many_arguments)]
fn merge_stack(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    place: &Place,
    source_container: i64,
    used: &mut f64,
    merge: ItemMerge,
    at_sim_time: i64,
    resources: &mut MoveResources,
    receipt: &mut MoveReceipt,
) -> Result<()> {
    let character = id(profile.character_id)?;
    let (source_id, destination_id) = (id(merge.source_id)?, id(merge.destination_id)?);
    if source_id == destination_id {
        return Err(changed(tx, true, destination_id, place.location));
    }
    let source = read_stack(tx, source_id)?;
    let destination = read_stack(tx, destination_id)?;
    if destination.owner != place.owner {
        return Err(Error::NotFound);
    }
    if source.location != source_container {
        return Err(changed(tx, false, source_id, place.location));
    }
    let taking = source.location != place.location;
    may_take(
        tx,
        profile,
        &source,
        source_id,
        taking.then_some(merge.quantity),
        resources,
        receipt,
    )?;
    if crucysian_domain::flags::is_fitted(source.flag as u32) {
        return Err(MoveRejection::FittingSlot.into());
    }
    if let Some(corporation) = place.office {
        note_peers(tx, corporation, character, receipt)?;
    }
    if destination.location != place.location || destination.flag != place.flag {
        return Err(changed(tx, true, destination_id, place.location));
    }
    if source.singleton != 0 || destination.singleton != 0 {
        return Err(MoveRejection::SingletonMerge.into());
    }
    if source.type_id != destination.type_id {
        return Err(changed(tx, true, destination_id, place.location));
    }
    if source.category == 17 && !tx.prepare_cached(
        "SELECT (SELECT assignment FROM courier_parcels WHERE item_id=?1)
        IS (SELECT assignment FROM courier_parcels WHERE item_id=?2)")?
        .query_row(params![source_id, destination_id], |r| r.get::<_,bool>(0))? {
        return Err(MoveRejection::SingletonMerge.into());
    }
    let quantity = i64::try_from(merge.quantity).map_err(|_| changed(tx, false, source_id, place.location))?;
    if quantity <= 0 || quantity > source.quantity {
        return Err(changed(tx, false, source_id, place.location));
    }
    let Some(total) = destination
        .quantity
        .checked_add(quantity)
        .filter(|total| *total <= MAX_STACK)
    else {
        return Err(changed(tx, true, destination_id, place.location));
    };
    if source.location != place.location || source.flag != place.flag {
        reserve_space(place, used, source.volume * quantity as f64)?;
    }
    if let Some(kind) = place.space {
        receipt.note_space(place.location, kind, None);
    }
    let from_space = profile.is_in_space() && resources.request.reaches(source.location);
    if taking && (from_space || place.space.is_some()) {
        audit(resources, from_space, &source, source_id, place, quantity)?;
    }
    set_stack(
        tx,
        destination_id,
        destination.location,
        total,
        destination.flag,
        0,
    )?;
    receipt.resized.push((
        destination.row(
            merge.destination_id,
            destination.location as u64,
            destination.flag,
            total,
        ),
        destination.quantity as u64,
    ));
    if quantity == source.quantity {
        // The merging pilot takes custody of a corporate stack to retire it. What an
        // in-space container holds is always its owner's (`space_cargo.rs`), so a
        // stack merged out of one retires there in its owner's name.
        let retiring_owner = if from_space {
            source.owner as u64
        } else {
            change_owner(tx, &source, source_id, character)?;
            profile.character_id
        };
        let retired = super::destruction::retire_merged_stack(tx, profile, retiring_owner, merge.source_id, at_sim_time)?;
        receipt.retired.push(RelocatedItem {
            item: retired,
            from_location: source.location as u64,
            from_flag: source.flag as u32,
            from_owner: source.owner as u64,
        });
    } else {
        let remaining = source.quantity - quantity;
        set_stack(tx, source_id, source.location, remaining, source.flag, 0)?;
        receipt.resized.push((
            source.row(
                merge.source_id,
                source.location as u64,
                source.flag,
                remaining,
            ),
            source.quantity as u64,
        ));
    }
    Ok(())
}
/// Target `const.typePlasticWrap` (01750:809): a courier package's wrap, never offered
/// for jettison (00803:327, 609).
const PLASTIC_WRAP_TYPE: i64 = 3468;
/// A jettison's moves into its can (`space_cargo.rs` `commit_jettison`): each item
/// the pilot's own, in its active ship's cargo hold and not plastic wrap
/// (`CannotJettisonItem`), then the same `move_stack` as every move, into the can's
/// own capacity, audited as a jettison.
pub(crate) fn jettison_into(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    request: MoveRequest,
    can: i64,
    items: &[u64],
) -> Result<MoveReceipt> {
    let (ship, character) = (id(profile.ship_item_id)?, id(profile.character_id)?);
    let stack = read_stack(tx, can)?;
    let place = Place {
        location: can,
        flag: NO_FLAG,
        capacity: Some(stack.capacity),
        container: Some(can),
        is_ship: false,
        owner: stack.owner,
        office: None,
        space: Some(ContainerKind::Jetcan),
    };
    let mut resources = MoveResources::new(request);
    resources.jettison = true;
    let mut receipt = MoveReceipt::default();
    let mut used = used_volume(tx, &place)?;
    for &item_id in items {
        let item = id(item_id)?;
        let dropped = read_stack(tx, item)?;
        if dropped.location != ship || dropped.flag != CARGO_FLAG || dropped.owner != character || dropped.type_id == PLASTIC_WRAP_TYPE {
            let type_id = u32::try_from(dropped.type_id).map_err(|_| Error::Integrity("item type".into()))?;
            return Err(MoveRejection::CannotJettison { type_id }.into());
        }
        let moved = ItemMove { item_id, source_id: ship as u64, quantity: None };
        move_stack(tx, profile, &place, &mut used, moved, &mut resources, &mut receipt)?;
    }
    resources.finish(tx)?;
    Ok(receipt)
}
fn bounded(count: usize) -> Result<()> {
    if count == 0 || count > MOVE_CHUNK_ITEMS {
        return Err(Error::Invalid("invalid item move chunk size"));
    }
    Ok(())
}

impl Storage {
    pub fn move_items<P, F>(
        &self,
        request: MoveRequest,
        target: MoveTarget,
        moves: Vec<ItemMove>,
        prepare: F,
    ) -> Result<MoveCommit<P>>
    where
        P: Send + 'static,
        F: FnOnce(&MoveReceipt) -> Result<P> + Send + 'static,
    {
        bounded(moves.len())?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = context(&tx, request)?;
            let place = resolve_place(&tx, &profile, target, &request)?;
            let mut used = used_volume(&tx, &place)?;
            crate::mark("context and place");
            let mut receipt = MoveReceipt::default();
            let mut resources = MoveResources::new(request);
            for item in moves {
                move_stack(&tx, &profile, &place, &mut used, item, &mut resources, &mut receipt)?;
            }
            resources.finish(&tx)?;
            space_cargo::settle(&tx, &profile, request.at_sim_time, &mut receipt.space)?;
            bump_revision(&tx, id(request.character_id)?)?;
            crate::mark("moves");
            let reservation = prepare(&receipt)?;
            crate::mark("notifications");
            tx.commit()?;
            crate::mark("commit");
            Ok(MoveCommit {
                receipt,
                reservation,
            })
        })
    }

    pub fn merge_items<P, F>(
        &self,
        request: MoveRequest,
        target: MoveTarget,
        source_container: u64,
        merges: Vec<ItemMerge>,
        prepare: F,
    ) -> Result<MoveCommit<P>>
    where
        P: Send + 'static,
        F: FnOnce(&MoveReceipt) -> Result<P> + Send + 'static,
    {
        bounded(merges.len())?;
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = context(&tx, request)?;
            let place = resolve_place(&tx, &profile, target, &request)?;
            let mut used = used_volume(&tx, &place)?;
            let source = id(source_container)?;
            let mut receipt = MoveReceipt::default();
            let mut resources = MoveResources::new(request);
            crate::mark("context and place");
            for merge in merges {
                merge_stack(
                    &tx,
                    &profile,
                    &place,
                    source,
                    &mut used,
                    merge,
                    request.at_sim_time,
                    &mut resources,
                    &mut receipt,
                )?;
            }
            resources.finish(&tx)?;
            space_cargo::settle(&tx, &profile, request.at_sim_time, &mut receipt.space)?;
            bump_revision(&tx, id(request.character_id)?)?;
            crate::mark("merges");
            let reservation = prepare(&receipt)?;
            crate::mark("notifications");
            tx.commit()?;
            crate::mark("commit");
            Ok(MoveCommit {
                receipt,
                reservation,
            })
        })
    }

    /// Stock Stack All: each type folds into its lowest-ID stack in this place, up
    /// to the largest stack the target's quantity field can carry.
    pub fn stack_all_plan(
        &self,
        request: MoveRequest,
        target: MoveTarget,
    ) -> Result<(u64, Vec<ItemMerge>)> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = context(&tx, request)?;
            let place = resolve_place(&tx, &profile, target, &request)?;
            let mut stacks: BTreeMap<(i64, Option<i64>), Vec<(i64, i64)>> = BTreeMap::new();
            {
                let mut statement = tx.prepare_cached("SELECT i.type_id,i.id,i.quantity,p.assignment FROM items i JOIN item_metadata m ON m.item_id=i.id
                     LEFT JOIN courier_parcels p ON p.item_id=i.id
                     WHERE i.owner_id=?1 AND i.location_id=?2 AND m.flag_id=?3 AND m.encoded_singleton=0
                     ORDER BY i.type_id,i.id LIMIT ?4")?;
                let rows = statement.query_map(
                    params![
                        place.owner,
                        place.location,
                        place.flag,
                        MAX_STACK_SCAN
                    ],
                    |r| Ok(((r.get::<_, i64>(0)?,r.get::<_, Option<i64>>(3)?), r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                )?;
                for row in rows {
                    let (type_id, item, quantity) = row?;
                    stacks.entry(type_id).or_default().push((item, quantity));
                }
            }
            let mut merges = Vec::new();
            for rows in stacks.values() {
                let (mut destination, mut total) = rows[0];
                for &(item, quantity) in &rows[1..] {
                    if total.saturating_add(quantity) > MAX_STACK {
                        (destination, total) = (item, quantity);
                        continue;
                    }
                    merges.push(ItemMerge {
                        source_id: item as u64,
                        destination_id: destination as u64,
                        quantity: quantity as u64,
                    });
                    total += quantity;
                }
            }
            tx.commit()?;
            Ok((place.location as u64, merges))
        })
    }

    /// Stock SplitStack: part of a packaged hangar stack becomes a new hangar stack.
    pub fn split_stack<P, F>(
        &self,
        request: MoveRequest,
        item_id: u64,
        quantity: u64,
        prepare: F,
    ) -> Result<MoveCommit<P>>
    where
        P: Send + 'static,
        F: FnOnce(&MoveReceipt) -> Result<P> + Send + 'static,
    {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = context(&tx, request)?;
            let (character, station) = (id(request.character_id)?, id(request.station_id.ok_or(Error::NotDocked)?)?);
            let item = id(item_id)?;
            let stack = read_stack(&tx, item)?;
            if stack.owner != character {
                return Err(Error::NotFound);
            }
            if stack.location != station || stack.flag != HANGAR_FLAG || stack.singleton != 0 {
                return Err(MoveRejection::SplitNotInHangar.into());
            }
            let split = i64::try_from(quantity).map_err(|_| MoveRejection::SplitQuantity)?;
            if split <= 0 || split >= stack.quantity {
                return Err(MoveRejection::SplitQuantity.into());
            }
            let place = resolve_place(&tx, &profile, MoveTarget::Hangar, &request)?;
            let remaining = stack.quantity - split;
            set_stack(&tx, item, station, remaining, HANGAR_FLAG, 0)?;
            let mut receipt = MoveReceipt::default();
            receipt.resized.push((
                stack.row(item_id, request.station_id.ok_or(Error::NotDocked)?, HANGAR_FLAG, remaining),
                stack.quantity as u64,
            ));
            let mut resources = MoveResources::new(request);
            receipt.created.push(new_stack(&tx, item, &stack, &place, split, &mut resources)?);
            bump_revision(&tx, character)?;
            let reservation = prepare(&receipt)?;
            tx.commit()?;
            Ok(MoveCommit {
                receipt,
                reservation,
            })
        })
    }

    /// Target `SetLabel`, for a ship or cargo container the pilot can reach, or in
    /// space its own jetcan standing in its system. Nothing clears a name: an empty
    /// one restores the type's own. `prepare` receives the item's position for the
    /// client's location row: its station's docked; in space the can's own, or the
    /// ship's for what is in its holds.
    pub fn set_item_label<P, F>(
        &self,
        request: MoveRequest,
        item_id: u64,
        label: String,
        prepare: F,
    ) -> Result<P>
    where
        P: Send + 'static,
        F: FnOnce([f64; 3]) -> Result<P> + Send + 'static,
    {
        let label = label.trim().to_owned();
        if label.chars().count() > MAX_LABEL_CHARS || label.chars().any(char::is_control) {
            return Err(Error::Invalid("invalid item label"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = context(&tx, request)?;
            let item = id(item_id)?;
            let (position, standing): ([f64; 3], bool) = if profile.is_in_space() {
                let standing = match space_cargo::live(&tx, id(profile.solar_system_id)?, item, request.at_sim_time) {
                    Ok(found) if found.owner == profile.character_id => true,
                    Ok(_) => return Err(Error::NotFound),
                    Err(Error::NotFound) => false,
                    Err(error) => return Err(error),
                };
                if !standing {
                    reachable_container(&tx, &profile, item)?;
                }
                let at = if standing { item } else { id(profile.ship_item_id)? };
                let position = tx
                    .prepare_cached("SELECT x,y,z FROM space_positions WHERE item_id=?1")?
                    .query_row([at], |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?]))
                    .optional()?
                    .ok_or(Error::NotFound)?;
                (position, standing)
            } else {
                reachable_container(&tx, &profile, item)?;
                let position = tx.prepare_cached("SELECT x,y,z FROM static_npcStations WHERE stationID=?1")?.query_row([id(request.station_id.ok_or(Error::NotDocked)?)?],
                    |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?]),
                )?;
                (position, false)
            };
            let name = (!label.is_empty()).then_some(label);
            let mut named = tx.prepare_cached("UPDATE item_custom_names SET custom_name=?2 WHERE item_id=?1")?.execute(params![item, name])?;
            if named == 0 && standing {
                // A wreck a loss left has no name row yet (`combat`'s
                // `place_in_space`); its owner may still name it (00803:2273-2275,
                // 2886-2888).
                named = tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,?2)")?.execute(params![item, name])?;
            }
            if named != 1 {
                return Err(Error::IncompleteCharacterProfile);
            }
            let reservation = prepare(position)?;
            tx.commit()?;
            Ok(reservation)
        })
    }

    /// Whether this item can be opened as a container: from the docked station, or
    /// in space one of its holds' containers or a container standing in its system
    /// (whose range the system has checked, `MoveRequest::reached`).
    pub fn reachable_container(&self, request: MoveRequest, item_id: u64) -> Result<()> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = context(&tx, request)?;
            let item = id(item_id)?;
            if profile.is_in_space() && request.reaches(item) {
                space_cargo::live(&tx, id(profile.solar_system_id)?, item, request.at_sim_time)?;
            } else if office_at(&tx, &profile, item)?.is_none() {
                reachable_container(&tx, &profile, item)?;
            }
            tx.commit()?;
            Ok(())
        })
    }
}

/// Check a bound container's listing and return the owner of its contents.
/// Opening the binding checks current reach. Listing it again uses the bound
/// container while it stands in the pilot's system.
pub(crate) fn require_reachable(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    item: i64,
) -> Result<i64> {
    if profile.is_in_space() {
        let standing: Option<i64> = tx
            .prepare_cached("SELECT owner_id FROM space_containers WHERE item_id=?1 AND solar_system_id=?2 AND gone=0 AND kind<>?3")?
            .query_row(params![item, id(profile.solar_system_id)?, ContainerKind::Corpse as i64], |r| r.get(0))
            .optional()?;
        if let Some(owner) = standing {
            return Ok(owner);
        }
    }
    reachable_container(tx, profile, item).map(|container| container.owner)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::development_commands::{CommandKind, DevelopmentCommand, ItemGrant};
    use crucysian_domain::roles::development_game_master;

    const SHIP: u64 = 10;
    pub(crate) const AMMO: u64 = 20;
    pub(crate) const CAN: u64 = 30;
    /// A drone (category 18, 5 m3); the fixture hull's drone bay holds 25 m3.
    pub(crate) const DRONE: u64 = 40;
    /// A wreck type (group 186) whose empty life is 10 minutes (attribute 1162).
    pub(crate) const WRECK: u64 = 50;
    /// A corpse (`const.typeCorpse`, group 14).
    pub(crate) const CORPSE: u64 = 25;

    pub(crate) struct Pilot {
        pub(crate) db: Storage,
        pub(crate) character: u64,
        pub(crate) ship: u64,
        pub(crate) request: MoveRequest,
        _directory: tempfile::TempDir,
    }
    impl Pilot {
        pub(crate) fn new() -> Result<Self> {
            Self::at_station(6)
        }
        pub(crate) fn at_station(station_id: u64) -> Result<Self> {
            let directory = tempfile::tempdir()?;
            let db = crate::characters::tests::fixture(&directory.path().join("moves.sqlite"))?;
            db.call(|conn| {
                let tx = conn.transaction()?;
                crate::account_profile::initialize_new(&tx, 1)?;
                tx.execute_batch(
                    "CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER,volume REAL,capacity REAL);
                     CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER);
                     INSERT INTO static_cache_600004 VALUES(10,25,27289.0,100.0),(20,83,1.0,0.0),(30,12,10.0,50.0),(3300,3,0.01,0.0),(3301,3,0.01,0.0),
                       (23,12,500.0,27500.0),(40,100,5.0,0.0),(50,186,0.0,0.0),(25,14,2.0,0.0);
                     INSERT INTO static_cache_600002 VALUES(25,6),(83,8),(12,2),(3,16),(100,18),(186,2),(14,2);
                     CREATE TABLE static_cache_800006(typeID INTEGER,attributeID INTEGER,value REAL);
                     INSERT INTO static_cache_800006 VALUES(10,283,25.0),(50,1162,600000.0);
                     CREATE TABLE static_cache_800004(attributeID INTEGER,defaultValue REAL);
                     INSERT INTO static_cache_800004 VALUES(1162,7200000.0),(283,0.0);",
                )?;
                tx.commit()?;
                Ok(())
            })?;
            let mut character = crate::characters::tests::command(1, "Mover", 1);
            character.station_id = station_id;
            // This pilot can return through character selection after an
            // inventory operation changes the active ship.
            character.appearance_v1 = b"CCA1owned".to_vec();
            character.portrait_v1 = b"CCP1owned".to_vec();
            let created = db.create_character_transaction(character)?;
            let request = MoveRequest {
                account_id: 1,
                character_id: created.character_id,
                expected_context_revision: 1,
                station_id: Some(station_id),
                now_filetime: 100,
                at_sim_time: 100,
                reached: [0; 2],
                cargo_capacity: None,
            };
            Ok(Self {
                db,
                character: created.character_id,
                ship: created.ship_item_id,
                request,
                _directory: directory,
            })
        }
        /// The same pilot after a server restart: its database closed and opened
        /// again (every other handle to it dropped first).
        pub(crate) fn restarted(self) -> Result<Self> {
            let Self { db, character, ship, request, _directory } = self;
            drop(db);
            let db = Storage::open(_directory.path().join("moves.sqlite"), 4)?;
            Ok(Self { db, character, ship, request, _directory })
        }
        pub(crate) fn grant(&self, nonce: u8, type_id: u64, quantity: u32, assembled: bool) -> Result<u64> {
            grant_to(&self.db, self.character, nonce, type_id, quantity, assembled)
        }
        /// Undock this pilot to the fixture's system 7; the request it moves with there.
        pub(crate) fn undock(&self, op: u8) -> Result<MoveRequest> {
            let docked = self.db.character_state_snapshot(1, self.character)?;
            let space = crate::space::tests::commit(&self.db, &docked, crate::space::tests::undock(6), op)?;
            Ok(MoveRequest { expected_context_revision: space.context_revision, station_id: None, ..self.request })
        }
        /// Another pilot of the same account in the same database, still docked.
        pub(crate) fn another(&self, name: &str, digest: u8) -> Result<Pilot> {
            let created = self.db.create_character_transaction(crate::characters::tests::command(1, name, digest))?;
            Ok(Pilot {
                db: self.db.clone(),
                character: created.character_id,
                ship: created.ship_item_id,
                request: MoveRequest { character_id: created.character_id, ..self.request },
                _directory: tempfile::tempdir()?,
            })
        }
        pub(crate) fn row(&self, item: u64) -> Result<(i64, i64, i64)> {
            self.db.call(move |conn| {
                Ok(conn.prepare_cached("SELECT i.location_id,i.quantity,m.flag_id FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1")?.query_row([item as i64],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
        }
        pub(crate) fn owner(&self, item: u64) -> Result<u64> {
            self.db.call(move |conn| {
                Ok(conn.prepare_cached("SELECT owner_id FROM items WHERE id=?1")?.query_row([item as i64], |r| r.get::<_, i64>(0))? as u64)
            })
        }
    }
    pub(crate) fn grant_to(db: &Storage, character: u64, nonce: u8, type_id: u64, quantity: u32, assembled: bool) -> Result<u64> {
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
                            type_id: type_id as u32,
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
    impl Pilot {
        pub(crate) fn move_to(
            &self,
            target: MoveTarget,
            item_id: u64,
            quantity: Option<u64>,
        ) -> Result<MoveReceipt> {
            Ok(self
                .db
                .move_items(
                    self.request,
                    target,
                    vec![ItemMove {
                        item_id,
                        source_id: self.row(item_id)?.0 as u64,
                        quantity,
                    }],
                    |_| Ok(()),
                )?
                .receipt)
        }
    }
    fn cargo(item_id: u64) -> MoveTarget {
        MoveTarget::Item {
            item_id,
            flag: None,
            capacity: None,
        }
    }

    /// Opt-in timing of a mass move on a COPY of a real database (never the working one):
    /// every stack of the first office goes to its renter's CEO's hangar and back, in the
    /// server's chunks. Run with `CRUCYSIAN_MOVE_BENCH=<copy> cargo test --release ...
    /// mass_move_timing -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs CRUCYSIAN_MOVE_BENCH naming a database copy"]
    fn mass_move_timing() -> Result<()> {
        let path = std::env::var("CRUCYSIAN_MOVE_BENCH")
            .map_err(|_| Error::Invalid("set CRUCYSIAN_MOVE_BENCH"))?;
        let db = Storage::open(&path, 64)?;
        let (office, station, ceo, account, stacks) = db.read(|conn| {
            let (office, station, ceo): (i64, i64, i64) = conn.prepare_cached("SELECT l.office_id,l.station_id,p.ceo_id FROM station_office_leases l JOIN player_corporations p ON p.corporation_id=l.corporation_id LIMIT 1")?.query_row([],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let account: i64 =
                conn.prepare_cached("SELECT account_id FROM characters WHERE id=?1")?.query_row([ceo], |r| r.get(0))?;
            let mut q = conn.prepare_cached("SELECT id FROM items WHERE location_id=?1 ORDER BY id")?;
            let stacks = q
                .query_map([office], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((office, station, ceo, account, stacks))
        })?;
        let profile = db.character_state_snapshot(account as u64, ceo as u64)?;
        let request = MoveRequest {
            account_id: account as u64,
            character_id: ceo as u64,
            expected_context_revision: profile.context_revision,
            station_id: Some(station as u64),
            now_filetime: 134_384_700_000_000_000,
            at_sim_time: 134_384_700_000_000_000,
            reached: [0; 2],
            cargo_capacity: None,
        };
        let office_target = MoveTarget::Item {
            item_id: office as u64,
            flag: Some(4),
            capacity: None,
        };
        for (label, target, source) in [
            ("office -> hangar", MoveTarget::Hangar, office),
            ("hangar -> office", office_target, station),
        ] {
            let started = std::time::Instant::now();
            let mut slowest = std::time::Duration::ZERO;
            for chunk in stacks.chunks(MOVE_CHUNK_ITEMS) {
                let moves = chunk
                    .iter()
                    .map(|&item| ItemMove {
                        item_id: item as u64,
                        source_id: source as u64,
                        quantity: None,
                    })
                    .collect();
                let one = std::time::Instant::now();
                db.move_items(request, target, moves, |_| Ok(()))?;
                slowest = slowest.max(one.elapsed());
            }
            let total = started.elapsed();
            println!(
                "{label}: {} stacks in {:.1} ms, {:.1} us per stack, {} chunks, slowest chunk {:.2} ms",
                stacks.len(),
                total.as_secs_f64() * 1000.0,
                total.as_secs_f64() * 1e6 / stacks.len() as f64,
                stacks.len().div_ceil(MOVE_CHUNK_ITEMS),
                slowest.as_secs_f64() * 1000.0
            );
        }
        // What a commit alone costs (one row written, then the WAL synced).
        let commits = stacks.len().div_ceil(MOVE_CHUNK_ITEMS);
        let started = std::time::Instant::now();
        for _ in 0..commits {
            db.call(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                bump_revision(&tx, ceo)?;
                tx.commit()?;
                Ok(())
            })?;
        }
        println!(
            "{commits} bare commits: {:.1} ms, {:.2} ms each",
            started.elapsed().as_secs_f64() * 1000.0,
            started.elapsed().as_secs_f64() * 1000.0 / commits as f64
        );
        Ok(())
    }

    #[test]
    fn moves_fill_a_hold_and_refuse_what_cannot_fit_or_cannot_move() -> Result<()> {
        let pilot = Pilot::new()?;
        let hull = pilot.grant(1, SHIP, 1, true)?;
        let ammo = pilot.grant(2, AMMO, 120, false)?;

        // Refusing at publication leaves everything where it was.
        assert!(matches!(
            pilot.db.move_items(
                pilot.request,
                cargo(hull),
                vec![ItemMove { item_id: ammo, source_id: 6, quantity: Some(10) }],
                |_| Err::<(), _>(Error::Conflict("test publication")),
            ),
            Err(Error::Conflict("test publication"))
        ));
        assert_eq!(pilot.row(ammo)?, (6, 120, 4));

        // Part of a stack becomes a new stack, and the source keeps its identity.
        let split = pilot.move_to(cargo(hull), ammo, Some(40))?;
        assert_eq!(split.resized[0].1, 120);
        let created = split.created[0].item.id;
        assert_eq!(pilot.row(ammo)?, (6, 80, 4));
        assert_eq!(pilot.row(created)?, (hull as i64, 40, 5));

        // The hold has 60 m3 left, and 80 units need 80.
        assert!(matches!(
            pilot.move_to(cargo(hull), ammo, None),
            Err(Error::MoveRejected(MoveRejection::NotEnoughSpace { .. }))
        ));
        assert_eq!(pilot.row(ammo)?, (6, 80, 4));
        // An evaluated hull capacity is what the check honours.
        let boosted = MoveTarget::Item {
            item_id: hull,
            flag: Some(5),
            capacity: Some(125.0),
        };
        let whole = pilot.move_to(boosted, ammo, None)?;
        assert_eq!(whole.moved[0].from_location, 6);
        assert_eq!(pilot.row(ammo)?, (hull as i64, 80, 5));

        // Back to the hangar from a ship's cargo. No space rule applies there.
        pilot.move_to(MoveTarget::Hangar, ammo, None)?;
        assert_eq!(pilot.row(ammo)?, (6, 80, 4));

        // Fitting slots wait for the fitting milestone.
        assert!(matches!(
            pilot.move_to(
                MoveTarget::Item { item_id: hull, flag: Some(27), capacity: None },
                ammo,
                None
            ),
            Err(Error::MoveRejected(MoveRejection::FittingSlot))
        ));
        assert!(matches!(
            pilot.move_to(cargo(pilot.ship), pilot.ship, None),
            Err(Error::MoveRejected(MoveRejection::ActiveShip))
        ));
        assert!(matches!(
            pilot.move_to(cargo(hull), hull, None),
            Err(Error::MoveRejected(MoveRejection::InsideItself))
        ));
        assert!(matches!(
            pilot.move_to(cargo(pilot.ship), hull, None),
            Err(Error::MoveRejected(MoveRejection::AssembledShip))
        ));
        // A packaged stack is not a container.
        assert!(matches!(
            pilot.move_to(cargo(ammo), created, None),
            Err(Error::MoveRejected(MoveRejection::NotAContainer))
        ));
        // A source the client has out of date never moves the item.
        assert!(matches!(
            pilot.db.move_items(
                pilot.request,
                MoveTarget::Hangar,
                vec![ItemMove { item_id: created, source_id: 6, quantity: None }],
                |_| Ok(()),
            ),
            Err(Error::MoveRejected(MoveRejection::ItemChanged { .. }))
        ));
        // Two partial moves share static ranges, but reserve distinct current
        // IDs and conserve both source stacks in the same committed request.
        let batch = pilot.db.move_items(
            pilot.request,
            cargo(hull),
            vec![
                ItemMove { item_id: ammo, source_id: 6, quantity: Some(5) },
                ItemMove { item_id: created, source_id: hull, quantity: Some(5) },
            ],
            |_| Ok(()),
        )?.receipt;
        assert_eq!(batch.created.len(), 2);
        assert_ne!(batch.created[0].item.id, batch.created[1].item.id);
        assert_eq!(pilot.row(ammo)?, (6, 75, 4));
        assert_eq!(pilot.row(created)?, (hull as i64, 35, 5));
        for item in batch.created {
            assert_eq!(pilot.row(item.item.id)?, (hull as i64, 5, 5));
        }
        pilot.db.shutdown()?;
        Ok(())
    }

    #[test]
    fn merges_and_splits_keep_every_unit_and_every_identity() -> Result<()> {
        let pilot = Pilot::new()?;
        let first = pilot.grant(1, AMMO, 100, false)?;
        let second = pilot.grant(2, AMMO, 30, false)?;
        let third = pilot.grant(3, AMMO, 5, false)?;

        // Stack All folds into the lowest ID and takes each whole source.
        let (source, plan) = pilot.db.stack_all_plan(pilot.request, MoveTarget::Hangar)?;
        assert_eq!(source, 6);
        assert_eq!(
            plan,
            vec![
                ItemMerge { source_id: second, destination_id: first, quantity: 30 },
                ItemMerge { source_id: third, destination_id: first, quantity: 5 },
            ]
        );

        // A partial merge leaves the source, a whole one retires it to custody.
        let merge = |source_id, quantity| {
            pilot.db.merge_items(
                pilot.request,
                MoveTarget::Hangar,
                6,
                vec![ItemMerge { source_id, destination_id: first, quantity }],
                |_| Ok(()),
            )
        };
        merge(second, 10)?;
        assert_eq!(pilot.row(first)?, (6, 110, 4));
        assert_eq!(pilot.row(second)?, (6, 20, 4));
        let retired = merge(second, 20)?.receipt;
        assert_eq!(retired.retired[0].item.item.id, second);
        assert_eq!(pilot.row(first)?, (6, 130, 4));
        assert_eq!(pilot.row(second)?.0, 10);
        let kept: bool = pilot.db.call(move |conn| {
            Ok(conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM item_destructions WHERE item_id=?1)")?.query_row([second as i64],
                |r| r.get(0),
            )?)
        })?;
        assert!(kept);
        // The retired stack cannot be merged again.
        assert!(matches!(merge(second, 1), Err(Error::NotFound)));

        // Splitting needs a remainder.
        let split = pilot.db.split_stack(pilot.request, first, 30, |_| Ok(()))?.receipt;
        assert_eq!(pilot.row(first)?, (6, 100, 4));
        assert_eq!(pilot.row(split.created[0].item.id)?, (6, 30, 4));
        assert!(matches!(
            pilot.db.split_stack(pilot.request, first, 100, |_| Ok(())),
            Err(Error::MoveRejected(MoveRejection::SplitQuantity))
        ));
        assert!(matches!(
            pilot.db.merge_items(
                pilot.request,
                MoveTarget::Hangar,
                6,
                vec![ItemMerge { source_id: third, destination_id: pilot.ship, quantity: 1 }],
                |_| Ok(()),
            ),
            Err(Error::MoveRejected(MoveRejection::SingletonMerge))
        ));
        pilot.db.shutdown()?;
        Ok(())
    }

    #[test]
    fn containers_open_for_their_owner_and_hold_their_own_items() -> Result<()> {
        let pilot = Pilot::new()?;
        let can = pilot.grant(1, CAN, 1, true)?;
        let ammo = pilot.grant(2, AMMO, 10, false)?;
        pilot.db.reachable_container(pilot.request, can)?;
        assert!(matches!(
            pilot.db.reachable_container(pilot.request, ammo),
            Err(Error::MoveRejected(MoveRejection::NotAContainer))
        ));
        pilot.move_to(cargo(can), ammo, None)?;
        // A plain container has no flags of its own.
        assert_eq!(pilot.row(ammo)?, (can as i64, 10, 0));
        let snapshot = pilot.db.selected_inventory_snapshot(
            1,
            pilot.character,
            1,
            crate::docked_inventory::DockedContainer::Item(can),
            16,
        )?;
        assert_eq!(snapshot.ship.item.id, can);
        assert_eq!(snapshot.items[0].item.id, ammo);
        pilot.db.shutdown()?;
        Ok(())
    }

    #[test]
    fn packaged_volume_follows_the_target_table() {
        // Rifter: a frigate packs to 2,500 m3 but keeps its real volume assembled.
        assert_eq!(unit_volume(587, 25, 6, 0, 27_289.0), 2_500.0);
        assert_eq!(unit_volume(587, 25, 6, 1, 27_289.0), 27_289.0);
        // The Cockroach is the target's one named exception.
        assert_eq!(unit_volume(BH_MEGA_CARGO_SHIP, 28, 6, 0, 1.0), 1.0);
        // Containers keep their own volume, packaged or not.
        assert_eq!(unit_volume(3293, 12, 2, 0, 325.0), 325.0);
    }

    #[test]
    fn in_space_the_pilot_moves_and_merges_its_own_cargo_without_a_station() -> Result<()> {
        let pilot = Pilot::new()?;
        let first = pilot.grant(1, AMMO, 10, false)?;
        let second = pilot.grant(2, AMMO, 5, false)?;
        let ship = MoveTarget::Item { item_id: pilot.ship, flag: None, capacity: None };
        pilot.move_to(ship, first, None)?;
        pilot.move_to(ship, second, None)?;
        crate::space::tests::static_map(&pilot.db)?;
        let docked = pilot.db.character_state_snapshot(1, pilot.character)?;
        let space = crate::space::tests::commit(&pilot.db, &docked, crate::space::tests::undock(6), 1)?;
        let request = MoveRequest {
            expected_context_revision: space.context_revision,
            station_id: None,
            ..pilot.request
        };
        // A merge in the hold retires the whole source through the general journal.
        let merged = pilot.db.merge_items(
            request,
            ship,
            pilot.ship,
            vec![ItemMerge { source_id: second, destination_id: first, quantity: 5 }],
            |_| Ok(()),
        )?;
        assert_eq!(merged.receipt.retired[0].item.item.id, second);
        assert_eq!(pilot.row(first)?, (pilot.ship as i64, 15, 5));
        assert_eq!(pilot.row(second)?.0, 10);
        // Nothing outside the pilot's own ship is reached, and the hangar is gone.
        assert!(pilot.db.move_items(request, MoveTarget::Hangar, vec![ItemMove { item_id: first, source_id: pilot.ship, quantity: None }], |_| Ok(())).is_err());
        Ok(())
    }

    /// Tests A.7: in space the hold works end to end without any container: cargo to
    /// drone bay and back, drones only, the bay's own capacity and refusal.
    #[test]
    fn in_space_the_drone_bay_takes_drones_only_and_only_what_fits() -> Result<()> {
        let pilot = Pilot::new()?;
        let drones = pilot.grant(1, DRONE, 4, false)?;
        let more = pilot.grant(2, DRONE, 2, false)?;
        let ammo = pilot.grant(3, AMMO, 10, false)?;
        let ship = MoveTarget::Item { item_id: pilot.ship, flag: None, capacity: None };
        for item in [drones, more, ammo] {
            pilot.move_to(ship, item, None)?;
        }
        crate::space::tests::static_map(&pilot.db)?;
        let request = pilot.undock(1)?;
        let bay = MoveTarget::Item { item_id: pilot.ship, flag: Some(crucysian_domain::flags::DRONE_BAY), capacity: None };
        let into = |target, item, quantity| {
            pilot.db.move_items(request, target, vec![ItemMove { item_id: item, source_id: pilot.ship, quantity }], |_| Ok(()))
        };
        into(bay, drones, None)?;
        assert_eq!(pilot.row(drones)?, (pilot.ship as i64, 4, 87));
        assert!(matches!(into(bay, ammo, None), Err(Error::MoveRejected(MoveRejection::NotADrone))));
        // 20 of 25 m3 are used: two more drones (10 m3) do not fit, one does.
        match into(bay, more, None) {
            Err(Error::MoveRejected(MoveRejection::NotEnoughSpace { location, flag, available, .. })) => {
                assert_eq!((location, flag), (pilot.ship, crucysian_domain::flags::DRONE_BAY));
                assert!((available - 5.0).abs() < 1e-9);
            }
            other => panic!("expected the drone bay's refusal, got {:?}", other.map(|_| ())),
        }
        let split = into(bay, more, Some(1))?;
        assert_eq!(split.receipt.created[0].flag_id, 87);
        // Back to the cargo, and an evaluated bay capacity is honoured.
        into(ship, drones, Some(2))?;
        assert_eq!(pilot.row(drones)?, (pilot.ship as i64, 2, 87));
        let roomy = MoveTarget::Item { item_id: pilot.ship, flag: Some(crucysian_domain::flags::DRONE_BAY), capacity: Some(50.0) };
        into(roomy, more, None)?;
        assert_eq!(pilot.row(more)?.2, 87);
        // Audit rows are only for crossings of an in-space container: none here.
        let audited: i64 = pilot.db.call(|conn| Ok(conn.query_row("SELECT count(*) FROM item_moves WHERE op LIKE 'loot%' OR op LIKE 'stow%' OR op LIKE 'jettison%'", [], |r| r.get(0))?))?;
        assert_eq!(audited, 0);
        Ok(())
    }

}

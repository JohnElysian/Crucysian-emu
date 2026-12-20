//! Cargo in space: the one storage authority for loot-bearing wrecks and jetcans
//! standing in a solar system (`space_containers`, schema 38), the jettison that
//! creates a can, the rules of who may take from one (`LootPermit`), and how a
//! container leaves: an emptied jetcan at once, any container at its expiry, both
//! through the general destruction journal (`destruction.rs`). What a container
//! holds is always its owner's (the contents-owner trigger), so listing and the
//! permit need nothing but the container's row.
use super::{
    CharacterStateSnapshot, Error, Result, Storage, characters,
    destruction::{self, DestructionKind},
    id,
    item_moves::{self, MoveCommit, MoveReceipt, MoveRejection, MoveRequest, SpaceCustody},
    combat::{LossDebris, PositionedDebris},
    space::FLAG_IN_SPACE,
};
use crucysian_domain::ids;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

/// Target `const.typeCargoContainer` (01750:697), the can a jettison creates, and
/// `const.groupCargoContainer` (01750:288).
pub const JETCAN_TYPE: u64 = 23;
pub const GROUP_CARGO_CONTAINER: u64 = 12;
/// Target `const.groupBiomass` (01750:273): a pilot's corpse (types 25 and 29148,
/// 01750:727-728).
pub const GROUP_BIOMASS: u64 = 14;
const TICKS_PER_SECOND: i64 = 10_000_000;
const TICKS_PER_MS: i64 = 10_000;
/// A jetcan lasts an hour: type 23's own description says so.
pub const JETCAN_LIFETIME: i64 = 3_600 * TICKS_PER_SECOND;
/// A player wreck that still holds loot. Reconstruction: the client has
/// no period for it; two hours, the attribute 1162 default an empty one follows.
pub const PLAYER_WRECK_LIFETIME: i64 = 7_200 * TICKS_PER_SECOND;
/// A pilot's corpse left by a pod loss. Reconstruction: neither the
/// client nor its data gives corpses a period (types 25 and 29148 carry no 1162 and
/// no description of one); two hours, as root set.
pub const CORPSE_LIFETIME: i64 = 7_200 * TICKS_PER_SECOND;
/// Target attribute 1162 (milliseconds): how long an empty wreck stays, per type
/// (`static_cache_800006`, default `static_cache_800004`).
pub const WRECK_LIFETIME_ATTRIBUTE: u32 = 1162;
/// One jettison per pilot every 180 s. Continuum's value
/// (`server/crates/domain/src/combat_outcome/custody.rs:1401-1403`, revision
/// f0dfb4de); the client proves only that a cooldown exists (`ShpJettisonPending`).
pub const JETTISON_INTERVAL: i64 = 180 * TICKS_PER_SECOND;
/// Maximum items to destroy in one expiry writer turn, including the container.
const CONTAINER_RETIRE_CHUNK_ITEMS: usize = 16;
/// Containers one abandon may name. The client sends one, or every wreck of one
/// group in its ballpark (`AbandonAllLoot`, 00803:4767-4799); a longer list is
/// refused whole, so one call holds the writer for a bounded time.
pub const MAX_ABANDON_ITEMS: usize = 256;
/// "You do not own that wreck, you can't abandon something you don't own!"
pub const NOT_OWNER: &str = "AbandonWreckNotOwner";

/// Schema 38. A container's row is history: it stays after the container is
/// destroyed (`gone`), and only the live ones are indexed for a system's spawn,
/// soonest to expire first. Kinds: 1 jetcan (group 12), 2 wreck (186), 3
/// corpse (14).
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE space_containers(
        item_id INTEGER PRIMARY KEY REFERENCES items(id),
        solar_system_id INTEGER NOT NULL CHECK(solar_system_id>0),
        kind INTEGER NOT NULL CHECK(kind IN (1,2,3)),
        owner_id INTEGER NOT NULL CHECK(owner_id>0),
        owner_corporation_id INTEGER NOT NULL CHECK(owner_corporation_id>0),
        launcher_id INTEGER CHECK(launcher_id IS NULL OR launcher_id>0),
        abandoned INTEGER NOT NULL CHECK(abandoned IN (0,1)),
        emptied INTEGER NOT NULL CHECK(emptied IN (0,1)),
        created_sim INTEGER NOT NULL CHECK(created_sim>0),
        expires_sim INTEGER NOT NULL CHECK(expires_sim>created_sim),
        gone INTEGER NOT NULL CHECK(gone IN (0,1)),
        CHECK(kind=2 OR (launcher_id IS NULL AND emptied=0)));
      CREATE INDEX space_containers_live ON space_containers(solar_system_id,expires_sim,item_id) WHERE gone=0;
      CREATE TABLE space_jettison_times(
        character_id INTEGER PRIMARY KEY REFERENCES characters(id),
        last_sim INTEGER NOT NULL CHECK(last_sim>0));
      CREATE TRIGGER space_container_valid BEFORE INSERT ON space_containers
       WHEN NEW.gone<>0 OR NOT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id
            JOIN space_positions p ON p.item_id=i.id AND p.solar_system_id=NEW.solar_system_id
            JOIN static_cache_600004 t ON t.typeID=i.type_id
            WHERE i.id=NEW.item_id AND i.location_id=NEW.solar_system_id AND i.owner_id=NEW.owner_id
              AND i.quantity=1 AND m.flag_id=0 AND m.encoded_singleton=1
              AND t.groupID=CASE NEW.kind WHEN 1 THEN 12 WHEN 2 THEN 186 WHEN 3 THEN 14 END)
       BEGIN SELECT RAISE(ABORT,'space container must stand in its system'); END;
      CREATE TRIGGER space_container_identity BEFORE UPDATE ON space_containers
       WHEN NEW.item_id<>OLD.item_id OR NEW.solar_system_id<>OLD.solar_system_id OR NEW.kind<>OLD.kind
         OR NEW.owner_id<>OLD.owner_id OR NEW.owner_corporation_id<>OLD.owner_corporation_id
         OR NEW.launcher_id IS NOT OLD.launcher_id OR NEW.created_sim<>OLD.created_sim
         OR NEW.abandoned<OLD.abandoned OR NEW.emptied<OLD.emptied OR NEW.gone<OLD.gone OR OLD.gone=1
       BEGIN SELECT RAISE(ABORT,'space container identity is fixed'); END;
      CREATE TRIGGER space_container_no_delete BEFORE DELETE ON space_containers
       BEGIN SELECT RAISE(ABORT,'space container history is retained'); END;
      CREATE TRIGGER space_container_contents_insert BEFORE INSERT ON items
       WHEN EXISTS(SELECT 1 FROM space_containers c WHERE c.item_id=NEW.location_id AND c.owner_id<>NEW.owner_id)
       BEGIN SELECT RAISE(ABORT,'a space container holds only its owner''s items'); END;
      CREATE TRIGGER space_container_contents_update BEFORE UPDATE OF location_id,owner_id ON items
       WHEN EXISTS(SELECT 1 FROM space_containers c WHERE c.item_id=NEW.location_id AND c.owner_id<>NEW.owner_id)
       BEGIN SELECT RAISE(ABORT,'a space container holds only its owner''s items'); END;
    "#)?;
    Ok(())
}

/// What stands in space (`space_containers.kind`). A corpse stands and expires
/// like the others but is never opened, taken from or put into.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ContainerKind {
    Jetcan = 1,
    Wreck = 2,
    Corpse = 3,
}
impl ContainerKind {
    fn from_column(kind: i64) -> Result<Self> {
        match kind {
            1 => Ok(Self::Jetcan),
            2 => Ok(Self::Wreck),
            3 => Ok(Self::Corpse),
            _ => Err(Error::Integrity("unknown space container kind".into())),
        }
    }
    /// Whether it holds items anyone may reach (a corpse holds none).
    pub fn holds_items(self) -> bool {
        self != Self::Corpse
    }
}

/// How a pilot takes from a container. Taking is never refused
/// for want of rights: the client asks first (`ConfirmTakeFromContainer`,
/// 00493:301-335), and a theft is the law's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LootPermit {
    Own,
    /// A member of the owner's player corporation (`HaveLootRight`, 00318:1170-1186).
    Rights,
    /// The owner gave it up (`IsAbandoned`, 00318:1187-1190).
    Abandoned,
    /// Anyone else: the owner, and the owner's corporation if it is a player one, are
    /// told of the theft.
    Theft { owner: u64, corporation: Option<u64> },
}
impl LootPermit {
    /// Combine the permits of one move: the weaker right wins (a theft over all).
    fn or(self, other: Self) -> Self {
        fn rank(permit: LootPermit) -> u8 {
            match permit {
                LootPermit::Own => 0,
                LootPermit::Rights => 1,
                LootPermit::Abandoned => 2,
                LootPermit::Theft { .. } => 3,
            }
        }
        if rank(other) > rank(self) { other } else { self }
    }
}
pub(crate) fn merge_permits(a: Option<LootPermit>, b: Option<LootPermit>) -> Option<LootPermit> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.or(b)),
        (a, b) => a.or(b),
    }
}

/// The loot rule, shared by storage and the system task: a player corporation's
/// members share its loot rights; an NPC corporation shares nothing.
pub fn loot_permit(owner: u64, owner_corporation: u64, abandoned: bool, pilot: u64, pilot_corporation: u64) -> LootPermit {
    let player_corporation = ids::is_player_corporation(owner_corporation as i64).then_some(owner_corporation);
    if owner == pilot {
        LootPermit::Own
    } else if abandoned {
        LootPermit::Abandoned
    } else if player_corporation.is_some() && player_corporation == Some(pilot_corporation) {
        LootPermit::Rights
    } else {
        LootPermit::Theft { owner, corporation: player_corporation }
    }
}

/// A container's row as it stands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpaceContainer {
    pub item_id: u64,
    pub type_id: u32,
    pub kind: ContainerKind,
    pub owner: u64,
    pub owner_corporation: u64,
    /// A wreck's ship.
    pub launcher: Option<u64>,
    pub abandoned: bool,
    pub emptied: bool,
    pub created_sim: i64,
    pub expires_sim: i64,
}
impl SpaceContainer {
    pub fn permit(&self, pilot: u64, pilot_corporation: u64) -> LootPermit {
        loot_permit(self.owner, self.owner_corporation, self.abandoned, pilot, pilot_corporation)
    }
}

pub(crate) const CONTAINER_COLUMNS: &str = "c.item_id,i.type_id,c.kind,c.owner_id,c.owner_corporation_id,c.launcher_id,c.abandoned,c.emptied,c.created_sim,c.expires_sim";
pub(crate) fn container_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, i64, i64, i64, i64, Option<i64>, bool, bool, i64, i64)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?))
}
pub(crate) fn container_of(row: (i64, i64, i64, i64, i64, Option<i64>, bool, bool, i64, i64)) -> Result<SpaceContainer> {
    let (item, type_id, kind, owner, corporation, launcher, abandoned, emptied, created, expires) = row;
    Ok(SpaceContainer {
        item_id: item as u64,
        type_id: u32::try_from(type_id).map_err(|_| Error::Integrity("container type".into()))?,
        kind: ContainerKind::from_column(kind)?,
        owner: owner as u64,
        owner_corporation: corporation as u64,
        launcher: launcher.map(|ship| ship as u64),
        abandoned,
        emptied,
        created_sim: created,
        expires_sim: expires,
    })
}

/// The container `item` standing in `system` now. NotFound when it never was a
/// space container; `NotAContainer` for a corpse; `ContainerGone` (naming its
/// type) once it is destroyed, expired or elsewhere.
pub(crate) fn live(tx: &Transaction<'_>, system: i64, item: i64, at_sim: i64) -> Result<SpaceContainer> {
    let row = tx
        // The columns of `CONTAINER_COLUMNS`, written out so the statement is
        // compiled at startup (`build.rs` collects literal SQL only).
        .prepare_cached(
            "SELECT c.item_id,i.type_id,c.kind,c.owner_id,c.owner_corporation_id,c.launcher_id,c.abandoned,c.emptied,c.created_sim,c.expires_sim,
                    c.gone=0 AND c.solar_system_id=?2 AND i.location_id=?2
             FROM space_containers c JOIN items i ON i.id=c.item_id WHERE c.item_id=?1",
        )?
        .query_row(params![item, system], |r| Ok((container_row(r)?, r.get::<_, bool>(10)?)))
        .optional()?;
    let (row, standing) = row.ok_or(Error::NotFound)?;
    let container = container_of(row)?;
    if !container.kind.holds_items() {
        return Err(MoveRejection::NotAContainer.into());
    }
    if !standing || container.expires_sim <= at_sim {
        return Err(MoveRejection::ContainerGone { type_id: container.type_id }.into());
    }
    Ok(container)
}

/// Record a container standing in space (its item, metadata and position exist),
/// and answer its row as committed: the one source of its expiry.
pub(crate) fn insert_container(tx: &Transaction<'_>, system: i64, container: SpaceContainer) -> Result<SpaceContainer> {
    let SpaceContainer { item_id, kind, owner, owner_corporation, launcher, emptied, created_sim, expires_sim, .. } = container;
    tx.prepare_cached("INSERT INTO space_containers VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0)")?.execute(params![
        id(item_id)?, system, kind as i64, id(owner)?, id(owner_corporation)?,
        launcher.map(id).transpose()?, container.abandoned, emptied, created_sim, expires_sim
    ])?;
    Ok(container)
}

/// Loot is rolled once at the kill. The storage worker allocates all item IDs
/// and commits the wreck before the system exposes it to any pilot.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct NpcWreck {
    pub system: u64,
    pub type_id: u32,
    pub owner: u64,
    pub owner_corporation: u64,
    pub launcher: Option<u64>,
    pub created_sim: i64,
    pub expires_sim: i64,
    pub position: [f64; 3],
    /// What it holds: a type and how many.
    pub loot: Vec<(u32, u32)>,
}

pub(super) fn record_wreck(tx: &Transaction<'_>, wreck: &NpcWreck) -> Result<SpaceContainer> {
    if wreck.loot.is_empty() || wreck.loot.len() > super::combat::MAX_LOST_ITEMS
        || wreck.loot.iter().any(|&(ty, count)| ty == 0 || count == 0)
    {
        return Err(Error::Invalid("invalid NPC wreck loot"));
    }
    let (owner, system) = (id(wreck.owner)?, id(wreck.system)?);
    let items = characters::allocate_item_batch(tx, &characters::StaticIdCheck::load(tx)?, wreck.loot.len() + 1)?;
    let item = items[0];
    super::combat::place_in_space(tx, item, u64::from(wreck.type_id), owner, system, super::space::finite(wreck.position)?)?;
    let container = insert_container(tx, system, SpaceContainer {
        item_id: item as u64,
        type_id: wreck.type_id,
        kind: ContainerKind::Wreck,
        owner: wreck.owner,
        owner_corporation: wreck.owner_corporation,
        launcher: wreck.launcher,
        abandoned: false,
        emptied: false,
        created_sim: wreck.created_sim,
        expires_sim: wreck.expires_sim,
    })?;
    let mut insert = tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?;
    for (stack, &(type_id, quantity)) in items.into_iter().skip(1).zip(&wreck.loot) {
        insert.execute(params![stack, type_id, owner, item, quantity])?;
        item_moves::restore_metadata(tx, stack, 0, 0)?;
    }
    Ok(container)
}

/// How long a wreck of this type stays once empty (attribute 1162).
fn empty_wreck_lifetime(tx: &Transaction<'_>, type_id: i64) -> Result<i64> {
    let ms = item_moves::type_attribute(tx, type_id, WRECK_LIFETIME_ATTRIBUTE)?;
    if !(ms.is_finite() && ms > 0.0) {
        return Ok(PLAYER_WRECK_LIFETIME);
    }
    Ok((ms as i64).saturating_mul(TICKS_PER_MS))
}

/// What a loss leaves standing, in the loss's own
/// transaction: a ship's wreck (`Some(ship)`; one born empty follows attribute
/// 1162) or a capsule's corpse (`None`), owned by the pilot `profile` was before.
pub(crate) fn record_loss_debris(
    tx: &Transaction<'_>,
    debris: i64,
    profile: &CharacterStateSnapshot,
    wreck_of: Option<i64>,
    empty: bool,
    at_sim: i64,
) -> Result<SpaceContainer> {
    let type_id: i64 = tx.prepare_cached("SELECT type_id FROM items WHERE id=?1")?.query_row([debris], |r| r.get(0))?;
    let (kind, lifetime) = match wreck_of {
        Some(_) if empty => (ContainerKind::Wreck, empty_wreck_lifetime(tx, type_id)?),
        Some(_) => (ContainerKind::Wreck, PLAYER_WRECK_LIFETIME),
        None => (ContainerKind::Corpse, CORPSE_LIFETIME),
    };
    let row = SpaceContainer {
        item_id: debris as u64,
        type_id: u32::try_from(type_id).map_err(|_| Error::Integrity("debris type".into()))?,
        kind,
        owner: profile.character_id,
        owner_corporation: profile.corporation_id,
        launcher: wreck_of.map(|ship| ship as u64),
        abandoned: false,
        emptied: wreck_of.is_some() && empty,
        created_sim: at_sim,
        expires_sim: at_sim.saturating_add(lifetime),
    };
    insert_container(tx, id(profile.solar_system_id)?, row)
}

/// A container's row whatever its state (a loss's replay reads its debris here).
pub(crate) fn container_by_id(conn: &rusqlite::Connection, item: i64) -> Result<Option<SpaceContainer>> {
    conn.prepare_cached(&format!("SELECT {CONTAINER_COLUMNS} FROM space_containers c JOIN items i ON i.id=c.item_id WHERE c.item_id=?1"))?
        .query_row([item], container_row)
        .optional()?
        .map(container_of)
        .transpose()
}

/// After a move: a jetcan left empty is destroyed in the same transaction; a wreck
/// left empty is marked so and shortened to its type's empty lifetime.
pub(crate) fn settle(tx: &Transaction<'_>, profile: &CharacterStateSnapshot, at_sim: i64, space: &mut [SpaceCustody]) -> Result<()> {
    for custody in space.iter_mut().filter(|c| c.permit.is_some()) {
        let container = id(custody.container)?;
        let empty: bool = tx
            .prepare_cached("SELECT NOT EXISTS(SELECT 1 FROM items WHERE location_id=?1)")?
            .query_row([container], |r| r.get(0))?;
        if !empty {
            continue;
        }
        match custody.kind {
            ContainerKind::Jetcan => {
                destruction::destroy(
                    tx,
                    &format!("{}_{container}", DestructionKind::JetcanEmptied.name()),
                    DestructionKind::JetcanEmptied,
                    Some(profile.character_id),
                    Some(profile.solar_system_id),
                    at_sim,
                    &[custody.container],
                )?;
                leave_space(tx, container)?;
                custody.destroyed = true;
            }
            ContainerKind::Wreck => {
                let (type_id, expires, emptied): (i64, i64, bool) = tx
                    .prepare_cached("SELECT i.type_id,c.expires_sim,c.emptied FROM space_containers c JOIN items i ON i.id=c.item_id WHERE c.item_id=?1")?
                    .query_row([container], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                if emptied {
                    continue;
                }
                let shortened = expires.min(at_sim.saturating_add(empty_wreck_lifetime(tx, type_id)?)).max(at_sim + 1);
                tx.prepare_cached("UPDATE space_containers SET emptied=1,expires_sim=?2 WHERE item_id=?1")?
                    .execute(params![container, shortened])?;
                custody.emptied = true;
                custody.expires_sim = Some(shortened);
            }
            // `live` never lets a move reach a corpse.
            ContainerKind::Corpse => {}
        }
    }
    Ok(())
}

/// A destroyed container's last trace in space: its position goes, its row stays
/// as history.
fn leave_space(tx: &Transaction<'_>, container: i64) -> Result<()> {
    tx.prepare_cached("DELETE FROM space_positions WHERE item_id=?1")?.execute([container])?;
    tx.prepare_cached("UPDATE space_containers SET gone=1 WHERE item_id=?1")?.execute([container])?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum RetirementProgress {
    Gone,
    More,
    Retired,
}

fn retire_container_batch(conn: &mut Connection, item: i64, at_sim: i64, wreck_system: Option<i64>) -> Result<RetirementProgress> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = retire_in_transaction(&tx, item, at_sim, wreck_system)?;
    tx.commit()?;
    Ok(result)
}

/// Salvage moved every child into its successor. Retire the shell under the
/// very same commit as those moves and the pilot's materials, or undo it all.
pub(super) fn retire_salvaged_wreck(tx: &Transaction<'_>, item: i64, system: i64, at_sim: i64) -> Result<()> {
    if tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE location_id=?1)")?
        .query_row([item], |row| row.get::<_, bool>(0))?
        || retire_in_transaction(tx, item, at_sim, Some(system))? != RetirementProgress::Retired
    {
        return Err(Error::Conflict("salvage did not retire an empty wreck"));
    }
    Ok(())
}

fn retire_in_transaction(tx: &Transaction<'_>, item: i64, at_sim: i64, wreck_system: Option<i64>) -> Result<RetirementProgress> {
    let row: Option<(i64, bool, i64, i64, i64)> = tx
        .prepare_cached("SELECT solar_system_id,gone,expires_sim,kind,created_sim FROM space_containers WHERE item_id=?1")?
        .query_row([item], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .optional()?;
    let Some((system, gone, expires, kind, created)) = row else { return Err(Error::NotFound) };
    if wreck_system.is_some_and(|expected| expected != system || kind != ContainerKind::Wreck as i64) {
        return Err(Error::Invalid("wreck cleanup requires a wreck in the selected system"));
    }
    if gone {
        return Ok(RetirementProgress::Gone);
    }
    let at_sim = if wreck_system.is_some() { at_sim.max(created + 1) } else { at_sim };
    if expires > at_sim {
        if wreck_system.is_none() {
            return Err(Error::Conflict("container expiry is not due"));
        }
        // Persist the shortened lifetime in the first chunk. The ordinary
        // expiry path then finishes the retirement even after a restart.
        tx.prepare_cached("UPDATE space_containers SET expires_sim=?2 WHERE item_id=?1")?
            .execute((item, at_sim))?;
    }

    // Walk by the location index, picking children before their parent. A short
    // turn does not scan the remaining contents. The next turn sees only items
    // that were still in the container when the previous turn committed.
    let mut children = tx.prepare_cached("SELECT id FROM items WHERE location_id=?1 AND id>?2 ORDER BY id LIMIT 1")?;
    let mut path = vec![(item, 0)];
    let mut items = Vec::with_capacity(CONTAINER_RETIRE_CHUNK_ITEMS);
    while items.len() < CONTAINER_RETIRE_CHUNK_ITEMS {
        let Some((parent, last_child)) = path.last_mut() else { break };
        let child = children.query_row(params![*parent, *last_child], |r| r.get::<_, i64>(0)).optional()?;
        if let Some(child) = child {
            *last_child = child;
            path.push((child, 0));
        } else {
            items.push(*parent as u64);
            path.pop();
        }
    }
    drop(children);

    let retired = path.is_empty();
    let kind = DestructionKind::ContainerExpiry;
    let operation = if retired {
        format!("{}_{item}", kind.name())
    } else {
        format!("{}_{item}_{}", kind.name(), items[0])
    };
    destruction::destroy(tx, &operation, kind, None, Some(system as u64), at_sim, &items)?;
    if retired {
        leave_space(tx, item)?;
    }
    Ok(if retired { RetirementProgress::Retired } else { RetirementProgress::More })
}

/// Where a jettison's items go: a new can at the ship's
/// position, or, for the chunks after the first, the pilot's can the first made.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum JettisonInto {
    NewCan { position: [f64; 3] },
    Can(u64),
}
/// A jettison chunk: the stacks the pilot drops out of its hull.
#[derive(Clone, Debug, PartialEq)]
pub struct JettisonPlan {
    pub items: Vec<u64>,
    pub into: JettisonInto,
}

/// What stands in a system at its spawn.
pub struct StandingDebris {
    pub debris: Vec<PositionedDebris>,
    /// Live rows beyond the budget, left unloaded (the latest to expire).
    pub overflow: u64,
}

impl Storage {
    /// What stands in a system at its spawn: its
    /// jetcans, wrecks and corpses from the live index, at most `limit`, the
    /// soonest to expire first. History never stops a spawn: rows beyond
    /// the budget are counted in `overflow` and left for later.
    pub fn space_debris(&self, system: u64, limit: usize) -> Result<StandingDebris> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let system = id(system)?;
            let cap = i64::try_from(limit).map_err(|_| Error::Invalid("debris limit"))?;
            let mut query = tx.prepare_cached(&format!(
                "SELECT {CONTAINER_COLUMNS},p.x,p.y,p.z,NOT EXISTS(SELECT 1 FROM items x WHERE x.location_id=c.item_id)
                 FROM space_containers c JOIN items i ON i.id=c.item_id AND i.location_id=c.solar_system_id
                 JOIN space_positions p ON p.item_id=c.item_id AND p.solar_system_id=c.solar_system_id
                 WHERE c.solar_system_id=?1 AND c.gone=0 ORDER BY c.expires_sim,c.item_id LIMIT ?2"
            ))?;
            let mut rows = query.query(params![system, cap.saturating_add(1)])?;
            let (mut debris, mut more) = (Vec::new(), false);
            while let Some(row) = rows.next()? {
                if debris.len() == limit {
                    more = true;
                    break;
                }
                let container = container_of(container_row(row)?)?;
                debris.push(PositionedDebris {
                    debris: LossDebris { container, empty: row.get(13)? },
                    position: [row.get(10)?, row.get(11)?, row.get(12)?],
                });
            }
            drop(rows);
            drop(query);
            let overflow = if more {
                let live: i64 = tx
                    .prepare_cached("SELECT count(*) FROM space_containers WHERE solar_system_id=?1 AND gone=0")?
                    .query_row([system], |r| r.get(0))?;
                (live - cap).max(0) as u64
            } else {
                0
            };
            Ok(StandingDebris { debris, overflow })
        })
    }

    /// A jettison chunk, one IMMEDIATE transaction. Into a new can:
    /// the cooldown (`JettisonPending`), the can at the ship and its row, then the
    /// cooldown's new time; into the pilot's can the first chunk made (within
    /// reach, `MoveRequest::reached`): neither. Both move each stack with the same
    /// `move_stack` every move uses, audited as a jettison. The new can is in the
    /// receipt (`jettisoned`).
    pub fn commit_jettison<P, F>(&self, request: MoveRequest, plan: JettisonPlan, prepare: F) -> Result<MoveCommit<P>>
    where
        P: Send + 'static,
        F: FnOnce(&MoveReceipt) -> Result<P> + Send + 'static,
    {
        if plan.items.is_empty() || plan.items.len() > item_moves::SPACE_CUSTODY_CHUNK_ITEMS || request.at_sim_time <= 0 {
            return Err(Error::Invalid("invalid jettison"));
        }
        let into = match plan.into {
            JettisonInto::NewCan { position } => JettisonInto::NewCan { position: super::space::finite(position)? },
            can => can,
        };
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = item_moves::context(&tx, request)?;
            if !profile.is_in_space() {
                return Err(Error::Conflict("jettison needs a ship in space"));
            }
            let (character, system) = (id(profile.character_id)?, id(profile.solar_system_id)?);
            let at = request.at_sim_time;
            let (can, created) = match into {
                JettisonInto::Can(can) => {
                    let found = live(&tx, system, id(can)?, at)?;
                    if found.kind != ContainerKind::Jetcan || found.owner != profile.character_id || !request.reached.contains(&can) {
                        return Err(Error::NotFound);
                    }
                    (id(can)?, None)
                }
                JettisonInto::NewCan { position } => {
                    let last: Option<i64> = tx
                        .prepare_cached("SELECT last_sim FROM space_jettison_times WHERE character_id=?1")?
                        .query_row([character], |r| r.get(0))
                        .optional()?;
                    if let Some(next) = last.map(|last| last.saturating_add(JETTISON_INTERVAL))
                        && at < next
                    {
                        return Err(MoveRejection::JettisonPending { remaining: next - at }.into());
                    }
                    let can = characters::allocate_skill_item(&tx, &characters::StaticIdCheck::load(&tx)?)?;
                    tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,1)")?
                        .execute(params![can, JETCAN_TYPE as i64, character, system])?;
                    item_moves::restore_metadata(&tx, can, i64::from(FLAG_IN_SPACE), 1)?;
                    tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([can])?;
                    let [x, y, z] = position;
                    tx.prepare_cached("INSERT INTO space_positions VALUES(?1,?2,?3,?4,?5)")?
                        .execute(params![can, system, x, y, z])?;
                    let container = insert_container(&tx, system, SpaceContainer {
                        item_id: can as u64,
                        type_id: JETCAN_TYPE as u32,
                        kind: ContainerKind::Jetcan,
                        owner: profile.character_id,
                        owner_corporation: profile.corporation_id,
                        launcher: None,
                        abandoned: false,
                        emptied: false,
                        created_sim: at,
                        expires_sim: at.saturating_add(JETCAN_LIFETIME),
                    })?;
                    tx.prepare_cached("INSERT INTO space_jettison_times VALUES(?1,?2) ON CONFLICT(character_id) DO UPDATE SET last_sim=excluded.last_sim")?
                        .execute(params![character, at])?;
                    (can, Some(container))
                }
            };
            let mut receipt = item_moves::jettison_into(&tx, &profile, request, can, &plan.items)?;
            // The can is the jettison's own: a custody change only of what it holds.
            receipt.space.retain(|c| c.container != can as u64);
            receipt.jettisoned = created;
            item_moves::bump_revision(&tx, character)?;
            let reservation = prepare(&receipt)?;
            tx.commit()?;
            Ok(MoveCommit { receipt, reservation })
        })
    }

    /// `beyonce.CmdAbandonLoot(ids)` (00803:4755-4802): the owner gives
    /// these containers up, in one transaction, and anyone may then take from them
    /// without theft (`IsAbandoned`, 00318:1187-1190). Each must be the pilot's own
    /// jetcan or wreck standing in its system, else nothing changes and the answer
    /// is `AbandonWreckNotOwner`; one already abandoned is left as it is. Answers
    /// the containers this call abandoned.
    pub fn abandon_space_containers(&self, character: u64, system: u64, containers: Vec<u64>, at_sim: i64) -> Result<Vec<u64>> {
        if containers.len() > MAX_ABANDON_ITEMS {
            return Err(Error::Invalid("too many containers to abandon"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let system = id(system)?;
            let mut abandoned = Vec::new();
            for container in containers {
                let found = match live(&tx, system, id(container)?, at_sim) {
                    Ok(found) if found.owner == character => found,
                    Ok(_) | Err(Error::NotFound | Error::MoveRejected(_)) => return Err(Error::Refused(NOT_OWNER)),
                    Err(error) => return Err(error),
                };
                if found.abandoned || abandoned.contains(&container) {
                    continue;
                }
                tx.prepare_cached("UPDATE space_containers SET abandoned=1 WHERE item_id=?1")?.execute([id(container)?])?;
                abandoned.push(container);
            }
            tx.commit()?;
            Ok(abandoned)
        })
    }

    /// Retire an expired container in bounded writer turns, children before
    /// their parent. An interrupted retirement resumes from live custody, and
    /// the final turn marks the container gone. Returns whether this call did so.
    pub fn retire_space_container(&self, container: u64, at_sim: i64) -> Result<bool> {
        self.retire_container(container, at_sim, None)
    }

    /// End a wreck's lifetime under an authorized grid cleanup.
    pub fn clear_space_wreck(&self, wreck: u64, system: u64, at_sim: i64) -> Result<bool> {
        self.retire_container(wreck, at_sim, Some(id(system)?))
    }

    fn retire_container(&self, container: u64, at_sim: i64, wreck_system: Option<i64>) -> Result<bool> {
        let item = id(container)?;
        loop {
            match self.call(move |conn| retire_container_batch(conn, item, at_sim, wreck_system))? {
                RetirementProgress::Gone => return Ok(false),
                RetirementProgress::More => {}
                RetirementProgress::Retired => return Ok(true),
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::space_events::{EventResult, SpaceEvent};
    use crate::space_salvage::{SalvageOutcome, SalvageRequest};
    use std::sync::Arc;
    use crate::item_moves::{
        ItemMerge, ItemMove, MoveTarget,
        tests::{AMMO, CAN, CORPSE, DRONE, Pilot, WRECK},
    };

    const AT: i64 = 1_000_000_000;

    fn count(db: &Storage, sql: &'static str) -> Result<i64> {
        db.call(move |conn| Ok(conn.query_row(sql, [], |r| r.get(0))?))
    }
    fn execute(db: &Storage, sql: &'static str) -> Result<usize> {
        db.call(move |conn| Ok(conn.execute(sql, [])?))
    }
    /// The owner in space with ammo in its cargo, and a second pilot beside it.
    fn two_pilots() -> Result<(Pilot, MoveRequest, Pilot, MoveRequest, [u64; 2])> {
        let owner = Pilot::new()?;
        let ammo = owner.grant(1, AMMO, 10, false)?;
        let more = owner.grant(2, AMMO, 4, false)?;
        let thief = owner.another("Thief", 9)?;
        let cargo = MoveTarget::Item { item_id: owner.ship, flag: None, capacity: None };
        owner.move_to(cargo, ammo, None)?;
        owner.move_to(cargo, more, None)?;
        crate::space::tests::static_map(&owner.db)?;
        let at = |request: MoveRequest| MoveRequest { at_sim_time: AT, ..request };
        let owner_request = at(owner.undock(1)?);
        let thief_request = at(thief.undock(2)?);
        Ok((owner, owner_request, thief, thief_request, [ammo, more]))
    }
    /// A jettison into a new can; its receipt and the can's row.
    struct Jettisoned {
        container: SpaceContainer,
        receipt: MoveReceipt,
    }
    fn jettison(pilot: &Pilot, request: MoveRequest, items: &[u64]) -> Result<Jettisoned> {
        let plan = JettisonPlan { items: items.to_vec(), into: JettisonInto::NewCan { position: [1.0e10, -2.5e9, 3.0e8] } };
        let commit = pilot.db.commit_jettison(request, plan, |_| Ok(()))?;
        let container = commit.receipt.jettisoned.ok_or(Error::NotFound)?;
        Ok(Jettisoned { container, receipt: commit.receipt })
    }

    /// Design B.6: a jettison makes a can at the ship holding what was dropped,
    /// audited, and the next waits out the cooldown.
    #[test]
    fn a_jettison_makes_a_can_at_the_ship_and_waits_out_its_cooldown() -> Result<()> {
        let (owner, request, _, _, [ammo, more]) = two_pilots()?;
        let done = jettison(&owner, request, &[ammo])?;
        let can = done.container.item_id;
        assert_eq!((done.container.kind, done.container.owner), (ContainerKind::Jetcan, owner.character));
        assert_eq!(done.container.expires_sim, AT + JETCAN_LIFETIME);
        assert_eq!(owner.row(can)?, (7, 1, 0));
        assert_eq!(owner.row(ammo)?, (can as i64, 10, 0));
        assert_eq!(done.receipt.moved.len(), 1);
        assert!(done.receipt.space.is_empty(), "the new can is the system's to add, not a custody change");
        assert_eq!(count(&owner.db, "SELECT count(*) FROM item_moves WHERE op LIKE 'jettison_%'")?, 1);
        let listed = owner.db.space_debris(7, 10)?.debris;
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].debris.empty && !listed[0].debris.wreck());
        assert_eq!(listed[0].debris.container, done.container);
        // The cooldown refuses until 180 s have passed, then allows.
        let soon = MoveRequest { at_sim_time: AT + JETTISON_INTERVAL - 1, ..request };
        match jettison(&owner, soon, &[more]) {
            Err(Error::MoveRejected(MoveRejection::JettisonPending { remaining })) => assert_eq!(remaining, 1),
            other => panic!("expected the cooldown, got {:?}", other.map(|_| ())),
        }
        let later = MoveRequest { at_sim_time: AT + JETTISON_INTERVAL, ..request };
        jettison(&owner, later, &[more])?;
        assert_eq!(owner.db.space_debris(7, 10)?.debris.len(), 2);
        // Over its budget a system still spawns, with the soonest to expire.
        let budget = owner.db.space_debris(7, 1)?;
        assert_eq!((budget.debris[0].debris.container, budget.overflow), (done.container, 1));
        Ok(())
    }

    /// Design B.6: only the pilot's own stacks in its cargo go out, no container
    /// in a can; the chunks after the first go into the pilot's can within reach,
    /// without the cooldown.
    #[test]
    fn a_jettison_takes_only_cargo_and_its_later_chunks_fill_the_same_can() -> Result<()> {
        let owner = Pilot::new()?;
        let cargo = MoveTarget::Item { item_id: owner.ship, flag: None, capacity: None };
        let bay = MoveTarget::Item { item_id: owner.ship, flag: Some(crucysian_domain::flags::DRONE_BAY), capacity: None };
        let (ammo, more, drone, box_) = (owner.grant(1, AMMO, 10, false)?, owner.grant(2, AMMO, 4, false)?,
            owner.grant(3, DRONE, 1, false)?, owner.grant(4, CAN, 1, true)?);
        for item in [ammo, more, drone, box_] {
            owner.move_to(cargo, item, None)?;
        }
        owner.move_to(bay, drone, None)?;
        crate::space::tests::static_map(&owner.db)?;
        let request = MoveRequest { at_sim_time: AT, ..owner.undock(1)? };
        let refused = |items: &[u64]| match jettison(&owner, request, items) {
            Err(Error::MoveRejected(rejection)) => Some(rejection),
            _ => None,
        };
        assert!(matches!(refused(&[drone]), Some(MoveRejection::CannotJettison { type_id }) if u64::from(type_id) == DRONE));
        assert!(matches!(refused(&[box_]), Some(MoveRejection::ContainerUnsuitable { group: 12 })));
        assert_eq!(count(&owner.db, "SELECT count(*) FROM space_containers")?, 0, "a refusal leaves no can");
        let can = jettison(&owner, request, &[ammo])?.container.item_id;
        let into = |reached: [u64; 2]| {
            let plan = JettisonPlan { items: vec![more], into: JettisonInto::Can(can) };
            owner.db.commit_jettison(MoveRequest { reached, ..request }, plan, |_| Ok(()))
        };
        assert!(matches!(into([0, 0]), Err(Error::NotFound)), "a later chunk needs the can in reach");
        let later = into([can, 0])?;
        assert!(later.receipt.jettisoned.is_none() && later.receipt.space.is_empty());
        assert_eq!(owner.row(more)?.0, can as i64);
        assert_eq!(count(&owner.db, "SELECT count(*) FROM item_moves WHERE op LIKE 'jettison_%'")?, 2);
        Ok(())
    }

    /// Design C.2: anyone may put into a can and the items become its owner's; a
    /// take needs the system's reach, records a theft for an NPC corporation's
    /// pilot, and an emptied can goes in the same transaction.
    #[test]
    fn a_can_takes_from_anyone_for_its_owner_and_implodes_once_emptied() -> Result<()> {
        let (owner, request, thief, thief_request, [ammo, more]) = two_pilots()?;
        let can = jettison(&owner, request, &[ammo])?.container.item_id;
        let into_can = MoveTarget::Item { item_id: can, flag: None, capacity: None };
        // Out of reach, the can is not there for the thief.
        let take = |request: MoveRequest, item: u64, quantity| {
            thief.db.move_items(request, MoveTarget::Item { item_id: thief.ship, flag: None, capacity: None },
                vec![ItemMove { item_id: item, source_id: can, quantity }], |_| Ok(()))
        };
        assert!(matches!(take(thief_request, ammo, Some(3)), Err(Error::NotFound)));
        let reached = MoveRequest { reached: [can, 0], ..thief_request };
        let partial = take(reached, ammo, Some(3))?;
        assert_eq!(partial.receipt.space.len(), 1);
        let custody = partial.receipt.space[0];
        assert_eq!(custody.permit, Some(LootPermit::Theft { owner: owner.character, corporation: None }));
        assert!(!custody.destroyed);
        let taken = partial.receipt.created[0].item.id;
        assert_eq!((thief.owner(taken)?, owner.row(ammo)?.1), (thief.character, 7));
        // The owner puts more in: still the owner's.
        let owner_reach = MoveRequest { reached: [can, 0], ..request };
        owner.db.move_items(owner_reach, into_can, vec![ItemMove { item_id: more, source_id: owner.ship, quantity: None }], |_| Ok(()))?;
        assert_eq!(owner.row(more)?.0, can as i64);
        // The thief stows its loot back: it becomes the can owner's.
        thief.db.move_items(reached, into_can, vec![ItemMove { item_id: taken, source_id: thief.ship, quantity: None }], |_| Ok(()))?;
        assert_eq!(owner.owner(taken)?, owner.character);
        // Merging out of the can retires the source in the owner's name.
        let merged = thief.db.move_items(reached, MoveTarget::Item { item_id: thief.ship, flag: None, capacity: None },
            vec![ItemMove { item_id: ammo, source_id: can, quantity: None }], |_| Ok(()))?;
        assert_eq!(merged.receipt.moved[0].from_owner, owner.character);
        thief.db.merge_items(reached, MoveTarget::Item { item_id: thief.ship, flag: None, capacity: None }, can,
            vec![ItemMerge { source_id: taken, destination_id: ammo, quantity: 3 }], |_| Ok(()))?;
        assert_eq!(owner.row(taken)?.0, 10, "the merged stack is journaled");
        // The last stack out leaves the can empty: it is destroyed with the take.
        let last = take(reached, more, None)?;
        assert!(last.receipt.space[0].destroyed);
        assert_eq!(owner.row(can)?.0, 10);
        assert!(owner.db.space_debris(7, 10)?.debris.is_empty());
        let put_back = thief.db.move_items(reached, into_can, vec![ItemMove { item_id: more, source_id: thief.ship, quantity: None }], |_| Ok(()));
        assert!(matches!(put_back, Err(Error::MoveRejected(MoveRejection::ContainerGone { type_id: 23 }))));
        let audited = count(&owner.db, "SELECT count(*) FROM item_moves WHERE op LIKE 'loot_%' OR op LIKE 'stow_%'")?;
        assert_eq!(audited, 6, "three takes, two stows and one merge out");
        Ok(())
    }

    /// A wreck takes nothing in; emptied, it stays, marked, for its
    /// type's empty life (attribute 1162).
    #[test]
    fn a_wreck_refuses_what_is_put_in_and_shortens_its_life_once_emptied() -> Result<()> {
        let (owner, request, thief, thief_request, [ammo, more]) = two_pilots()?;
        // The fixture's stand-in for a loss: a wreck in system 7 holding the ammo.
        let wreck = owner.ship + 1_000;
        stand(&owner.db, &[wreck], ContainerKind::Wreck, owner.character, AT + PLAYER_WRECK_LIFETIME)?;
        let to_wreck = MoveTarget::Item { item_id: wreck, flag: None, capacity: None };
        let reach = MoveRequest { reached: [wreck, 0], ..request };
        let refused = owner.db.move_items(reach, to_wreck, vec![ItemMove { item_id: ammo, source_id: owner.ship, quantity: None }], |_| Ok(()));
        assert!(matches!(refused, Err(Error::MoveRejected(MoveRejection::IntoWreck))));
        // Fill it the way a loss does (straight into its contents).
        owner.db.call(move |conn| Ok(conn.execute("UPDATE items SET location_id=?2 WHERE id=?1", params![more as i64, wreck as i64])?))?;
        owner.db.call(move |conn| Ok(conn.execute("INSERT INTO item_metadata VALUES(?1,0,0)", [more as i64])?))?;
        let later = AT + 100;
        let reached = MoveRequest { reached: [wreck, 0], at_sim_time: later, ..thief_request };
        let taken = thief.db.move_items(reached, MoveTarget::Item { item_id: thief.ship, flag: None, capacity: None },
            vec![ItemMove { item_id: more, source_id: wreck, quantity: None }], |_| Ok(()))?;
        let custody = taken.receipt.space[0];
        assert!(custody.emptied && !custody.destroyed);
        assert_eq!(custody.expires_sim, Some(later + 600 * TICKS_PER_SECOND), "the system hears the new expiry");
        let standing = owner.db.space_debris(7, 4)?.debris;
        let row = standing[0].debris.container;
        assert!(standing[0].debris.empty && row.emptied);
        assert_eq!(row.expires_sim, later + 600 * TICKS_PER_SECOND);
        Ok(())
    }

    fn npc_wreck(owner: &Pilot, loot: Vec<(u32, u32)>) -> Arc<SpaceEvent> {
        Arc::new(SpaceEvent::Wreck(NpcWreck {
            system: 7, type_id: WRECK as u32, owner: owner.character, owner_corporation: 5,
            launcher: Some(99), created_sim: AT, expires_sim: AT + PLAYER_WRECK_LIFETIME,
            position: [1.0e10, -2.5e9, 3.0e8], loot,
        }))
    }

    fn salvage(pilot: &Pilot, request: MoveRequest, wreck: u64) -> SalvageRequest {
        SalvageRequest {
            character: pilot.character, ship: pilot.ship, system: 7, context: request.expected_context_revision,
            at_sim: AT + 1000, wreck: Some(wreck), position: [1.0e10, -2.5e9, 3.0e8],
            hold_capacity: 100.0, materials: vec![(AMMO as u32, 3)],
        }
    }

    #[test]
    fn an_unopened_npc_wreck_survives_unload_restart_and_redelivery() -> Result<()> {
        let (owner, request, _, _, _) = two_pilots()?;
        let event = npc_wreck(&owner, vec![(AMMO as u32, 25)]);
        let EventResult::Wreck(Some(row)) = owner.db.record_space_event([1; 16], event.clone())? else { panic!() };
        let owner = owner.restarted()?;
        let debris = owner.db.space_debris(7, 4)?.debris;
        assert!(debris.len() == 1 && !debris[0].debris.empty);
        assert_eq!(debris[0].debris.container, row);
        assert_eq!(debris[0].position, [1.0e10, -2.5e9, 3.0e8]);
        assert_eq!((row.owner, row.launcher, row.expires_sim), (owner.character, Some(99), AT + PLAYER_WRECK_LIFETIME));
        assert_eq!(owner.db.record_space_event([1; 16], event.clone())?, EventResult::Wreck(Some(row)));
        let wreck = row.item_id;
        assert_eq!(count(&owner.db, "SELECT count(*) FROM items i JOIN space_containers c ON i.location_id=c.item_id")?, 1);
        let item = owner.db.call(move |conn| Ok(conn.query_row("SELECT id FROM items WHERE location_id=?1", [wreck as i64], |r| r.get::<_, i64>(0))?))? as u64;
        let reached = MoveRequest { reached: [wreck, 0], at_sim_time: AT + 301 * TICKS_PER_SECOND, ..request };
        let hold = MoveTarget::Item { item_id: owner.ship, flag: None, capacity: None };
        let taken = owner.db.move_items(reached, hold, vec![ItemMove { item_id: item, source_id: wreck, quantity: None }], |_| Ok(()))?;
        assert!(taken.receipt.space[0].emptied);
        assert_eq!(owner.row(item)?.1, 25);
        assert!(owner.db.retire_space_container(wreck, row.expires_sim)?);
        assert_eq!(owner.db.record_space_event([1; 16], event)?, EventResult::Wreck(None));
        assert!(owner.db.space_debris(7, 4)?.debris.is_empty());
        Ok(())
    }

    #[test]
    fn looting_and_salvage_in_either_commit_order_leave_one_copy_of_the_loot() -> Result<()> {
        for take_first in [true, false] {
            let (owner, request, pilot, pilot_request, _) = two_pilots()?;
            let event = npc_wreck(&owner, vec![(AMMO as u32, 5)]);
            let EventResult::Wreck(Some(row)) = owner.db.record_space_event([4; 16], event.clone())? else { panic!() };
            let wreck = row.item_id;
            let item = owner.db.call(move |conn| Ok(conn.query_row(
                "SELECT id FROM items WHERE location_id=?1", [id(wreck)?], |r| r.get::<_, u64>(0),
            )?))?;
            let take = |source, time| {
                let reached = MoveRequest { reached: [source, 0], at_sim_time: time, ..request };
                let hold = MoveTarget::Item { item_id: owner.ship, flag: None, capacity: None };
                let movement = ItemMove { item_id: item, source_id: source, quantity: None };
                owner.db.move_items(reached, hold, vec![movement], |_| Ok(()))
            };
            if take_first {
                assert!(take(wreck, AT + 100)?.receipt.space[0].emptied);
            }
            let request = salvage(&pilot, pilot_request, wreck);
            let SalvageOutcome::Salvaged { can, .. } = pilot.db.salvage_wreck(request.clone())? else { panic!() };
            assert_eq!(can.is_none(), take_first);
            assert!(take(wreck, AT + 1100).is_err());
            if let Some(can) = can {
                assert_eq!(owner.row(item)?.0, can.item_id as i64);
                take(can.item_id, AT + 1200)?;
            }
            assert_eq!(owner.row(item)?, (owner.ship as i64, 5, i64::from(crucysian_domain::flags::CARGO)));
            assert!(pilot.db.salvage_wreck(request).is_err());
            assert_eq!(pilot.db.ship_cargo(pilot.ship)?, [[AMMO as i64, 3]]);
            assert_eq!(owner.db.record_space_event([4; 16], event)?, EventResult::Wreck(None));
            assert!(owner.db.space_debris(7, 4)?.debris.is_empty());
        }
        Ok(())
    }

    #[test]
    fn failed_salvage_rolls_back_then_moves_all_abandoned_stacks_and_pays_once() -> Result<()> {
        let (owner, _, pilot, request, _) = two_pilots()?;
        let event = npc_wreck(&owner, vec![(AMMO as u32, 1); 17]);
        let EventResult::Wreck(Some(row)) = owner.db.record_space_event([2; 16], event.clone())? else { panic!() };
        owner.db.abandon_space_containers(owner.character, 7, vec![row.item_id], AT + 20)?;
        let salvage = salvage(&pilot, request, row.item_id);
        owner.db.call(|conn| Ok(conn.execute_batch(
            "CREATE TEMP TRIGGER fail_cleanup BEFORE UPDATE OF expires_sim ON space_containers
             BEGIN SELECT RAISE(ABORT,'simulated cleanup failure'); END;"
        )?))?;
        assert!(matches!(pilot.db.salvage_wreck(salvage.clone()), Err(Error::Sql(_))));
        assert!(pilot.db.ship_cargo(pilot.ship)?.is_empty());
        let remaining = owner.db.space_debris(7, 4)?.debris;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].debris.container, SpaceContainer { abandoned: true, ..row });
        owner.db.call(|conn| Ok(conn.execute_batch("DROP TRIGGER fail_cleanup")?))?;
        let SalvageOutcome::Salvaged { can: Some(can), .. } = pilot.db.salvage_wreck(salvage.clone())? else { panic!() };
        assert_eq!(can.permit(pilot.character, 9), LootPermit::Abandoned);
        assert!(pilot.db.salvage_wreck(salvage).is_err());
        assert_eq!(pilot.db.ship_cargo(pilot.ship)?, [[AMMO as i64, 3]]);
        assert_eq!(owner.db.record_space_event([2; 16], event)?, EventResult::Wreck(None));
        drop(pilot);
        let owner = owner.restarted()?;
        let remaining = owner.db.space_debris(7, 4)?.debris;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].debris.container, can);
        assert_eq!(count(&owner.db, "SELECT count(*) FROM items i JOIN space_containers c ON i.location_id=c.item_id WHERE c.kind=1 AND c.gone=0")?, 17);
        Ok(())
    }

    #[test]
    fn salvage_rejects_real_volume_overflow_without_touching_the_wreck_or_paying() -> Result<()> {
        let (owner, _, pilot, request, _) = two_pilots()?;
        let event = npc_wreck(&owner, vec![(AMMO as u32, 27_501)]);
        let EventResult::Wreck(Some(row)) = owner.db.record_space_event([3; 16], event)? else { panic!() };
        let result = pilot.db.salvage_wreck(salvage(&pilot, request, row.item_id))?;
        assert!(matches!(result, SalvageOutcome::TooMuchLoot { volume: 27_501.0, most: 27_500.0 }));
        assert_eq!(owner.db.space_debris(7, 4)?.debris[0].debris.container, row);
        assert!(pilot.db.ship_cargo(pilot.ship)?.is_empty());
        Ok(())
    }

    /// Design C.1, D.4 in space: the owner names its own can and wreck where they
    /// stand, no one else does; a take out of a can is audited with both owners.
    #[test]
    fn an_owner_names_its_containers_in_space_and_a_take_is_audited() -> Result<()> {
        let (owner, request, thief, thief_request, [ammo, _]) = two_pilots()?;
        let can = jettison(&owner, request, &[ammo])?.container.item_id;
        let wreck = owner.ship + 1_000;
        stand(&owner.db, &[wreck], ContainerKind::Wreck, owner.character, AT + PLAYER_WRECK_LIFETIME)?;
        let label = |pilot: &Pilot, request: MoveRequest, item: u64, name: &str| pilot.db.set_item_label(request, item, name.to_owned(), Ok);
        assert_eq!(label(&owner, request, can, "Mine")?, [1.0e10, -2.5e9, 3.0e8], "named where it stands");
        assert_eq!(label(&owner, request, wreck, "Old hull")?, [0.0; 3]);
        assert!(matches!(label(&thief, thief_request, can, "Theirs"), Err(Error::NotFound)));
        let names = count(&owner.db, "SELECT count(*) FROM item_custom_names WHERE custom_name IN ('Mine','Old hull')")?;
        assert_eq!(names, 2);
        let reached = MoveRequest { reached: [can, 0], ..thief_request };
        thief.db.move_items(reached, MoveTarget::Item { item_id: thief.ship, flag: None, capacity: None },
            vec![ItemMove { item_id: ammo, source_id: can, quantity: None }], |_| Ok(()))?;
        let sql = format!(
            "SELECT count(*) FROM item_moves m JOIN item_move_metadata d USING(op) WHERE m.item_id={ammo} AND m.from_owner={} AND m.to_owner={}
               AND m.from_location={can} AND m.to_location={} AND d.quantity=10",
            owner.character, thief.character, thief.ship
        );
        let audited: i64 = owner.db.call(move |conn| Ok(conn.query_row(&sql, [], |r| r.get(0))?))?;
        assert_eq!(audited, 1);
        Ok(())
    }

    /// Containers standing in the fixture's system 7, written as a loss writes a
    /// wreck (a jetcan of type 23, a wreck of the fixture's wreck type), a metre
    /// apart, all expiring at `expires`.
    fn stand(db: &Storage, items: &[u64], kind: ContainerKind, owner: u64, expires: i64) -> Result<()> {
        let (items, type_id) = (items.to_vec(), if kind == ContainerKind::Wreck { WRECK } else { JETCAN_TYPE });
        db.call(move |conn| {
            let tx = conn.transaction()?;
            for (n, &item) in items.iter().enumerate() {
                let item = item as i64;
                tx.execute("INSERT INTO items VALUES(?1,?2,?3,7,1)", params![item, type_id as i64, owner as i64])?;
                tx.execute("INSERT INTO item_metadata VALUES(?1,0,1)", [item])?;
                tx.execute("INSERT INTO space_positions VALUES(?1,7,?2,0.0,0.0)", params![item, n as f64])?;
                let launcher = (kind == ContainerKind::Wreck).then_some(1);
                tx.execute("INSERT INTO space_containers VALUES(?1,7,?2,?3,5,?4,0,0,?5,?6,0)",
                    params![item, kind as i64, owner as i64, launcher, AT, expires])?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Design D.2, D.3 across a restart: what stood before stands after, as
    /// committed (abandoned, emptied, where), the soonest to expire first and the
    /// rest over the budget counted; what expired while the server was down is
    /// retired after it, once.
    #[test]
    fn containers_stand_across_a_restart_and_retire_after_it() -> Result<()> {
        let (owner, request, _, _, [ammo, _]) = two_pilots()?;
        let can = jettison(&owner, request, &[ammo])?.container.item_id;
        owner.db.abandon_space_containers(owner.character, 7, vec![can], AT)?;
        let wreck = owner.ship + 1_000;
        stand(&owner.db, &[wreck], ContainerKind::Wreck, owner.character, AT + PLAYER_WRECK_LIFETIME)?;
        let rows = |standing: &StandingDebris| standing.debris.iter().map(|row| (row.debris, row.position)).collect::<Vec<_>>();
        let before = owner.db.space_debris(7, 4)?;
        let owner = owner.restarted()?;
        let after = owner.db.space_debris(7, 4)?;
        assert_eq!(rows(&after), rows(&before));
        let rows = after.debris.iter().map(|row| (row.debris.container.item_id, row.debris.container.abandoned)).collect::<Vec<_>>();
        assert_eq!(rows, [(can, true), (wreck, false)], "the soonest to expire first");
        assert_eq!(after.debris[0].position, [1.0e10, -2.5e9, 3.0e8]);
        let budget = owner.db.space_debris(7, 1)?;
        assert_eq!((budget.debris.len(), budget.overflow), (1, 1));
        assert!(owner.db.retire_space_container(can, AT + JETCAN_LIFETIME)?);
        let owner = owner.restarted()?;
        assert!(!owner.db.retire_space_container(can, AT + JETCAN_LIFETIME)?, "retired once");
        let left = owner.db.space_debris(7, 4)?.debris;
        assert_eq!(left.iter().map(|row| row.debris.container.item_id).collect::<Vec<_>>(), [wreck]);
        Ok(())
    }

    /// A corpse stands as a container row but is never opened, taken
    /// from or put into, even within reach.
    #[test]
    fn a_corpse_is_never_opened_taken_from_or_put_into() -> Result<()> {
        let (owner, request, _, _, [ammo, _]) = two_pilots()?;
        let (corpse, character) = (owner.ship + 2_000, owner.character);
        owner.db.call(move |conn| {
            let tx = conn.transaction()?;
            tx.execute("INSERT INTO items VALUES(?1,?2,?3,7,1)", params![corpse as i64, CORPSE as i64, character as i64])?;
            tx.execute("INSERT INTO item_metadata VALUES(?1,0,1)", [corpse as i64])?;
            tx.execute("INSERT INTO space_positions VALUES(?1,7,0.0,0.0,0.0)", [corpse as i64])?;
            tx.execute("INSERT INTO space_containers VALUES(?1,7,3,?2,5,NULL,0,0,?3,?4,0)",
                params![corpse as i64, character as i64, AT, AT + CORPSE_LIFETIME])?;
            tx.commit()?;
            Ok(())
        })?;
        let reach = MoveRequest { reached: [corpse, 0], ..request };
        let into = owner.db.move_items(reach, MoveTarget::Item { item_id: corpse, flag: None, capacity: None },
            vec![ItemMove { item_id: ammo, source_id: owner.ship, quantity: None }], |_| Ok(()));
        assert!(matches!(into, Err(Error::MoveRejected(MoveRejection::NotAContainer))));
        assert!(owner.db.reachable_container(reach, corpse).is_err());
        let standing = owner.db.space_debris(7, 4)?.debris;
        assert_eq!(standing[0].debris.container.kind, ContainerKind::Corpse);
        // It leaves the way every container does.
        assert!(owner.db.retire_space_container(corpse, AT + CORPSE_LIFETIME)?);
        assert!(owner.db.space_debris(7, 4)?.debris.is_empty());
        Ok(())
    }

    /// Design D.3: expiry retires the contents, then the container, once.
    #[test]
    fn an_expired_container_retires_its_contents_then_itself_once() -> Result<()> {
        let (owner, request, _, _, [ammo, more]) = two_pilots()?;
        let can = jettison(&owner, request, &[ammo, more])?.container.item_id;
        assert!(owner.db.retire_space_container(can, AT + JETCAN_LIFETIME)?);
        assert!(!owner.db.retire_space_container(can, AT + JETCAN_LIFETIME)?);
        for item in [ammo, more, can] {
            assert_eq!(owner.row(item)?.0, 10);
        }
        let ordinals = count(&owner.db, "SELECT max(ordinal) FROM item_destructions WHERE operation LIKE 'container_expiry_%'")?;
        assert_eq!(ordinals, 2);
        assert!(owner.db.space_debris(7, 10)?.debris.is_empty());
        assert_eq!(count(&owner.db, "SELECT count(*) FROM space_positions WHERE item_id NOT IN (SELECT active_ship_id FROM character_runtime)")?, 0);
        Ok(())
    }

    #[test]
    fn a_grid_cleanup_can_retire_a_live_wreck_in_its_own_system() -> Result<()> {
        let (owner, request, _, _, [ammo, _]) = two_pilots()?;
        let can = jettison(&owner, request, &[ammo])?.container.item_id;
        let wreck = owner.ship + 1_000;
        stand(&owner.db, &[wreck], ContainerKind::Wreck, owner.character, AT + PLAYER_WRECK_LIFETIME)?;
        assert!(matches!(owner.db.clear_space_wreck(can, 7, AT + 1), Err(Error::Invalid(_))));
        assert!(matches!(owner.db.clear_space_wreck(wreck, 8, AT + 1), Err(Error::Invalid(_))));
        assert!(owner.db.clear_space_wreck(wreck, 7, AT + 1)?);
        assert!(!owner.db.clear_space_wreck(wreck, 7, AT + 1)?);
        let left = owner.db.space_debris(7, 4)?.debris;
        assert_eq!(left.iter().map(|row| row.debris.container.item_id).collect::<Vec<_>>(), [can]);
        Ok(())
    }

    #[test]
    fn an_expired_wreck_resumes_bounded_retirement_after_a_restart() -> Result<()> {
        let (owner, request, _, _, _) = two_pilots()?;
        let (wreck, character) = (owner.ship + 1_000, owner.character);
        let expires = AT + PLAYER_WRECK_LIFETIME;
        stand(&owner.db, &[wreck], ContainerKind::Wreck, character, expires)?;
        let nested = wreck + 1;
        let leaves = CONTAINER_RETIRE_CHUNK_ITEMS as u64 + 1;
        owner.db.call(move |conn| {
            let tx = conn.transaction()?;
            let (nested, wreck, character) = (id(nested)?, id(wreck)?, id(character)?);
            tx.execute("INSERT INTO items VALUES(?1,?2,?3,?4,1)", params![nested, id(CAN)?, character, wreck])?;
            item_moves::restore_metadata(&tx, nested, 0, 1)?;
            for leaf in nested + 1..=nested + leaves as i64 {
                tx.execute("INSERT INTO items VALUES(?1,?2,?3,?4,1)", params![leaf, id(AMMO)?, character, nested])?;
                item_moves::restore_metadata(&tx, leaf, 0, 0)?;
            }
            tx.commit()?;
            Ok(())
        })?;

        assert!(matches!(owner.db.reachable_container(request, wreck), Err(Error::NotFound)));
        let reached = MoveRequest { reached: [wreck, 0], ..request };
        owner.db.reachable_container(reached, wreck)?;
        assert!(matches!(owner.db.retire_space_container(wreck, expires - 1), Err(Error::Conflict(_))));
        let progress = owner.db.call(move |conn| retire_container_batch(conn, id(wreck)?, expires, None))?;
        assert_eq!(progress, RetirementProgress::More);
        assert_eq!(owner.row(nested)?.0, id(wreck)?);
        assert_eq!(owner.row(nested + 1)?.0, 10);
        assert_eq!(owner.row(nested + leaves)?.0, id(nested)?);
        let request = MoveRequest { at_sim_time: expires, ..reached };
        assert!(matches!(owner.db.reachable_container(request, wreck), Err(Error::MoveRejected(MoveRejection::ContainerGone { .. }))));

        let owner = owner.restarted()?;
        assert!(owner.db.retire_space_container(wreck, expires)?);
        assert!(!owner.db.retire_space_container(wreck, expires)?);
        let operations = count(&owner.db, "SELECT count(*) FROM item_destruction_operations WHERE kind='container_expiry'")?;
        let destroyed = count(&owner.db, "SELECT count(*) FROM item_destructions")?;
        assert_eq!((operations, destroyed), (2, leaves as i64 + 2));
        assert!(owner.db.space_debris(7, 10)?.debris.is_empty());
        Ok(())
    }

    /// Design D.7: the database refuses what the code must never do.
    #[test]
    fn the_schema_refuses_containers_that_do_not_stand_in_space_and_foreign_contents() -> Result<()> {
        let (owner, request, thief, _, [ammo, _]) = two_pilots()?;
        let can = jettison(&owner, request, &[ammo])?.container.item_id;
        let refused = |sql: String| -> Result<bool> { owner.db.call(move |conn| Ok(conn.execute(&sql, []).is_err())) };
        // A docked item, or the can again, is no new container.
        assert!(refused(format!("INSERT INTO space_containers VALUES({},7,1,{},5,NULL,0,0,1,2,0)", owner.ship, owner.character))?);
        assert!(refused(format!("INSERT INTO space_containers VALUES({can},7,1,{},5,NULL,0,0,1,2,0)", owner.character))?);
        // Identity, history and contents.
        assert!(refused(format!("UPDATE space_containers SET owner_id={} WHERE item_id={can}", thief.character))?);
        assert!(refused(format!("DELETE FROM space_containers WHERE item_id={can}"))?);
        assert!(refused(format!("UPDATE items SET owner_id={} WHERE id={ammo}", thief.character))?);
        assert!(refused(format!("UPDATE items SET location_id={can} WHERE id={}", thief.ship))?);
        // Abandoning is the owner's, once.
        let abandon = |character: u64| owner.db.abandon_space_containers(character, 7, vec![can, can], AT);
        assert!(matches!(abandon(thief.character), Err(Error::Refused(NOT_OWNER))));
        assert_eq!(abandon(owner.character)?, [can]);
        assert!(abandon(owner.character)?.is_empty(), "already abandoned is a no-op");
        assert!(matches!(owner.db.abandon_space_containers(owner.character, 7, vec![can, owner.ship], AT), Err(Error::Refused(NOT_OWNER))));
        assert!(refused(format!("UPDATE space_containers SET abandoned=0 WHERE item_id={can}"))?);
        assert_eq!(execute(&owner.db, "UPDATE space_containers SET expires_sim=expires_sim+1")?, 1);
        Ok(())
    }

    /// The owner in space with `stacks` single-unit ammo stacks in its cargo, the
    /// thief beside it.
    fn loaded_pilots(stacks: u8) -> Result<(Pilot, MoveRequest, Pilot, MoveRequest, Vec<u64>)> {
        let owner = Pilot::new()?;
        let cargo = MoveTarget::Item { item_id: owner.ship, flag: None, capacity: None };
        let mut items = Vec::with_capacity(usize::from(stacks));
        for nonce in 0..stacks {
            let item = owner.grant(20 + nonce, AMMO, 1, false)?;
            owner.move_to(cargo, item, None)?;
            items.push(item);
        }
        let thief = owner.another("Thief", 9)?;
        crate::space::tests::static_map(&owner.db)?;
        let at = |request: MoveRequest| MoveRequest { at_sim_time: AT, ..request };
        let (owner_request, thief_request) = (at(owner.undock(1)?), at(thief.undock(2)?));
        Ok((owner, owner_request, thief, thief_request, items))
    }

    /// Median and slowest of the samples, total and writer, in milliseconds.
    fn report(label: &str, mut total: Vec<std::time::Duration>, mut writer: Vec<std::time::Duration>) {
        total.sort_unstable();
        writer.sort_unstable();
        let ms = |duration: std::time::Duration| duration.as_secs_f64() * 1e3;
        eprintln!("{label}, {} samples: total median {:.3} ms, max {:.3} ms; writer median {:.3} ms, max {:.3} ms",
            total.len(), ms(total[total.len() / 2]), ms(*total.last().unwrap()), ms(writer[writer.len() / 2]), ms(*writer.last().unwrap()));
    }
    const SAMPLES: usize = 12;

    /// Design B.5: a jettison of 8 stacks into a new can, one writer turn. The pilot
    /// jettisoned once before, as a universe holds cans and cooldowns already: the
    /// first rows ever written to a fresh fixture's tables cost about 1.3 ms more,
    /// which no running server pays.
    #[test]
    #[ignore = "release timing: cargo test --release -p crucysian-storage jettison_timing -- --ignored --nocapture"]
    fn jettison_timing() -> Result<()> {
        let (mut total, mut writer) = (Vec::new(), Vec::new());
        for _ in 0..SAMPLES {
            let (owner, request, _, _, mut items) = loaded_pilots(9)?;
            let earlier = items.pop().ok_or(Error::NotFound)?;
            jettison(&owner, request, &[earlier])?;
            let request = MoveRequest { at_sim_time: AT + JETTISON_INTERVAL, ..request };
            // Statements compiled and static ID ranges loaded, as the server does
            // before serving players.
            owner.db.warm_static_ids()?;
            owner.db.warm_statements()?;
            owner.db.start_ledger();
            let started = std::time::Instant::now();
            jettison(&owner, request, &items)?;
            total.push(started.elapsed());
            writer.push(owner.db.take_ledger().iter().filter(|site| site.writer).map(|site| site.run).sum());
        }
        report("jettison of 8 stacks", total, writer);
        Ok(())
    }

    /// Design D.2, D.6: a system's spawn reads a full budget of 5,000 standing
    /// containers (`space_containers`, `ServerLimits`) in one indexed read, off
    /// the writer.
    #[test]
    #[ignore = "release timing: cargo test --release -p crucysian-storage container_load_timing -- --ignored --nocapture"]
    fn container_load_timing() -> Result<()> {
        const BUDGET: usize = 5_000;
        let owner = Pilot::new()?;
        crate::space::tests::static_map(&owner.db)?;
        let cans = (0..BUDGET as u64).map(|n| owner.ship + 10_000 + n).collect::<Vec<_>>();
        stand(&owner.db, &cans, ContainerKind::Jetcan, owner.character, AT + JETCAN_LIFETIME)?;
        owner.db.warm_statements()?;
        let mut times = Vec::new();
        for _ in 0..SAMPLES {
            let started = std::time::Instant::now();
            let standing = owner.db.space_debris(7, BUDGET)?;
            times.push(started.elapsed());
            assert_eq!((standing.debris.len(), standing.overflow), (BUDGET, 0));
        }
        times.sort_unstable();
        let ms = |duration: std::time::Duration| duration.as_secs_f64() * 1e3;
        eprintln!("spawn read of {BUDGET} containers, {SAMPLES} samples, no writer: median {:.3} ms, max {:.3} ms",
            ms(times[SAMPLES / 2]), ms(times[SAMPLES - 1]));
        Ok(())
    }

    /// Design C.8: Loot All of two full chunks out of another pilot's can into the
    /// cargo. The first turn leaves the can standing and the last destroys it.
    /// An earlier can has come and gone already, as in a running universe (see
    /// `jettison_timing`).
    #[test]
    #[ignore = "release timing: cargo test --release -p crucysian-storage loot_all_timing -- --ignored --nocapture"]
    fn loot_all_timing() -> Result<()> {
        let chunk = item_moves::SPACE_CUSTODY_CHUNK_ITEMS;
        let stack_count = chunk * 2;
        let (mut total, mut writer) = (Vec::new(), Vec::new());
        for _ in 0..SAMPLES {
            let (owner, request, thief, thief_request, mut items) = loaded_pilots(stack_count as u8 + 1)?;
            let earlier = items.pop().ok_or(Error::NotFound)?;
            let gone = jettison(&owner, request, &[earlier])?.container.item_id;
            owner.db.retire_space_container(gone, AT + JETCAN_LIFETIME)?;
            let later = |request: MoveRequest| MoveRequest { at_sim_time: AT + JETTISON_INTERVAL, ..request };
            let (first, second) = items.split_at(chunk);
            let can = jettison(&owner, later(request), first)?.container.item_id;
            let reached = |request| MoveRequest { reached: [can, 0], ..later(request) };
            owner.db.commit_jettison(reached(request), JettisonPlan { items: second.to_vec(), into: JettisonInto::Can(can) }, |_| Ok(()))?;
            let into = MoveTarget::Item { item_id: thief.ship, flag: None, capacity: None };
            thief.db.warm_statements()?;
            for (turn, stacks) in [first, second].into_iter().enumerate() {
                let moves = stacks.iter().map(|&item_id| ItemMove { item_id, source_id: can, quantity: None }).collect();
                thief.db.start_ledger();
                let started = std::time::Instant::now();
                let looted = thief.db.move_items(reached(thief_request), into, moves, |_| Ok(()))?;
                total.push(started.elapsed());
                writer.push(thief.db.take_ledger().iter().filter(|site| site.writer).map(|site| site.run).sum());
                assert_eq!(looted.receipt.moved.len(), stacks.len());
                assert_eq!(looted.receipt.space[0].destroyed, turn == 1);
            }
        }
        report(&format!("loot all of {stack_count} stacks ({chunk} per turn)"), total, writer);
        Ok(())
    }

    #[test]
    fn loot_rights_are_the_owner_its_player_corporation_or_an_abandoned_container() {
        let (owner, pilot) = (90_000_001, 90_000_002);
        let (player_corp, npc_corp) = (98_000_001, 1_000_044);
        assert_eq!(loot_permit(owner, npc_corp, false, owner, npc_corp), LootPermit::Own);
        assert_eq!(loot_permit(owner, player_corp, false, pilot, player_corp), LootPermit::Rights);
        // An NPC corporation shares nothing.
        assert_eq!(
            loot_permit(owner, npc_corp, false, pilot, npc_corp),
            LootPermit::Theft { owner, corporation: None }
        );
        assert_eq!(
            loot_permit(owner, player_corp, false, pilot, 98_000_002),
            LootPermit::Theft { owner, corporation: Some(player_corp) }
        );
        assert_eq!(loot_permit(owner, npc_corp, true, pilot, npc_corp), LootPermit::Abandoned);
        assert_eq!(merge_permits(Some(LootPermit::Own), Some(LootPermit::Abandoned)), Some(LootPermit::Abandoned));
        assert_eq!(merge_permits(None, Some(LootPermit::Rights)), Some(LootPermit::Rights));
    }
}

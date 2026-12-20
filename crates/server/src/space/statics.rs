//! A solar system's fixed contents, prepared once and shared by every pilot in it:
//! its celestial and station balls and their slim items, each station's undock
//! point, its stargates and where they lead, and the scenery at those gates
//! (billboards and sentry guns) and the guns at its stations. Prepared off the pilot's call path on first use and
//! kept while the server runs (static data never changes under a running server).
use super::wire::ShipDamage;
use crate::{dogma_static::DogmaStaticCatalog, static_catalog::InventoryTypeCatalog};
use anyhow::{Context, Result, ensure};
use crucysian_domain::{ids, security};
use crucysian_simulation::destiny::{Ball, FLAG_GLOBAL, FLAG_MASSIVE, Vector, normalize};
use crucysian_storage::{
    Storage,
    space::{CelestialRow, GateLink, StationRow, SystemStaticRows},
};
use serde::Deserialize;
use std::{collections::HashMap, path::Path, sync::Arc};

/// Target groups (const.group*): asteroid belts are markers, not solid bodies.
pub(crate) const GROUP_ASTEROID_BELT: u32 = 9;
pub(crate) const GROUP_STATION: u32 = 15;
/// Suns, planets and moons (01750:601, 532, 521): with belts, the celestials no ship
/// may lock. The client refuses planets, moons and belts itself (00964:798-812); suns
/// are refused by the server too.
const GROUP_SUN: u32 = 6;
const GROUP_PLANET: u32 = 7;
const GROUP_MOON: u32 = 8;
const UNLOCKABLE_GROUPS: [u32; 4] = [GROUP_SUN, GROUP_PLANET, GROUP_MOON, GROUP_ASTEROID_BELT];
/// Target `const.ownerSystem` ("EVE System"), owner of unclaimed celestials.
pub(crate) const OWNER_SYSTEM: u64 = 1;
/// Target type 5, "Solar System".
pub(crate) const TYPE_SOLAR_SYSTEM: u32 = 5;
/// Target `shieldRechargeRate` (479), milliseconds: a damage entry's shield time.
const SHIELD_RECHARGE_ATTRIBUTE: u32 = crate::dogma_service::SHIELD_RECHARGE_ATTRIBUTE;

// Gate scenery. The rules are those of Continuum, an earlier server of
// ours (`world/src/services/space/scene.rs` `billboards` and
// `scene_security.rs` `load`/`placement`/`sentry_types`), not Crucible evidence;
// the IDs, types, groups and owners are the target's own data.
/// Target type 11136, "Concord Billboard" (group 323, `const.groupBillboard`,
/// 01750:271), which the client fills itself (billboardMgr, 00240:34-48).
const TYPE_BILLBOARD: u32 = 11136;
/// Target `const.ownerCONCORD` (01750:2275): the billboards' owner.
const OWNER_CONCORD: u64 = 1_000_125;
/// A billboard's place relative to its gate (Continuum `billboards`).
const BILLBOARD_OFFSET: Vector = [-18_000.0, 10_000.0, -28_000.0];
/// Sentry guns stand this far from their gate's centre, on the eight diagonals of
/// `SENTRY_DIRECTIONS` (Continuum `sentry_offsets(50_000.0)`).
const SENTRY_REACH: f64 = 50_000.0;
/// How far beyond a big station's hull its guns stand at least.
const SENTRY_CLEARANCE: f64 = 10_000.0;
const SENTRY_DIRECTIONS: [Vector; ids::MAX_GATE_SENTRIES] = [
    [-1.0, 1.0, 0.0],
    [1.0, -1.0, 0.0],
    [-1.0, -1.0, 0.0],
    [1.0, 1.0, 0.0],
    [0.0, 1.0, -1.0],
    [0.0, -1.0, 1.0],
    [0.0, -1.0, -1.0],
    [0.0, 1.0, 1.0],
];
/// Sentry guns per gate by displayed security in tenths (Continuum `load`): none
/// at 0.0 or below, two to 0.4, six to 0.7, eight from 0.8.
fn sentries_per_gate(security_tenths: i32) -> usize {
    match security_tenths {
        i32::MIN..=0 => 0,
        1..=4 => 2,
        5..=7 => 6,
        _ => ids::MAX_GATE_SENTRIES,
    }
}
/// Target factions (`const.faction*`, 01750:2332-2342). A system without one keeps
/// CONCORD's guns (Continuum `load`; no system above 0.0 lacks one in the target map).
const FACTION_MINMATAR: u64 = 500_002;
const FACTION_AMARR: u64 = 500_003;
const FACTION_GALLENTE: u64 = 500_004;
const FACTION_CONCORD: u64 = 500_006;
const FACTION_AMMATAR: u64 = 500_007;
const FACTION_KHANID: u64 = 500_008;
/// Target sentry gun types (group 99, `const.groupSentryGun`, 01750:566).
const SENTRY_CALDARI: [u32; 3] = [3740, 3741, 3739];
const SENTRY_MINMATAR: u32 = 3743;
const SENTRY_AMARR: u32 = 1194;
const SENTRY_GALLENTE: u32 = 3742;
/// The guns a faction posts at its gates, cycled in placement order (Continuum
/// `sentry_types`): Minmatar, Amarr (with Ammatar and Khanid) and Gallente have
/// one type; everyone else, Caldari included, the three Caldari guns.
fn sentry_types(faction: u64) -> &'static [u32] {
    match faction {
        FACTION_MINMATAR => &[SENTRY_MINMATAR],
        FACTION_AMARR | FACTION_AMMATAR | FACTION_KHANID => &[SENTRY_AMARR],
        FACTION_GALLENTE => &[SENTRY_GALLENTE],
        _ => &SENTRY_CALDARI,
    }
}

/// The facts a scenery body is made from, read once from the verified catalogs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SceneryType {
    pub type_id: u32,
    pub group_id: u32,
    pub radius: f64,
    pub shield_recharge_ms: f64,
}
/// The billboard and every sentry gun type, prepared when the server starts.
pub(crate) struct SceneryTypes {
    billboard: SceneryType,
    sentries: HashMap<u32, SceneryType>,
}
impl SceneryTypes {
    pub(crate) fn load(types: &InventoryTypeCatalog, dogma: &DogmaStaticCatalog) -> Result<Self> {
        let read = |type_id: u32| -> Result<SceneryType> {
            let facts = types.classify(u64::from(type_id))?;
            let radius = types.columns(u64::from(type_id))?.radius;
            let shield_recharge_ms = dogma
                .type_override(type_id, SHIELD_RECHARGE_ATTRIBUTE)?
                .with_context(|| format!("scenery type {type_id} has no shield recharge time"))?;
            ensure!(
                radius.is_finite() && radius > 0.0 && shield_recharge_ms.is_finite() && shield_recharge_ms > 0.0,
                "scenery type {type_id} has no usable radius or shield recharge time"
            );
            Ok(SceneryType { type_id, group_id: facts.group_id, radius, shield_recharge_ms })
        };
        let mut sentries = HashMap::new();
        for type_id in SENTRY_CALDARI.into_iter().chain([SENTRY_MINMATAR, SENTRY_AMARR, SENTRY_GALLENTE]) {
            sentries.insert(type_id, read(type_id)?);
        }
        Ok(Self { billboard: read(TYPE_BILLBOARD)?, sentries })
    }
    /// The target's values for these types (static_cache_600004 radius and
    /// dgmTypeAttribs 479), for tests without the verified catalogs.
    #[cfg(test)]
    pub(crate) fn target_values() -> Self {
        let kind = |type_id, group_id, radius, shield_recharge_ms| SceneryType { type_id, group_id, radius, shield_recharge_ms };
        let sentries = SENTRY_CALDARI
            .into_iter()
            .chain([SENTRY_MINMATAR, SENTRY_AMARR, SENTRY_GALLENTE])
            .map(|t| (t, kind(t, 99, 45.0, 500_000.0)))
            .collect();
        Self { billboard: kind(TYPE_BILLBOARD, 323, 644.0, 5_000.0), sentries }
    }
    fn sentry(&self, type_id: u32) -> Result<SceneryType> {
        self.sentries
            .get(&type_id)
            .copied()
            .with_context(|| format!("sentry type {type_id} not prepared"))
    }
}
const CATALOG_POLICY: &str = "ReviewedCrucibleStationUndockV1";
/// The reviewed Crucible 1.5 staStationTypes conversion the catalog was built from
/// (docs/STATION_OFFICE_STARTUP_EVIDENCE.md records the same hashes).
const SOURCE_COMPRESSED_SHA256: &str =
    "eaede7839b3bec64da79276933e7bbbb674371b43dce95275e327387053970bd";
const SOURCE_DECODED_SHA256: &str =
    "d074d9e9e63d6d8a938cde314f9e948a9d7c9863a1414661a63e2f583bedcf54";

/// Where a station type releases undocking ships, in its own coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct UndockGeometry {
    pub dock_entry: Vector,
    /// Normalised.
    pub direction: Vector,
}
/// `runtime/catalogs/station-undock.json` (tools/Catalogs/station_undock.py).
pub(crate) struct UndockCatalog {
    types: HashMap<u32, UndockGeometry>,
}
#[derive(Deserialize)]
struct CatalogFile {
    policy: String,
    source: CatalogSource,
    types: Vec<CatalogType>,
}
#[derive(Deserialize)]
struct CatalogSource {
    compressed_sha256: String,
    decoded_sha256: String,
}
#[derive(Deserialize)]
struct CatalogType {
    type_id: u32,
    dock_entry: [f64; 3],
    undock_direction: [f64; 3],
}
impl UndockCatalog {
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let file: CatalogFile = serde_json::from_slice(
            &std::fs::read(path).with_context(|| format!("station undock catalog {}", path.display()))?,
        )?;
        ensure!(
            file.policy == CATALOG_POLICY
                && file.source.compressed_sha256 == SOURCE_COMPRESSED_SHA256
                && file.source.decoded_sha256 == SOURCE_DECODED_SHA256,
            "station undock catalog is not the reviewed source"
        );
        let mut types = HashMap::with_capacity(file.types.len());
        for t in file.types {
            ensure!(
                t.dock_entry.iter().chain(&t.undock_direction).all(|v| v.is_finite())
                    && t.undock_direction.iter().any(|v| *v != 0.0),
                "station undock geometry"
            );
            ensure!(
                types
                    .insert(t.type_id, UndockGeometry {
                        dock_entry: t.dock_entry,
                        direction: normalize(t.undock_direction),
                    })
                    .is_none(),
                "duplicate station undock type"
            );
        }
        Ok(Self { types })
    }
    #[cfg(test)]
    pub(crate) fn from_types(types: Vec<(u32, Vector, Vector)>) -> Self {
        Self {
            types: types
                .into_iter()
                .map(|(t, dock_entry, direction)| (t, UndockGeometry { dock_entry, direction: normalize(direction) }))
                .collect(),
        }
    }
    pub(crate) fn geometry(&self, station_type: u32) -> Option<UndockGeometry> {
        self.types.get(&station_type).copied()
    }
}

/// A fixed body's slim-item facts: the one shape for celestials, stations, gates and
/// scenery. Absent attributes read as None on the client, and groupID/categoryID
/// it derives from typeID itself (00231:20-33).
#[derive(Clone, Debug)]
pub(crate) struct FixedSlim {
    pub item_id: u64,
    pub type_id: u32,
    pub group_id: u32,
    pub owner_id: u64,
    /// A station's owning corporation.
    pub corporation_id: Option<u64>,
    /// A stargate's destination (`slimItem.jumps`).
    pub jumps: Option<GateLink>,
}
#[derive(Clone, Debug)]
pub(crate) struct StationFacts {
    pub row: StationRow,
    /// The point a ship leaves the station from, and the direction it flies.
    pub undock_point: Vector,
    pub undock_direction: Vector,
}
/// A stargate: where it stands and where it leads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct GateFacts {
    pub id: u64,
    pub position: Vector,
    pub radius: f64,
    pub destination: GateLink,
}
/// How far beyond the gate's and ship's surfaces an arriving ship appears, before
/// the random spread (Continuum `world/src/services/space/mod.rs:1275-1288`,
/// revision f0dfb4de, fitted to TQ jumps; no Crucible evidence of the rule exists).
const ARRIVAL_CLEARANCE: f64 = 12_000.0;
/// The spread: the distance grows by up to this fraction.
const ARRIVAL_SPREAD: f64 = 1.0 / 12.0;
impl GateFacts {
    /// Where a ship of `ship_radius` arriving through this gate appears:
    /// `gate + u * (gateRadius + shipRadius + 12000) * (1 + r/12)`, with `u` a
    /// uniform direction and `r` uniform in [0, 1), from three uniform `unit`
    /// numbers in [0, 1).
    pub(crate) fn arrival_point(&self, ship_radius: f64, unit: [f64; 3]) -> Vector {
        arrival_point((self.position, self.radius), ship_radius, unit)
    }
}
pub(super) fn arrival_point((position, radius): (Vector, f64), ship_radius: f64, unit: [f64; 3]) -> Vector {
    let z = 2.0 * unit[0] - 1.0;
    let angle = std::f64::consts::TAU * unit[1];
    let across = (1.0 - z * z).max(0.0).sqrt();
    let reach = (radius + ship_radius + ARRIVAL_CLEARANCE) * (1.0 + unit[2] * ARRIVAL_SPREAD);
    offset(position, [across * angle.cos() * reach, across * angle.sin() * reach, z * reach])
}
/// A sentry gun at a stargate or station: its gun stats come from its type in the
/// dogma catalog.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SentryFacts {
    pub ball_id: i64,
    pub type_id: u32,
    pub owner_id: u64,
    pub position: Vector,
}
/// A non-global fixed body (billboard or sentry gun): pilots see it only in its
/// bubble, so it travels with the ships in SetState and AddBalls.
#[derive(Clone, Debug)]
pub(crate) struct SceneryBody {
    pub ball: Ball,
    pub slim: FixedSlim,
    pub damage: ShipDamage,
}
pub(crate) struct SystemStatics {
    pub rows: SystemStaticRows,
    /// Global bodies (celestials and stations): every pilot in the system sees them.
    pub balls: Vec<Ball>,
    pub slims: Vec<FixedSlim>,
    pub stations: HashMap<u64, StationFacts>,
    pub gates: HashMap<u64, GateFacts>,
    pub scenery: Vec<SceneryBody>,
    /// Ball ID -> index into `scenery`.
    scenery_index: HashMap<i64, usize>,
    /// The celestials no ship may lock (suns, planets, moons, belts): ball -> type.
    unlockable: HashMap<i64, u32>,
    pub sentries: Vec<SentryFacts>,
}
fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}
fn fixed_ball(id: u64, radius: f64, position: Vector, massive: bool) -> Ball {
    let flags = FLAG_GLOBAL | if massive { FLAG_MASSIVE } else { 0 };
    Ball::rigid(to_i64(id), radius as f32, position, flags)
}
fn offset(origin: Vector, by: Vector) -> Vector {
    [origin[0] + by[0], origin[1] + by[1], origin[2] + by[2]]
}
fn scenery_body(id: i64, kind: SceneryType, owner: u64, position: Vector, massive: bool) -> SceneryBody {
    SceneryBody {
        ball: Ball::rigid(id, kind.radius as f32, position, if massive { FLAG_MASSIVE } else { 0 }),
        slim: FixedSlim {
            item_id: id as u64,
            type_id: kind.type_id,
            group_id: kind.group_id,
            owner_id: owner,
            corporation_id: None,
            jumps: None,
        },
        damage: ShipDamage::whole(kind.shield_recharge_ms),
    }
}
/// A system's scenery, by its displayed security and faction (rules in the constants
/// above).
struct Scenery<'a> {
    security_tenths: i32,
    faction: u64,
    types: &'a SceneryTypes,
    bodies: Vec<SceneryBody>,
    sentries: Vec<SentryFacts>,
}
impl Scenery<'_> {
    fn gate(&mut self, gate: &GateFacts) -> Result<()> {
        if self.security_tenths <= 0 {
            return Ok(());
        }
        let gate_id = i64::try_from(gate.id)?;
        let billboard = ids::gate_billboard_id(gate_id).with_context(|| format!("gate {} has no scenery ID", gate.id))?;
        self.bodies.push(scenery_body(billboard, self.types.billboard, OWNER_CONCORD, offset(gate.position, BILLBOARD_OFFSET), false));
        self.guns(gate.position, SENTRY_REACH, |index| ids::gate_sentry_id(gate_id, index))
    }
    /// A station's guns stand clear of its hull (a reconstruction: as many as a gate's).
    fn station(&mut self, station: &StationRow) -> Result<()> {
        let station_id = i64::try_from(station.id)?;
        self.guns(station.position, SENTRY_REACH.max(station.radius + SENTRY_CLEARANCE), |index| ids::station_sentry_id(station_id, index))
    }
    fn guns(&mut self, centre: Vector, reach: f64, id: impl Fn(usize) -> Option<i64>) -> Result<()> {
        let kinds = sentry_types(self.faction);
        let reach = reach / std::f64::consts::SQRT_2;
        for (index, direction) in SENTRY_DIRECTIONS.iter().take(sentries_per_gate(self.security_tenths)).enumerate() {
            let id = id(index).context("no sentry ID")?;
            let kind = self.types.sentry(kinds[index % kinds.len()])?;
            let position = offset(centre, direction.map(|v| v * reach));
            self.bodies.push(scenery_body(id, kind, self.faction, position, true));
            self.sentries.push(SentryFacts { ball_id: id, type_id: kind.type_id, owner_id: self.faction, position });
        }
        Ok(())
    }
}
impl SystemStatics {
    pub(crate) fn prepare(rows: SystemStaticRows, undock: &UndockCatalog, types: &SceneryTypes) -> Result<Self> {
        let mut balls = Vec::with_capacity(rows.celestials.len() + rows.stations.len());
        let mut slims = Vec::with_capacity(balls.capacity());
        let mut gates = HashMap::new();
        let mut unlockable = HashMap::new();
        for CelestialRow { id, type_id, group_id, radius, position, destination } in &rows.celestials {
            balls.push(fixed_ball(*id, *radius, *position, *group_id != GROUP_ASTEROID_BELT));
            if UNLOCKABLE_GROUPS.contains(group_id) {
                unlockable.insert(to_i64(*id), *type_id);
            }
            slims.push(FixedSlim {
                item_id: *id,
                type_id: *type_id,
                group_id: *group_id,
                owner_id: OWNER_SYSTEM,
                corporation_id: None,
                jumps: *destination,
            });
            if let Some(destination) = destination {
                gates.insert(*id, GateFacts { id: *id, position: *position, radius: *radius, destination: *destination });
            }
        }
        // Gates in ID order, so scenery and sentry order never depends on hashing.
        let mut ordered: Vec<&GateFacts> = gates.values().collect();
        ordered.sort_by_key(|g| g.id);
        let mut scenery = Scenery {
            security_tenths: security::displayed_tenths(rows.security),
            faction: rows.faction_id.unwrap_or(FACTION_CONCORD),
            types,
            bodies: Vec::new(),
            sentries: Vec::new(),
        };
        for gate in ordered {
            scenery.gate(gate)?;
        }
        for station in &rows.stations {
            scenery.station(station)?;
        }
        let Scenery { bodies: scenery, sentries, .. } = scenery;
        let scenery_index = scenery.iter().enumerate().map(|(i, s)| (s.ball.id, i)).collect();
        let mut stations = HashMap::with_capacity(rows.stations.len());
        // Stations collide through their miniballs, which the server sends
        // (flag 0x40; the client only reads `ball.miniBalls`, 00803:3618) and
        // which are not recovered yet. Their bounding sphere holds the undock
        // point, so a solid sphere would throw an undocking ship out: until
        // miniballs exist a station is not massive.
        for row in &rows.stations {
            let geometry = undock
                .geometry(row.type_id)
                .with_context(|| format!("no undock geometry for station type {}", row.type_id))?;
            let p = row.position;
            let e = geometry.dock_entry;
            stations.insert(row.id, StationFacts {
                row: row.clone(),
                undock_point: [p[0] + e[0], p[1] + e[1], p[2] + e[2]],
                undock_direction: geometry.direction,
            });
            balls.push(fixed_ball(row.id, row.radius, row.position, false));
            slims.push(FixedSlim {
                item_id: row.id,
                type_id: row.type_id,
                group_id: GROUP_STATION,
                owner_id: row.owner_id,
                corporation_id: Some(row.owner_id),
                jumps: None,
            });
        }
        Ok(Self { rows, balls, slims, stations, gates, scenery, scenery_index, unlockable, sentries })
    }
    pub(crate) fn system_id(&self) -> u64 {
        self.rows.solar_system_id
    }
    pub(super) fn solar_arrival_anchor(&self) -> Option<(Vector, f64)> {
        if let Some(gate) = self.gates.values().min_by_key(|gate| gate.id) {
            return Some((gate.position, gate.radius));
        }
        self.rows.celestials.iter().find(|row| row.group_id == GROUP_SUN)
            .map(|sun| (sun.position, sun.radius))
    }
    /// The scenery body a ball ID names, if it is one.
    pub(crate) fn scenery(&self, ball: i64) -> Option<&SceneryBody> {
        self.scenery_index.get(&ball).map(|i| &self.scenery[*i])
    }
    /// The type of a celestial no ship may lock (sun, planet, moon or belt).
    pub(crate) fn unlockable(&self, ball: i64) -> Option<u32> {
        self.unlockable.get(&ball).copied()
    }
}

/// Every prepared system, shared.
pub(crate) struct StaticsCache {
    storage: Storage,
    undock: Arc<UndockCatalog>,
    scenery: Arc<SceneryTypes>,
    systems: std::sync::Mutex<HashMap<u64, Arc<SystemStatics>>>,
}
impl StaticsCache {
    pub(crate) fn new(storage: Storage, undock: Arc<UndockCatalog>, scenery: Arc<SceneryTypes>) -> Self {
        Self {
            storage,
            undock,
            scenery,
            systems: std::sync::Mutex::new(HashMap::new()),
        }
    }
    /// A prefetch hint must not load the map or the database on a socket worker.
    pub(super) fn gate_destination(&self, system: u64, gate: u64) -> Option<u64> {
        let systems = self.systems.lock().ok()?;
        Some(systems.get(&system)?.gates.get(&gate)?.destination.system)
    }
    /// Blocking on first use of a system: run on the bounded worker.
    pub(crate) fn system(&self, system_id: u64) -> Result<Arc<SystemStatics>> {
        if let Some(found) = self
            .systems
            .lock()
            .map_err(|_| anyhow::anyhow!("static systems unavailable"))?
            .get(&system_id)
        {
            return Ok(Arc::clone(found));
        }
        let prepared = Arc::new(SystemStatics::prepare(
            self.storage.solar_system_statics(system_id)?,
            &self.undock,
            &self.scenery,
        )?);
        let mut systems = self
            .systems
            .lock()
            .map_err(|_| anyhow::anyhow!("static systems unavailable"))?;
        Ok(Arc::clone(systems.entry(system_id).or_insert(prepared)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::wire::tests::system_rows;

    fn prepared(security: f64, faction: Option<u64>) -> SystemStatics {
        let mut rows = system_rows();
        rows.security = security;
        rows.faction_id = faction;
        let catalog = UndockCatalog::from_types(vec![(1529, [-170.0, 3217.0, 12112.0], [0.0, 0.0, 1.0])]);
        SystemStatics::prepare(rows, &catalog, &SceneryTypes::target_values()).unwrap()
    }
    fn distance(a: Vector, b: Vector) -> f64 {
        ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
    }

    #[test]
    fn gates_lead_somewhere_and_carry_scenery_by_security_and_faction() {
        let s = prepared(0.9, Some(500001));
        let gate = s.gates[&50001248];
        assert_eq!(gate.destination, GateLink { system: 30000144, gate: 50000056 });
        assert_eq!(s.gates.len(), 1, "only stargates are gates");
        // A billboard, then eight Caldari guns cycling through the three types, at the
        // gate and at the station.
        let kinds: Vec<u32> = s.scenery.iter().map(|b| b.slim.type_id).collect();
        let guns = [3740, 3741, 3739, 3740, 3741, 3739, 3740, 3741];
        assert_eq!((kinds[0], &kinds[1..9], &kinds[9..]), (11136, &guns[..], &guns[..]));
        let station = s.stations.values().next().unwrap().row.clone();
        for sentry in &s.scenery[9..] {
            let reach = distance(sentry.ball.position, station.position);
            assert!((reach - SENTRY_REACH.max(station.radius + SENTRY_CLEARANCE)).abs() < 1e-2);
            assert!(s.sentries.iter().any(|gun| gun.ball_id == sentry.ball.id && gun.owner_id == 500001));
        }
        let billboard = &s.scenery[0];
        assert_eq!(billboard.ball.position, offset(gate.position, BILLBOARD_OFFSET));
        assert_eq!((billboard.slim.owner_id, billboard.slim.group_id), (OWNER_CONCORD, 323));
        assert_eq!(billboard.ball.flags & (FLAG_GLOBAL | FLAG_MASSIVE), 0, "seen per bubble, not solid");
        for sentry in &s.scenery[1..9] {
            assert_eq!(sentry.ball.flags, FLAG_MASSIVE);
            // Millimetres at trillions of metres from the sun is a double's precision.
            assert!((distance(sentry.ball.position, gate.position) - SENTRY_REACH).abs() < 1e-2);
            assert_eq!(sentry.slim.owner_id, 500001);
            assert_eq!(sentry.damage.shield_recharge_ms, 500_000.0);
        }
        let mut ids: Vec<i64> = s.scenery.iter().map(|b| b.ball.id).collect();
        assert!(ids.iter().all(|id| ids::SPACE_SCENERY.contains(id) && s.scenery(*id).is_some()));
        ids.dedup();
        assert_eq!(ids.len(), 17);
        // Fewer guns as security falls, by the faction's own type; none at 0.0.
        for (security, faction, guns, kind) in [
            (0.6, Some(500002), 6, 3743),
            (0.3, Some(500003), 2, 1194),
            (0.02, Some(500004), 2, 3742),
        ] {
            let s = prepared(security, faction);
            assert_eq!(s.scenery.len(), 1 + 2 * guns, "{security}");
            assert!(s.scenery[1..].iter().all(|b| b.slim.type_id == kind));
        }
        assert!(prepared(0.0, Some(500001)).scenery.is_empty());
        assert!(prepared(-0.4, None).scenery.is_empty());
        // A system without a faction keeps CONCORD's guns, the Caldari pattern.
        assert_eq!(prepared(0.5, None).scenery[1].slim.owner_id, FACTION_CONCORD);
    }

    #[test]
    fn arrivals_ring_the_gate_outside_its_and_the_ships_surfaces() {
        let gate = GateFacts {
            id: 50001248,
            position: [1e12, 0.0, -2e11],
            radius: 3532.0,
            destination: GateLink { system: 30000144, gate: 50000056 },
        };
        let base = 3532.0 + 50.0 + ARRIVAL_CLEARANCE;
        for unit in [[0.0, 0.0, 0.0], [0.5, 0.25, 0.999], [0.999, 0.75, 0.5], [0.25, 0.1, 0.0]] {
            let d = distance(gate.arrival_point(50.0, unit), gate.position);
            assert!(d >= base - 1e-6 && d < base * (1.0 + ARRIVAL_SPREAD) + 1e-6, "{unit:?}: {d}");
        }
    }
}

//! Filtered numerical room geometry shared by every installed host.
//! The target has no private mission scripts. Offer only simple combat sites
//! with an unambiguous entry and exit count, no special delivery or equipment
//! test, and an implemented hostile faction. Cross-room destinations, group
//! strength and settlement rates are Crucysian reconstructions.
use anyhow::{Context, Result, ensure};
use crucysian_domain::compatibility::sha256_matches_hex;
use crucysian_storage::{
    Storage,
    missions::{Agent, Mission, Terms},
};
use rusqlite::types::Value;
use serde::{Deserialize, de::IgnoredAny};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::Path,
    sync::Arc,
};

const REVISION: u32 = 1;
const DIGEST: &str = "9905c0d4c3acca92666ed15474b76381cbc358e401aac3ca22ce9075814aceab";
const MAX_BYTES: usize = 24 * 1024 * 1024;
const MAX_DISTANCE: f64 = 105_000.;
const MAX_SCENERY: usize = 320;
const GATE_RANGE: f64 = 50_000.;

// Destructible Sentry Gun includes gun, missile, stasis and drain towers.
// Large Collidable Structure and Deadspace Overseer's Structure have HP.
// The similar looking Large Collidable Object (226) is scenery.
pub(crate) const DEFENCE_GROUP: u32 = 383;
pub(crate) fn installation_group(group: u32) -> bool {
    matches!(group, DEFENCE_GROUP | 319 | 494)
}

#[derive(Deserialize)]
struct Pack {
    format: u32,
    client: u32,
    source: u32,
    dungeons: Vec<Layout>,
    missions: Vec<Link>,
    couriers: Vec<super::routes::Record>,
}
#[derive(Deserialize)]
struct Layout {
    id: u32,
    archetype: u32,
    faction: Option<u32>,
    level: Option<u8>,
    entry: u32,
    rooms: Vec<Room>,
    gates: Vec<[Option<u32>; 4]>,
    objectives: Option<u32>,
    ships: Option<Vec<u32>>,
}
#[derive(Deserialize)]
struct Room {
    id: u32,
    objects: Vec<Object>,
}
// object, type, position, radius, 3 rotations, order, name, group, guard, entities
#[derive(Deserialize)]
struct Object(
    u32,
    u32,
    [f64; 3],
    Option<f32>,
    Option<f64>,
    Option<f64>,
    Option<f64>,
    IgnoredAny,
    IgnoredAny,
    IgnoredAny,
    Option<[Option<f64>; 11]>,
    Vec<Spawn>,
);
#[derive(Deserialize)]
struct Spawn(u32, u32, u8, IgnoredAny, IgnoredAny);
#[derive(Deserialize)]
struct Link {
    id: u32,
    name: u32,
    dungeon: u32,
    faction: Option<u32>,
    ordinary: bool,
    objective: Option<u32>,
    group: Option<u32>,
    container: Option<u32>,
    reward: [Option<i64>; 2],
    bonus: [Option<i64>; 2],
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Prop {
    pub ty: u32,
    pub installation: Option<u8>,
    pub group: u32,
    pub radius: f32,
    pub at: [f64; 3],
    pub rotation: Option<[f64; 3]>,
    pub exit: bool,
    pub massive: bool,
    pub triggered: bool,
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct Enemy {
    pub index: u8,
    pub wave: u8,
    pub seed: u64,
    pub at: [f64; 3],
    pub acquire: Option<f64>,
    pub orbit: Option<f64>,
}
#[derive(Debug)]
pub(crate) struct Pocket {
    pub props: Vec<Prop>,
    pub enemies: Vec<Enemy>,
}
impl Pocket {
    pub fn mask(&self) -> u64 {
        self.enemies
            .iter()
            .fold(0, |mask, e| mask | (1u64 << e.index))
    }
}

#[derive(Debug)]
pub(crate) struct Encounter {
    pub terms: Terms,
    pub name: u32,
    pub faction: Option<u32>,
    pub pirates: &'static str,
    pub pirate_faction: u32,
    pub pockets: Vec<Pocket>,
}
pub(crate) struct Catalog {
    pub(super) routes: super::routes::Routes,
    plans: BTreeMap<u32, Arc<Encounter>>,
    pool: [Vec<u32>; 5],
    factions: BTreeMap<u32, u32>,
}

#[derive(Clone, Copy)]
struct Type {
    group: u32,
    radius: f32,
}
type Types = BTreeMap<u32, Type>;

fn target(storage: &Storage) -> Result<(Types, BTreeMap<u32, u32>)> {
    let mut types = Types::new();
    for row in storage.read_rows(
        "SELECT typeID,groupID,radius FROM static_cache_600004 WHERE typeID>0",
        vec![],
    )? {
        let [Value::Integer(id), Value::Integer(group), radius] = &row[..] else {
            anyhow::bail!("invalid site type")
        };
        let radius = match radius {
            Value::Real(r) => *r as f32,
            Value::Integer(r) => *r as f32,
            _ => anyhow::bail!("invalid type radius"),
        };
        types.insert(
            u32::try_from(*id)?,
            Type {
                group: u32::try_from(*group)?,
                radius,
            },
        );
    }
    let mut factions = BTreeMap::new();
    for row in storage.read_rows(
        "SELECT corporationID,factionID FROM static_cache_2800006 WHERE deleted=0 AND factionID>0",
        vec![],
    )? {
        let [Value::Integer(id), Value::Integer(fac)] = &row[..] else {
            anyhow::bail!("invalid agent faction")
        };
        factions.insert(u32::try_from(*id)?, u32::try_from(*fac)?);
    }
    Ok((types, factions))
}

fn dist(p: [f64; 3]) -> f64 {
    p.iter().map(|v| v * v).sum::<f64>().sqrt()
}

fn plan(link: Link, layout: &Layout, types: &Types) -> Option<Encounter> {
    let level = layout.level.filter(|n| (1..=5).contains(n))?;
    if !link.ordinary
        || layout.archetype != 20
        || layout.ships.is_some()
        || layout.objectives.is_some()
        || link.objective.is_some()
        || link.group.is_some()
        || link.container.is_some()
        || link.reward[0].is_some()
        || link.bonus[0].is_some()
        || layout.rooms.len() != layout.gates.len() + 1
        || layout
            .gates
            .iter()
            .any(|g| g[1..].iter().any(Option::is_some))
    {
        return None;
    }
    let pirates = match layout.faction? {
        500010 => "Guristas",
        500011 => "Angel Cartel",
        500012 => "Blood Raider",
        500019 => "Sansha",
        500020 => "Serpentis",
        _ => return None,
    };
    // A gate identifies its source object. No destination ID was exported.
    // Keep only linear paths and reconstruct the order from the entry room,
    // authored gate sequence and sole remaining terminal room.
    let gates = layout
        .gates
        .iter()
        .map(|g| g[0])
        .collect::<Option<BTreeSet<_>>>()?;
    let mut path = Vec::new();
    let mut end = None;
    for room in &layout.rooms {
        let initial = room.objects.iter().any(|o| o.0 == layout.entry);
        let exits = room
            .objects
            .iter()
            .filter(|o| gates.contains(&o.0))
            .collect::<Vec<_>>();
        match &exits[..] {
            [gate] => path.push((
                !initial,
                layout.gates.iter().position(|g| g[0] == Some(gate.0))?,
                room,
            )),
            [] if end.is_none() && (!initial || layout.gates.is_empty()) => end = Some(room),
            _ => return None,
        }
    }
    path.sort_by_key(|&(other, rank, _)| (other, rank));
    path.push((true, 0, end?));
    let mut pockets = Vec::new();
    let mut count = 0u8;
    let mut installations = 0usize;
    for (number, (_, _, room)) in path.into_iter().enumerate() {
        if room.objects.len() > MAX_SCENERY {
            return None;
        }
        let origin = room
            .objects
            .iter()
            .filter(|o| {
                if number == 0 {
                    o.0 == layout.entry
                } else {
                    matches!(o.1, 10124 | 10645 | 19728)
                }
            })
            .min_by_key(|o| (o.1 != 10124, o.0))?
            .2;
        let mut props = Vec::new();
        let mut mobs = Vec::new();
        for object in &room.objects {
            let kind = types.get(&object.1)?;
            let at = std::array::from_fn(|i| object.2[i] - origin[i]);
            let exit = gates.contains(&object.0);
            let guard = |i: usize| object.10.as_ref().and_then(|g| g[i]);
            let triggered = guard(9) == Some(1.);
            if exit && (kind.group != 366 || dist(at) > GATE_RANGE || triggered) {
                return None;
            }
            if kind.group == 366 && !exit {
                return None;
            }
            // Crucible's LargeCollidableObject loads a fixed-size type model
            // (00742). Only scalable asteroid models (00190) resize to the
            // placed radius. Modern rock placements can exceed 70 km.
            let asteroid = matches!(kind.group, 450..=462 | 465 | 467..=469);
            let installation = if installation_group(kind.group) {
                let slot = u8::try_from(installations).ok()?;
                installations += 1;
                Some(slot)
            } else {
                None
            };
            let fixed = kind.group == 226 || installation.is_some();
            let radius = if asteroid {
                object.3.filter(|r| *r > 0.).unwrap_or(kind.radius)
            } else {
                kind.radius
            }
            .clamp(1., 5_000_000.);
            let angles = [object.4, object.5, object.6];
            let rotation = (fixed && angles.iter().any(Option::is_some))
                .then(|| angles.map(Option::unwrap_or_default));
            // A beacon or a volume effect is a marker, not a solid obstacle.
            let massive = (fixed || asteroid)
                && object.1 != 10124
                && dist(at) > f64::from(radius) + 2500.
                && radius < 75_000.;
            props.push(Prop {
                ty: object.1,
                installation,
                group: kind.group,
                at,
                rotation,
                radius,
                exit,
                massive,
                triggered,
            });
            if object.11.is_empty() {
                continue;
            }
            if dist(at) > MAX_DISTANCE || guard(2) == Some(1.) {
                return None;
            }
            for spawn in &object.11 {
                let seed = (u64::from(spawn.0) << 32) | u64::from(spawn.1);
                mobs.push((
                    triggered || spawn.2 != 0,
                    Enemy {
                        index: 0,
                        wave: 0,
                        seed,
                        at,
                        acquire: guard(0),
                        orbit: guard(1),
                    },
                ))
            }
        }
        if number == layout.rooms.len() - 1 && mobs.is_empty() {
            return None;
        }
        // Assets do not identify the ships in each NPC group. Reconstruct
        // a small force at each anchor. A pocket with only trigger groups
        // uses room entry as its first trigger. Bound simultaneous attackers.
        mobs.sort_by_key(|(triggered, _)| *triggered);
        if !mobs.is_empty() {
            let n = mobs.len();
            let floor = [2, 3, 4, 6, 8][level as usize - 1];
            for i in n..floor {
                let (late, mut mob) = mobs[i % n];
                mob.seed = mix(mob.seed + i as u64);
                mobs.push((late, mob))
            }
        }
        let mut enemies = Vec::new();
        let mut wave = 0;
        let mut in_wave = 0;
        let mut late = false;
        for (secondary, mut enemy) in mobs {
            if in_wave > 0 && (in_wave >= 2 + level || secondary != late) {
                wave += 1;
                in_wave = 0
            }
            late = secondary;
            if count == 62 {
                return None;
            }
            enemy.index = count;
            enemy.wave = wave;
            count += 1;
            in_wave += 1;
            enemies.push(enemy)
        }
        pockets.push(Pocket { props, enemies })
    }
    let i = usize::from(level - 1);
    let effort = i64::from(count) + 2 * (pockets.len() as i64 - 1);
    let base = [18000, 45000, 125000, 360000, 900000][i];
    let per = [2700, 5800, 12000, 25000, 50000][i];
    let reward = (base + effort * per) * 100;
    let points = [30, 95, 300, 900, 2400][i] + effort * [4, 8, 15, 45, 120][i];
    let terms = Terms {
        delivery: None,
        mission: link.id,
        dungeon: layout.id,
        targets: count,
        revision: REVISION,
        reward,
        bonus: reward / 2,
        points,
        bonus_minutes: 15 + effort as u32 * 2 + u32::from(level) * 3,
    };
    Some(Encounter {
        terms,
        name: link.name,
        faction: link.faction,
        pirates,
        pirate_faction: layout.faction?,
        pockets,
    })
}

impl Catalog {
    #[cfg(test)]
    pub(crate) fn encounter_plans(&self) -> impl Iterator<Item = &Arc<Encounter>> {
        self.plans.values()
    }

    pub(crate) fn load(path: &Path, storage: &Storage) -> Result<Self> {
        let mut bytes = Vec::new();
        File::open(path)
            .with_context(|| format!("Missing mission pack {}. Run Setup.", path.display()))?
            .take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_BYTES && sha256_matches_hex(&Sha256::digest(&bytes).into(), DIGEST),
            "Unrecognized mission pack. Restore dungeons-360229-v2.json with the matching Setup."
        );
        let (types, factions) = target(storage)?;
        let mut catalog = Self::prepare(&bytes, &types)?;
        catalog.factions = factions;
        catalog.routes.prepare(storage)?;
        eprintln!(
            "Security missions: {} reviewed encounter links, per level {:?}",
            catalog.plans.len(),
            catalog.pool.each_ref().map(Vec::len)
        );
        Ok(catalog)
    }

    fn prepare(bytes: &[u8], types: &Types) -> Result<Self> {
        let pack: Pack = serde_json::from_slice(bytes)?;
        ensure!(
            (
                pack.format,
                pack.client,
                pack.source,
                pack.dungeons.len(),
                pack.missions.len(),
                pack.couriers.len()
            ) == (2, 360229, 3820848, 3075, 1265, 238),
            "wrong encounter source"
        );
        let layouts: BTreeMap<_, _> = pack.dungeons.into_iter().map(|d| (d.id, d)).collect();
        ensure!(layouts.len() == 3075, "duplicate dungeon");
        for d in layouts.values() {
            let mut seen = BTreeSet::new();
            for room in &d.rooms {
                ensure!(
                    room.id != 0 && !room.objects.is_empty(),
                    "invalid dungeon room"
                );
                for o in &room.objects {
                    ensure!(
                        seen.insert(o.0) && types.contains_key(&o.1),
                        "dungeon {} object {} is not supported by this installation",
                        d.id,
                        o.0
                    );
                }
            }
            ensure!(
                seen.contains(&d.entry)
                    && d.gates
                        .iter()
                        .all(|g| g[0].is_some_and(|id| seen.contains(&id))),
                "unresolved route"
            );
        }
        let mut catalog = Self {
            routes: super::routes::Routes::new(pack.couriers),
            plans: BTreeMap::new(),
            pool: Default::default(),
            factions: BTreeMap::new(),
        };
        for link in pack.missions {
            let site = layouts
                .get(&link.dungeon)
                .context("mission has no corresponding site")?;
            let Some(plan) = plan(link, site, types) else {
                continue;
            };
            let id = plan.terms.mission;
            catalog.pool[usize::from(site.level.context("invalid security level")? - 1)].push(id);
            ensure!(
                catalog.plans.insert(id, Arc::new(plan)).is_none(),
                "duplicate mission"
            );
        }
        for pool in &catalog.pool {
            ensure!(
                pool.iter().any(|key| catalog.plans[key].faction.is_none()),
                "no general Security missions at this level"
            );
        }
        Ok(catalog)
    }

    pub fn agent(&self, agents: &crate::agent_service::AgentCatalog, id: u32) -> Option<Agent> {
        let a = agents.assignment(id)?;
        if !matches!(a.division_id, 22 | 24) || a.agent_type_id != 2 {
            return None;
        }
        let agent = Agent {
            distribution: a.division_id == 22,
            id,
            corporation: a.corporation_id,
            faction: self.factions.get(&a.corporation_id).copied(),
            station: a.station_id?,
            system: agents.solar_system_of(id)?,
            level: a.level,
        };
        (!agent.distribution || self.routes.available(agent)).then_some(agent)
    }

    pub fn encounter(&self, m: Mission) -> Result<Arc<Encounter>> {
        let e = self
            .plans
            .get(&m.terms.mission)
            .context("assignment refers to an unknown mission")?;
        ensure!(
            (e.terms.dungeon, e.terms.revision, e.terms.targets)
                == (m.terms.dungeon, m.terms.revision, m.terms.targets),
            "assignment data revision changed"
        );
        Ok(Arc::clone(e))
    }

    pub fn offer(&self, agent: Agent, pilot: u64, last: Option<(i64, u32)>) -> Result<Terms> {
        if agent.distribution {
            return self.routes.offer(agent, pilot, last);
        }
        let choices = &self.pool[usize::from(agent.level - 1)];
        // Give a new Navy contractor a local introduction with a gate. Later
        // assignments vary by pilot and last ticket, including after a decline.
        let opening = match (agent.faction, agent.level) {
            (Some(500001), 1) => Some(1182),
            (Some(500001), 4) => Some(3044),
            _ => None,
        };
        if last.is_none()
            && let Some(key) = opening
            && choices.contains(&key)
        {
            return Ok(self.plans[&key].terms);
        }
        let nonce = mix(pilot ^ (u64::from(agent.id) << 32) ^ mix(last.map_or(0, |p| p.0 as u64)));
        let mut available = choices.iter().filter(|key| {
            let plan = &self.plans[key];
            plan.faction.is_none_or(|f| Some(f) == agent.faction)
                && last.is_none_or(|(_, old)| old != **key)
        });
        let n = available.clone().count().max(1);
        let id = available
            .nth(nonce as usize % n)
            .context("no matching encounter")?;
        Ok(self.plans[id].terms)
    }
}

// Stable scatter for site placement and reconstructed ship choices only.
pub(crate) fn mix(x: u64) -> u64 {
    let mut n = x.wrapping_add(0x9e3779b97f4a7c15);
    n = (n ^ (n >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    n = (n ^ (n >> 27)).wrapping_mul(0x94d049bb133111eb);
    n ^ (n >> 31)
}

pub(crate) fn landing(m: Mission, pocket: usize) -> [f64; 3] {
    let seed = mix(m.id as u64 ^ m.pilot.rotate_left(17) ^ u64::from(m.agent.system));
    let unit = |n| ((mix(n) >> 11) as f64) / (1u64 << 53) as f64;
    let angle = unit(seed) * std::f64::consts::TAU;
    let r = (0.6 + unit(seed ^ 1) * 3.) * 149_597_870_700. + pocket as f64 * 50_000_000.;
    [
        angle.cos() * r,
        (unit(seed ^ 2) - 0.5) * 9_000_000_000.,
        angle.sin() * r,
    ]
}

#[cfg(all(test, developer_copy))]
mod tests {
    use super::*;
    fn exercise_client_wire(catalog: &Catalog, plan: &Encounter, level: u8) -> Result<()> {
        use crate::missions::dialogue;
        use crate::wire::Out;
        use crucysian_protocol::{Graph, Limits, Value as V, decode, encode_legacy};
        use crucysian_storage::missions::{Outcome, Response};
        let agent = Agent {
            distribution: false,
            id: 3012040,
            corporation: 1000035,
            faction: Some(500001),
            station: 60003895,
            system: 30001405,
            level,
        };
        let now = 134420000000000000i64;
        let mut m = Mission {
            cargo: Default::default(),
            id: 17,
            pilot: 90000000,
            agent,
            terms: plan.terms,
            accepted: false,
            expires: now + 6048000000000,
            bonus_until: 0,
            cleared: 0,
            destroyed: Default::default(),
        };
        let wire = |out: Out| -> Result<Graph> {
            let limits = Limits::default();
            Ok(decode(
                &encode_legacy(&out.graph(limits)?, limits)?,
                limits,
            )?)
        };
        for phase in 0..3 {
            m.accepted = phase > 0;
            if m.accepted {
                m.bonus_until = now + 600000000;
            }
            if phase == 2 {
                m.cleared = (1u64 << m.terms.targets) - 1;
            }
            let response = Response {
                distribution: false,
                freight: Vec::new(),
                outcome: Outcome::Current,
                assignment: Some(m),
                free_decline: 0,
                loyalty: 0,
                balance: None,
                earned: 0,
                bonus: 0,
                standings: Vec::new(),
            };
            wire(dialogue::conversation(catalog, &response, false, now)?)?;
            for method in [
                b"GetMissionBriefingInfo".as_slice(),
                b"GetMissionObjectiveInfo",
                b"GetMissionJournalInfo",
            ] {
                let detail = wire(dialogue::details(method, m, plan, now, 0))?;
                let V::Dict(fields) = &detail.nodes[detail.root] else {
                    anyhow::bail!("missing details")
                };
                if method == b"GetMissionJournalInfo" {
                    // All direct lookups in the native journal renderer (00310:520-539).
                    let field =
                        |name: &str| -> Result<&V> {
                            fields.iter().find_map(|(key, val)| {
                            matches!(&detail.nodes[*key], V::Bytes(b) if b == name.as_bytes())
                                .then_some(&detail.nodes[*val])
                        }).with_context(|| format!("missing mission journal field {name}"))
                        };
                    assert_eq!(field("missionNameID")?, &V::Int(i64::from(plan.name)));
                    assert_eq!(field("contentID")?, &V::Int(m.id));
                    assert!(matches!(field("missionImage")?, V::Unicode(_)));
                    assert!(matches!(field("briefingTextID")?, V::Unicode(s) if !s.is_empty()));
                    assert_eq!(field("expirationTime")?, &V::Int(m.expires));
                    assert_eq!(
                        field("missionState")?,
                        &V::Int(if m.accepted { 2 } else { 1 })
                    );
                    assert!(matches!(field("objectives")?, V::Dict(_)));
                }
            }
            let journal = wire(dialogue::journal(catalog, &[m])?)?;
            let nodes = &journal.nodes;
            let V::Tuple(parts) = &nodes[journal.root] else {
                anyhow::bail!("journal tuple")
            };
            let V::List(rows) = &nodes[parts[0]] else {
                anyhow::bail!("mutable missions")
            };
            let V::Tuple(row) = &nodes[rows[0]] else {
                anyhow::bail!("mission row")
            };
            assert_eq!(row.len(), 9);
            let V::List(points) = &nodes[row[6]] else {
                anyhow::bail!("bookmark list")
            };
            if !m.accepted {
                assert!(points.is_empty());
                continue;
            }
            assert_eq!(points.len(), 1);
            let V::Instance { class, state } = &nodes[points[0]] else {
                anyhow::bail!("bookmark object")
            };
            assert_eq!(nodes[*class], V::Bytes(b"util.KeyVal".to_vec()));
            let V::Dict(props) = &nodes[*state] else {
                anyhow::bail!("bookmark fields")
            };
            let field = |name: &str| -> Result<&V> {
                props
                    .iter()
                    .find_map(|(key, value)| {
                        matches!(&nodes[*key], V::Bytes(b) if b == name.as_bytes())
                            .then_some(&nodes[*value])
                    })
                    .with_context(|| format!("missing mission bookmark field {name}"))
            };
            // The space menu reads these before it calls the celestial menu.
            // On build 360229 even one incomplete bookmark breaks right-click.
            for name in ["solarsystemID", "itemID", "locationID"] {
                assert_eq!(field(name)?, &V::Int(i64::from(agent.system)));
            }
            assert_eq!(field("agentID")?, &V::Int(i64::from(agent.id)));
            assert_eq!(field("typeID")?, &V::Int(5));
            assert_eq!(field("locationType")?, &V::Bytes(b"dungeon".to_vec()));
            assert_eq!(field("locationNumber")?, &V::Int(0));
            assert_eq!(field("referringAgentID")?, &V::None);
            assert!(matches!(field("hint")?, V::Bytes(h) if !h.is_empty()));
            for (name, coordinate) in ["x", "y", "z"].into_iter().zip(landing(m, 0)) {
                assert_eq!(field(name)?, &V::Float(coordinate));
            }
            for name in [
                "bookmarkID",
                "ownerID",
                "memo",
                "note",
                "created",
                "flag",
                "deadspace",
                "folderID",
            ] {
                field(name)?;
            }
        }
        Ok(())
    }

    #[test]
    fn filters_mixed_objects_and_keeps_spawn_anchors_separate_from_the_ships() -> Result<()> {
        let file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../private/catalogs/dungeons-360229-v2.json");
        let bytes = std::fs::read(file)?;
        ensure!(
            sha256_matches_hex(&Sha256::digest(&bytes).into(), DIGEST),
            "unreviewed content"
        );
        let pack: Pack = serde_json::from_slice(&bytes)?;
        let mut types = Types::new();
        for layout in &pack.dungeons {
            for r in &layout.rooms {
                for o in &r.objects {
                    types.insert(
                        o.1,
                        Type {
                            group: if matches!(o.1, 17831 | 12273 | 23828 | 24706) {
                                366
                            } else {
                                226
                            },
                            radius: if o.1 == 10785 { 1500. } else { 1. },
                        },
                    );
                }
            }
        }
        drop(pack);
        let c = Catalog::prepare(&bytes, &types)?;
        eprintln!(
            "filtered Security pools {:?}",
            c.pool.each_ref().map(Vec::len)
        );
        let e = &c.plans[&1182];
        assert_eq!(e.terms.dungeon, 283);
        assert_eq!(e.pockets.len(), 2);
        assert_eq!(e.pockets[0].props.iter().filter(|p| p.exit).count(), 1);
        assert_eq!(e.pockets[1].enemies.len(), 6);
        assert_eq!(
            e.pockets[1].enemies.iter().filter(|e| e.wave == 1).count(),
            3
        );
        assert_eq!(e.pirates, "Guristas");
        assert!(c.pool[3].contains(&3044));
        let rocks: Vec<_> = c.plans[&3044].pockets[2]
            .props
            .iter()
            .filter(|p| p.ty == 10785)
            .collect();
        assert_eq!(rocks.len(), 184);
        assert!(rocks.iter().all(|p| p.radius == 1500.));
        for index in [79, 94] {
            let rock = rocks[index];
            assert!(rock.massive && rock.rotation.is_some());
            assert!(dist(rock.at) > f64::from(rock.radius) + 25_000.);
        }
        for (level, pool) in c.pool.iter().enumerate() {
            for key in pool {
                exercise_client_wire(&c, &c.plans[key], level as u8 + 1)?;
            }
        }
        for plan in c.plans.values() {
            let mask = plan.pockets.iter().fold(0, |mask, p| mask | p.mask());
            assert_eq!(mask, (1u64 << plan.terms.targets) - 1);
        }
        Ok(())
    }
}

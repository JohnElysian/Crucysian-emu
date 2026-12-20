//! One immutable chart shared by every pilot. Only the installed static data is
//! read. Live prices, possessions, contacts and destinations come from the game.
use crate::settings::Settings;
use anyhow::{Result, ensure};
use crucysian_domain::security::displayed_tenths;
use rusqlite::{Connection, OpenFlags};
mod ordnance;
pub(crate) use ordnance::Launcher;
use std::sync::{Arc, Mutex};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::Duration,
};

const LIGHT_YEAR: f64 = 9_460_730_472_580_800.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate {
    pub id: i64,
    pub other: i64,
    pub system: i64,
}

#[derive(Debug, Default)]
pub struct System {
    pub name: String,
    pub region: i64,
    pub security: i32,
    pub x: f64,
    pub y: f64,
    pub belts: Vec<i64>,
    pub stations: Vec<i64>,
    pub exits: Vec<Gate>,
}
impl System {
    pub fn allowed(&self, s: &Settings) -> bool {
        match self.security {
            5.. => s.high_sec,
            1..=4 => s.low_sec,
            _ => s.null_sec,
        }
    }
}
#[derive(Debug, Default)]
pub struct Kind {
    pub name: String,
    pub group: i64,
    pub category: i64,
    pub fair: f64,
    pub volume: f64,
    pub portion: i64,
    pub capacity: f64,
    pub market: bool,
    pub rat: bool,
    pub deadspace: bool,
    pub attack: Option<&'static str>,
    pub support: Option<&'static str>,
    pub requirements: Vec<(i64, i64)>,
    pub bounty: f64,
    pub hit_points: f64,
    pub turrets: usize,
    pub high_slots: usize,
    pub med_slots: usize,
    pub low_slots: usize,
    pub damage: f64,
    pub weapon_cycle_ms: f64,
    pub(crate) launcher: Option<Launcher>,
    pub optimal: f64,
    pub acquire: f64,
}
impl Kind {
    pub fn civilian(&self) -> bool {
        self.name.starts_with("Civilian ") || self.group == 237
    }
    pub fn ore(&self) -> bool {
        self.category == 25 && self.group != 465
    }
    pub fn mineral(&self) -> bool {
        self.group == 18
    }
}
#[derive(Default)]
pub struct Catalog {
    pub industry: crucysian_storage::manufacturing::Catalog,
    /// Public unrefined portions. The station quote sets the actual yield.
    pub recovery_yield: HashMap<i64, Vec<(i64, i64)>>,
    pub refineries: HashSet<i64>,
    pub repair_yards: HashSet<i64>,
    pub systems: HashMap<i64, System>,
    pub npc_factions: HashMap<i64, i64>,
    pub station_system: HashMap<i64, i64>,
    pub station_names: HashMap<i64, String>,
    pub types: HashMap<i64, Kind>,
    /// Published industrial and combat hulls. Build the shortlist once,
    /// instead of scanning every item at every docking.
    pub(crate) larger_hulls: Vec<i64>,
    distances: Mutex<Distances>,
}
type Origin = (i64, bool, bool, bool);
#[derive(Default)]
struct Distances {
    tables: HashMap<Origin, Arc<HashMap<i64, u8>>>,
    oldest: VecDeque<Origin>,
}
pub(crate) fn reader(path: &str) -> Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_secs(2))?;
    db.pragma_update(None, "query_only", true)?;
    Ok(db)
}
/// Never take the first account's GM grant. No identity or role is read.
pub fn owner_claimed(path: &str) -> Result<bool> {
    Ok(
        reader(path)?.query_row("SELECT EXISTS(SELECT 1 FROM account_roles)", [], |row| {
            row.get(0)
        })?,
    )
}
impl Catalog {
    pub fn load(path: &str) -> Result<Self> {
        let db = reader(path)?;
        let mut c = Self::default();
        let mut factions = db.prepare(
            "SELECT corporationID,factionID FROM static_cache_2800006 WHERE deleted=0 AND factionID>0",
        )?;
        for pair in factions.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
            let (corporation, faction) = pair?;
            c.npc_factions.insert(corporation, faction);
        }
        let mut st = db.prepare(
            "SELECT s.solar_system_id,s.solar_system_name,s.region_id,s.security,p.x,p.z
            FROM solar_systems s JOIN static_cache_1400011 p ON p.solarSystemID=s.solar_system_id",
        )?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            c.systems.insert(
                r.get(0)?,
                System {
                    name: r.get(1)?,
                    region: r.get(2)?,
                    security: displayed_tenths(r.get(3)?),
                    x: r.get::<_, f64>(4)? / LIGHT_YEAR,
                    y: r.get::<_, f64>(5)? / LIGHT_YEAR,
                    ..Default::default()
                },
            );
        }
        let mut st = db.prepare(
            "SELECT s.stationID,s.solarSystemID,n.stationName,coalesce(o.serviceMask,0) FROM static_npcStations s
            LEFT JOIN static_cache_2209987 n ON n.stationID=s.stationID
            LEFT JOIN static_cache_2209999 o ON o.operationID=s.operationID
            WHERE s.isConquerable=0 ORDER BY s.stationID",
        )?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let (station, system) = (r.get(0)?, r.get(1)?);
            if let Some(s) = c.systems.get_mut(&system) {
                s.stations.push(station);
                c.station_system.insert(station, system);
                let services = r.get::<_, i64>(3)?;
                if services & 48 != 0 {
                    c.refineries.insert(station);
                }
                if services & 4096 != 0 {
                    c.repair_yards.insert(station);
                }
                if let Some(name) = r.get::<_, Option<String>>(2)? {
                    c.station_names.insert(station, name);
                }
            }
        }
        let mut st = db.prepare(
            "SELECT celestialID,solarSystemID,groupID,celestialNameID FROM static_celestials
            WHERE groupID IN(9,10) AND typeID<>17774 ORDER BY celestialID",
        )?;
        let mut rows = st.query([])?;
        let mut gates = HashMap::new();
        while let Some(r) = rows.next()? {
            let (id, sys, group): (i64, i64, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
            if group == 9 {
                if let Some(s) = c.systems.get_mut(&sys) {
                    s.belts.push(id);
                }
            } else if let Some(to) = r.get::<_, Option<i64>>(3)? {
                gates.insert((sys, to), id);
            }
        }
        for (&(from, to), &id) in &gates {
            if let Some(&other) = gates.get(&(to, from))
                && let Some(s) = c.systems.get_mut(&from)
            {
                s.exits.push(Gate {
                    id,
                    other,
                    system: to,
                });
            }
        }
        for sys in c.systems.values_mut() {
            sys.exits.sort_unstable_by_key(|g| g.id);
        }
        let mut st=db.prepare("SELECT t.typeID,coalesce(t.typeName,''),t.groupID,g.categoryID,
            coalesce(m.base_price,0),coalesce(t.volume,0),max(coalesce(t.portionSize,1),1),
            coalesce(t.capacity,0),m.type_id IS NOT NULL,g.categoryID=11 AND coalesce(g.groupName,'') LIKE 'Asteroid %',
            g.categoryID=11 AND ((coalesce(g.groupName,'') LIKE 'Deadspace %'
                AND g.groupID NOT IN (494,495,496)) OR g.groupID=383)
            FROM static_cache_600004 t JOIN static_cache_600002 g USING(groupID)
            LEFT JOIN market_types m ON t.typeID=m.type_id")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            c.types.insert(
                r.get(0)?,
                Kind {
                    name: r.get(1)?,
                    group: r.get(2)?,
                    category: r.get(3)?,
                    fair: r.get(4)?,
                    volume: r.get(5)?,
                    portion: r.get(6)?,
                    capacity: r.get(7)?,
                    market: r.get(8)?,
                    rat: r.get(9)?,
                    deadspace: r.get(10)?,
                    ..Default::default()
                },
            );
        }
        // The stock setup has different default effects for starter
        // turrets and the projectile/hybrid modules pilots can buy later.
        let mut effects = db.prepare(
            "SELECT t.typeID,e.effectName FROM static_cache_800007 t
            JOIN static_cache_800005 e USING(effectID) WHERE t.isDefault=1
            AND e.effectName IN ('targetAttack','projectileFired','shieldBoosting','speedBoostMassAddition')",
        )?;
        let mut rows = effects.query([])?;
        while let Some(r) = rows.next()? {
            let ty = r.get::<_, i64>(0)?;
            if let Some(k) = c.types.get_mut(&ty) {
                match r.get_ref(1)?.as_str()? {
                    "targetAttack" => k.attack = Some("targetAttack"),
                    "projectileFired" => k.attack = Some("projectileFired"),
                    "shieldBoosting" if matches!(ty, 399 | 10836 | 10838) => {
                        k.support = Some("shieldBoosting")
                    }
                    "speedBoostMassAddition" if matches!(ty, 439 | 12056 | 12066) => {
                        k.support = Some("speedBoostMassAddition")
                    }
                    _ => {}
                }
            }
        }
        let mut attrs=db.prepare("SELECT typeID,
            coalesce(max(CASE WHEN attributeID=481 THEN value END),0),
            coalesce(sum(CASE WHEN attributeID IN(9,263,265) THEN value END),0),
            coalesce(sum(CASE WHEN attributeID IN(114,116,117,118) THEN value END),0)
              * coalesce(max(CASE WHEN attributeID=64 THEN value END),1),
            coalesce(max(CASE WHEN attributeID=54 THEN value END),0),
            coalesce(max(CASE WHEN attributeID=247 THEN value END),0),
            coalesce(max(CASE WHEN attributeID=51 THEN value END),0)
            FROM static_cache_800006 WHERE attributeID IN(481,9,263,265,114,116,117,118,64,54,247,51) GROUP BY typeID")?;
        let mut stats = attrs.query([])?;
        while let Some(row) = stats.next()? {
            if let Some(kind) = c.types.get_mut(&row.get::<_, i64>(0)?) {
                kind.bounty = row.get(1)?;
                kind.hit_points = row.get(2)?;
                kind.damage = row.get(3)?;
                kind.optimal = row.get(4)?;
                kind.acquire = row.get(5)?;
                kind.weapon_cycle_ms = row.get(6)?;
            }
        }
        // Base hull limits. Count occupied hardpoints from this character's
        // dogma snapshot, including offline modules, before buying another.
        let mut hulls = db.prepare(
            "SELECT a.typeID,a.attributeID,cast(a.value AS INTEGER)
            FROM static_cache_800006 a JOIN static_cache_600004 t USING(typeID)
            JOIN static_cache_600002 g USING(groupID)
            WHERE g.categoryID=6 AND a.attributeID IN (12,13,14,102) AND a.value>0",
        )?;
        let mut rows = hulls.query([])?;
        while let Some(r) = rows.next()? {
            if let Some(k) = c.types.get_mut(&r.get::<_, i64>(0)?) {
                let n = r.get::<_, usize>(2)?;
                match r.get::<_, i64>(1)? {
                    12 => k.low_slots = n,
                    13 => k.med_slots = n,
                    14 => k.high_slots = n,
                    102 => k.turrets = n,
                    _ => {}
                }
            }
        }
        ordnance::load(&db, &mut c.types)?;
        let mut st=db.prepare("SELECT a.typeID,cast(a.value AS INTEGER),cast(coalesce(b.value,1) AS INTEGER)
            FROM static_cache_800006 a LEFT JOIN static_cache_800006 b ON a.typeID=b.typeID
            AND b.attributeID=CASE a.attributeID WHEN 182 THEN 277 WHEN 183 THEN 278 WHEN 184 THEN 279
                WHEN 1285 THEN 1286 WHEN 1289 THEN 1287 WHEN 1290 THEN 1288 END
            WHERE a.attributeID IN (182,183,184,1285,1289,1290) AND a.value>0")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            if let Some(t) = c.types.get_mut(&r.get::<_, i64>(0)?) {
                t.requirements.push((r.get(1)?, r.get(2)?));
            }
        }
        c.larger_hulls = c
            .types
            .iter()
            .filter(|(_, k)| {
                k.market && k.category == 6 && matches!(k.group, 26 | 27 | 28 | 419 | 420)
            })
            .map(|(&ty, _)| ty)
            .collect();
        c.larger_hulls.sort_unstable();
        let mut ores = db.prepare(
            "SELECT m.typeID,materialTypeID,quantity FROM static_cache_600005 m
             JOIN static_cache_600004 t ON t.typeID=m.typeID
             JOIN static_cache_600002 g ON g.groupID=t.groupID
             WHERE ((g.categoryID=25 AND g.groupID<>465) OR g.categoryID=7 OR (g.categoryID=8 AND t.typeID IN (248,249,256,257,259,260))) AND materialTypeID BETWEEN 34 AND 40
               AND quantity>0 ORDER BY m.typeID,materialTypeID",
        )?;
        let mut rows = ores.query([])?;
        while let Some(r) = rows.next()? {
            c.recovery_yield
                .entry(r.get(0)?)
                .or_default()
                .push((r.get(1)?, r.get(2)?));
        }
        c.industry = crucysian_storage::manufacturing::Catalog::load(&db)?;
        crate::industry::cost_anchors(&mut c);
        ensure!(
            !c.systems.is_empty() && !c.types.is_empty() && !gates.is_empty(),
            "Install the universe with Setup first"
        );
        Ok(c)
    }
    pub fn name(&self, ty: i64) -> &str {
        self.types
            .get(&ty)
            .map_or("Unknown item", |k| k.name.as_str())
    }
    pub fn system_name(&self, id: i64) -> &str {
        self.systems
            .get(&id)
            .map_or("In transit", |s| s.name.as_str())
    }

    /// Evaluating a regional book can involve hundreds of quotes. Share one
    /// short-distance table per origin and permitted security profile across
    /// all pilot accounts, and discard old origins when traders move away.
    pub fn jumps(&self, start: i64, goal: i64, s: &Settings, max: u8) -> Option<u8> {
        if !self.systems.get(&goal)?.allowed(s) {
            return None;
        }
        if start == goal {
            return Some(0);
        }
        if max > 32 {
            return self.route(start, s, max, |id, _| id == goal).map(|p| p.2);
        }
        let key = (start, s.high_sec, s.low_sec, s.null_sec);
        if let Some(table) = self.distances.lock().unwrap().tables.get(&key) {
            return table.get(&goal).copied().filter(|&d| d <= max);
        }
        let mut seen = HashMap::from([(start, 0u8)]);
        let mut queue = VecDeque::from([(start, 0u8)]);
        while let Some((id, d)) = queue.pop_front() {
            if d >= 32 {
                continue;
            }
            let Some(sys) = self.systems.get(&id) else {
                continue;
            };
            let entered = sys.allowed(s);
            for gate in &sys.exits {
                if seen.contains_key(&gate.system) {
                    continue;
                }
                let Some(next) = self.systems.get(&gate.system) else {
                    continue;
                };
                if entered && !next.allowed(s) {
                    continue;
                }
                seen.insert(gate.system, d + 1);
                queue.push_back((gate.system, d + 1));
            }
        }
        let result = seen.get(&goal).copied().filter(|&d| d <= max);
        let mut cache = self.distances.lock().unwrap();
        if !cache.tables.contains_key(&key) {
            if cache.tables.len() >= 64
                && let Some(remove) = cache.oldest.pop_front()
            {
                cache.tables.remove(&remove);
            }
            cache.oldest.push_back(key);
            cache.tables.insert(key, Arc::new(seen));
        }
        result
    }

    /// Shortest legal path. When the chosen area excludes the starting school
    /// the only trip through excluded space is the shortest way out to it.
    pub fn route(
        &self,
        start: i64,
        settings: &Settings,
        max: u8,
        goal: impl Fn(i64, &System) -> bool,
    ) -> Option<(i64, Option<Gate>, u8)> {
        let mut seen = HashSet::from([start]);
        let mut todo = VecDeque::from([(start, None, 0)]);
        while let Some((id, first, depth)) = todo.pop_front() {
            let Some(s) = self.systems.get(&id) else {
                continue;
            };
            let allowed = s.allowed(settings);
            if allowed && goal(id, s) {
                return Some((id, first, depth));
            }
            if depth >= max {
                continue;
            }
            for &g in &s.exits {
                if seen.contains(&g.system) {
                    continue;
                }
                let Some(next) = self.systems.get(&g.system) else {
                    continue;
                };
                if allowed && !next.allowed(settings) {
                    continue;
                }
                seen.insert(g.system);
                todo.push_back((g.system, first.or(Some(g)), depth + 1));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires the installed static game catalog"]
    fn inspect_supported_types_in_installed_catalog() {
        // A public source export has no universe. Let its ignored integration
        // test use the same installed catalog in read-only mode.
        let root = std::env::var_os("CRUCYSIAN_TEST_CATALOG")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../runtime/crucysian.sqlite")
            });
        let c = Catalog::load(root.to_str().unwrap()).unwrap();
        for ty in [3634, 3636, 3638, 3640, 450] {
            assert_eq!(c.types[&ty].attack, Some("targetAttack"));
        }
        for ty in [484, 561, 562, 563] {
            assert_eq!(c.types[&ty].attack, Some("projectileFired"));
        }
        for ty in [399, 10836, 10838] {
            assert_eq!(c.types[&ty].support, Some("shieldBoosting"));
            assert!(c.types[&ty].attack.is_none());
        }
        for ty in [439, 12056, 12066] {
            assert_eq!(c.types[&ty].support, Some("speedBoostMassAddition"));
            assert!(c.types[&ty].attack.is_none());
        }
        for ty in [18, 20, 1224, 1227, 1228, 1230, 17470, 17471] {
            assert!(c.types[&ty].ore());
        }
        assert!(c.types[&10013].rat);
        assert_eq!(c.recovery_yield[&1228], [(34, 833), (35, 416)]);
        assert!(c.recovery_yield[&1949].contains(&(37, 5)));
        assert!(c.recovery_yield[&3469].contains(&(39, 1)));
        crate::industry::verify_starter_prices(&c);
        assert!(c.refineries.contains(&60006691));
        // Elonaya has refineries with and without a repair facility.
        assert!(c.refineries.contains(&60007372));
        assert!(!c.repair_yards.contains(&60007372));
        assert!(c.repair_yards.contains(&60000256));
        // This catalog's Cargo Scanner I uses Electronics, already part of
        // the scout's normal training plan.
        let needed = &c.types[&442].requirements;
        assert!(!needed.is_empty());
        assert!(
            needed
                .iter()
                .all(|(skill, _)| crate::pilot::Career::Scout.skills().contains(skill))
        );
        assert!(c.systems.len() > 5000);
    }
    #[test]
    fn a_shortcut_must_respect_security() {
        let mut c = Catalog::default();
        for (id, security, exits) in [
            (1, 9, vec![2, 3]),
            (2, 2, vec![4]),
            (3, 6, vec![5]),
            (4, 8, vec![]),
            (5, 5, vec![4]),
        ] {
            c.systems.insert(
                id,
                System {
                    security,
                    exits: exits
                        .into_iter()
                        .map(|system| Gate {
                            id,
                            system,
                            other: 99,
                        })
                        .collect(),
                    ..Default::default()
                },
            );
        }
        let s = Settings {
            low_sec: false,
            ..Settings::default()
        };
        let path = c.route(1, &s, 3, |id, _| id == 4).unwrap();
        assert_eq!((path.1.unwrap().system, path.2), (3, 3));
        assert!(c.route(1, &s, 2, |id, _| id == 4).is_none());
        assert_eq!(
            c.route(
                1,
                &Settings {
                    low_sec: true,
                    ..s.clone()
                },
                2,
                |id, _| id == 4
            )
            .unwrap()
            .2,
            2
        );
        assert_eq!(c.jumps(1, 4, &s, 2), None);
        assert_eq!(c.jumps(1, 4, &s, 3), Some(3));
        assert_eq!(
            c.jumps(
                1,
                4,
                &Settings {
                    low_sec: true,
                    ..s.clone()
                },
                2
            ),
            Some(2)
        );
        assert_eq!(c.jumps(1, 2, &s, 3), None);
        assert_eq!(c.jumps(1, 1, &s, 0), Some(0));
    }
}

//! Static, public production facts. Both a planner and the authority can read
//! these tables. No wallet, character, order, item or job is read here.
use crate::{Error, Result};
use rusqlite::Connection;
use std::collections::{BTreeMap, HashMap, HashSet};

pub const FACTORY_LINE: i64 = 6;
pub const FACTORY_FLAG: u32 = 100;
pub const FACTORY_ACTIVITY: i64 = 1;
pub const MAX_SECONDS: i64 = 30 * 24 * 60 * 60;
/// Local station policy. The target exposes an hourly minimum and receives
/// the number of slots and the installation fee from the service.
pub const STATION_LINES: i64 = 50;
pub const INSTALL_MINOR: i64 = 100_000;

#[derive(Clone, Debug)]
pub struct Facility {
    pub station: i64,
    pub system: i64,
    pub region: i64,
    pub owner: i64,
    pub ty: i64,
}
impl Facility {
    pub fn lines(&self) -> std::ops::Range<i64> {
        // Stable across restarts and catalog additions. Reserve the rest
        // of each station's block for other activities.
        let first = 1 + self.station.rem_euclid(60_000_000) * 64;
        first..first + STATION_LINES
    }
}
#[derive(Clone, Debug)]
pub struct Extra {
    pub ty: i64,
    pub quantity: i64,
    pub damage: f64,
    pub recycle: bool,
}
#[derive(Default, Debug, Clone)]
pub struct Recipe {
    pub blueprint: i64,
    pub product: i64,
    pub portion: i64,
    pub seconds: i64,
    pub tech: i64,
    pub productivity_modifier: i64,
    pub waste: i64,
    pub max_copy_runs: i64,
    pub research_material: i64,
    pub research_time: i64,
    pub research_copy: i64,
    pub research_tech: i64,
    pub station_allowed: bool,
    pub materials: BTreeMap<i64, i64>,
    pub extras: Vec<Extra>,
    pub skills: BTreeMap<i64, i64>,
}
#[derive(Debug, Default)]
pub struct Catalog {
    pub facilities: BTreeMap<i64, Facility>,
    pub recipes: HashMap<i64, Recipe>,
    pub hourly_minor: i64,
}

fn invalid(detail: &str) -> Error {
    Error::Integrity(format!("Manufacturing catalog: {detail}"))
}
impl Catalog {
    pub fn load(db: &Connection) -> Result<Self> {
        let (time, material, hourly): (f64, f64, f64) = db.query_row(
            "SELECT baseTimeMultiplier,baseMaterialMultiplier,minCostPerHour
            FROM static_cache_1800006 WHERE assemblyLineTypeID=?1 AND activityID=?2",
            (FACTORY_LINE, FACTORY_ACTIVITY),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if time != 1.
            || material != 1.
            || !hourly.is_finite()
            || !(0.01..=1_000_000.).contains(&hourly)
        {
            return Err(invalid("unrecognized station line terms"));
        }
        let mut result = Self {
            hourly_minor: (hourly * 100.).round() as i64,
            ..Default::default()
        };
        // A station has an installation only if its operation provides the
        // factory service. No generic line at labs or in every school.
        let mut facilities = db.prepare(
            "SELECT s.stationID,s.solarSystemID,c.regionID,s.ownerID,s.typeID
            FROM static_npcStations s JOIN static_cache_2209999 o ON o.operationID=s.operationID
            JOIN static_cache_1400011 m ON m.solarSystemID=s.solarSystemID
            JOIN static_cache_1400010 c ON c.constellationID=m.constellationID
            WHERE (o.serviceMask & 8192)<>0",
        )?;
        for row in facilities.query_map([], |r| {
            Ok(Facility {
                station: r.get(0)?,
                system: r.get(1)?,
                region: r.get(2)?,
                owner: r.get(3)?,
                ty: r.get(4)?,
            })
        })? {
            let f = row?;
            if !(60_000_000..=61_000_000).contains(&f.station)
                || result.facilities.insert(f.station, f).is_some()
            {
                return Err(invalid("unrecognized installation"));
            }
        }
        let mut eligible = HashSet::new();
        let mut lines=db.prepare("SELECT 0,categoryID,timeMultiplier,materialMultiplier FROM static_cache_1800004 WHERE assemblyLineTypeID=?1
            UNION ALL SELECT 1,groupID,timeMultiplier,materialMultiplier FROM static_cache_1800005 WHERE assemblyLineTypeID=?1")?;
        let mut rows = lines.query([FACTORY_LINE])?;
        while let Some(r) = rows.next()? {
            if r.get::<_, f64>(2)? != 1. || r.get::<_, f64>(3)? != 1. {
                return Err(invalid("unrecognized line multiplier"));
            }
            eligible.insert((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?));
        }
        let mut materials = HashMap::<i64, BTreeMap<i64, i64>>::new();
        let mut parts = db.prepare(
            "SELECT typeID,materialTypeID,quantity FROM static_cache_600005 WHERE quantity>0",
        )?;
        let mut rows = parts.query([])?;
        while let Some(r) = rows.next()? {
            if materials
                .entry(r.get(0)?)
                .or_default()
                .insert(r.get(1)?, r.get(2)?)
                .is_some()
            {
                return Err(invalid("duplicate material"));
            }
        }
        let mut types=db.prepare(
            "SELECT b.blueprintTypeID,b.productTypeID,p.portionSize,b.productionTime,b.techLevel,
            b.productivityModifier,b.wasteFactor,b.maxProductionLimit,b.researchMaterialTime,
            b.researchProductivityTime,b.researchCopyTime,b.researchTechTime,g.categoryID,p.groupID,
            t.published AND p.published
            FROM static_cache_1200001 b JOIN static_cache_600004 t ON t.typeID=b.blueprintTypeID
            JOIN static_cache_600004 p ON p.typeID=b.productTypeID JOIN static_cache_600002 g ON g.groupID=p.groupID")?;
        let mut rows = types.query([])?;
        while let Some(r) = rows.next()? {
            let product = r.get(1)?;
            let permitted =
                eligible.contains(&(0, r.get(12)?)) || eligible.contains(&(1, r.get(13)?));
            let recipe = Recipe {
                blueprint: r.get(0)?,
                product,
                portion: r.get(2)?,
                seconds: r.get(3)?,
                tech: r.get(4)?,
                productivity_modifier: r.get(5)?,
                waste: r.get(6)?,
                max_copy_runs: r.get(7)?,
                research_material: r.get(8)?,
                research_time: r.get(9)?,
                research_copy: r.get(10)?,
                research_tech: r.get(11)?,
                station_allowed: permitted && r.get::<_, bool>(14)?,
                materials: materials.get(&product).cloned().unwrap_or_default(),
                ..Default::default()
            };
            if result.recipes.insert(recipe.blueprint, recipe).is_some() {
                return Err(invalid("duplicate blueprint"));
            }
        }
        // Only the target's 100 HP tools use fractional damage. Do not
        // silently interpret another group's damage as tool durability.
        let tools = db
            .prepare(
                "SELECT t.typeID FROM static_cache_600004 t
            JOIN static_cache_800006 d ON d.typeID=t.typeID AND d.attributeID=9
            WHERE t.groupID=332 AND d.value=100",
            )?
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        let mut requirements=db.prepare("SELECT r.typeID,r.requiredTypeID,r.quantity,r.damagePerJob,r.recycle,g.categoryID
           FROM static_cache_1800001 r LEFT JOIN static_cache_600004 t ON t.typeID=r.requiredTypeID
           LEFT JOIN static_cache_600002 g ON g.groupID=t.groupID WHERE r.activityID=?1 ORDER BY r.typeID,r.requiredTypeID")?;
        let mut rows = requirements.query([FACTORY_ACTIVITY])?;
        while let Some(r) = rows.next()? {
            let Some(bp) = result.recipes.get_mut(&r.get::<_, i64>(0)?) else {
                continue;
            };
            let ty = r.get(1)?;
            let quantity: i64 = r.get(2)?;
            let category = r.get::<_, Option<i64>>(5)?;
            if category.is_none() || quantity <= 0 {
                bp.station_allowed = false;
                continue;
            }
            if category == Some(16) {
                bp.skills.insert(ty, quantity);
            } else {
                let extra = Extra {
                    ty,
                    quantity,
                    damage: r.get(3)?,
                    recycle: r.get(4)?,
                };
                // Recyclable components contribute their own materials to
                // the product's reprocessing yield. Don't charge them twice.
                if extra.recycle
                    && let Some(contents) = materials.get(&ty)
                {
                    for (material, units) in contents {
                        if let Some(gross) = bp.materials.get_mut(material) {
                            *gross = gross.saturating_sub(units.saturating_mul(quantity));
                        }
                    }
                }
                if extra.damage != 1.0
                    && (extra.recycle
                        || !tools.contains(&extra.ty)
                        || !(extra.damage > 0. && extra.damage < 1.))
                {
                    bp.station_allowed = false;
                }
                bp.extras.push(extra);
            }
        }
        for bp in result.recipes.values_mut() {
            bp.materials.retain(|_, n| *n > 0);
            bp.station_allowed &= bp.seconds > 0
                && bp.portion > 0
                && (0..=100).contains(&bp.waste)
                && bp.materials.len() + bp.extras.len() <= 64
                && bp.skills.len() <= 32
                && (!bp.materials.is_empty() || !bp.extras.is_empty())
                && bp.skills.values().all(|level| (1..=5).contains(level));
        }
        if result.facilities.is_empty() || !result.recipes.contains_key(&1130) {
            return Err(invalid("missing manufacturing data"));
        }
        Ok(result)
    }
}

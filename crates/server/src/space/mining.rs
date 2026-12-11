//! Ore fields at the stock belt markers. Placement and reserve sizes are local
//! reconstruction choices. Ore types, volumes and market variants come from 360229.
use super::statics::{FixedSlim, GROUP_ASTEROID_BELT, OWNER_SYSTEM, SystemStatics};
use crate::static_catalog::InventoryTypeCatalog;
use anyhow::{Context, Result, ensure};
use crucysian_domain::ids;
use crucysian_simulation::destiny::{Ball, FLAG_MASSIVE};
use crucysian_storage::space::{CelestialRow, SystemStaticRows};
use std::collections::BTreeMap;

const ORES: [u32; 16] = [
    1230, 1228, 1224, 18, 1227, 20, 1226, 1231, 21, 1229, 1232, 19, 1225, 1223, 22, 11396,
];
const ICES: [u32; 12] = [
    16262, 16263, 16264, 16265, 16266, 16267, 16268, 16269, 17975, 17976, 17977, 17978,
];
const ICE_FIELD_TYPE: u32 = 17774;
const ROCKS_PER_BELT: usize = 24;
const DAY_TICKS: i64 = 864_000_000_000;
// Use the normal daily downtime hour as the local replenishment boundary.
const REPLENISH_UTC: i64 = 396_000_000_000;

pub(super) fn generation(now: i64) -> i64 {
    now.saturating_sub(REPLENISH_UTC).div_euclid(DAY_TICKS).max(0)
}

struct Ore {
    group: u32,
    volume: f64,
}

pub(super) struct OreCatalog(BTreeMap<u32, Ore>);

pub(super) struct Rock {
    pub ball: Ball,
    pub slim: FixedSlim,
    pub initial: u64,
    pub remaining: u64,
}

impl OreCatalog {
    pub(super) fn load(types: &InventoryTypeCatalog) -> Result<Self> {
        let mut ores = BTreeMap::new();
        for type_id in ORES.into_iter().chain(ICES) {
            let columns = types.columns(type_id.into())?;
            let class = types.classify(type_id.into())?;
            ensure!(
                i64::from(class.category_id) == crucysian_storage::item_moves::ASTEROID_CATEGORY
                    && columns.volume.is_finite() && columns.volume > 0.0,
                "invalid 360229 belt ore type {type_id}"
            );
            ores.insert(type_id, Ore { group: class.group_id, volume: columns.volume });
        }
        Ok(Self(ores))
    }

    pub(super) fn layout(
        &self,
        system: &SystemStatics,
        depletion: Vec<(u64, u64)>,
    ) -> Result<BTreeMap<i64, Rock>> {
        let depletion: BTreeMap<_, _> = depletion.into_iter().collect();
        let mut rocks = BTreeMap::new();
        for belt in system.rows.celestials.iter().filter(|belt| belt.group_id == GROUP_ASTEROID_BELT) {
            for slot in 0..ROCKS_PER_BELT {
                let placed = place(&system.rows, belt, slot)?;
                let ore = self.0.get(&placed.type_id).context("belt ore missing from catalog")?;
                let initial = (placed.reserve / ore.volume).floor().max(1.0) as u64;
                let radius = (140.0 + placed.reserve.cbrt() * 19.0) as f32;
                let id = placed.id;
                let remaining = initial.saturating_sub(depletion.get(&(id as u64)).copied().unwrap_or(0));
                let ball = Ball::rigid(id, radius, placed.position, FLAG_MASSIVE);
                let slim = FixedSlim {
                    item_id: id as u64,
                    type_id: placed.type_id,
                    group_id: ore.group,
                    owner_id: OWNER_SYSTEM,
                    corporation_id: None,
                    jumps: None,
                };
                rocks.insert(id, Rock { ball, slim, initial, remaining });
            }
        }
        Ok(rocks)
    }

    /// A belt rock's type and position by its scene ID, when it lies at a belt of
    /// `system`: the client primes a rock's location row (`cfg.evelocations`), as it
    /// never hints one from the slim item (00318:785).
    pub(super) fn locate(&self, system: &SystemStatics, ball: i64) -> Result<Option<(u32, [f64; 3])>> {
        let Some((belt, slot)) = ids::belt_asteroid_slot(ball) else { return Ok(None) };
        let Some(belt) = system.rows.celestials.iter()
            .find(|row| row.group_id == GROUP_ASTEROID_BELT && i64::try_from(row.id) == Ok(belt))
        else {
            return Ok(None);
        };
        if slot >= ROCKS_PER_BELT {
            return Ok(None);
        }
        let placed = place(&system.rows, belt, slot)?;
        ensure!(self.0.contains_key(&placed.type_id), "belt ore missing from catalog");
        Ok(Some((placed.type_id, placed.position)))
    }
}

/// Where one rock of a belt lies, what it is and how much it holds (m3): the one
/// deterministic placement both the system's layout and a location read use.
struct Placed {
    id: i64,
    type_id: u32,
    position: [f64; 3],
    reserve: f64,
}

fn place(rows: &SystemStaticRows, belt: &CelestialRow, slot: usize) -> Result<Placed> {
    let id = ids::belt_asteroid_id(i64::try_from(belt.id)?, slot)
        .with_context(|| format!("belt {} has no scene ID", belt.id))?;
    let seed = id as u64;
    let direction = uniform(belt.id) * std::f64::consts::TAU;
    let angle = direction + (uniform(seed) - 0.5) * 2.6;
    let distance = if slot < 5 {
        4_800.0 + slot as f64 * 1_300.0
    } else {
        13_000.0 + uniform(seed.rotate_left(13)) * 27_000.0
    };
    let position = [
        belt.position[0] + angle.cos() * distance,
        belt.position[1] + (uniform(seed.rotate_left(27)) - 0.5) * 2400.0,
        belt.position[2] + angle.sin() * distance,
    ];
    let ice_field = belt.type_id == ICE_FIELD_TYPE;
    let selection = uniform(seed.rotate_left(44));
    let type_id = if ice_field {
        let local_ice = ice_choices(rows.faction_id, rows.security);
        local_ice[(selection * local_ice.len() as f64) as usize]
    } else if slot == 0 {
        1230
    } else {
        let choices = ore_choices(rows.faction_id, rows.security);
        choices[(selection * choices.len() as f64) as usize]
    };
    let amount = uniform(seed.rotate_left(51));
    let reserve = if ice_field { 70_000.0 + amount * 130_000.0 } else { 950.0 + amount * 2_550.0 };
    Ok(Placed { id, type_id, position, reserve })
}

fn ice_choices(faction: Option<u64>, security: f64) -> Vec<u32> {
    let (ordinary, rich) = match faction {
        Some(500_001 | 500_010) => (16265, 17976),
        Some(500_002 | 500_011) => (16263, 17977),
        Some(500_004 | 500_009 | 500_020) => (16264, 17975),
        _ => (16262, 17978),
    };
    let mut pool = vec![ordinary; 6];
    if security < 0.05 {
        pool.extend([rich, 16266, 16267, 16268, 16269]);
    }
    pool
}

fn uniform(seed: u64) -> f64 {
    let mut v = seed.wrapping_add(0x9e3779b97f4a7c15);
    v = (v ^ (v >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    v = (v ^ (v >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((v ^ (v >> 31)) >> 11) as f64 / (1_u64 << 53) as f64
}

/// Regional mixtures and true-security bands for locally generated fields.
fn ore_choices(faction: Option<u64>, security: f64) -> Vec<u32> {
    let mut choices = vec![1230, 1230, 1228, 1228];
    if security < 0.95 {
        match faction {
            Some(500_003) => choices.extend([1224, 1224]),
            Some(500_001) => choices.extend([1224, 18]),
            _ => choices.extend([18, 18]),
        }
    }
    if security < 0.75 {
        choices.push(if faction == Some(500_003) { 20 } else { 1227 });
    }
    if security < 0.45 {
        choices.extend([1226, 1226, 1231]);
    }
    if security < 0.25 {
        choices.extend([1231, 21, 21]);
    }
    if security < 0.05 {
        choices.extend([1229, 1232, 19]);
    }
    if security < -0.35 {
        choices.extend([1225, 1223, 22]);
    }
    if security < -0.65 {
        choices.extend([22, 11396]);
    }
    choices
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::wire::tests::statics;

    #[test]
    fn a_located_rock_is_the_rock_the_layout_places() -> Result<()> {
        let ores = OreCatalog(ORES.into_iter().chain(ICES).map(|t| (t, Ore { group: 450, volume: 0.1 })).collect());
        let system = statics();
        let rocks = ores.layout(&system, Vec::new())?;
        assert_eq!(rocks.len(), ROCKS_PER_BELT);
        for (&id, rock) in &rocks {
            assert_eq!(ores.locate(&system, id)?, Some((rock.slim.type_id, rock.ball.position)));
        }
        // Past the belt's rocks, at a belt elsewhere, or not a rock at all: no row.
        assert_eq!(ores.locate(&system, ids::belt_asteroid_id(40_009_077, ROCKS_PER_BELT).unwrap())?, None);
        assert_eq!(ores.locate(&system, ids::belt_asteroid_id(40_008_607, 0).unwrap())?, None);
        assert_eq!(ores.locate(&system, 40_009_077)?, None);
        Ok(())
    }
}

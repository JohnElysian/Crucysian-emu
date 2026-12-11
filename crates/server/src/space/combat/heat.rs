//! Heat (overloading): what a ship and its modules bring to it, and what a seat keeps
//! of it. Each rack's heat follows the client's own gauge (00109, `GetHeatState`), so
//! the two never drift apart.
use super::activation::TICKS_PER_MS;
use crate::dogma_service::{CatalogBundle, HP_ATTRIBUTE, activation::overload_effect};
use crate::fitting::racks::slot_count_attribute;
use anyhow::Result;
use crucysian_domain::flags::Rack;
use crucysian_simulation::recharge::SimTime100ns;
use std::collections::{BTreeMap, BTreeSet};

/// The racks that take heat.
pub(crate) const RACKS: [Rack; 3] = [Rack::High, Rack::Medium, Rack::Low];
/// The ship's attributes of each, in that order.
const RACK_ATTRIBUTES: [RackAttributes; 3] = [
    RackAttributes { heat: 1175, absorption: 1182, capacity: 1178, dissipation: 1179, attenuation: 1259 },
    RackAttributes { heat: 1176, absorption: 1183, capacity: 1199, dissipation: 1196, attenuation: 1261 },
    RackAttributes { heat: 1177, absorption: 1184, capacity: 1200, dissipation: 1198, attenuation: 1262 },
];
struct RackAttributes {
    heat: u32,
    absorption: u32,
    capacity: u32,
    dissipation: u32,
    attenuation: u32,
}
const HEAT_GENERATION_MULTIPLIER: u32 = 1224;
/// A module's `heatAbsorbtionRateModifier`, `heatDamage` and `requiredThermoDynamicsSkill`.
const HEAT_ABSORPTION_RATE: u32 = 1180;
const HEAT_DAMAGE: u32 = 1211;
const REQUIRED_THERMODYNAMICS: u32 = 1212;
const THERMODYNAMICS_SKILL: u32 = 28_164;
/// A pilot's `moduleRepairRate` (points a minute) and
/// `shipBrokenModuleRepairCostMultiplier` (units of paste a point).
const MODULE_REPAIR_RATE: u32 = 1267;
const MODULE_REPAIR_COST: u32 = 1277;
/// A rack takes no heat in below this rate (the client's own limit).
const LEAST_ABSORPTION: f64 = 5e-8;
const TICKS_PER_SECOND: f64 = TICKS_PER_MS * 1_000.0;

/// A rack's heat attributes: its heat, and how fast it takes heat in.
pub(crate) fn gauge_attributes(rack: usize) -> (u32, u32) {
    (RACK_ATTRIBUTES[rack].heat, RACK_ATTRIBUTES[rack].absorption)
}

/// A ship's and its pilot's part in heat. All zero for a ship with no pilot.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct HeatProfile {
    pub generation: f64,
    pub racks: [RackHeat; 3],
    pub thermodynamics: u8,
    pub repair_rate: f64,
    pub repair_cost: f64,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct RackHeat {
    pub capacity: f64,
    pub dissipation: f64,
    pub attenuation: f64,
    pub slots: f64,
}
impl HeatProfile {
    pub(crate) fn read(
        ship: impl Fn(u32) -> Result<f64>,
        pilot: impl Fn(u32) -> Result<f64>,
        skills: &crucysian_storage::skills::SkillSnapshot,
    ) -> Result<Self> {
        let mut racks = [RackHeat::default(); 3];
        for ((rack, kind), attributes) in racks.iter_mut().zip(RACKS).zip(&RACK_ATTRIBUTES) {
            *rack = RackHeat {
                capacity: ship(attributes.capacity)?,
                dissipation: ship(attributes.dissipation)?,
                attenuation: ship(attributes.attenuation)?,
                slots: ship(slot_count_attribute(kind))?,
            };
        }
        Ok(Self {
            generation: ship(HEAT_GENERATION_MULTIPLIER)?,
            racks,
            thermodynamics: skills.skills.iter().find(|s| s.type_id == THERMODYNAMICS_SKILL).map_or(0, |s| s.level),
            repair_rate: pilot(MODULE_REPAIR_RATE)?,
            repair_cost: pilot(MODULE_REPAIR_COST)?,
        })
    }
    fn slots(&self) -> f64 {
        self.racks.iter().map(|rack| rack.slots).sum()
    }
    /// The chance that one overloaded cycle damages a module `distance` slots away in a
    /// rack this hot, with `fitted` modules online. (A reconstruction from the ship's
    /// `heatAttenuation`; the client does not show the rule.)
    pub(crate) fn damage_chance(&self, rack: usize, heat: f64, distance: u32, fitted: usize) -> f64 {
        let facts = &self.racks[rack];
        let slots = self.slots();
        if facts.capacity <= 0.0 || slots <= 0.0 {
            return 0.0;
        }
        (heat / facts.capacity) * facts.attenuation.powi(distance as i32) * (fitted as f64 / slots).min(1.0)
    }
}

/// A module's part in heat: how much it takes before it burns out, and what
/// overloading it does.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ModuleHeat {
    pub hp: f64,
    /// Its damage as storage has it.
    pub damage: f64,
    pub overload: Option<Overload>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Overload {
    pub effect: u32,
    pub absorption: f64,
    pub damage: f64,
    pub thermodynamics: u8,
}
impl ModuleHeat {
    pub(crate) fn read(catalogs: &CatalogBundle, type_id: u32, damage: f64, module: impl Fn(u32) -> Result<f64>) -> Result<Self> {
        let overload = match overload_effect(catalogs, type_id)? {
            None => None,
            Some(effect) => Some(Overload {
                effect,
                absorption: module(HEAT_ABSORPTION_RATE)?,
                damage: module(HEAT_DAMAGE)?,
                thermodynamics: module(REQUIRED_THERMODYNAMICS)? as u8,
            }),
        };
        Ok(Self { hp: module(HP_ATTRIBUTE)?, damage, overload })
    }
}

/// A rack's heat at one moment, and how fast it took heat in from then on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Gauge {
    pub heat: f64,
    pub at: SimTime100ns,
    pub absorption: f64,
}
impl Default for Gauge {
    fn default() -> Self {
        Self { heat: 0.0, at: SimTime100ns(0), absorption: 0.0 }
    }
}
impl Gauge {
    pub(crate) fn heat(&self, now: SimTime100ns, rack: &RackHeat, generation: f64) -> f64 {
        let seconds = now.0.saturating_sub(self.at.0).max(0) as f64 / TICKS_PER_SECOND;
        if self.absorption < LEAST_ABSORPTION {
            return self.heat * (-seconds * rack.dissipation).exp();
        }
        let left = (-seconds * self.absorption * generation).exp();
        rack.capacity * (1.0 - left) + self.heat * left
    }
}

/// A module being mended with repair paste.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Repair {
    pub seq: u64,
    pub started: SimTime100ns,
    pub units: u64,
    /// Its paste is being used now.
    pub finishing: bool,
}
/// What a seat keeps of heat.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Heat {
    pub gauges: [Gauge; 3],
    pub overloaded: BTreeSet<u64>,
    /// Overloads to start or stop as a running module's cycle ends.
    pub pending: BTreeMap<u64, bool>,
    pub repairs: BTreeMap<u64, Repair>,
    /// The banks whose running cycle takes its length from the next profile.
    pub retimed: BTreeSet<u64>,
}
impl Heat {
    /// What follows a ship into another system.
    pub(crate) fn carried(&self) -> Self {
        Self { gauges: self.gauges, overloaded: self.overloaded.clone(), ..Self::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rack_heats_towards_its_capacity_and_cools_again() {
        let rack = RackHeat { capacity: 100.0, dissipation: 0.01, attenuation: 0.5, slots: 4.0 };
        let at = |seconds: f64| SimTime100ns((seconds * TICKS_PER_SECOND) as i64);
        let hot = Gauge { heat: 0.0, at: at(0.0), absorption: 0.02 };
        assert!((hot.heat(at(50.0), &rack, 1.0) - 100.0 * (1.0 - (-1.0_f64).exp())).abs() < 1e-9);
        // A hull that makes half the heat takes twice as long.
        assert!((hot.heat(at(100.0), &rack, 0.5) - hot.heat(at(50.0), &rack, 1.0)).abs() < 1e-9);
        let cooling = Gauge { heat: 60.0, at: at(0.0), absorption: 0.0 };
        assert!((cooling.heat(at(100.0), &rack, 1.0) - 60.0 * (-1.0_f64).exp()).abs() < 1e-9);
    }

    #[test]
    fn damage_is_likelier_in_a_hot_full_rack_and_near_the_module() {
        let racks = [RackHeat { capacity: 100.0, dissipation: 0.01, attenuation: 0.5, slots: 4.0 }; 3];
        let heat = HeatProfile { generation: 1.0, racks, ..HeatProfile::default() };
        assert_eq!(heat.damage_chance(0, 50.0, 0, 12), 0.5);
        assert_eq!(heat.damage_chance(0, 50.0, 1, 12), 0.25);
        assert_eq!(heat.damage_chance(0, 50.0, 0, 6), 0.25);
        assert_eq!(heat.damage_chance(0, 0.0, 0, 12), 0.0);
        assert_eq!(HeatProfile::default().damage_chance(0, 50.0, 0, 12), 0.0);
    }
}

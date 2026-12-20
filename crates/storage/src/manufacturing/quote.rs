//! Production plans are recomputed at confirmation from the current blueprint,
//! trained levels, station and real hangar. No client-supplied bill is trusted.
use super::{Catalog, Extra, INSTALL_MINOR, MAX_SECONDS, Recipe};
use crate::{Error, Result};
use std::collections::BTreeMap;
pub type Counts = BTreeMap<i64, i64>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Blueprint {
    pub item: i64,
    pub ty: i64,
    pub station: i64,
    pub quantity: i64,
    pub singleton: i64,
    pub material_level: i64,
    pub productivity_level: i64,
    pub remaining: i64,
}
impl Blueprint {
    pub fn original(ty: i64) -> Self {
        Self {
            item: 0,
            ty,
            station: 0,
            quantity: 1,
            singleton: 0,
            material_level: 0,
            productivity_level: 0,
            remaining: -1,
        }
    }
    pub fn waste(&self, bp: &Recipe) -> f64 {
        let base = bp.waste as f64 / 100.;
        if self.material_level >= 0 {
            base / (1. + self.material_level as f64)
        } else {
            base * (1. - self.material_level as f64)
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Levels(pub Counts);
impl Levels {
    pub fn get(&self, ty: i64) -> i64 {
        self.0.get(&ty).copied().unwrap_or(0).clamp(0, 5)
    }
    pub fn slots(&self) -> i64 {
        1 + self.get(3387) + self.get(24625)
    }
    pub fn labs(&self) -> i64 {
        1 + self.get(3406) + self.get(24624)
    }
    pub fn time(&self) -> f64 {
        (100 - 4 * self.get(3380)) as f64 / 100.
    }
    pub fn materials(&self) -> f64 {
        (125 - 5 * self.get(3388)) as f64 / 100.
    }
}

#[derive(Debug, Clone)]
pub struct ToolReturn {
    pub ty: i64,
    pub quantity: i64,
    /// Tenths of a hit point on a 100 HP tool. No floating point wear is
    /// accumulated over a long run, including for 0.4% per job.
    pub damage_tenths: i64,
}
pub(super) const MAX_RETURNED_TOOLS: i64 = 40;

#[derive(Debug, Clone)]
pub struct Quote {
    pub item: i64,
    pub product: i64,
    pub units: i64,
    pub seconds: i64,
    pub starts: i64,
    pub cost_minor: i64,
    pub time_multiplier: f64,
    pub material_multiplier: f64,
    pub raw: Counts,
    pub waste: Counts,
    pub extras: Vec<Extra>,
    pub skills: Counts,
    pub missing: Counts,
    pub consume: Counts,
    pub returns: Vec<ToolReturn>,
}
fn checked(quantity: i64, runs: i64) -> Result<i64> {
    quantity
        .checked_mul(runs)
        .filter(|q| (1..=i32::MAX as i64).contains(q))
        .ok_or(Error::Invalid(
            "That production quantity is outside the supported range.",
        ))
}
fn add(map: &mut Counts, ty: i64, qty: i64) -> Result<()> {
    let n = map.entry(ty).or_default();
    *n = n
        .checked_add(qty)
        .filter(|&n| n <= i32::MAX as i64)
        .ok_or(Error::Invalid("The material total is too large."))?;
    Ok(())
}
impl Catalog {
    pub fn plan(
        &self,
        bp: Blueprint,
        runs: i64,
        skills: &Levels,
        stock: &Counts,
        starts: i64,
    ) -> Result<Quote> {
        let r = self
            .recipes
            .get(&bp.ty)
            .filter(|b| b.station_allowed)
            .ok_or(Error::Invalid(
                "This blueprint cannot be built on a station manufacturing line.",
            ))?;
        if runs < 1
            || !(0..=2).contains(&bp.singleton)
            || (bp.singleton == 2 && bp.remaining < runs)
            || (bp.singleton != 2 && bp.remaining != -1)
        {
            return Err(Error::Invalid(
                "There are not enough licensed runs on this blueprint.",
            ));
        }
        let units = checked(r.portion, runs)?;
        let time_saving = if bp.productivity_level >= 0 {
            1. - 1. / (1. + bp.productivity_level as f64)
        } else {
            bp.productivity_level as f64 - 1.
        };
        // Show Info truncates the batch time, then applies the character
        // multiplier and truncates again. Keep every run consistent with it.
        let base = (r.seconds as f64 - r.productivity_modifier as f64 * time_saving).trunc();
        let seconds = ((base * skills.time()) as i64).saturating_mul(runs);
        if !(1..=MAX_SECONDS).contains(&seconds) {
            return Err(Error::Invalid(
                "Choose a production run between one second and 30 days.",
            ));
        }
        // Prorate the station's published hourly tariff to the second. Round
        // once to the next whole cent for the whole reservation.
        let usage = (self.hourly_minor * seconds + 3599) / 3600;
        let mut q = Quote {
            item: bp.item,
            product: r.product,
            units,
            seconds,
            starts,
            cost_minor: INSTALL_MINOR + usage,
            time_multiplier: skills.time(),
            material_multiplier: skills.materials(),
            raw: Counts::new(),
            waste: Counts::new(),
            extras: Vec::new(),
            skills: r.skills.clone(),
            missing: Counts::new(),
            consume: Counts::new(),
            returns: Vec::new(),
        };
        for (&ty, &required) in &r.skills {
            let short = required - skills.get(ty);
            if short > 0 {
                q.missing.insert(ty, short);
            }
        }
        for (&ty, &qty) in &r.materials {
            let raw = checked(qty, runs)?;
            // Build 360229 Show Info rounds one run with both waste
            // contributions included. Compute once before scaling the job.
            let per_run =
                (qty as f64 * (bp.waste(r) + skills.materials() - 1.) + 1e-9).round() as i64;
            let wasted = if per_run > 0 {
                checked(per_run, runs)?
            } else {
                0
            };
            q.raw.insert(ty, raw);
            if wasted > 0 {
                q.waste.insert(ty, wasted);
            }
            add(&mut q.consume, ty, raw + wasted)?;
        }
        let mut total_tools = 0;
        for extra in &r.extras {
            let qty = if extra.damage == 1.0 {
                checked(extra.quantity, runs)?
            } else {
                // The public recipe specifies the number of tools working
                // in parallel and the damage per run. Station policy carries
                // wear between runs in one order and replaces worn-out tools.
                let scaled = extra.damage * 1000.;
                let step = scaled.round() as i64;
                if extra.recycle
                    || !(1..1000).contains(&step)
                    || (scaled - step as f64).abs() > 0.0001
                {
                    return Err(Error::Invalid("Unrecognized industrial tool wear."));
                }
                let wear = step
                    .checked_mul(runs)
                    .ok_or(Error::Invalid("Tool wear exceeds production limits."))?;
                let qty = checked(extra.quantity, (wear + 999) / 1000)?;
                if wear % 1000 != 0 {
                    total_tools += extra.quantity;
                    if total_tools > MAX_RETURNED_TOOLS {
                        return Err(Error::Invalid(
                            "Too many tools for a single production line.",
                        ));
                    }
                    q.returns.push(ToolReturn {
                        ty: extra.ty,
                        quantity: extra.quantity,
                        damage_tenths: wear % 1000,
                    });
                }
                qty
            };
            add(&mut q.consume, extra.ty, qty)?;
            // The client looks up shortages by type. Combine overlapping
            // extras only after applying waste to the original raw bill.
            if extra.damage == 1.0 && q.raw.contains_key(&extra.ty) {
                add(&mut q.raw, extra.ty, qty)?;
                continue;
            }
            q.extras.push(Extra {
                quantity: qty,
                ..extra.clone()
            });
        }
        if q.consume.is_empty() {
            return Err(Error::Invalid(
                "No verified material bill for this blueprint.",
            ));
        }
        for (&ty, &qty) in &q.consume {
            let have = stock.get(&ty).copied().unwrap_or(0).max(0);
            if have < qty {
                q.missing.insert(ty, qty - have);
            }
        }
        Ok(q)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn iron() -> Catalog {
        let recipe = Recipe {
            blueprint: 1130,
            product: 215,
            portion: 100,
            seconds: 300,
            tech: 1,
            productivity_modifier: 60,
            waste: 10,
            max_copy_runs: 1500,
            station_allowed: true,
            materials: Counts::from([(34, 24), (35, 19)]),
            skills: Counts::from([(3380, 1)]),
            ..Default::default()
        };
        Catalog {
            hourly_minor: 33_300,
            recipes: HashMap::from([(1130, recipe)]),
            ..Default::default()
        }
    }
    use std::collections::HashMap;
    #[test]
    fn target_ammunition_quote_is_per_run_and_has_real_shortfalls() -> Result<()> {
        let c = iron();
        let bp = Blueprint::original(1130);
        let novice = Levels::default();
        let q = c.plan(bp, 1, &novice, &Counts::new(), 1)?;
        assert_eq!(q.missing, Counts::from([(34, 32), (35, 26), (3380, 1)]));
        let trained = Levels(Counts::from([(3380, 1)]));
        let q = c.plan(bp, 2, &trained, &Counts::from([(34, 69), (35, 47)]), 1)?;
        assert_eq!(q.raw, Counts::from([(34, 48), (35, 38)]));
        assert_eq!(q.waste, Counts::from([(34, 16), (35, 14)]));
        assert_eq!(q.consume, Counts::from([(34, 64), (35, 52)]));
        assert_eq!(q.missing, Counts::from([(35, 5)]));
        assert_eq!((q.seconds, q.units, q.cost_minor), (576, 200, 105_328));
        Ok(())
    }
    #[test]
    fn licensing_time_and_quantities_are_checked_before_reservation() -> Result<()> {
        let c = iron();
        let mut bp = Blueprint::original(1130);
        let skills = Levels(Counts::from([(3380, 5), (3388, 5), (3387, 1)]));
        assert_eq!(skills.slots(), 2);
        let plan = |b, r| c.plan(b, r, &skills, &Counts::new(), 1);
        for n in [i64::MIN, -1, 0, i64::MAX, 10_801] {
            assert!(plan(bp, n).is_err());
        }
        let q = plan(bp, 1)?;
        assert_eq!(q.consume, Counts::from([(34, 26), (35, 21)]));
        assert_eq!(q.seconds, 240);
        bp.singleton = 2;
        assert!(plan(bp, 1).is_err());
        bp.remaining = 1;
        assert!(plan(bp, 1).is_ok() && plan(bp, 2).is_err());
        Ok(())
    }
}

//! A support cycle has no target. The same dogma service, capacitor costs,
//! cycle times and activation refusals apply as for a human pilot.
use super::*;

#[derive(Default)]
pub(super) struct Defence {
    boost_after: u64,
    thrust_after: u64,
    orbit: i64,
    #[cfg(feature = "day-test")]
    pub(super) boosts: u64,
    #[cfg(feature = "day-test")]
    pub(super) burns: u64,
    #[cfg(feature = "day-test")]
    pub(super) orbits: u64,
}

fn affordable(module: Module, (charge, capacity): (f64, f64), reserve: f64) -> bool {
    module.support()
        && module.discharge > 0.
        && module.period > 0.
        && capacity > 0.
        && charge - module.discharge >= capacity * reserve
}

// Close the gap with one afterburner cycle at a time. Give the shield
// booster first call on the capacitor, leaving charge for guns and escape.
fn cycle(
    equipment: &[Module],
    active: &HashSet<i64>,
    shield: f64,
    capacitor: (f64, f64),
    closing: bool,
    defence: &Defence,
    at: u64,
) -> Option<Module> {
    let available = |effect, reserve| {
        equipment.iter().copied().find(|m| {
            m.effect == Some(effect)
                && !active.contains(&m.id)
                && affordable(*m, capacitor, reserve)
        })
    };
    if shield < 0.82
        && at >= defence.boost_after
        && let Some(m) = available("shieldBoosting", 0.23)
    {
        return Some(m);
    }
    if closing && at >= defence.thrust_after {
        return available("speedBoostMassAddition", 0.5);
    }
    None
}

// Orbit only if the primary can track at cruising speed, and within
// useful range of the shortest working weapon. Remain on approach when
// high angular velocity would cost most of a volley.
fn radius(gun: Module, guns: &[Module], speed: f64) -> Option<f64> {
    if !(speed.is_finite() && speed > 0. && gun.tracking > 0.) {
        return None;
    }
    let shortest = guns
        .iter()
        .filter(|m| planning::ready_gun(m))
        .map(|m| m.range + m.falloff * 0.38)
        .reduce(f64::min)?;
    let distance = (gun.range * 0.88).clamp(1200., 18000.).min(shortest);
    (distance >= 800. && speed / distance <= gun.tracking * 0.78).then_some(distance)
}

impl Pilot<'_> {
    pub(super) async fn support_cycle(&mut self, closing: bool) -> Result<()> {
        let at = now();
        if !self.on_mission_grid()
            || self.record.interrupted()
            || self.c.sight.me().is_none_or(|me| me.warping)
            || self.c.session.ship != self.fit.id
        {
            return Ok(());
        }
        let Some(cap) = self.c.sight.capacitor(self.fit.id) else {
            return Ok(());
        };
        let defence = &mut self.memory.work.missions.flight.defence;
        let Some(m) = cycle(
            &self.fit.equipment,
            &self.c.sight.active,
            self.c.sight.damage.map_or(1., |hp| hp[0]),
            cap,
            closing,
            defence,
            at,
        ) else {
            return Ok(());
        };
        let Some(effect) = m.effect else {
            return Ok(());
        };
        let shield = effect == "shieldBoosting";
        let next = if shield {
            &mut defence.boost_after
        } else {
            &mut defence.thrust_after
        };
        *next = at + (m.period / 1000.).ceil().clamp(1., 120.) as u64;
        match self
            .c
            .bound("dogmaIM", "Activate", vec![I(m.id), tag(effect), Nil, I(0)])
            .await
        {
            Ok(_) =>
            {
                #[cfg(feature = "day-test")]
                if shield {
                    defence.boosts += 1
                } else {
                    defence.burns += 1
                }
            }
            Err(e) if e.downcast_ref::<Refused>().is_some() => *next = (*next).max(at + 15),
            Err(e) => return Err(e),
        }
        Ok(())
    }
    pub(super) async fn orbit_guard(&mut self, gun: Module, target: i64) -> Result<()> {
        if self.memory.work.missions.flight.defence.orbit == target
            || self.record.interrupted()
            || !self.on_mission_grid()
            || !self.c.sight.active.contains(&gun.id)
            || !self.c.sight.targets.contains(&target)
        {
            return Ok(());
        }
        let Some(me) = self.c.sight.me().filter(|me| !me.warping) else {
            return Ok(());
        };
        let Some(distance) = radius(gun, &self.fit.guns, me.max_speed) else {
            return Ok(());
        };
        if self
            .range(target)
            .is_none_or(|range| range > distance * 1.15)
        {
            return Ok(());
        }
        let defence = &mut self.memory.work.missions.flight.defence;
        defence.orbit = target;
        match self
            .c
            .bound("beyonce", "CmdOrbit", vec![I(target), F(distance)])
            .await
        {
            Ok(_) => {
                #[cfg(feature = "day-test")]
                {
                    defence.orbits += 1
                }
            }
            Err(e) if e.downcast_ref::<Refused>().is_some() => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orbit_stays_inside_the_shorter_guns_reach_and_respects_tracking() {
        let gun = Module {
            ty: 561,
            range: 6000.,
            falloff: 3000.,
            tracking: 0.1365,
            online: true,
            loaded: 50,
            effect: Some("projectileFired"),
            ..Default::default()
        };
        let short = Module {
            range: 3300.,
            ..gun
        };
        assert_eq!(radius(gun, &[gun], 405.), Some(5280.));
        assert_eq!(radius(gun, &[gun, short], 400.), Some(4440.));
        assert!(radius(gun, &[gun, short], 890.).is_none());
        assert!(radius(gun, &[gun], f64::NAN).is_none());
        assert!(radius(gun, &[], 400.).is_none());
    }

    #[test]
    fn shield_first_and_leave_capacitor_for_escape() {
        let booster = Module {
            id: 4,
            ty: 399,
            online: true,
            effect: Some("shieldBoosting"),
            period: 2000.,
            discharge: 20.,
            ..Default::default()
        };
        let prop = Module {
            id: 5,
            ty: 439,
            effect: Some("speedBoostMassAddition"),
            ..booster
        };
        let choose = |hp, cap, closing, active: &[i64], defence: &Defence| {
            cycle(
                &[prop, booster],
                &active.iter().copied().collect(),
                hp,
                (cap, 100.),
                closing,
                defence,
                40,
            )
            .map(|m| m.id)
        };
        let ok = &Defence::default();
        assert_eq!(choose(0.65, 90., true, &[], ok), Some(4));
        assert_eq!(choose(0.95, 90., true, &[], ok), Some(5));
        assert_eq!(choose(0.95, 90., false, &[], ok), None);
        assert_eq!(choose(0.2, 42., true, &[], ok), None);
        assert_eq!(choose(0.2, 45., true, &[], ok), Some(4));
        assert_eq!(choose(0.2, 65., true, &[4], ok), None);
        assert_eq!(
            choose(
                0.5,
                100.,
                false,
                &[],
                &Defence {
                    boost_after: 41,
                    ..Default::default()
                }
            ),
            None
        );
        assert!(!affordable(
            Module {
                online: false,
                ..booster
            },
            (100., 100.),
            0.23
        ));
        assert!(!affordable(
            Module {
                discharge: 0.,
                ..booster
            },
            (100., 100.),
            0.23
        ));
    }
}

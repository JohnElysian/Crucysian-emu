//! Plan additional equipment from known slots, trained skills and the
//! current dogma fit. Purchases use the ordinary order book and fitting
//! is complete only after the server reports the exact module online.
use super::*;
use crucysian_domain::flags::{Rack, rack_of};

fn occupied(fit: &Fit, which: Rack) -> usize {
    fit.equipment
        .iter()
        .filter(|m| u32::try_from(m.flag).ok().and_then(rack_of) == Some(which))
        .count()
}
pub(super) fn free_gun_slot(fit: &Fit, chart: &Catalog) -> bool {
    chart.types.get(&fit.ty).is_some_and(|ship| {
        let miners = usize::from(fit.miner.is_some());
        occupied(fit, Rack::High) < ship.high_slots && fit.guns.len() + miners < ship.turrets
    })
}

// A working miner stays aboard until the pilot actually has the second
// weapon and its ammunition. Never evict a paid tool or the last turret.
pub(super) fn replaceable_miner(
    career: Career,
    s: &Settings,
    f: &Fit,
    chart: &Catalog,
) -> Option<Module> {
    let hull = chart.types.get(&f.ty)?;
    f.miner.filter(|m| {
        career == Career::Hunter
            && s.security_missions
            && m.ty == 3651
            && hull.turrets > f.guns.len()
            && !free_gun_slot(f, chart)
            && f.guns
                .iter()
                .any(|g| g.online && g.loaded > 0 && ammo(g.ty).is_some())
    })
}

pub(super) fn extend(list: &mut Vec<i64>, career: Career, s: &Settings, f: &Fit, chart: &Catalog) {
    let Some(hull) = chart.types.get(&f.ty) else {
        return;
    };
    if !matches!(hull.group, 25 | 26 | 27 | 28 | 237 | 419 | 420) {
        return;
    }
    if career == Career::Hauler
        && s.distribution_missions
        && hull.group != 237
        && f.capacity <= 8000.
        && occupied(f, Rack::Low) < hull.low_slots
    {
        // An ordinary hull can take more than one expander. Reconsider
        // the actual free slots and dogma hold after each installation.
        if f.meets(1317, chart) {
            list.push(1317);
        }
        if !f.equipment.iter().any(|m| matches!(m.ty, 1315 | 1317)) {
            list.push(BASIC_EXPANDER);
        }
    }
    if career != Career::Hunter || !s.security_missions || hull.group == 28 {
        return;
    }
    if hull.group != 237
        && occupied(f, Rack::Low) < hull.low_slots
        && !f.equipment.iter().any(|m| m.ty == BASIC_PLATING)
    {
        list.push(BASIC_PLATING);
    }
    let size = match hull.group {
        27 => 2,
        26 | 419 => 1,
        _ => 0,
    };
    if occupied(f, Rack::Medium) < hull.med_slots {
        // These are alternatives until one is actually installed. Recheck
        // available slots after every fitting. Do not displace a working
        // tank or try to fit two propulsion modules.
        let booster = [399, 10836, 10838][size];
        let burner = [439, 12056, 12066][size];
        let has = |group| {
            f.equipment
                .iter()
                .any(|m| chart.types.get(&m.ty).is_some_and(|k| k.group == group))
        };
        let supported = |ty| chart.types.get(&ty).is_some_and(|k| k.support.is_some());
        if !has(40) && supported(booster) {
            list.push(booster);
        }
        if !has(38) {
            list.push([377, 3829, 3839][size]);
        }
        if !has(46) && supported(burner) && hull.group != 237 {
            list.push(burner);
        }
    }
    if f.turret
        .is_none_or(|m| matches!(m.ty, 3634 | 3636 | 3638 | 3640))
        || (!free_gun_slot(f, chart) && replaceable_miner(career, s, f, chart).is_none())
    {
        return;
    }
    let types = match small_turret(f) {
        484 => [484, 489, 494],
        450 => [450, 456, 460],
        _ => [561, 567, 572],
    };
    // Reserve slots for heavier weapons on a large hull. Do not fill
    // them with small guns just because they happen to be cheaper.
    let gun = types[size];
    if size == 0 && hull.group == 25 && !list.contains(&gun) {
        let ranged = match gun {
            484 => 487,
            450 => 452,
            _ => 565,
        };
        if !f.guns.iter().any(|m| m.ty == ranged) {
            list.push(ranged);
        }
    }
    if !list.contains(&gun) {
        list.push(gun)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Kind;
    #[test]
    fn trained_support_modules_are_options_only_where_a_slot_is_free() {
        let mut chart = Catalog::default();
        chart.types.insert(
            608,
            Kind {
                group: 25,
                med_slots: 2,
                ..Default::default()
            },
        );
        chart.types.insert(
            399,
            Kind {
                group: 40,
                support: Some("shieldBoosting"),
                ..Default::default()
            },
        );
        chart.types.insert(
            439,
            Kind {
                group: 46,
                support: Some("speedBoostMassAddition"),
                ..Default::default()
            },
        );
        chart.types.insert(
            377,
            Kind {
                group: 38,
                ..Default::default()
            },
        );
        let mut fit = Fit {
            ty: 608,
            ..Default::default()
        };
        let want = |f: &Fit| {
            let mut types = vec![];
            extend(&mut types, Career::Hunter, &Settings::default(), f, &chart);
            types
        };
        assert_eq!(want(&fit), [399, 377, 439]);
        fit.equipment.push(Module {
            ty: 399,
            flag: 19,
            ..Default::default()
        });
        assert_eq!(want(&fit), [377, 439]);
        fit.equipment.push(Module {
            ty: 439,
            flag: 20,
            ..Default::default()
        });
        assert!(want(&fit).is_empty());
    }

    #[test]
    fn hunter_only_trades_a_civilian_miner_for_a_second_weapon_on_a_two_turret_ship() {
        let mut chart = Catalog::default();
        chart.types.insert(
            588,
            Kind {
                group: 237,
                turrets: 2,
                high_slots: 2,
                med_slots: 1,
                low_slots: 1,
                ..Default::default()
            },
        );
        let gun = Module {
            flag: 27,
            ty: 484,
            online: true,
            loaded: 100,
            ..Default::default()
        };
        let miner = Module {
            flag: 28,
            ty: 3651,
            online: true,
            ..Default::default()
        };
        let mut fit = Fit {
            ty: 588,
            turret: Some(gun),
            miner: Some(miner),
            guns: vec![gun],
            equipment: vec![gun, miner],
            ..Default::default()
        };
        fit.skills.insert(3302, 3);
        let s = Settings::default();
        let mut list = vec![];
        extend(&mut list, Career::Hunter, &s, &fit, &chart);
        assert_eq!(list, [377, 484]);
        assert!(replaceable_miner(Career::Miner, &s, &fit, &chart).is_none());
        assert!(replaceable_miner(Career::Hunter, &s, &fit, &chart).is_some());
        fit.miner.as_mut().unwrap().ty = 483;
        assert!(replaceable_miner(Career::Hunter, &s, &fit, &chart).is_none());
        fit.miner = Some(miner);
        chart.types.get_mut(&588).unwrap().turrets = 1;
        assert!(replaceable_miner(Career::Hunter, &s, &fit, &chart).is_none());
    }
    #[test]
    fn occupied_slots_and_offline_guns_are_never_treated_as_empty() {
        let mut chart = Catalog::default();
        chart.types.insert(
            8,
            Kind {
                group: 26,
                turrets: 4,
                high_slots: 4,
                med_slots: 1,
                low_slots: 1,
                ..Default::default()
            },
        );
        let gun = Module {
            flag: 27,
            ty: 561,
            online: true,
            ..Default::default()
        };
        let mut fit = Fit {
            ty: 8,
            turret: Some(gun),
            guns: vec![gun],
            equipment: vec![gun],
            ..Default::default()
        };
        let mut want = vec![];
        extend(
            &mut want,
            Career::Hunter,
            &Settings::default(),
            &fit,
            &chart,
        );
        assert_eq!(want, vec![1302, 3829, 567]);
        for flag in 28..=30 {
            let offline = Module {
                flag,
                online: false,
                ..gun
            };
            fit.guns.push(offline);
            fit.equipment.push(offline);
        }
        assert!(!free_gun_slot(&fit, &chart));
        want.clear();
        extend(
            &mut want,
            Career::Hunter,
            &Settings {
                security_missions: false,
                ..Settings::default()
            },
            &fit,
            &chart,
        );
        assert!(want.is_empty());
    }
}

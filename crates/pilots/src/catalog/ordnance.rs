//! Damage estimates from the published ammunition and entity launcher.
//! One read when the shared chart is built. Nothing on a pilot's route
//! depends on reading a live entity or another character's fittings.
use super::{Connection, HashMap, Kind, Result};

#[derive(Debug, Clone, Copy)]
pub(crate) struct Launcher {
    pub volley: f64,
    pub period_ms: f64,
}

impl Launcher {
    pub(crate) fn pressure(self) -> Option<f64> {
        (self.volley.is_finite()
            && self.volley > 0.
            && self.period_ms.is_finite()
            && self.period_ms > 0.)
            .then(|| 1000. * self.volley / self.period_ms)
    }
}

pub(super) fn load(db: &Connection, types: &mut HashMap<i64, Kind>) -> Result<()> {
    // 569 is the launcher effect. Also having a turret does not remove
    // it. Resolve its own cycle (506), charge (507) and multiplier (212).
    let mut query = db.prepare(
        "SELECT e.typeID, cast(m.value AS INTEGER), p.value, coalesce(f.value,1)
         FROM static_cache_800007 e
         LEFT JOIN static_cache_800006 m ON m.typeID=e.typeID AND m.attributeID=507
         LEFT JOIN static_cache_800006 p ON p.typeID=e.typeID AND p.attributeID=506
         LEFT JOIN static_cache_800006 f ON f.typeID=e.typeID AND f.attributeID=212
         WHERE e.effectID=569",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let ship: i64 = row.get(0)?;
        if !types.get(&ship).is_some_and(|k| k.rat) {
            continue;
        }
        // Missing missile data must never be mistaken for a harmless ship.
        let charge = row.get::<_, Option<i64>>(1)?.and_then(|id| types.get(&id));
        let multiplier: f64 = row.get(3)?;
        let launcher = Launcher {
            volley: charge.map_or(0., |k| k.damage) * multiplier,
            period_ms: row.get::<_, Option<f64>>(2)?.unwrap_or_default(),
        };
        if let Some(kind) = types.get_mut(&ship) {
            kind.launcher = Some(launcher);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mixed_weapon_uses_its_own_missile_cycle_and_an_unknown_charge_is_not_safe() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE static_cache_800007(typeID,effectID);
             CREATE TABLE static_cache_800006(typeID,attributeID,value);
             INSERT INTO static_cache_800007 VALUES(1,10),(1,569),(2,569),(3,10);
             INSERT INTO static_cache_800006 VALUES
                (1,507,40),(1,506,12000),(1,212,1.5),(2,507,41),(2,506,5000),(3,507,40);",
        )?;
        let ship = || Kind {
            rat: true,
            damage: 5.,
            weapon_cycle_ms: 2500.,
            ..Kind::default()
        };
        let mut types = HashMap::from([
            (1, ship()),
            (2, ship()),
            (3, ship()),
            (
                40,
                Kind {
                    damage: 32.,
                    ..Kind::default()
                },
            ),
        ]);
        load(&db, &mut types)?;
        assert_eq!(types[&1].damage, 5.);
        assert_eq!(types[&1].launcher.unwrap().pressure(), Some(4.));
        assert_eq!(types[&2].launcher.unwrap().pressure(), None);
        assert!(types[&3].launcher.is_none());
        Ok(())
    }
}

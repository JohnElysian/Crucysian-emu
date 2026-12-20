//! Ordinary Distribution agents. The source supplies item, quantity, title
//! and restrictions. Build 360229 supplies the cargo volume, station types and
//! gate graph. Levels, destination selection and quotes are reconstructed.
use super::catalog::mix;
use anyhow::{Context, Result, ensure};
use crucysian_storage::{
    Storage,
    missions::{Agent, Delivery, Mission, Terms},
};
use rusqlite::types::Value;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const REVISION: u32 = 1;

#[derive(Deserialize, Clone, Copy, Debug)]
pub(super) struct Record {
    id: u32,
    name: u32,
    item: u32,
    quantity: u32,
    singleton: bool,
    faction: Option<u32>,
    corporation: Option<u32>,
}

#[derive(Debug)]
pub(super) struct Shipment {
    record: Record,
    pub name: u32,
    pub goods: String,
    pub volume: f64,
    level: u8,
}
#[derive(Clone, Copy, Debug)]
pub(super) struct Port {
    pub station: u32,
    pub system: u32,
    pub owner: u32,
    pub kind: u32,
}
impl Port {
    pub fn link(self, label: &str) -> String {
        format!(
            "<a href=showinfo:{}//{}>{label}</a>",
            self.kind, self.station
        )
    }
}
#[derive(Default)]
struct System {
    high: bool,
    stations: Vec<u32>,
    gates: Vec<u32>,
}
#[derive(Default)]
pub(super) struct Routes {
    source: Vec<Record>,
    shipments: BTreeMap<u32, Shipment>,
    pool: [Vec<u32>; 4],
    ports: BTreeMap<u32, Port>,
    systems: BTreeMap<u32, System>,
}
#[derive(Clone, Copy)]
pub(super) struct Job<'a> {
    pub shipment: &'a Shipment,
    pub from: Port,
    pub to: Port,
    pub cargo: Delivery,
    pub low_security: bool,
}

impl Routes {
    pub fn new(source: Vec<Record>) -> Self {
        Self {
            source,
            ..Default::default()
        }
    }
    pub fn prepare(&mut self, storage: &Storage) -> Result<()> {
        let mut goods = BTreeMap::new();
        for row in storage.read_rows(
            "SELECT t.typeID,t.typeName,t.volume FROM static_cache_600004 t
            JOIN static_cache_600002 g USING(groupID) WHERE g.categoryID=17
            AND t.marketGroupID IS NULL AND t.volume>0",
            vec![],
        )? {
            let [Value::Integer(ty), Value::Text(name), value] = &row[..] else {
                anyhow::bail!("invalid goods row")
            };
            let v = match value {
                Value::Real(v) => *v,
                Value::Integer(n) => *n as f64,
                _ => anyhow::bail!("invalid cargo volume"),
            };
            goods.insert(u32::try_from(*ty)?, (name.clone(), v));
        }
        for record in self.source.drain(..) {
            let Some((goods, v)) = goods.get(&record.item) else {
                continue;
            };
            let volume = v * f64::from(record.quantity);
            ensure!(
                record.name > 0
                    && (1..=64).contains(&record.quantity)
                    && (!record.singleton || record.quantity == 1)
                    && volume > 0.
                    && volume <= 8000.,
                "invalid shipment"
            );
            let level = if volume <= 250. {
                1
            } else if volume <= 500. {
                2
            } else if volume <= 3000. {
                3
            } else {
                4
            };
            let shipment = Shipment {
                record,
                name: record.name,
                goods: goods.clone(),
                volume,
                level,
            };
            self.pool[usize::from(level - 1)].push(record.id);
            ensure!(
                self.shipments.insert(record.id, shipment).is_none(),
                "duplicate courier mission"
            );
        }
        ensure!(
            self.pool.each_ref().map(Vec::len) == [92, 45, 34, 56],
            "incomplete mission-only cargo on this installation"
        );
        for row in storage.read_rows(
            "SELECT solarSystemID,CASE WHEN security>=0.45 THEN 1 ELSE 0 END
            FROM static_cache_1400011 WHERE solarSystemID>0",
            vec![],
        )? {
            let [Value::Integer(system), Value::Integer(high)] = row[..] else {
                anyhow::bail!("invalid system row")
            };
            self.systems.insert(
                u32::try_from(system)?,
                System {
                    high: high == 1,
                    ..Default::default()
                },
            );
        }
        for row in storage.read_rows(
            "SELECT n.stationID,n.solarSystemID,n.typeID,n.ownerID FROM static_npcStations n
            JOIN stations s ON s.station_id=n.stationID AND s.solar_system_id=n.solarSystemID
            WHERE n.isConquerable=0 ORDER BY n.stationID",
            vec![],
        )? {
            let [
                Value::Integer(s),
                Value::Integer(y),
                Value::Integer(t),
                Value::Integer(o),
            ] = row[..]
            else {
                anyhow::bail!("invalid station row")
            };
            let p = Port {
                station: s.try_into()?,
                system: y.try_into()?,
                kind: t.try_into()?,
                owner: o.try_into()?,
            };
            self.systems
                .get_mut(&p.system)
                .context("station outside courier map")?
                .stations
                .push(p.station);
            self.ports.insert(p.station, p);
        }
        // Only use paired, navigable stargates. No jump bridge, shortcut or
        // disconnected destination can be introduced by a template.
        let mut edges = BTreeSet::new();
        for row in storage.read_rows(
            "SELECT solarSystemID,celestialNameID FROM static_celestials
            WHERE groupID=10 AND celestialNameID>0",
            vec![],
        )? {
            if let [Value::Integer(a), Value::Integer(b)] = row[..] {
                edges.insert((u32::try_from(a)?, u32::try_from(b)?));
            }
        }
        for &(a, b) in &edges {
            if edges.contains(&(b, a))
                && self.systems.contains_key(&b)
                && let Some(s) = self.systems.get_mut(&a)
            {
                s.gates.push(b)
            }
        }
        ensure!(
            !edges.is_empty() && !self.ports.is_empty(),
            "empty courier map"
        );
        eprintln!(
            "Distribution missions: {} shipments, per level {:?}, {} stations",
            self.shipments.len(),
            self.pool.each_ref().map(Vec::len),
            self.ports.len()
        );
        Ok(())
    }
    pub fn available(&self, agent: Agent) -> bool {
        (1..=4).contains(&agent.level)
            && self
                .ports
                .get(&agent.station)
                .is_some_and(|p| p.system == agent.system)
    }
    fn destination(&self, agent: Agent, seed: u64) -> Option<(Port, u32)> {
        let origin = self.systems.get(&agent.system)?;
        let wanted = 1 + (seed % u64::from(agent.level)) as u32;
        let mut seen = BTreeSet::from([agent.system]);
        let mut next = VecDeque::from([(agent.system, 0u32)]);
        let mut best = None;
        let mut score = u64::MAX;
        // Aim for 1..level jumps, expanding a little further only when no
        // inhabited system is close. Prefer an entirely high-security path.
        while let Some((id, hops)) = next.pop_front() {
            let Some(s) = self.systems.get(&id) else {
                continue;
            };
            if hops > wanted && best.is_some_and(|(_, n)| n > 0 && n < hops) {
                break;
            }
            for &station in &s.stations {
                if station == agent.station {
                    continue;
                }
                let d = hops.abs_diff(wanted);
                let rank = if hops == 0 { 16 } else { d };
                let choice = (u64::from(rank) << 56) | (mix(seed ^ u64::from(station)) >> 8);
                if choice < score {
                    score = choice;
                    best = Some((*self.ports.get(&station)?, hops))
                }
            }
            if hops >= 6 || (hops >= wanted && best.is_some_and(|(_, n)| n > 0)) {
                continue;
            }
            for &dest in &s.gates {
                if seen.insert(dest) && (!origin.high || self.systems.get(&dest)?.high) {
                    next.push_back((dest, hops + 1))
                }
            }
        }
        // A single-station high-sec island can have no such route. Offer
        // only its immediate neighbour in this case. Both the briefing and
        // the native objective warn the pilot before acceptance.
        best.or_else(|| {
            origin
                .gates
                .iter()
                .filter_map(|id| self.systems.get(id))
                .filter(|s| !s.high)
                .flat_map(|s| &s.stations)
                .filter_map(|id| self.ports.get(id))
                .min_by_key(|p| mix(seed ^ u64::from(p.station)))
                .map(|p| (*p, 1))
        })
    }
    pub fn offer(&self, agent: Agent, pilot: u64, last: Option<(i64, u32)>) -> Result<Terms> {
        ensure!(self.available(agent), "unknown distribution agent station");
        let seed = mix(pilot ^ (u64::from(agent.id) << 32) ^ mix(last.map_or(0, |v| v.0 as u64)));
        let index = usize::from(agent.level - 1);
        let template = self.pool[index]
            .iter()
            .map(|id| &self.shipments[id].record)
            .filter(|r| {
                r.faction.is_none_or(|f| Some(f) == agent.faction)
                    && r.corporation.is_none_or(|c| c == agent.corporation)
                    && last.is_none_or(|v| v.1 != r.id)
            })
            .min_by_key(|r| mix(seed ^ u64::from(r.id)))
            .context("no suitable cargo")?;
        let (to, jumps) = self
            .destination(agent, mix(seed))
            .context("no reachable delivery station")?;
        let reward = ([15000, 40000, 95000, 215000][index]
            + i64::from(jumps) * [4000, 8000, 16500, 32500][index])
            * 100;
        Ok(Terms {
            mission: template.id,
            dungeon: 0,
            targets: 0,
            revision: REVISION,
            delivery: Some(Delivery {
                station: to.station,
                system: to.system,
                type_id: template.item,
                quantity: template.quantity,
                singleton: template.singleton,
            }),
            reward,
            bonus: reward / 2,
            points: [25, 60, 145, 335][index] + i64::from(jumps) * [6, 12, 24, 42][index],
            bonus_minutes: 15 + jumps * 8 + u32::from(agent.level) * 3,
        })
    }
    pub fn job(&self, m: Mission) -> Result<Job<'_>> {
        let cargo = m.terms.delivery.context("missing courier cargo")?;
        let shipment = self
            .shipments
            .get(&m.terms.mission)
            .context("unknown delivery")?;
        let from = *self.ports.get(&m.agent.station).context("unknown pickup")?;
        let to = *self.ports.get(&cargo.station).context("unknown drop off")?;
        let r = shipment.record;
        ensure!(
            m.terms.revision == REVISION
                && m.agent.distribution
                && from.system == m.agent.system
                && to.system == cargo.system
                && r.item == cargo.type_id
                && r.quantity == cargo.quantity
                && r.singleton == cargo.singleton
                && shipment.level == m.agent.level,
            "courier terms changed"
        );
        Ok(Job {
            low_security: !self.systems[&to.system].high,
            shipment,
            from,
            to,
            cargo,
        })
    }
}

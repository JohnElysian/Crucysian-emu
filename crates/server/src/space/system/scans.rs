//! Ship, cargo and survey scanners: what their cycle finds goes to the scanning pilot
//! alone, as the events their windows listen for.
use super::super::combat::{Owner, profile::ModuleEffect};
use super::{SystemTask, surface_distance};
use crate::dogma_service::activation::{Event, SURVEY_SCAN_RANGE};
use crate::outbound::SelectedEvent;
use crucysian_protocol::{Graph, NodeId, Value, push};
use std::{collections::BTreeMap, sync::Arc};

/// A list of integer tuples.
fn rows<const N: usize>(graph: &mut Graph, rows: impl IntoIterator<Item = [i64; N]>) -> NodeId {
    let rows = rows.into_iter().map(|row| {
        let cells = row.map(|cell| push(graph, Value::Int(cell))).to_vec();
        push(graph, Value::Tuple(cells))
    }).collect();
    push(graph, Value::List(rows))
}
fn event(name: &'static str, build: impl FnOnce(&mut Graph) -> Vec<NodeId>) -> Arc<SelectedEvent> {
    let mut graph = Graph { root: 0, nodes: Vec::new() };
    let arguments = build(&mut graph);
    graph.root = push(&mut graph, Value::Tuple(arguments));
    Arc::new(SelectedEvent { name, arguments: Arc::new(graph) })
}
/// `OnCargoScanComplete(shipID, [(typeID, quantity)])`.
pub(in crate::space) fn cargo_scan(ship: i64, cargo: impl IntoIterator<Item = [i64; 2]>) -> Arc<SelectedEvent> {
    event("OnCargoScanComplete", |graph| vec![push(graph, Value::Int(ship)), rows(graph, cargo)])
}

impl SystemTask {
    pub(super) fn scan(&self, ship: i64, target: Option<i64>, effect: &ModuleEffect, scan: Event) {
        let Some(character) = self.pilot_character(ship) else { return };
        let found = match (scan, target) {
            (Event::ScanShip, Some(target)) => self.ship_scan(target),
            (Event::ScanCargo, Some(target)) => match (self.pilot_character(target), u64::try_from(target)) {
                // Storage has the hold; the scan's answer comes from there.
                (Some(_), Ok(scanned)) => {
                    self.profiles.scan_cargo(character, scanned);
                    None
                }
                _ => Some(cargo_scan(target, [])),
            },
            (Event::ScanRocks, _) => self.survey(ship, effect.value(SURVEY_SCAN_RANGE)),
            _ => None,
        };
        if let Some(found) = found { self.hub.notify(&[character], &found); }
    }
    /// `OnShipScanCompleted(shipID, capacitorCharge, capacitorCapacity, [(typeID, quantity)])`.
    fn ship_scan(&self, target: i64) -> Option<Arc<SelectedEvent>> {
        let seat = self.combat.seats.get(&target)?;
        let mut fitted = BTreeMap::<u32, i64>::new();
        if matches!(seat.owner, Owner::Pilot { .. }) {
            for module in seat.profile.modules.values() { *fitted.entry(module.type_id).or_default() += 1; }
        }
        let (charge, capacity) = (seat.capacitor(self.now), seat.profile.hull.capacitor_capacity);
        Some(event("OnShipScanCompleted", |graph| vec![
            push(graph, Value::Int(target)),
            push(graph, Value::Float(charge)),
            push(graph, Value::Float(capacity)),
            rows(graph, fitted.into_iter().map(|(type_id, count)| [i64::from(type_id), count])),
        ]))
    }
    /// `OnSurveyScanComplete([(ballID, typeID, quantity)])`.
    fn survey(&self, ship: i64, range: f64) -> Option<Arc<SelectedEvent>> {
        let (body, bubble) = (self.park.ball(ship)?, self.park.bubble_of(ship)?);
        let found: Vec<[i64; 3]> = self.park.bubble_members(bubble).filter_map(|ball| {
            let (rock, other) = (self.mining.rock(ball)?, self.park.ball(ball)?);
            let near = surface_distance(body, other.position, f64::from(other.radius)) <= range;
            near.then(|| [ball, i64::from(rock.slim.type_id), i64::try_from(rock.remaining).unwrap_or(i64::MAX)])
        }).collect();
        Some(event("OnSurveyScanComplete", |graph| vec![rows(graph, found)]))
    }
}

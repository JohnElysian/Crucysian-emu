use crate::outbound::SelectedEvent;
use anyhow::{Result, ensure};
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, pack_dbrow_literals};
use crucysian_storage::dogma::PendingDogmaTransition;
use crucysian_storage::skills::{SkillEvent, SkillEventKind};
use crucysian_storage::skills::{SkillHistoryEntry, SkillSnapshot};
use std::sync::Arc;

pub(super) use crucysian_protocol::push;
pub(super) fn none() -> Graph {
    Graph {
        root: 0,
        nodes: vec![Value::None],
    }
}
pub(crate) fn queue(snapshot: &SkillSnapshot) -> Result<Graph> {
    let mut g = none();
    let mut entries = Vec::with_capacity(snapshot.queue.len());
    for entry in &snapshot.queue {
        let ty = push(&mut g, Value::Int(i64::from(entry.type_id)));
        let level = push(&mut g, Value::Int(i64::from(entry.target_level)));
        entries.push(push(&mut g, Value::Tuple(vec![ty, level])));
    }
    let queue = push(&mut g, Value::List(entries));
    let free = push(
        &mut g,
        Value::Int(i64::try_from(snapshot.free_skill_points)?),
    );
    g.root = push(&mut g, Value::Tuple(vec![queue, free]));
    Ok(g)
}
pub(super) fn end(snapshot: &SkillSnapshot) -> Result<Graph> {
    Ok(Graph {
        root: 0,
        nodes: vec![match &snapshot.training {
            Some(t) => Value::Int(i64::try_from(t.ends)?),
            None => Value::None,
        }],
    })
}
pub(super) fn remap(snapshot: &SkillSnapshot) -> Result<Graph> {
    let mut g = none();
    let next = push(&mut g, Value::Bytes(b"nextTimedRespec".to_vec()));
    let value = push(
        &mut g,
        match snapshot.remap.next_timed_respec {
            Some(v) => Value::Int(i64::try_from(v)?),
            None => Value::None,
        },
    );
    let free = push(&mut g, Value::Bytes(b"freeRespecs".to_vec()));
    let count = push(&mut g, Value::Int(i64::from(snapshot.remap.free_respecs)));
    g.root = push(&mut g, Value::Dict(vec![(next, value), (free, count)]));
    Ok(g)
}
/// Target skillsvc caches GetRespecInfo until this notification. A remap that
/// consumes entitlement necessarily changes a base attribute; the same durable
/// Dogma transition retains those exact deltas through socket acknowledgement.
pub(crate) fn remap_invalidation(
    transition: &PendingDogmaTransition,
) -> Option<Arc<SelectedEvent>> {
    transition
        .deltas
        .iter()
        .any(|delta| {
            delta.item_id == transition.character_id
                && (164..=168).contains(&delta.attribute_id)
                && delta.old_value != delta.new_value
        })
        .then(|| {
            Arc::new(SelectedEvent {
                name: "OnRespecInfoChanged",
                arguments: Arc::new(Graph {
                    root: 0,
                    nodes: vec![Value::Tuple(vec![])],
                }),
            })
        })
}
/// Field names are target-observed. FILETIME/I4/R8 widths are explicit server
/// schema policy; DBRow's physical scalar order is width-sorted independently.
pub(super) fn history(rows: &[SkillHistoryEntry], limits: Limits) -> Result<Graph> {
    let mut g = none();
    let class = push(&mut g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut cols = Vec::new();
    for (name, kind) in [
        (b"logDate".as_slice(), 64),
        (b"skillTypeID".as_slice(), 3),
        (b"eventTypeID".as_slice(), 3),
        (b"absolutePoints".as_slice(), 5),
    ] {
        let name = push(&mut g, Value::Bytes(name.to_vec()));
        let kind = push(&mut g, Value::Int(kind));
        cols.push(push(&mut g, Value::Tuple(vec![name, kind])));
    }
    let cols = push(&mut g, Value::Tuple(cols));
    let args = push(&mut g, Value::Tuple(vec![cols]));
    let data = push(&mut g, Value::Tuple(vec![class, args]));
    let descriptor = push(
        &mut g,
        Value::Reduce {
            data,
            list: vec![],
            dict: vec![],
        },
    );
    let class = push(&mut g, Value::Global(b"dbutil.CRowset".to_vec()));
    let constructor = push(&mut g, Value::Tuple(vec![class]));
    let header = push(&mut g, Value::Bytes(b"header".to_vec()));
    let state = push(&mut g, Value::Dict(vec![(header, descriptor)]));
    let data = push(&mut g, Value::Tuple(vec![constructor, state]));
    let mut list = Vec::with_capacity(rows.len());
    for row in rows {
        ensure!(
            row.log_date > 0
                && row.log_date <= i64::MAX as u64
                && row.skill_type_id > 0
                && row.skill_type_id <= i32::MAX as u32
                && row.absolute_points.is_finite()
                && row.absolute_points >= 0.0,
            "invalid retained skill history"
        );
        let mut raw = [0u8; 25];
        raw[0..8].copy_from_slice(&row.log_date.to_le_bytes());
        raw[8..16].copy_from_slice(&row.absolute_points.to_le_bytes());
        raw[16..20].copy_from_slice(&row.skill_type_id.to_le_bytes());
        raw[20..24].copy_from_slice(&row.event_type_id.to_le_bytes());
        list.push(push(
            &mut g,
            Value::DbRow {
                descriptor,
                packed: pack_dbrow_literals(&raw, 64)?,
                objects: vec![],
            },
        ));
    }
    g.root = push(
        &mut g,
        Value::NewObj {
            data,
            list,
            dict: vec![],
        },
    );
    encode_legacy(&g, limits)?;
    Ok(g)
}

/// Instance/item updates precede these callbacks in the shared ordered outbox.
/// Every argument is a durable fact from the actual training transaction.
pub(crate) fn callbacks(events: &[SkillEvent], limits: Limits) -> Result<Vec<Arc<SelectedEvent>>> {
    ensure!(events.len() <= 256, "skill callback batch exceeds bound");
    events
        .iter()
        .map(|event| {
            ensure!(
                event.item_id > 0
                    && event.type_id > 0
                    && event.simulation_time.is_some_and(|t| t > 0)
                    && event.absolute_points.is_finite()
                    && event.absolute_points >= 0.0,
                "invalid pending skill fact"
            );
            let mut graph = none();
            let item = push(&mut graph, Value::Int(i64::try_from(event.item_id)?));
            let (name, args) = match event.kind {
                SkillEventKind::Started => {
                    let end = event
                        .training_end
                        .ok_or_else(|| anyhow::anyhow!("started skill has no durable ETA"))?;
                    let end = push(&mut graph, Value::Int(i64::try_from(end)?));
                    ("OnSkillStartTraining", vec![item, end])
                }
                SkillEventKind::Completed => ("OnSkillTrained", vec![item]),
                SkillEventKind::Paused => {
                    let silent = push(&mut graph, Value::Bool(event.silent));
                    ("OnSkillTrainingStopped", vec![item, silent])
                }
                SkillEventKind::Granted => {
                    if event.history_code==56 {
                        ("OnSkillInjected",vec![])
                    } else if event.history_code==307 {
                        let remaining=event.free_points_remaining.ok_or_else(||anyhow::anyhow!("missing free-point event balance"))?;
                        let remaining=push(&mut graph,Value::Int(i64::try_from(remaining)?));
                        ("OnFreeSkillPointsChanged",vec![remaining])
                    } else {
                        let ty = push(&mut graph, Value::Int(i64::from(event.type_id)));
                        let sp = push(&mut graph, Value::Float(event.absolute_points));
                        ("OnAdminSkillChange", vec![item, ty, sp])
                    }
                }
            };
            graph.root = push(&mut graph, Value::Tuple(args));
            encode_legacy(&graph, limits)?;
            Ok(Arc::new(SelectedEvent {
                name,
                arguments: Arc::new(graph),
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{DbCell, dbrow_cells, decode};

    #[test]
    fn history_layout_and_historical_training_eta_survive_wire_roundtrip() -> Result<()> {
        let graph = history(
            &[SkillHistoryEntry {
                log_date: 123,
                skill_type_id: 3300,
                event_type_id: 37,
                absolute_points: 1415.0,
            }],
            Limits::default(),
        )?;
        let decoded = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::NewObj { list, .. } = &decoded.nodes[decoded.root] else {
            panic!("CRowset")
        };
        let (_, cells) = dbrow_cells(&decoded, list[0])?;
        assert_eq!(
            cells,
            vec![
                DbCell::Unsigned(123),
                DbCell::Signed(3300),
                DbCell::Signed(37),
                DbCell::Float64(1415.0)
            ]
        );
        let event = SkillEvent {
            id: 1,
            item_id: 90_000_001,
            type_id: 3300,
            level: 2,
            occurred: 123,
            kind: SkillEventKind::Started,
            absolute_points: 250.0,
            simulation_time: Some(999),
            history_code: 36,
            training_end: Some(456),
            sp_per_minute: Some(30.0),
            silent: false,
            free_points_remaining: None,
        };
        let callbacks = callbacks(std::slice::from_ref(&event), Limits::default())?;
        assert_eq!(callbacks[0].name, "OnSkillStartTraining");
        let Value::Tuple(args) = &callbacks[0].arguments.nodes[callbacks[0].arguments.root] else {
            panic!("args")
        };
        assert!(matches!(
            callbacks[0].arguments.nodes[args[1]],
            Value::Int(456)
        ));
        let mut corrupt = event;
        corrupt.training_end = None;
        assert!(self::callbacks(&[corrupt], Limits::default()).is_err());
        Ok(())
    }
}

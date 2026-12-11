//! Combined local-world ship kill/loss history for the selected character.
use crate::{
    blocking_work::BlockingWork,
    bulk_service::{ascii, integer},
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, exceptions::PublicError, rpc::ServiceRequest,
};
use crucysian_storage::{Storage, combat_history::ShipKillReport, map_history::HistorySource};
use std::sync::Arc;

pub const COMBAT_HISTORY_METHODS: &[&str] = &["GetRecentShipKillsAndLosses"];

pub struct CombatHistoryService {
    storage: Storage,
    work: BlockingWork,
    source: HistorySource,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl CombatHistoryService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        source: HistorySource,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "combat history marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            source,
            strings,
            limits,
        })
    }
}
impl ServiceHandler for CombatHistoryService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("combat history requires a selected publication") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            if !session.uses_storage(&self.storage) {
                return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
            }
            let Some(selected) = session.selected_character()? else {
                return Ok(ServiceReply::public_error(PublicError::Unavailable));
            };
            let graph = request.graph();
            if ascii(graph, request.method(), &self.strings)? != b"GetRecentShipKillsAndLosses" {
                return Ok(ServiceReply::public_error(PublicError::Unavailable));
            }
            let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            };
            if args.len() != 2
                || request.kwargs().is_some_and(
                    |k| !matches!(graph.nodes.get(k),Some(Value::Dict(v)) if v.is_empty()),
                )
            {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            }
            let size = graph
                .nodes
                .get(args[0])
                .and_then(|v| integer(v).ok())
                .and_then(|v| u32::try_from(v).ok());
            let Some(size) =
                size.filter(|v| (1..=crucysian_storage::combat_history::MAX_PAGE).contains(v))
            else {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            };
            let before = match graph.nodes.get(args[1]) {
                Some(Value::None) => None,
                Some(value) => match integer(value)
                    .ok()
                    .and_then(|v| u64::try_from(v).ok())
                    .filter(|v| *v > 0 && *v <= i64::MAX as u64)
                {
                    Some(value) => Some(value),
                    None => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
                },
                None => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
            };
            let (storage, expected, source, limits) = (
                self.storage.clone(),
                Arc::clone(&selected),
                self.source,
                self.limits,
            );
            let prepared = self
                .work
                .submit(move || -> Result<_> {
                    let snapshot = storage.character_combat_history_snapshot(
                        expected.account_id,
                        expected.character_id,
                        expected.context_revision,
                        source,
                        size,
                        before,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &snapshot.profile),
                        "combat history context changed"
                    );
                    let graph = project(&snapshot.reports, limits)?;
                    let (current, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &current)
                            && current.data_revision == snapshot.profile.data_revision,
                        "combat history changed before publication"
                    );
                    Ok((Arc::new(graph), guard))
                })?
                .await?;
            let (graph, guard) = match prepared {
                Ok(value) => value,
                Err(error) => {
                    if matches!(
                        error.downcast_ref::<crucysian_storage::Error>(),
                        Some(
                            crucysian_storage::Error::NotFound
                                | crucysian_storage::Error::IncompleteCharacterProfile
                        )
                    ) {
                        return Ok(ServiceReply::public_error(PublicError::Unavailable));
                    }
                    if matches!(
                        error.downcast_ref::<crucysian_storage::Error>(),
                        Some(crucysian_storage::Error::Conflict(_))
                    ) {
                        return Ok(ServiceReply::public_error(PublicError::Busy));
                    }
                    return Err(error);
                }
            };
            if !session
                .selected_character()?
                .is_some_and(|current| Arc::ptr_eq(&current, &selected))
            {
                return Ok(ServiceReply::public_error(PublicError::Unavailable));
            }
            Ok(ServiceReply::guarded_graph(graph, guard))
        })
    }
}

fn project(rows: &[ShipKillReport], limits: Limits) -> Result<Graph> {
    ensure!(
        rows.len() <= crucysian_storage::combat_history::MAX_PAGE as usize,
        "combat history row bound"
    );
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let class = push(&mut graph, Value::Bytes(b"util.KeyVal".to_vec()));
    let mut output = Vec::with_capacity(rows.len());
    for r in rows {
        let required = |v: u64| -> Result<Value> { Ok(Value::Int(i64::try_from(v)?)) };
        let optional = |v: Option<u64>| -> Result<Value> {
            v.map(|v| i64::try_from(v).map(Value::Int))
                .transpose()
                .map(|v| v.unwrap_or(Value::None))
                .map_err(Into::into)
        };
        let fields = [
            ("killID", required(r.kill_id)?),
            ("killTime", required(r.kill_time)?),
            ("solarSystemID", required(r.solar_system_id)?),
            ("moonID", optional(r.moon_id)?),
            ("victimCharacterID", optional(r.victim_character_id)?),
            ("victimCorporationID", optional(r.victim_corporation_id)?),
            ("victimAllianceID", optional(r.victim_alliance_id)?),
            ("victimFactionID", optional(r.victim_faction_id)?),
            ("victimShipTypeID", optional(r.victim_ship_type_id)?),
            ("victimDamageTaken", required(r.victim_damage_taken)?),
            ("finalCharacterID", optional(r.final_character_id)?),
            ("finalCorporationID", optional(r.final_corporation_id)?),
            ("finalAllianceID", optional(r.final_alliance_id)?),
            ("finalFactionID", optional(r.final_faction_id)?),
            ("finalShipTypeID", optional(r.final_ship_type_id)?),
            ("finalWeaponTypeID", optional(r.final_weapon_type_id)?),
            ("finalDamageDone", required(r.final_damage_done)?),
            (
                "finalSecurityStatus",
                r.final_security_status
                    .map(Value::Float)
                    .unwrap_or(Value::None),
            ),
            ("killBlob", Value::Bytes(r.kill_blob.as_bytes().to_vec())),
        ];
        let mut values = Vec::with_capacity(fields.len());
        for (name, value) in fields {
            let key = push(&mut graph, Value::Bytes(name.as_bytes().to_vec()));
            let value = push(&mut graph, value);
            values.push((key, value));
        }
        let state = push(&mut graph, Value::Dict(values));
        output.push(push(&mut graph, Value::Instance { class, state }));
    }
    graph.root = push(&mut graph, Value::List(output));
    encode_legacy(&graph, limits).context("combat history wire budget")?;
    Ok(graph)
}
use crucysian_protocol::push;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonempty_report_encodes_actual_source_fields() -> Result<()> {
        let row = ShipKillReport {
            kill_id: 42,
            kill_time: 123,
            solar_system_id: 30_000_142,
            moon_id: None,
            victim_character_id: Some(10),
            victim_corporation_id: Some(20),
            victim_alliance_id: None,
            victim_faction_id: None,
            victim_ship_type_id: Some(30),
            victim_damage_taken: 81,
            final_character_id: Some(11),
            final_corporation_id: Some(21),
            final_alliance_id: None,
            final_faction_id: None,
            final_ship_type_id: Some(31),
            final_weapon_type_id: Some(32),
            final_damage_done: 50,
            final_security_status: Some(0.5),
            kill_blob: "<attackers/>".into(),
        };
        let graph = project(&[row], Limits::default())?;
        let Value::List(rows) = &graph.nodes[graph.root] else {
            anyhow::bail!("expected list")
        };
        let Value::Instance { state, .. } = &graph.nodes[rows[0]] else {
            anyhow::bail!("expected row")
        };
        let Value::Dict(fields) = &graph.nodes[*state] else {
            anyhow::bail!("expected fields")
        };
        let value = |name: &[u8]| {
            fields.iter().find_map(|(key, value)| {
                matches!(&graph.nodes[*key], Value::Bytes(bytes) if bytes == name)
                    .then_some(&graph.nodes[*value])
            })
        };
        assert!(matches!(value(b"killID"), Some(Value::Int(42))));
        assert!(matches!(value(b"victimCharacterID"), Some(Value::Int(10))));
        assert!(matches!(value(b"moonID"), Some(Value::None)));
        assert!(matches!(value(b"finalSecurityStatus"), Some(Value::Float(v)) if *v == 0.5));
        assert!(matches!(value(b"killBlob"), Some(Value::Bytes(v)) if v == b"<attackers/>"));
        Ok(())
    }
}

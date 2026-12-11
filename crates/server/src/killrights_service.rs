//! Exact selected-character GetMyKillRights read over initialized authority.
use crate::{
    blocking_work::BlockingWork,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, rpc::ServiceRequest};
use crucysian_storage::{
    Storage,
    killrights::{KillRight, KillRightsRequest, MAX_KILL_RIGHTS_PER_DIRECTION},
};
use std::sync::Arc;

pub const KILL_RIGHTS_METHODS: &[&str] = &["GetMyKillRights"];
pub struct KillRightsService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl KillRightsService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "kill-right marshal string table mismatch"
        );
        ensure!(
            limits.nodes >= 3 && limits.container_items >= 2,
            "kill-right graph limits"
        );
        Ok(Self {
            storage,
            work,
            strings,
            limits,
        })
    }
}
impl ServiceHandler for KillRightsService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("kill-right read requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "kill-right session authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("kill-right read requires selected character")?;
            let graph = request.graph();
            ensure!(
                crate::bulk_service::ascii(graph, request.method(), &self.strings)?
                    == b"GetMyKillRights",
                "unsupported kill-right method"
            );
            ensure!(
                matches!(graph.nodes.get(request.args()),Some(Value::Tuple(a)) if a.is_empty()),
                "kill-right read takes no arguments"
            );
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs),Some(Value::Dict(a)) if a.is_empty()),
                    "kill-right read takes no keywords"
                );
            }
            let (storage, expected, limits) =
                (self.storage.clone(), Arc::clone(&selected), self.limits);
            let (reply, guard) = self
                .work
                .submit(move || -> Result<_> {
                    let snapshot = storage.character_kill_rights_snapshot(KillRightsRequest {
                        account_id: expected.account_id,
                        character_id: expected.character_id,
                        expected_context_revision: expected.context_revision,
                    })?;
                    ensure!(
                        same_inventory_context(&expected, &snapshot.profile),
                        "kill-right selected context changed"
                    );
                    let reply = Arc::new(project(&snapshot.outgoing, &snapshot.incoming, limits)?);
                    let (current, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &current)
                            && current.data_revision == snapshot.profile.data_revision,
                        "kill-right state changed before publication"
                    );
                    Ok((reply, guard))
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|s| Arc::ptr_eq(&s, &selected)),
                "kill-right selection revoked during preparation"
            );
            Ok(ServiceReply::guarded_graph(reply, guard))
        })
    }
}
fn project(outgoing: &[KillRight], incoming: &[KillRight], limits: Limits) -> Result<Graph> {
    ensure!(
        outgoing.len() <= MAX_KILL_RIGHTS_PER_DIRECTION
            && incoming.len() <= MAX_KILL_RIGHTS_PER_DIRECTION,
        "kill-right projection exceeds bound"
    );
    let nodes = outgoing
        .len()
        .checked_add(incoming.len())
        .and_then(|n| n.checked_mul(2))
        .and_then(|n| n.checked_add(3))
        .context("kill-right node count overflow")?;
    ensure!(nodes <= limits.nodes, "kill-right node budget");
    let mut graph = Graph {
        root: 0,
        nodes: Vec::with_capacity(nodes),
    };
    let mut directions = Vec::with_capacity(2);
    for rights in [outgoing, incoming] {
        let mut entries = Vec::with_capacity(rights.len());
        let mut previous = 0;
        for right in rights {
            ensure!(
                right.counterpart_character_id > previous && right.issued_filetime > 0,
                "invalid or duplicate kill-right projection"
            );
            previous = right.counterpart_character_id;
            let key = graph.nodes.len();
            graph
                .nodes
                .push(Value::Int(i64::try_from(right.counterpart_character_id)?));
            let time = graph.nodes.len();
            graph
                .nodes
                .push(Value::Int(i64::try_from(right.issued_filetime)?));
            entries.push((key, time));
        }
        directions.push(graph.nodes.len());
        graph.nodes.push(Value::Dict(entries));
    }
    graph.root = graph.nodes.len();
    graph.nodes.push(Value::Tuple(directions));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::decode;
    #[test]
    fn target_dictionaries_keep_direction_issued_time_and_distinct_mutable_empty_objects()
    -> Result<()> {
        let outgoing = [KillRight {
            counterpart_character_id: 90_000_002,
            issued_filetime: 134_380_900_000_000_000,
        }];
        let incoming = [KillRight {
            counterpart_character_id: 90_000_003,
            issued_filetime: 134_380_800_000_000_000,
        }];
        let graph = project(&outgoing, &incoming, Limits::default())?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Tuple(dirs) = &graph.nodes[graph.root] else {
            panic!("two dictionaries")
        };
        assert_eq!(dirs.len(), 2);
        for (id, right) in dirs.iter().zip([outgoing[0], incoming[0]]) {
            let Value::Dict(entries) = &graph.nodes[*id] else {
                panic!("mutable dict")
            };
            assert_eq!(entries.len(), 1);
            assert!(
                matches!(graph.nodes[entries[0].0],Value::Int(n) if n==right.counterpart_character_id as i64)
            );
            assert!(
                matches!(graph.nodes[entries[0].1],Value::Int(n) if n==right.issued_filetime as i64)
            );
        }
        let empty = project(&[], &[], Limits::default())?;
        let empty = decode(
            &encode_legacy(&empty, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Tuple(dirs) = &empty.nodes[empty.root] else {
            panic!("empty tuple")
        };
        assert_ne!(dirs[0], dirs[1]);
        assert!(
            dirs.iter()
                .all(|&id| matches!(&empty.nodes[id],Value::Dict(d) if d.is_empty()))
        );
        assert!(project(&[outgoing[0], outgoing[0]], &[], Limits::default()).is_err());
        assert!(
            project(
                &outgoing,
                &incoming,
                Limits {
                    nodes: 3,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        Ok(())
    }
}

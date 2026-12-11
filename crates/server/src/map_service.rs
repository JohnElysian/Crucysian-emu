//! Source-bound local activity history for the stock map service.
use crate::{
    blocking_work::BlockingWork,
    bulk_service::BulkBaseline,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    station_map_service::StationMapService,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    clock::filetime_now,
    compatibility::{matches_target_marshal_table, sha256_matches_hex},
};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, exceptions::PublicError, rpc::ServiceRequest,
};
use crucysian_storage::{
    Storage,
    map_history::{HistorySnapshot, HistorySource},
};
use std::sync::Arc;

pub const MAP_METHODS: &[&str] = &["GetHistory"];
pub struct MapService {
    storage: Storage,
    work: BlockingWork,
    source: HistorySource,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    _map: Arc<StationMapService>,
    _baseline: Arc<BulkBaseline>,
}
impl MapService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        baseline: Arc<BulkBaseline>,
        map: Arc<StationMapService>,
        source: HistorySource,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            map.uses_storage(&storage)
                && baseline.proof()?.uses_storage(&storage)
                && baseline.generation() == source.generation
                && sha256_matches_hex(&source.manifest, baseline.manifest_sha256())
                && matches_target_marshal_table(&strings),
            "map history source authority mismatch"
        );
        Ok(Self {
            storage,
            work,
            source,
            strings,
            limits,
            _map: map,
            _baseline: baseline,
        })
    }
    fn request(&self, req: &ServiceRequest) -> Result<(u8, u8)> {
        let graph = req.graph();
        ensure!(
            crate::bulk_service::ascii(graph, req.method(), &self.strings)? == b"GetHistory",
            "unknown map method"
        );
        if let Some(kwargs) = req.kwargs() {
            ensure!(
                matches!(graph.nodes.get(kwargs),Some(Value::Dict(v)) if v.is_empty()),
                "map history takes no keywords"
            );
        }
        let Some(Value::Tuple(args)) = graph.nodes.get(req.args()) else {
            bail!("map history arguments must be tuple")
        };
        ensure!(args.len() == 2, "map history requires kind and hours");
        let read = |index: usize| -> Result<i64> {
            crate::bulk_service::integer(
                graph
                    .nodes
                    .get(args[index])
                    .context("missing map history argument")?,
            )
        };
        let (kind, hours) = (read(0)?, read(1)?);
        ensure!(
            [1, 3, 5].contains(&kind) && [1, 24].contains(&hours),
            "unsupported map history kind/window"
        );
        Ok((kind as u8, hours as u8))
    }
}
impl ServiceHandler for MapService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("map history requires guarded reply lifecycle") })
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
            let (kind, hours) = match self.request(request) {
                Ok(v) => v,
                Err(_) => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
            };
            let selected = session
                .selected_character()?
                .context("map history requires selected character")?;
            let (storage, source, limits) = (self.storage.clone(), self.source, self.limits);
            let graph = self
                .work
                .submit(move || -> Result<_> {
                    let snapshot =
                        storage.map_history_snapshot(source, kind, hours, filetime_now()?)?;
                    Ok(Arc::new(history_graph(&snapshot, limits)?))
                })?
                .await??;
            let (storage, expected) = (self.storage.clone(), Arc::clone(&selected));
            let guard = self
                .work
                .submit(move || -> Result<_> {
                    let (current, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &current),
                        "map history selected context changed"
                    );
                    Ok(guard)
                })?
                .await??;
            Ok(ServiceReply::guarded_graph(graph, guard))
        })
    }
}
use crucysian_protocol::push;
fn history_graph(snapshot: &HistorySnapshot, limits: Limits) -> Result<Graph> {
    ensure!(
        snapshot.rows.len() <= limits.container_items
            && snapshot
                .rows
                .len()
                .checked_mul(11)
                .and_then(|n| n.checked_add(1))
                .is_some_and(|n| n <= limits.nodes),
        "map history graph budget exceeded"
    );
    let mut graph = Graph {
        root: 0,
        nodes: Vec::with_capacity(snapshot.rows.len() * 11 + 1),
    };
    let mut rows = Vec::with_capacity(snapshot.rows.len());
    for row in &snapshot.rows {
        let mut fields = Vec::with_capacity(4);
        for (name, value) in [
            (b"solarSystemID".as_slice(), i64::from(row.system_id)),
            (b"value1".as_slice(), row.value1),
            (b"value2".as_slice(), row.value2),
            (b"value3".as_slice(), row.value3),
        ] {
            let key = push(&mut graph, Value::Bytes(name.to_vec()));
            let value = push(&mut graph, Value::Int(value));
            fields.push((key, value));
        }
        let class = push(&mut graph, Value::Bytes(b"util.KeyVal".to_vec()));
        let state = push(&mut graph, Value::Dict(fields));
        let item = push(&mut graph, Value::Instance { class, state });
        rows.push(item);
    }
    graph.root = push(&mut graph, Value::List(rows));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

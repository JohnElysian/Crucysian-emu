//! Local infoGatheringSvc capability policy. Disabled means no event types and
//! no worker; no collection/upload operation or invented acknowledgement exists.
//! Target 00864:30-40 consumes these six fields before entering SERVICE_RUNNING.
use crate::{
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::Storage;
use std::sync::Arc;

pub const INFO_GATHERING_METHODS: &[&str] = &["GetStateAndConfig"];
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfoGatheringPolicy {
    Disabled,
}
pub struct TelemetryService {
    storage: Storage,
    strings: Arc<[Vec<u8>]>,
    reply: Arc<Graph>,
}
impl TelemetryService {
    pub fn new(
        storage: Storage,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        policy: InfoGatheringPolicy,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "telemetry marshal table mismatch"
        );
        let reply = match policy {
            InfoGatheringPolicy::Disabled => disabled_configuration(),
        };
        encode_legacy(&reply, limits)?;
        Ok(Self {
            storage,
            strings,
            reply: Arc::new(reply),
        })
    }
}
impl ServiceHandler for TelemetryService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage) && session.account().id > 0,
                "telemetry account authority mismatch"
            );
            let graph = request.graph();
            let method = match graph.nodes.get(request.method()) {
                Some(Value::Unicode(text)) => text.as_bytes(),
                _ => resolve_bytes(graph, request.method(), &self.strings)?,
            };
            ensure!(
                method == b"GetStateAndConfig",
                "unsupported telemetry configuration method"
            );
            ensure!(
                matches!(graph.nodes.get(request.args()),Some(Value::Tuple(args)) if args.is_empty()),
                "telemetry configuration takes no arguments"
            );
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs),Some(Value::Dict(args)) if args.is_empty()),
                    "telemetry configuration takes no keywords"
                );
            }
            // Immutable local service policy: neither selected-character state
            // nor a SQL/publication fence is relevant to this capability read.
            Ok(Arc::clone(&self.reply))
        })
    }
}
use crucysian_protocol::push;
fn empty_set(graph: &mut Graph, class: usize) -> usize {
    // CPython's genuine set reduction is (__builtin__.set, ([],)). Each call
    // produces a distinct mutable set, matching the client's separate domains.
    let elements = push(graph, Value::List(vec![]));
    let args = push(graph, Value::Tuple(vec![elements]));
    let data = push(graph, Value::Tuple(vec![class, args]));
    push(
        graph,
        Value::Reduce {
            data,
            list: vec![],
            dict: vec![],
        },
    )
}
fn disabled_configuration() -> Graph {
    let mut graph = Graph {
        root: 0,
        nodes: vec![],
    };
    let set = push(&mut graph, Value::Global(b"__builtin__.set".to_vec()));
    let enabled = push(&mut graph, Value::Bool(false));
    let types = empty_set(&mut graph, set);
    let interval = push(&mut graph, Value::Int(0));
    let once = empty_set(&mut graph, set);
    let aggregates = push(&mut graph, Value::Dict(vec![]));
    let parameters = push(&mut graph, Value::Dict(vec![]));
    let fields = [
        ("isEnabled", enabled),
        ("infoTypes", types),
        ("clientWorkerInterval", interval),
        ("infoTypesOncePerRun", once),
        ("infoTypeAggregates", aggregates),
        ("infoTypeParameters", parameters),
    ]
    .into_iter()
    .map(|(name, value)| {
        (
            push(&mut graph, Value::Bytes(name.as_bytes().to_vec())),
            value,
        )
    })
    .collect();
    let state = push(&mut graph, Value::Dict(fields));
    // Legacy instances require their GUID string, not a resolved Global object.
    let class = push(&mut graph, Value::Bytes(b"util.KeyVal".to_vec()));
    graph.root = push(&mut graph, Value::Instance { class, state });
    graph
}

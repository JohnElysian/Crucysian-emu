//! CQ reports over actual world-event state and prepared period agent catalogs.
use crate::{
    blocking_work::BlockingWork,
    career_agent_catalog::CareerAgentCatalog,
    epic_arc_catalog::EpicArcCatalog,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{clock::filetime_now, compatibility::matches_target_marshal_table};
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, rpc::ServiceRequest};
use crucysian_storage::{
    Storage,
    world_reports::{
        HoloscreenReportsSnapshot, REPORT_CACHE_SECONDS, ReportPolicy, ReportReadRequest,
    },
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub const HOLOSCREEN_METHODS: &[&str] = &[
    "GetTwoHourCache",
    "GetRuntimeCache",
    "GetRecentEpicArcCompletions",
];
struct CachedReport {
    prepared: Instant,
    graph: Arc<Graph>,
}
pub struct HoloscreenService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    policy: ReportPolicy,
    _career: Arc<CareerAgentCatalog>,
    _epic: Arc<EpicArcCatalog>,
    runtime: Arc<Graph>,
    cache: Mutex<Option<CachedReport>>,
}
impl HoloscreenService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        career: Arc<CareerAgentCatalog>,
        epic: Arc<EpicArcCatalog>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        policy: ReportPolicy,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings)
                && career.matches_storage(&storage)?
                && epic.matches_storage(&storage)?,
            "holoscreen catalog authority mismatch"
        );
        ensure!(
            policy.max_rows() <= limits.container_items
                && policy
                    .max_rows()
                    .checked_mul(16)
                    .and_then(|n| n.checked_add(7))
                    .is_some_and(|n| n <= limits.nodes),
            "holoscreen report graph bound"
        );
        let runtime = Arc::new(runtime_graph(
            &career.holoscreen_groups(),
            &epic.holoscreen_agents(),
            limits,
        )?);
        Ok(Self {
            storage,
            work,
            strings,
            limits,
            policy,
            _career: career,
            _epic: epic,
            runtime,
            cache: Mutex::new(None),
        })
    }
}
impl ServiceHandler for HoloscreenService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("holoscreen read requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "holoscreen session authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("holoscreen requires selected character")?;
            let graph = request.graph();
            let method = crate::bulk_service::ascii(graph, request.method(), &self.strings)?;
            ensure!(
                HOLOSCREEN_METHODS
                    .iter()
                    .any(|known| known.as_bytes() == method),
                "unsupported holoscreen method"
            );
            ensure!(
                matches!(graph.nodes.get(request.args()),Some(Value::Tuple(a)) if a.is_empty()),
                "holoscreen read takes no arguments"
            );
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs),Some(Value::Dict(a)) if a.is_empty()),
                    "holoscreen read takes no keywords"
                );
            }
            let reply = match method {
                b"GetRuntimeCache" => Arc::clone(&self.runtime),
                b"GetTwoHourCache" => {
                    let mut cache = self.cache.lock().await;
                    if cache.as_ref().is_none_or(|value| {
                        value.prepared.elapsed() >= Duration::from_secs(REPORT_CACHE_SECONDS)
                    }) {
                        let (storage, expected, policy, limits) = (
                            self.storage.clone(),
                            Arc::clone(&selected),
                            self.policy,
                            self.limits,
                        );
                        let graph = self
                            .work
                            .submit(move || -> Result<_> {
                                let snapshot = storage.holoscreen_reports_snapshot(
                                    read_request(&expected)?,
                                    policy.lookback_filetime(),
                                    policy.max_rows(),
                                )?;
                                ensure!(
                                    same_inventory_context(&expected, &snapshot.profile),
                                    "holoscreen selected context changed"
                                );
                                Ok(Arc::new(two_hour_graph(&snapshot, limits)?))
                            })?
                            .await??;
                        *cache = Some(CachedReport {
                            prepared: Instant::now(),
                            graph,
                        });
                    }
                    Arc::clone(&cache.as_ref().expect("prepared holoscreen report").graph)
                }
                b"GetRecentEpicArcCompletions" => {
                    // No target evidence establishes a two-hour delay for this
                    // separate call. Query actual current completion facts.
                    let (storage, expected, policy, limits) = (
                        self.storage.clone(),
                        Arc::clone(&selected),
                        self.policy,
                        self.limits,
                    );
                    let graph = self
                        .work
                        .submit(move || -> Result<_> {
                            let snapshot = storage.holoscreen_reports_snapshot(
                                read_request(&expected)?,
                                policy.lookback_filetime(),
                                policy.max_rows(),
                            )?;
                            ensure!(
                                same_inventory_context(&expected, &snapshot.profile),
                                "epic completion selected context changed"
                            );
                            Ok(Arc::new(completions_graph(&snapshot, limits)?))
                        })?
                        .await??;
                    graph
                }
                _ => unreachable!("validated holoscreen method"),
            };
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
                        "holoscreen selected state changed before publication"
                    );
                    Ok(guard)
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|current| Arc::ptr_eq(&current, &selected)),
                "holoscreen selection revoked during preparation"
            );
            Ok(ServiceReply::guarded_graph(reply, guard))
        })
    }
}
fn read_request(profile: &crucysian_storage::CharacterStateSnapshot) -> Result<ReportReadRequest> {
    Ok(ReportReadRequest {
        account_id: profile.account_id,
        character_id: profile.character_id,
        expected_context_revision: profile.context_revision,
        now_filetime: filetime_now()?,
    })
}
use crucysian_protocol::push;
fn keyval(graph: &mut Graph, values: Vec<(&[u8], Value)>) -> usize {
    let fields = values
        .into_iter()
        .map(|(name, value)| {
            let key = push(graph, Value::Bytes(name.to_vec()));
            let value = push(graph, value);
            (key, value)
        })
        .collect();
    let class = push(graph, Value::Bytes(b"util.KeyVal".to_vec()));
    let state = push(graph, Value::Dict(fields));
    push(graph, Value::Instance { class, state })
}
fn two_hour_graph(snapshot: &HoloscreenReportsSnapshot, limits: Limits) -> Result<Graph> {
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut sov = Vec::new();
    let mut incursions = Vec::new();
    for row in &snapshot.sovereignty_changes {
        sov.push(keyval(
            &mut graph,
            vec![
                (
                    b"solarSystemID",
                    Value::Int(i64::from(i32::try_from(row.system_id)?)),
                ),
                (
                    b"oldOwnerID",
                    Value::Int(i64::from(i32::try_from(row.old_owner_id)?)),
                ),
                (
                    b"newOwnerID",
                    Value::Int(i64::from(i32::try_from(row.new_owner_id)?)),
                ),
            ],
        ));
    }
    for row in &snapshot.incursions {
        ensure!(
            row.influence.is_finite() && (0.0..=1.0).contains(&row.influence),
            "invalid incursion influence projection"
        );
        incursions.push(keyval(
            &mut graph,
            vec![
                (
                    b"stagingSolarSystemID",
                    Value::Int(i64::from(i32::try_from(row.staging_system_id)?)),
                ),
                (b"influence", Value::Float(row.influence)),
            ],
        ));
    }
    let sov = push(&mut graph, Value::List(sov));
    let incursions = push(&mut graph, Value::List(incursions));
    let a = push(&mut graph, Value::Bytes(b"sovChangesReport".to_vec()));
    let b = push(&mut graph, Value::Bytes(b"incursionReport".to_vec()));
    let state = push(&mut graph, Value::Dict(vec![(a, sov), (b, incursions)]));
    let class = push(&mut graph, Value::Bytes(b"util.KeyVal".to_vec()));
    graph.root = push(&mut graph, Value::Instance { class, state });
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
fn completions_graph(snapshot: &HoloscreenReportsSnapshot, limits: Limits) -> Result<Graph> {
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut rows = Vec::new();
    for row in &snapshot.epic_arc_completions {
        rows.push(keyval(
            &mut graph,
            vec![
                (
                    b"characterID",
                    Value::Int(i64::from(i32::try_from(row.character_id)?)),
                ),
                (
                    b"completionDate",
                    Value::Int(i64::try_from(row.completed_filetime)?),
                ),
            ],
        ));
    }
    graph.root = push(&mut graph, Value::List(rows));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
fn runtime_graph(career: &Graph, epic: &Graph, limits: Limits) -> Result<Graph> {
    ensure!(
        matches!(career.nodes.get(career.root),Some(Value::Dict(groups)) if groups.len()==5),
        "holoscreen career groups incomplete"
    );
    ensure!(
        matches!(epic.nodes.get(epic.root),Some(Value::List(agents)) if !agents.is_empty()),
        "holoscreen epic starters incomplete"
    );
    let mut graph = career.clone();
    let career_root = graph.root;
    let offset = graph.nodes.len();
    let child = |id: usize| -> Result<usize> {
        ensure!(id < epic.nodes.len(), "invalid prepared epic node");
        offset.checked_add(id).context("epic graph offset overflow")
    };
    // One-time combination of the two already validated prepared catalogs.
    // Epic's audited projection is primitive KeyVal/list data; no DBRow arena
    // is copied or relocated from the shared career catalog during an RPC.
    for node in &epic.nodes {
        graph.nodes.push(match node {
            Value::Int(v) => Value::Int(*v),
            Value::Bytes(v) => Value::Bytes(v.clone()),
            Value::List(v) => Value::List(v.iter().map(|id| child(*id)).collect::<Result<_>>()?),
            Value::Dict(v) => Value::Dict(
                v.iter()
                    .map(|(key, value)| Ok((child(*key)?, child(*value)?)))
                    .collect::<Result<_>>()?,
            ),
            Value::Instance { class, state } => Value::Instance {
                class: child(*class)?,
                state: child(*state)?,
            },
            _ => bail!("unexpected prepared epic graph value"),
        });
    }
    let epic_root = child(epic.root)?;
    let a = push(&mut graph, Value::Bytes(b"careerAgents".to_vec()));
    let b = push(&mut graph, Value::Bytes(b"epicArcAgents".to_vec()));
    let state = push(
        &mut graph,
        Value::Dict(vec![(a, career_root), (b, epic_root)]),
    );
    let class = push(&mut graph, Value::Bytes(b"util.KeyVal".to_vec()));
    graph.root = push(&mut graph, Value::Instance { class, state });
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

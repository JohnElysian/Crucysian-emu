//! Selected character's stock aggression-manager read.
use crate::{
    bindings::{AggressionBinding, BoundService, SessionBinding},
    blocking_work::BlockingWork,
    bound_objects::PendingBoundBatch,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    space::SpaceService,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{clock::filetime_now, compatibility::matches_target_marshal_table, simulation_clock::SimulationClock};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy,
    exceptions::PublicError,
    object_refs::build_reference,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{Storage, map_history::HistorySource};
use std::sync::{Arc, OnceLock, Weak};

pub const AGGRESSION_METHODS: &[&str] = &["MachoResolveObject", "MachoBindObject"];
/// What a call on the bound `aggressionMgr` (`Moniker('aggressionMgr', solarsystemID)`,
/// 00767:133-136) asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Query {
    /// `GetCriminalTimeStamps(charID)`: the pilot's aggression entries.
    CriminalTimeStamps,
    /// `CheckLootRightExceptions(containerID)` (00493:322-325): whether taking from
    /// it needs no theft warning; the client caches the answer per container.
    LootRight(u64),
}
pub struct AggressionService {
    storage: Storage,
    work: BlockingWork,
    source: HistorySource,
    clock: Arc<SimulationClock>,
    space: OnceLock<Weak<SpaceService>>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl AggressionService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        source: HistorySource,
        clock: Arc<SimulationClock>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "aggression marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            source,
            clock,
            space: OnceLock::new(),
            strings,
            limits,
        })
    }
    pub(crate) fn install_space(&self, space: &Arc<SpaceService>) -> Result<()> {
        self.space.set(Arc::downgrade(space)).map_err(|_| anyhow::anyhow!("aggression space already installed"))
    }

    /// The answer to `query` (None: a bind without a call), held until it is sent.
    async fn snapshot(
        &self,
        session: &LoginSession,
        binding: &AggressionBinding,
        query: Option<Query>,
    ) -> Result<(Arc<Graph>, crucysian_storage::CharacterPublicationGuard)> {
        binding.validate(session, &self.storage)?;
        let expected = binding.context.profile_arc();
        let (storage, source, limits) = (self.storage.clone(), self.source, self.limits);
        let space = self.space.get().and_then(Weak::upgrade);
        let live = match &space {
            Some(space) if query == Some(Query::CriminalTimeStamps) && expected.is_in_space() => space.aggression(&expected).await?,
            _ => None,
        };
        // An unknown container, or none in a system the pilot flies in, has no
        // exception.
        let loot_right = match (&space, query) {
            (Some(space), Some(Query::LootRight(container))) => space.loot_right(&expected, container).await?.unwrap_or(false),
            _ => false,
        };
        let now = self.clock.now()?;
        let (graph, guard) = self
            .work
            .submit(move || -> Result<_> {
                let (revision, aggression) = match live {
                    Some(aggression) => (None, aggression),
                    None => {
                        let (profile, aggression) = storage.docked_aggression_snapshot(
                            expected.account_id, expected.character_id, expected.context_revision,
                            expected.solar_system_id, source, now,
                        )?;
                        (Some(profile.data_revision), aggression)
                    }
                };
                let graph = match query {
                    Some(Query::CriminalTimeStamps) => {
                        let mut graph = Graph { root: 0, nodes: Vec::new() };
                        graph.root = crate::space::wire::aggression_inner(&mut graph, &aggression);
                        graph
                    }
                    Some(Query::LootRight(_)) => Graph { root: 0, nodes: vec![Value::Bool(loot_right)] },
                    None => Graph { root: 0, nodes: vec![Value::None] },
                };
                encode_legacy(&graph, limits)?;
                let (current, guard) = storage
                    .reserve_character_publication(expected.account_id, expected.character_id)?;
                ensure!(
                    same_inventory_context(&expected, &current)
                        && revision.is_none_or(|revision| current.data_revision == revision),
                    "aggression snapshot changed before publication"
                );
                Ok((Arc::new(graph), guard))
            })?
            .await??;
        binding.validate(session, &self.storage)?;
        Ok((graph, guard))
    }
    fn parse_query(
        &self,
        graph: &Graph,
        method: NodeId,
        args: NodeId,
        kwargs: Option<NodeId>,
        character: u64,
    ) -> Result<Query> {
        keywords(graph, kwargs)?;
        let args = tuple(graph, args)?;
        ensure!(args.len() == 1, "aggression calls take one argument");
        match crate::bulk_service::ascii(graph, method, &self.strings)? {
            b"GetCriminalTimeStamps" => {
                ensure!(
                    integer(graph, args[0])? == i64::try_from(character)?,
                    "aggression character differs from selected owner"
                );
                Ok(Query::CriminalTimeStamps)
            }
            b"CheckLootRightExceptions" => Ok(Query::LootRight(u64::try_from(integer(graph, args[0])?)?)),
            _ => bail!("unsupported aggression method"),
        }
    }
    async fn service(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> Result<ServiceReply> {
        let binding = AggressionBinding::from_session(session)?;
        binding.validate(session, &self.storage)?;
        let g = request.graph();
        keywords(g, request.kwargs())?;
        let args = tuple(g, request.args())?;
        ensure!(
            args.len() == 2
                && integer(g, args[0])?
                    == i64::try_from(binding.context.profile().solar_system_id)?,
            "aggression system binding differs"
        );
        match crate::bulk_service::ascii(g, request.method(), &self.strings)? {
            b"MachoResolveObject" => {
                ensure!(
                    matches!(integer(g, args[1])?, 0 | 1),
                    "invalid aggression resolve query"
                );
                let (_, guard) = self.snapshot(session, &binding, None).await?;
                Ok(ServiceReply::guarded_graph(
                    Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
                    }),
                    guard,
                ))
            }
            b"MachoBindObject" => {
                let query = if matches!(g.nodes.get(args[1]), Some(Value::None)) {
                    None
                } else {
                    let call = request.nested_call(args[1], &self.strings)?;
                    Some(self.parse_query(
                        call.graph(),
                        call.method(),
                        call.args(),
                        call.kwargs(),
                        binding.context.profile().character_id,
                    )?)
                };
                let (graph, guard) = self.snapshot(session, &binding, query).await?;
                let pending = session.bound_objects().reserve_cached(
                    binding.cache_key(),
                    Arc::new(SessionBinding::Aggression(binding)),
                    session.next_bound_reference_id(filetime_now()?)?,
                )?;
                let batch = PendingBoundBatch::new(vec![pending])?;
                let mut graph = (*graph).clone();
                let result = graph.root;
                let (object, id) = batch
                    .references()
                    .next()
                    .context("aggression reference absent")?;
                let object_node = graph.nodes.len();
                graph
                    .nodes
                    .push(Value::Bytes(object.to_string().into_bytes()));
                let id_node = graph.nodes.len();
                graph.nodes.push(Value::Int(i64::try_from(id)?));
                let overlay = build_reference(
                    &graph,
                    object_node,
                    None,
                    id_node,
                    &self.strings,
                    self.limits,
                    8,
                )?;
                graph.nodes.extend(overlay.nodes);
                graph.root = graph.nodes.len();
                graph.nodes.push(Value::Tuple(vec![overlay.root, result]));
                encode_legacy(&graph, self.limits)?;
                let mut reply = ServiceReply::bound(Arc::new(graph), batch)?;
                reply._hold = Some(Arc::new(guard));
                Ok(reply)
            }
            _ => bail!("unsupported aggression service method"),
        }
    }
}
impl ServiceHandler for AggressionService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("aggression requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move { self.service(session, request).await.or_else(recoverable) })
    }
}
impl BoundService for AggressionService {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let result = async {
                let SessionBinding::Aggression(binding) = binding else {
                    bail!("wrong aggression binding")
                };
                let query = self.parse_query(
                    request.graph(),
                    request.method(),
                    request.args(),
                    request.kwargs(),
                    binding.context.profile().character_id,
                )?;
                let (graph, guard) = self.snapshot(session, binding, Some(query)).await?;
                Ok(ServiceReply::guarded_graph(graph, guard))
            }
            .await;
            result.or_else(recoverable)
        })
    }
}
fn recoverable(error: anyhow::Error) -> Result<ServiceReply> {
    if matches!(
        error.downcast_ref::<crucysian_storage::Error>(),
        Some(
            crucysian_storage::Error::PublicationBusy
                | crucysian_storage::Error::PendingDogmaTransition
        )
    ) || matches!(
        error.downcast_ref::<crate::blocking_work::BlockingWorkError>(),
        Some(crate::blocking_work::BlockingWorkError::Busy)
    ) {
        return Err(error);
    }
    Ok(ServiceReply::public_error(PublicError::Unavailable))
}
fn tuple(g: &Graph, node: NodeId) -> Result<&[NodeId]> {
    match g.nodes.get(node) {
        Some(Value::Tuple(v)) => Ok(v),
        _ => bail!("expected tuple"),
    }
}
fn integer(g: &Graph, node: NodeId) -> Result<i64> {
    crate::bulk_service::integer(g.nodes.get(node).context("missing integer")?)
}
fn keywords(g: &Graph, node: Option<NodeId>) -> Result<()> {
    if let Some(node) = node {
        ensure!(
            matches!(g.nodes.get(node),Some(Value::Dict(v)) if v.is_empty()),
            "unexpected keywords"
        );
    }
    Ok(())
}

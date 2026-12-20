//! Stock station-bound reprocessing, with exact prepared rules and resumable
//! material credits. Every changed-inventory turn awaits a real socket write.
use crate::{
    bindings::{BoundService, ReprocessingBinding, SessionBinding},
    blocking_work::{BlockingWork, BlockingWorkError},
    bound_objects::PendingBoundBatch,
    inventory_descriptor::InventoryDescriptorService,
    inventory_service::same_inventory_context,
    login::LoginSession,
    outbound::{
        OutboundHub, OutboundIdentity, SelectedEvent, SelectedIdentity, SelectedReserveError,
    },
    reprocessing_catalog::ReprocessingCatalog,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    skills_service::SkillUpdateWake,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    clock::filetime_now, compatibility::matches_target_marshal_table,
    simulation_clock::SimulationClock,
};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    object_refs::build_reference,
    pack_dbrow_literals,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{
    CharacterPublicationGuard, Storage,
    reprocessing::{
        ActorSnapshot, InputQuote, MAX_INPUTS, MAX_MATERIAL_ROWS, PreparedReprocessing,
        ReprocessingError, ReprocessingReceipt, ReprocessingRequest, SNAPSHOT_PAGE,
    },
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

pub const REPROCESSING_METHODS: &[&str] = &["MachoResolveObject", "MachoBindObject"];
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
#[derive(Debug)]
struct Rejected(PublicError);
impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "reprocessing request rejected: {:?}", self.0)
    }
}
impl std::error::Error for Rejected {}
#[derive(Debug)]
struct Interrupted {
    consumed: u32,
    total: u32,
    delivered_stacks: u32,
}
impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("durable reprocessing remains unfinished")
    }
}
impl std::error::Error for Interrupted {}
enum Action {
    Context,
    Info,
    Quotes(Vec<u64>),
    Process(Vec<u64>),
}
pub struct ReprocessingService {
    storage: Storage,
    work: BlockingWork,
    catalog: Arc<ReprocessingCatalog>,
    descriptor: Arc<InventoryDescriptorService>,
    hub: Arc<OutboundHub>,
    clock: Arc<SimulationClock>,
    updates: Arc<dyn SkillUpdateWake>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl ReprocessingService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        catalog: Arc<ReprocessingCatalog>,
        descriptor: Arc<InventoryDescriptorService>,
        hub: Arc<OutboundHub>,
        clock: Arc<SimulationClock>,
        updates: Arc<dyn SkillUpdateWake>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings) && catalog.uses_storage(&storage)?,
            "reprocessing authority mismatch"
        );
        Ok(Self {
            storage,
            work,
            catalog,
            descriptor,
            hub,
            clock,
            updates,
            strings,
            limits,
        })
    }
    fn request(
        &self,
        session: &LoginSession,
        binding: &ReprocessingBinding,
    ) -> Result<ReprocessingRequest> {
        binding
            .validate(session, &self.storage)
            .map_err(|_| Rejected(PublicError::PermissionDenied))?;
        let p = binding.context.profile();
        Ok(ReprocessingRequest {
            account_id: p.account_id,
            character_id: p.character_id,
            context_revision: p.context_revision,
            station_id: p.docked_station()?,
            active_ship_id: p.ship_item_id,
            effective_filetime: filetime_now()?,
            at_sim_time: self.clock.now()?,
        })
    }
    fn identity(session: &LoginSession) -> OutboundIdentity {
        OutboundIdentity {
            session_id: session.session_id(),
            client_id: session.client_id(),
            account_id: session.account().id,
        }
    }
    async fn prepare(
        &self,
        session: &LoginSession,
        binding: &ReprocessingBinding,
        ids: Vec<u64>,
    ) -> Result<(Arc<ActorSnapshot>, Vec<InputQuote>)> {
        let request = self.request(session, binding)?;
        let (storage, catalog, updates, identity) = (
            self.storage.clone(),
            Arc::clone(&self.catalog),
            Arc::clone(&self.updates),
            Self::identity(session),
        );
        let (actor, quotes) = self
            .work
            .submit(move || -> Result<_> {
                // Settlement and its required updater stay in admitted work,
                // even when the RPC stops awaiting its result.
                let actor = storage
                    .snapshot_reprocessing_inputs(
                        request,
                        vec![],
                        Arc::clone(&catalog.rules),
                        Arc::clone(&catalog.skills),
                        None,
                    )?
                    .actor;
                updates.wake(identity, request.context_revision, &actor.skills)?;
                let mut quotes = Vec::with_capacity(ids.len());
                let mut material_rows = 0_usize;
                for page in ids.chunks(SNAPSHOT_PAGE) {
                    let snapshot = storage.snapshot_reprocessing_inputs(
                        request,
                        page.to_vec(),
                        Arc::clone(&catalog.rules),
                        Arc::clone(&catalog.skills),
                        Some(Arc::clone(&actor)),
                    )?;
                    for item in snapshot.inputs {
                        let quote = snapshot.actor.quote(item)?;
                        material_rows = material_rows
                            .checked_add(quote.recoverables.len())
                            .ok_or(Rejected(PublicError::BadRequest))?;
                        ensure_request(material_rows <= MAX_MATERIAL_ROWS)?;
                        quotes.push(quote);
                    }
                }
                Ok((actor, quotes))
            })?
            .await??;
        binding
            .validate(session, &self.storage)
            .map_err(|_| Rejected(PublicError::PermissionDenied))?;
        Ok((actor, quotes))
    }
    async fn fence(
        &self,
        session: &LoginSession,
        binding: &ReprocessingBinding,
        revision: Option<u64>,
    ) -> Result<CharacterPublicationGuard> {
        let (storage, expected) = (self.storage.clone(), binding.context.profile_arc());
        let guard = self
            .work
            .submit(move || -> Result<_> {
                let (current, guard) = storage
                    .reserve_character_publication(expected.account_id, expected.character_id)?;
                if !same_inventory_context(&expected, &current)
                    || revision.is_some_and(|r| current.data_revision != r)
                {
                    return Err(crucysian_storage::Error::Conflict(
                        "reprocessing publication snapshot changed",
                    )
                    .into());
                }
                Ok(guard)
            })?
            .await??;
        binding
            .validate(session, &self.storage)
            .map_err(|_| Rejected(PublicError::PermissionDenied))?;
        Ok(guard)
    }
    /// Recovery occurs only under an ordered authenticated selected capability.
    /// It does not run an opportunistic background inventory mutation.
    pub async fn resume_pending(&self, session: &LoginSession) -> Result<()> {
        let binding = ReprocessingBinding::from_session(session)?;
        let request = self.request(session, &binding)?;
        let (storage, catalog) = (self.storage.clone(), Arc::clone(&self.catalog.rules));
        let pending = self
            .work
            .submit(move || storage.find_reprocessing(request, None, catalog))?
            .await??;
        if let Some(plan) = pending {
            let progress = Mutex::new((0, 0));
            let result = self
                .drain(session, &binding, Arc::clone(&plan), &progress)
                .await;
            if let Err(error) = result {
                let (consumed, delivered_stacks) = *progress
                    .lock()
                    .map_err(|_| anyhow::anyhow!("reprocessing progress poisoned"))?;
                if consumed > 0 {
                    return Err(Interrupted {
                        consumed,
                        total: plan.total_inputs(),
                        delivered_stacks,
                    }
                    .into());
                }
                let storage = self.storage.clone();
                let aborted = self
                    .work
                    .submit(move || storage.abort_unconsumed_reprocessing(plan))?
                    .await??;
                if aborted.consumed_inputs > 0 {
                    return Err(Interrupted {
                        consumed: aborted.consumed_inputs,
                        total: aborted.total_inputs,
                        delivered_stacks: aborted.delivered_stacks,
                    }
                    .into());
                }
                return Err(error);
            }
        }
        Ok(())
    }
    async fn process(
        &self,
        session: &LoginSession,
        binding: &ReprocessingBinding,
        ids: Vec<u64>,
    ) -> Result<ServiceReply> {
        let progress = Mutex::new((0_u32, 0_u32));
        let total = ids.len() as u32;
        let result = async {
            let request = self.request(session, binding)?;
            let (storage, catalog, requested) = (
                self.storage.clone(),
                Arc::clone(&self.catalog.rules),
                ids.clone(),
            );
            let previous = self
                .work
                .submit(move || storage.find_reprocessing(request, Some(requested), catalog))?
                .await??;
            let plan = if let Some(previous) = previous {
                if !previous.matches_selection(&ids) {
                    return Err(crucysian_storage::Error::Conflict(
                        "another reprocessing selection is pending",
                    )
                    .into());
                }
                previous
            } else {
                let (actor, quotes) = self.prepare(session, binding, ids).await?;
                let plan = Arc::new(PreparedReprocessing::new(&actor, quotes)?);
                let (storage, catalog, prepared) = (
                    self.storage.clone(),
                    Arc::clone(&self.catalog.rules),
                    Arc::clone(&plan),
                );
                self.work
                    .submit(move || storage.begin_reprocessing(prepared, catalog))?
                    .await??;
                plan
            };
            let result = self
                .drain(session, binding, Arc::clone(&plan), &progress)
                .await;
            let consumed = progress
                .lock()
                .map_err(|_| anyhow::anyhow!("reprocessing progress poisoned"))?
                .0;
            if result.is_err() && consumed == 0 {
                let storage = self.storage.clone();
                let aborted = self
                    .work
                    .submit(move || storage.abort_unconsumed_reprocessing(plan))?
                    .await??;
                *progress
                    .lock()
                    .map_err(|_| anyhow::anyhow!("reprocessing progress poisoned"))? =
                    (aborted.consumed_inputs, aborted.delivered_stacks);
            }
            result?;
            let guard = self.fence(session, binding, None).await?;
            Ok::<_, anyhow::Error>(ServiceReply::guarded_graph(
                Arc::new(Graph {
                    root: 0,
                    nodes: vec![Value::None],
                }),
                guard,
            ))
        }
        .await;
        match result {
            Ok(reply) => Ok(reply),
            Err(error) => {
                let (consumed, delivered_stacks) = *progress
                    .lock()
                    .map_err(|_| anyhow::anyhow!("reprocessing progress poisoned"))?;
                if consumed > 0 {
                    return Ok(ServiceReply::user_error(UserError::new(
                        UserErrorCode::ReprocessingPartial,
                        UserErrorArgs::ReprocessingPartial {
                            consumed,
                            total,
                            delivered_stacks,
                        },
                    )?));
                }
                Err(error)
            }
        }
    }
    async fn drain(
        &self,
        session: &LoginSession,
        binding: &ReprocessingBinding,
        plan: Arc<PreparedReprocessing>,
        progress: &Mutex<(u32, u32)>,
    ) -> Result<()> {
        let (storage, prepared) = (self.storage.clone(), Arc::clone(&plan));
        let initial = self
            .work
            .submit(move || storage.reprocessing_progress(prepared))?
            .await??;
        *progress
            .lock()
            .map_err(|_| anyhow::anyhow!("reprocessing progress poisoned"))? =
            (initial.consumed_inputs, initial.delivered_stacks);
        if initial.complete {
            return Ok(());
        }
        let identity = Self::identity(session);
        let selected = SelectedIdentity {
            character_id: binding.context.profile().character_id,
            context_revision: binding.context.profile().context_revision,
        };
        loop {
            self.request(session, binding)?;
            let deadline = tokio::time::Instant::now() + WRITE_TIMEOUT;
            let complete = loop {
                let capacity = self.hub.capacity_revision();
                let (storage, prepared, catalog, hub, descriptor, types, limits) = (
                    self.storage.clone(),
                    Arc::clone(&plan),
                    Arc::clone(&self.catalog.rules),
                    Arc::clone(&self.hub),
                    Arc::clone(&self.descriptor),
                    Arc::clone(&self.catalog.types),
                    self.limits,
                );
                let execution = self
                    .work
                    .submit(move || {
                        let mut execution = storage.execute_reprocessing_turn(
                            prepared,
                            catalog,
                            move |receipt| {
                                let events = inventory_events(receipt, &descriptor, &types, limits)
                                    .map_err(|_| {
                                        ReprocessingError::Storage(
                                            crucysian_storage::Error::Integrity(
                                                "cannot prepare actual reprocessing notification"
                                                    .into(),
                                            ),
                                        )
                                    })?;
                                hub.try_reserve_selected_ack(identity, selected, &events)
                                    .map_err(|e| match e {
                                        SelectedReserveError::Full
                                        | SelectedReserveError::Transition => {
                                            ReprocessingError::PublicationFull
                                        }
                                        _ => ReprocessingError::PublicationUnavailable,
                                    })
                            },
                        )?;
                        // Admitted durable work owns this commit even if the
                        // awaiting RPC is cancelled or its result is dropped.
                        // SQL has committed; no SQL transaction spans this call.
                        let written = execution.publication.take().map(|(publication, written)| {
                            publication.commit();
                            written
                        });
                        Ok::<_, ReprocessingError>((execution.receipt, written))
                    })?
                    .await?;
                match execution {
                    Err(ReprocessingError::PublicationFull) => {
                        if self.hub.live_selected(identity) != Some(selected) {
                            return Err(ReprocessingError::PublicationUnavailable.into());
                        }
                        tokio::time::timeout_at(deadline, self.hub.wait_capacity_change(capacity))
                            .await
                            .map_err(|_| ReprocessingError::PublicationUnavailable)?;
                    }
                    Err(error) => return Err(error.into()),
                    Ok((receipt, written)) => {
                        *progress
                            .lock()
                            .map_err(|_| anyhow::anyhow!("reprocessing progress poisoned"))? =
                            (receipt.consumed_inputs, receipt.delivered_stacks);
                        if let Some(written) = written {
                            let written = tokio::time::timeout_at(deadline, written)
                                .await
                                .map_err(|_| ReprocessingError::PublicationUnavailable)?
                                .map_err(|_| ReprocessingError::PublicationUnavailable)?;
                            if !written {
                                return Err(ReprocessingError::PublicationUnavailable.into());
                            }
                        }
                        break receipt.complete;
                    }
                }
            };
            if complete {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok(())
    }
    async fn projected(
        &self,
        session: &LoginSession,
        binding: &ReprocessingBinding,
        action: Action,
    ) -> Result<ServiceReply> {
        match action {
            Action::Process(ids) => self.process(session, binding, ids).await,
            Action::Context => {
                let guard = self.fence(session, binding, None).await?;
                Ok(ServiceReply::guarded_graph(
                    Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::None],
                    }),
                    guard,
                ))
            }
            Action::Info | Action::Quotes(_) => {
                self.resume_pending(session).await?;
                let ids = match action {
                    Action::Quotes(ids) => ids,
                    _ => vec![],
                };
                let info = ids.is_empty();
                let (actor, quotes) = self.prepare(session, binding, ids).await?;
                let revision = actor.profile.data_revision;
                let limits = self.limits;
                let graph = self
                    .work
                    .submit(move || {
                        if info {
                            info_graph(actor.info, limits)
                        } else {
                            quotes_graph(&quotes, limits)
                        }
                    })?
                    .await??;
                let guard = self.fence(session, binding, Some(revision)).await?;
                Ok(ServiceReply::guarded_graph(Arc::new(graph), guard))
            }
        }
    }
    async fn service(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> Result<ServiceReply> {
        let graph = request.graph();
        keywords(graph, request.kwargs())?;
        let args = tuple(graph, request.args())?;
        ensure_request(args.len() == 2)?;
        let binding = ReprocessingBinding::from_session(session)
            .map_err(|_| Rejected(PublicError::PermissionDenied))?;
        ensure_request(
            integer(graph, args[0])? == i64::try_from(binding.context.profile().docked_station()?)?,
        )?;
        match crate::bulk_service::ascii(graph, request.method(), &self.strings)? {
            b"MachoResolveObject" => {
                ensure_request(matches!(integer(graph, args[1])?, 0 | 1))?;
                let guard = self.fence(session, &binding, None).await?;
                Ok(ServiceReply::guarded_graph(
                    Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
                    }),
                    guard,
                ))
            }
            b"MachoBindObject" => {
                let action = if matches!(graph.nodes.get(args[1]), Some(Value::None)) {
                    Action::Context
                } else {
                    let call = request.nested_call(args[1], &self.strings)?;
                    parse_action(
                        call.graph(),
                        call.method(),
                        call.args(),
                        call.kwargs(),
                        &self.strings,
                        binding.context.profile(),
                    )?
                };
                // Extract the already guarded graph without dropping its hold;
                // ServiceReply's bound helper composes that same guard below.
                let reply = self.projected(session, &binding, action).await?;
                bind_reply(session, binding, reply, &self.strings, self.limits)
            }
            _ => Err(Rejected(PublicError::Unavailable).into()),
        }
    }
}
impl ServiceHandler for ReprocessingService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("reprocessing requires guarded reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move { self.service(session, request).await.or_else(recoverable) })
    }
}
impl BoundService for ReprocessingService {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let SessionBinding::Reprocessing(binding) = binding else {
                return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
            };
            let action = parse_action(
                request.graph(),
                request.method(),
                request.args(),
                request.kwargs(),
                &self.strings,
                binding.context.profile(),
            );
            match action {
                Ok(action) => self.projected(session, binding, action).await,
                Err(error) => Err(error),
            }
            .or_else(recoverable)
        })
    }
}
fn recoverable(error: anyhow::Error) -> Result<ServiceReply> {
    if let Some(partial) = error.downcast_ref::<Interrupted>() {
        return Ok(ServiceReply::user_error(UserError::new(
            UserErrorCode::ReprocessingPartial,
            UserErrorArgs::ReprocessingPartial {
                consumed: partial.consumed,
                total: partial.total,
                delivered_stacks: partial.delivered_stacks,
            },
        )?));
    }
    if let Some(rejected) = error.downcast_ref::<Rejected>() {
        return Ok(ServiceReply::public_error(rejected.0));
    }
    // The processing and recovery paths report committed consumption as a
    // partial result first. For a rolled-back turn dispatch needs the concrete
    // storage error to recognize its bounded publication contention retry.
    let error = match error.downcast::<ReprocessingError>() {
        Ok(ReprocessingError::PublicationFull | ReprocessingError::PublicationUnavailable) => {
            return Ok(ServiceReply::public_error(PublicError::Busy));
        }
        Ok(ReprocessingError::Storage(cause)) => anyhow::Error::new(cause),
        Err(error) => error,
    };
    let public = match error.downcast_ref::<crucysian_storage::Error>() {
        Some(crucysian_storage::Error::Invalid(_)) => Some(PublicError::BadRequest),
        Some(crucysian_storage::Error::NotFound) => Some(PublicError::PermissionDenied),
        Some(crucysian_storage::Error::Conflict(_)) => Some(PublicError::Busy),
        Some(crucysian_storage::Error::IncompleteCharacterProfile) => {
            Some(PublicError::Unavailable)
        }
        _ => None,
    };
    // PublicationBusy, PendingDogmaTransition and bounded-worker Busy retain
    // their typed dispatch handling. Unknown faults are never blanket ACKed.
    if error.downcast_ref::<BlockingWorkError>().is_some() {
        return Err(error);
    }
    match public {
        Some(public) => Ok(ServiceReply::public_error(public)),
        None => Err(error),
    }
}
fn ensure_request(valid: bool) -> Result<()> {
    if !valid {
        return Err(Rejected(PublicError::BadRequest).into());
    }
    Ok(())
}
fn integer(graph: &Graph, node: NodeId) -> Result<i64> {
    crate::bulk_service::integer(
        graph
            .nodes
            .get(node)
            .ok_or(Rejected(PublicError::BadRequest))?,
    )
    .map_err(|_| Rejected(PublicError::BadRequest).into())
}
fn tuple(graph: &Graph, node: NodeId) -> Result<&[NodeId]> {
    match graph.nodes.get(node) {
        Some(Value::Tuple(args)) => Ok(args),
        _ => Err(Rejected(PublicError::BadRequest).into()),
    }
}
fn keywords(graph: &Graph, node: Option<NodeId>) -> Result<()> {
    ensure_request(
        node.is_none_or(|n| matches!(graph.nodes.get(n),Some(Value::Dict(v)) if v.is_empty())),
    )
}
fn item_ids(graph: &Graph, node: NodeId) -> Result<Vec<u64>> {
    let values = match graph.nodes.get(node) {
        Some(Value::List(v) | Value::Tuple(v)) => v,
        _ => return Err(Rejected(PublicError::BadRequest).into()),
    };
    ensure_request(!values.is_empty() && values.len() <= MAX_INPUTS)?;
    let mut ids = values
        .iter()
        .map(|n| {
            let value = integer(graph, *n)?;
            ensure_request(value > 0)?;
            Ok(value as u64)
        })
        .collect::<Result<Vec<_>>>()?;
    ids.sort_unstable();
    ensure_request(!ids.windows(2).any(|p| p[0] == p[1]))?;
    Ok(ids)
}
fn parse_action(
    graph: &Graph,
    method: NodeId,
    args: NodeId,
    kwargs: Option<NodeId>,
    strings: &[Vec<u8>],
    profile: &crucysian_storage::CharacterStateSnapshot,
) -> Result<Action> {
    keywords(graph, kwargs)?;
    let args = tuple(graph, args)?;
    match crate::bulk_service::ascii(graph, method, strings)? {
        b"GetReprocessingInfo" => {
            ensure_request(args.is_empty())?;
            Ok(Action::Info)
        }
        b"GetQuotes" => {
            ensure_request(args.len() == 2)?;
            ensure_request(integer(graph, args[1])? == i64::try_from(profile.ship_item_id)?)?;
            Ok(Action::Quotes(item_ids(graph, args[0])?))
        }
        b"Reprocess" => {
            ensure_request(args.len() == 6)?;
            ensure_request(integer(graph, args[1])? == i64::try_from(profile.docked_station()?)?)?;
            let owner = matches!(graph.nodes.get(args[2]), Some(Value::None))
                || integer(graph, args[2]).is_ok_and(|n| n == profile.character_id as i64);
            let flag = matches!(graph.nodes.get(args[3]), Some(Value::None))
                || integer(graph, args[3]).is_ok_and(|n| n == 4);
            ensure_request(
                owner && flag && matches!(graph.nodes.get(args[4]), Some(Value::Bool(true))),
            )?;
            ensure_request(
                matches!(graph.nodes.get(args[5]),Some(Value::List(v)|Value::Tuple(v)) if v.is_empty()),
            )?;
            Ok(Action::Process(item_ids(graph, args[0])?))
        }
        _ => Err(Rejected(PublicError::Unavailable).into()),
    }
}

use crucysian_protocol::push;
fn info_graph(
    info: crucysian_domain::reprocessing::ReprocessingInfo,
    limits: Limits,
) -> Result<Graph> {
    let mut graph = Graph {
        root: 0,
        nodes: vec![],
    };
    let mut fields = vec![];
    for (name, value) in [
        (b"yield".as_slice(), info.equipment_yield),
        (b"combinedyield".as_slice(), info.combined_yield),
    ] {
        let key = push(&mut graph, Value::Bytes(name.to_vec()));
        let value = push(&mut graph, Value::Float(value));
        fields.push((key, value));
    }
    let key = push(&mut graph, Value::Bytes(b"wetake".to_vec()));
    let rate = push(&mut graph, Value::Float(info.station_take));
    let standing = push(&mut graph, Value::Float(info.effective_standing));
    let values = push(&mut graph, Value::Tuple(vec![rate, standing]));
    fields.push((key, values));
    graph.root = push(&mut graph, Value::Dict(fields));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
fn quotes_graph(quotes: &[InputQuote], limits: Limits) -> Result<Graph> {
    let rows = quotes.iter().map(|q| q.recoverables.len()).sum::<usize>();
    ensure_request(
        quotes.len() <= MAX_INPUTS
            && rows <= MAX_MATERIAL_ROWS
            && rows
                .checked_add(quotes.len().saturating_mul(4))
                .is_some_and(|n| n + 32 <= limits.nodes),
    )?;
    let mut graph = Graph {
        root: 0,
        nodes: Vec::with_capacity(rows + quotes.len() * 4 + 32),
    };
    let class = push(&mut graph, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut columns = vec![];
    for (name, kind) in [
        (b"typeID".as_slice(), 3),
        (b"client".as_slice(), 20),
        (b"station".as_slice(), 20),
        (b"unrecoverable".as_slice(), 20),
    ] {
        let name = push(&mut graph, Value::Bytes(name.to_vec()));
        let kind = push(&mut graph, Value::Int(kind));
        columns.push(push(&mut graph, Value::Tuple(vec![name, kind])));
    }
    let cols = push(&mut graph, Value::Tuple(columns));
    let args = push(&mut graph, Value::Tuple(vec![cols]));
    let data = push(&mut graph, Value::Tuple(vec![class, args]));
    let descriptor = push(
        &mut graph,
        Value::Reduce {
            data,
            list: vec![],
            dict: vec![],
        },
    );
    let rowset = push(&mut graph, Value::Global(b"dbutil.CRowset".to_vec()));
    let rowset = push(&mut graph, Value::Tuple(vec![rowset]));
    let header = push(&mut graph, Value::Bytes(b"header".to_vec()));
    let state = push(&mut graph, Value::Dict(vec![(header, descriptor)]));
    let state = push(&mut graph, Value::Tuple(vec![rowset, state]));
    // An instance names its class with a plain string. A global here makes the
    // client's unmarshal fail with "expected string".
    let keyval = push(&mut graph, Value::Bytes(b"util.KeyVal".to_vec()));
    let recoverables = push(&mut graph, Value::Bytes(b"recoverables".to_vec()));
    let mut output = Vec::with_capacity(quotes.len());
    for quote in quotes {
        let mut rows = Vec::with_capacity(quote.recoverables.len());
        for material in &quote.recoverables {
            // DBRow packs I8 fields before I4, followed by one null bitmap byte.
            let mut raw = [0_u8; 29];
            for (i, value) in [material.client, material.station, material.unrecoverable]
                .into_iter()
                .enumerate()
            {
                raw[i * 8..i * 8 + 8].copy_from_slice(&i64::try_from(value)?.to_le_bytes());
            }
            raw[24..28].copy_from_slice(&i32::try_from(material.type_id)?.to_le_bytes());
            rows.push(push(
                &mut graph,
                Value::DbRow {
                    descriptor,
                    packed: pack_dbrow_literals(&raw, limits.bytes)?,
                    objects: vec![],
                },
            ));
        }
        let rows = push(
            &mut graph,
            Value::NewObj {
                data: state,
                list: rows,
                dict: vec![],
            },
        );
        let values = push(&mut graph, Value::Dict(vec![(recoverables, rows)]));
        let quotevalue = push(
            &mut graph,
            Value::Instance {
                class: keyval,
                state: values,
            },
        );
        let item = push(&mut graph, Value::Int(i64::try_from(quote.input.item_id)?));
        output.push((item, quotevalue));
    }
    graph.root = push(&mut graph, Value::Dict(output));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
fn inventory_events(
    receipt: &ReprocessingReceipt,
    descriptor: &InventoryDescriptorService,
    types: &crate::static_catalog::InventoryTypeCatalog,
    limits: Limits,
) -> Result<Vec<Arc<SelectedEvent>>> {
    type Change = (bool, Option<u64>, Option<u32>, Option<i64>);
    let mut groups: BTreeMap<Change, Vec<crucysian_storage::inventory::InventoryItem>> =
        BTreeMap::new();
    for change in &receipt.changes {
        let new = change.previous_location == 0;
        let key = (
            new,
            (!new && change.current.item.location_id != change.previous_location)
                .then_some(change.previous_location),
            (!new && change.current.flag_id != change.previous_flag)
                .then_some(change.previous_flag),
            (!new && change.current.wire_quantity()? != change.previous_quantity)
                .then_some(change.previous_quantity),
        );
        groups.entry(key).or_default().push(change.current.clone());
    }
    let mut events = vec![];
    for ((new, location, flag, quantity), mut items) in groups {
        items.sort_unstable_by_key(|i| i.item.id);
        let mut graph = descriptor.rowset(types, &items, limits)?;
        let rows = graph.root;
        let mut fields = vec![];
        for (field, value) in [
            (3, location.map(|v| Value::Int(v as i64))),
            (4, flag.map(|v| Value::Int(i64::from(v)))),
            (5, quantity.map(Value::Int)),
        ] {
            if let Some(value) = value {
                let key = push(&mut graph, Value::Int(field));
                let value = push(&mut graph, value);
                fields.push((key, value));
            }
        }
        if new {
            for field in [3, 4] {
                let key = push(&mut graph, Value::Int(field));
                let absent = push(&mut graph, Value::None);
                fields.push((key, absent));
            }
        }
        let change = push(&mut graph, Value::Dict(fields));
        graph.root = push(&mut graph, Value::Tuple(vec![rows, change]));
        encode_legacy(&graph, limits)?;
        events.push(Arc::new(SelectedEvent {
            name: "OnItemsChanged",
            arguments: Arc::new(graph),
        }));
    }
    ensure!(
        !events.is_empty() && events.len() <= 32,
        "invalid reprocessing notification turn"
    );
    Ok(events)
}

fn bind_reply(
    session: &LoginSession,
    binding: ReprocessingBinding,
    mut reply: ServiceReply,
    strings: &[Vec<u8>],
    limits: Limits,
) -> Result<ServiceReply> {
    // Keep the original reply (including its publication hold) alive through
    // the composed bound reply. A public error publishes no bound capability.
    let crate::service_registry::ReplyBody::Graph(graph) = &reply.body else {
        return Ok(reply);
    };
    let pending = session.bound_objects().reserve_cached(
        binding.cache_key(),
        Arc::new(SessionBinding::Reprocessing(binding)),
        session.next_bound_reference_id(filetime_now()?)?,
    )?;
    let batch = PendingBoundBatch::new(vec![pending])?;
    let (id, reference) = batch
        .references()
        .next()
        .context("missing reprocessing bound reference")?;
    let mut graph = (**graph).clone();
    let nested = graph.root;
    let object = push(&mut graph, Value::Bytes(id.to_string().into_bytes()));
    let reference = push(&mut graph, Value::Int(i64::try_from(reference)?));
    let overlay = build_reference(&graph, object, None, reference, strings, limits, 8)?;
    graph.nodes.extend(overlay.nodes);
    graph.root = push(&mut graph, Value::Tuple(vec![overlay.root, nested]));
    encode_legacy(&graph, limits)?;
    ensure!(
        reply.commit.is_none() && reply.session_change.is_none(),
        "unexpected reprocessing reply side effects"
    );
    let mut bound = ServiceReply::bound(Arc::new(graph), batch)?;
    bound._hold = reply._hold.take();
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_registry::ReplyBody;
    use crucysian_storage::Error;

    #[test]
    fn reprocessing_contention_reaches_dispatch_without_losing_partial_progress() -> Result<()> {
        // Dispatch checks the concrete storage error, even for a nested turn.
        for busy in [Error::PublicationBusy, Error::PendingDogmaTransition] {
            let kind = std::mem::discriminant(&busy);
            let error = recoverable(ReprocessingError::Storage(busy).into())
                .err()
                .expect("a rolled back turn remains eligible for contention handling");
            assert_eq!(
                error.downcast_ref::<Error>().map(std::mem::discriminant),
                Some(kind)
            );
        }
        let partial = Interrupted {
            consumed: 32,
            total: 34,
            delivered_stacks: 0,
        };
        let reply = recoverable(partial.into())?;
        let expected = UserError::new(
            UserErrorCode::ReprocessingPartial,
            UserErrorArgs::ReprocessingPartial {
                consumed: 32,
                total: 34,
                delivered_stacks: 0,
            },
        )?;
        assert!(matches!(reply.body, ReplyBody::UserError(actual) if actual == expected));
        assert!(matches!(
            recoverable(ReprocessingError::PublicationFull.into())?.body,
            ReplyBody::PublicError(PublicError::Busy)
        ));
        Ok(())
    }
}

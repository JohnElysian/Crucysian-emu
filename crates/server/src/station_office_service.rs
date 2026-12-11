//! Station office reads that precede the native station-services window.
//! The explicitly initialized, sealed v1 domain has no rentals. Absence of its
//! provenance is an error, never a synthetic successful empty office response.
use crate::{
    bindings::{BoundService, SessionBinding, StationOfficeBinding},
    blocking_work::{BlockingWork, BlockingWorkError},
    bound_objects::PendingBoundBatch,
    inventory_service::same_inventory_context,
    login::LoginSession,
    outbound::{OutboundHub, SelectedIdentity},
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    station_map_service::StationMapService,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{clock::filetime_now, compatibility::matches_target_marshal_table};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    object_refs::build_reference,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{
    CharacterPublicationGuard, Error as StorageError, Storage,
    station_offices::MAX_STATION_OFFICES, station_services::StationServiceRequest,
};
use std::sync::Arc;

pub const STATION_OFFICE_METHODS: &[&str] = &["MachoResolveObject", "MachoBindObject"];
const OFFICE_COLUMNS: crate::wire::Columns = &[
    ("corporationID", crate::wire::Kind::Int),
    ("itemID", crate::wire::Kind::Int),
    ("officeFolderID", crate::wire::Kind::Int),
];
type OfficeDomain = crate::rpc::Docked<crate::corporation_domain::CorporationDomain>;
#[derive(Clone, Copy)]
enum Action {
    Context,
    Own,
    All,
    Available,
    StandingCheck,
    PotentialHomes,
    SetHome(u64),
    SetClone(u32),
}
impl Action {
    fn mutates(self) -> bool {
        matches!(self, Self::SetHome(_) | Self::SetClone(_))
    }
}
pub struct StationOfficeService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    empty: Arc<Graph>,
    npc_capacity: Option<(Arc<StationMapService>, u32)>,
    hub: Option<Arc<OutboundHub>>,
    domain: Option<Arc<OfficeDomain>>,
}
impl StationOfficeService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "station office marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            limits,
            empty: Arc::new(empty_offices(limits)?),
            npc_capacity: None,
            hub: None,
            domain: None,
        })
    }
    pub fn with_outbound(mut self, hub: Arc<OutboundHub>) -> Self {
        self.hub = Some(hub);
        self
    }
    /// Renting, cancelling and moving a headquarters are corporation business.
    pub(crate) fn with_domain(mut self, domain: Arc<OfficeDomain>) -> Self {
        self.domain = Some(domain);
        self
    }
    fn domain(&self) -> Result<&OfficeDomain> {
        self.domain.as_deref().context("corporation domain is not configured")
    }
    /// Stock `SetHomeStation` and `SetCloneTypeID`. A rejection reply when the
    /// target would refuse; the balance event is reserved before the charge commits.
    async fn mutate(
        &self,
        session: &LoginSession,
        binding: &StationOfficeBinding,
        action: Action,
    ) -> Result<Option<ServiceReply>> {
        binding.validate(session, &self.storage)?;
        let hub = self.hub.clone().context("medical events are not configured")?;
        let expected = binding.context.profile_arc();
        let request = StationServiceRequest {
            account_id: expected.account_id,
            character_id: expected.character_id,
            expected_context_revision: expected.context_revision,
            station_id: expected.docked_station()?,
            now_filetime: filetime_now()?,
        };
        let identity = session.outbound_identity();
        let selected = SelectedIdentity {
            character_id: expected.character_id,
            context_revision: expected.context_revision,
        };
        let character = expected.character_id;
        let (storage, limits) = (self.storage.clone(), self.limits);
        let outcome = self
            .work
            .submit(move || {
                let prepare = move |balance: i64| {
                    let event =
                        crate::wallet_transfer_service::balance_event(character, balance, limits)
                            .map_err(|_| StorageError::Invalid("medical balance event"))?;
                    hub.try_reserve_characters_selected(
                        &[character],
                        (identity, selected),
                        move |_| Ok(Arc::clone(&event)),
                    )
                    .map_err(|_| StorageError::PublicationBusy)
                };
                match action {
                    Action::SetHome(station) => storage.set_home_station(request, station, prepare),
                    Action::SetClone(clone) => storage.upgrade_clone_type(request, clone, prepare),
                    _ => Err(StorageError::Invalid("not a medical mutation")),
                }
                .map(|charge| charge.reservation.commit())
            })?
            .await?;
        match outcome {
            Ok(()) => Ok(None),
            Err(StorageError::InsufficientIsk {
                balance_minor,
                amount_minor,
            }) => Ok(Some(ServiceReply::user_error(UserError::new(
                UserErrorCode::NotEnoughMoney,
                UserErrorArgs::InsufficientIsk {
                    balance_minor,
                    amount_minor,
                },
            )?))),
            Err(StorageError::Invalid(_) | StorageError::NotFound) => {
                Ok(Some(ServiceReply::public_error(PublicError::BadRequest)))
            }
            Err(error) => Err(error.into()),
        }
    }
    fn bind_reply(
        &self,
        mut graph: Graph,
        batch: &PendingBoundBatch<SessionBinding>,
    ) -> Result<Graph> {
        let (id, reference) = batch
            .references()
            .next()
            .context("station office reference missing")?;
        let nested = graph.root;
        let object = push(&mut graph, Value::Bytes(id.to_string().into_bytes()));
        let reference = push(&mut graph, Value::Int(i64::try_from(reference)?));
        let overlay = build_reference(
            &graph,
            object,
            None,
            reference,
            &self.strings,
            self.limits,
            8,
        )?;
        graph.nodes.extend(overlay.nodes);
        graph.root = push(&mut graph, Value::Tuple(vec![overlay.root, nested]));
        encode_legacy(&graph, self.limits)?;
        Ok(graph)
    }
    /// Explicit local NPC-station rule, not an inferred value for NULL SDE
    /// officeSlots. The shared map proves station identity and non-conquerability.
    pub fn with_npc_capacity(mut self, map: Arc<StationMapService>, capacity: u32) -> Result<Self> {
        ensure!(
            (1..=i32::MAX as u32).contains(&capacity),
            "NPC office capacity must be a positive 32-bit integer"
        );
        ensure!(
            map.uses_storage(&self.storage),
            "NPC office map authority mismatch"
        );
        self.npc_capacity = Some((map, capacity));
        Ok(self)
    }
    fn binding(
        &self,
        session: &LoginSession,
        graph: &Graph,
        node: NodeId,
    ) -> Result<StationOfficeBinding> {
        let binding = StationOfficeBinding::from_session(session)?;
        binding.validate(session, &self.storage)?;
        ensure!(
            binding.context.profile().station_id.is_some()
                && integer(graph, node)? == i64::try_from(binding.context.profile().docked_station()?)?,
            "station office bind must name current station"
        );
        Ok(binding)
    }
    async fn projected(
        &self,
        session: &LoginSession,
        binding: &StationOfficeBinding,
        action: Action,
    ) -> Result<(Arc<Graph>, CharacterPublicationGuard)> {
        binding.validate(session, &self.storage)?;
        let (storage, expected, empty, capacity, limits) = (
            self.storage.clone(),
            binding.context.profile_arc(),
            Arc::clone(&self.empty),
            self.npc_capacity.clone(),
            self.limits,
        );
        let result = self
            .work
            .submit(move || -> Result<_> {
                if matches!(action, Action::PotentialHomes) {
                    let (map, _) = capacity.context("station facts are not configured")?;
                    let sheet = storage.character_sheet_snapshot(
                        expected.account_id,
                        expected.character_id,
                        expected.context_revision,
                    )?;
                    let graph = Arc::new(potential_homes(
                        &map,
                        expected.docked_station()?,
                        sheet.home_station_id,
                        limits,
                    )?);
                    let (current, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &current)
                            && current.data_revision == sheet.profile.data_revision,
                        "home station context changed before publication"
                    );
                    return Ok((graph, guard));
                }
                if matches!(action, Action::Available) {
                    let (map, capacity) =
                        capacity.context("NPC office capacity is not configured")?;
                    ensure!(
                        map.selected_station_has_npc_capacity_policy(&expected)?,
                        "selected station requires its own office-capacity authority"
                    );
                    let snapshot = storage.station_office_availability_snapshot(
                        expected.account_id,
                        expected.character_id,
                        expected.context_revision,
                        expected.docked_station()?,
                    )?;
                    let available = capacity
                        .checked_sub(snapshot.leased_offices)
                        .context("station office leases exceed configured capacity")?;
                    let graph = Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Int(i64::from(available))],
                    });
                    let (current, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &current)
                            && same_inventory_context(&snapshot.profile, &current)
                            && current.data_revision == snapshot.profile.data_revision,
                        "station office context changed before capacity publication"
                    );
                    return Ok((graph, guard));
                }
                let snapshot = storage.station_offices_snapshot(
                    expected.account_id,
                    expected.character_id,
                    expected.context_revision,
                    expected.docked_station()?,
                    !matches!(action, Action::All),
                    MAX_STATION_OFFICES,
                )?;
                // No player-owned stations exist yet, so there is no access rule to
                // evaluate: a standing check passes by returning.
                let graph = if matches!(action, Action::Context | Action::StandingCheck) {
                    Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::None],
                    })
                } else if snapshot.offices.is_empty() {
                    empty
                } else {
                    Arc::new(
                        crate::wire::rows(
                            OFFICE_COLUMNS,
                            snapshot
                                .offices
                                .iter()
                                .map(|office| {
                                    crate::row![office.corporation_id, office.item_id, office.office_folder_id]
                                })
                                .collect(),
                        )
                        .graph(limits)?,
                    )
                };
                let (current, guard) = storage
                    .reserve_character_publication(expected.account_id, expected.character_id)?;
                ensure!(
                    same_inventory_context(&expected, &current)
                        && same_inventory_context(&snapshot.profile, &current)
                        && current.data_revision == snapshot.profile.data_revision,
                    "station office context changed before publication"
                );
                Ok((graph, guard))
            })?
            .await??;
        binding.validate(session, &self.storage)?;
        Ok(result)
    }
    async fn service(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> Result<ServiceReply> {
        let graph = request.graph();
        keywords(graph, request.kwargs())?;
        let args = tuple(graph, request.args())?;
        ensure!(args.len() == 2, "station office binding arity");
        // A corporation's home screen cancels offices at stations the pilot is not in,
        // and the client asks for a nested method only this domain knows.
        let elsewhere = integer(graph, args[0])? != session_station(session)?;
        let nested_domain = match graph.nodes.get(args[1]) {
            Some(Value::None | Value::Int(_)) | None => false,
            Some(_) => {
                let call = request.nested_call(args[1], &self.strings)?;
                is_domain_method(crate::bulk_service::ascii(call.graph(), call.method(), &self.strings)?)
            }
        };
        if elsewhere || nested_domain {
            return self
                .domain()?
                .moniker(session, request, crate::bindings::BoundServiceKind::Offices, |key| {
                    key.as_int().context("station moniker key")
                })
                .await;
        }
        let binding = self.binding(session, graph, args[0])?;
        match crate::bulk_service::ascii(graph, request.method(), &self.strings)? {
            b"MachoResolveObject" => {
                ensure!(
                    matches!(integer(graph, args[1])?, 0 | 1),
                    "invalid station office resolve query"
                );
                let (_, guard) = self.projected(session, &binding, Action::Context).await?;
                Ok(ServiceReply::guarded_graph(
                    Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
                    }),
                    guard,
                ))
            }
            b"MachoBindObject" => {
                let action = match graph.nodes.get(args[1]) {
                    Some(Value::None) => Action::Context,
                    Some(_) => {
                        let call = request.nested_call(args[1], &self.strings)?;
                        parse_action(
                            call.graph(),
                            call.method(),
                            call.args(),
                            call.kwargs(),
                            &self.strings,
                        )?
                    }
                    None => bail!("missing nested station office call"),
                };
                if action.mutates() {
                    // Prove the bound reply can be built before charging for it.
                    let pending = session.bound_objects().reserve_cached(
                        binding.cache_key(),
                        Arc::new(SessionBinding::StationOffice(
                            StationOfficeBinding::from_session(session)?,
                        )),
                        session.next_bound_reference_id(filetime_now()?)?,
                    )?;
                    let batch = PendingBoundBatch::new(vec![pending])?;
                    let graph = self.bind_reply(
                        Graph {
                            root: 0,
                            nodes: vec![Value::None],
                        },
                        &batch,
                    )?;
                    if let Some(rejection) = self.mutate(session, &binding, action).await? {
                        return Ok(rejection);
                    }
                    return ServiceReply::bound(Arc::new(graph), batch);
                }
                let (graph, guard) = self.projected(session, &binding, action).await?;
                let pending = session.bound_objects().reserve_cached(
                    binding.cache_key(),
                    Arc::new(SessionBinding::StationOffice(binding)),
                    session.next_bound_reference_id(filetime_now()?)?,
                )?;
                let batch = PendingBoundBatch::new(vec![pending])?;
                let graph = self.bind_reply((*graph).clone(), &batch)?;
                ServiceReply::bound_guarded(Arc::new(graph), batch, guard)
            }
            _ => bail!("unsupported station office service method"),
        }
    }
    async fn bound(
        &self,
        session: &LoginSession,
        binding: &StationOfficeBinding,
        request: &ObjectRequest,
    ) -> Result<ServiceReply> {
        let name = crate::bulk_service::ascii(request.graph(), request.method(), &self.strings)?;
        if is_domain_method(name) {
            let name = String::from_utf8_lossy(name).into_owned();
            let args = crate::wire::Args::read(request.graph(), request.args(), request.kwargs(), &self.strings)?;
            let station = i64::try_from(binding.context.profile().docked_station()?)?;
            return self.domain()?.run(session, name, args, station).await;
        }
        let action = parse_action(
            request.graph(),
            request.method(),
            request.args(),
            request.kwargs(),
            &self.strings,
        )?;
        if action.mutates() {
            return Ok(self
                .mutate(session, binding, action)
                .await?
                .unwrap_or_else(|| {
                    ServiceReply::graph(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::None],
                    }))
                }));
        }
        let (graph, guard) = self.projected(session, binding, action).await?;
        Ok(ServiceReply::guarded_graph(graph, guard))
    }
}
/// A clone contract moves only to the station the pilot is docked in. The
/// current contract is listed too, so the stock picker can show and refuse it.
fn potential_homes(
    map: &StationMapService,
    current: u64,
    home: u64,
    limits: Limits,
) -> Result<Graph> {
    let mut graph = Graph {
        root: 0,
        nodes: vec![],
    };
    let mut rows = vec![];
    let stations = if current == home {
        vec![current]
    } else {
        vec![current, home]
    };
    for station in stations {
        let facts = map
            .station_facts(station)
            .context("home station is absent from the verified map")?;
        let mut fields = vec![];
        for (name, value) in [
            (b"stationID".as_slice(), i64::try_from(station)?),
            (b"typeID", i64::from(facts.type_id())),
            (b"serviceMask", i64::from(facts.service_mask())),
        ] {
            let key = push(&mut graph, Value::Bytes(name.to_vec()));
            let value = push(&mut graph, Value::Int(value));
            fields.push((key, value));
        }
        let class = push(&mut graph, Value::Bytes(b"util.KeyVal".to_vec()));
        let state = push(&mut graph, Value::Dict(fields));
        rows.push(push(&mut graph, Value::Instance { class, state }));
    }
    graph.root = push(&mut graph, Value::List(rows));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
impl ServiceHandler for StationOfficeService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("station office capability requires reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            self.service(session, request)
                .await
                .or_else(recoverable_error)
        })
    }
}
impl BoundService for StationOfficeService {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            match binding {
                SessionBinding::StationOffice(binding) => self
                    .bound(session, binding, request)
                    .await
                    .or_else(recoverable_error),
                _ => Ok(ServiceReply::public_error(PublicError::PermissionDenied)),
            }
        })
    }
}
fn recoverable_error(error: anyhow::Error) -> Result<ServiceReply> {
    if matches!(
        error.downcast_ref::<crucysian_storage::Error>(),
        Some(
            crucysian_storage::Error::PublicationBusy
                | crucysian_storage::Error::PendingDogmaTransition
        )
    ) || matches!(
        error.downcast_ref::<BlockingWorkError>(),
        Some(BlockingWorkError::Busy)
    ) {
        return Err(error);
    }
    Ok(ServiceReply::public_error(PublicError::Unavailable))
}
fn is_domain_method(name: &[u8]) -> bool {
    matches!(
        name,
        b"GetQuoteForRentingAnOffice"
            | b"RentOffice"
            | b"CancelRentOfOffice"
            | b"MoveCorpHQHere"
            | b"DoesPlayersCorpHaveJunkAtStation"
            | b"GetQuoteForGettingCorpJunkBack"
            | b"PayForReturnOfCorpJunk"
    )
}
fn session_station(session: &LoginSession) -> Result<i64> {
    Ok(i64::try_from(
        crate::bindings::SelectedContext::from_session(session)?
            .profile()
            .docked_station()?,
    )?)
}
fn tuple(graph: &Graph, node: NodeId) -> Result<&[NodeId]> {
    match graph.nodes.get(node) {
        Some(Value::Tuple(args)) => Ok(args),
        _ => bail!("expected tuple"),
    }
}
fn integer(graph: &Graph, node: NodeId) -> Result<i64> {
    match graph.nodes.get(node) {
        Some(value @ (Value::Int(_) | Value::Long(_))) => crate::bulk_service::integer(value),
        _ => bail!("expected integer"),
    }
}
fn keywords(graph: &Graph, node: Option<NodeId>) -> Result<()> {
    if let Some(node) = node {
        ensure!(
            matches!(graph.nodes.get(node),Some(Value::Dict(args)) if args.is_empty()),
            "station office methods take no keywords"
        );
    }
    Ok(())
}
fn parse_action(
    graph: &Graph,
    method: NodeId,
    args: NodeId,
    kwargs: Option<NodeId>,
    strings: &[Vec<u8>],
) -> Result<Action> {
    keywords(graph, kwargs)?;
    let name = crate::bulk_service::ascii(graph, method, strings)?;
    if name == b"DoStandingCheckForStationService" {
        let args = tuple(graph, args)?;
        ensure!(args.len() == 1, "station service check takes one service");
        integer(graph, args[0])?;
        return Ok(Action::StandingCheck);
    }
    if matches!(name, b"SetHomeStation" | b"SetCloneTypeID") {
        let args = tuple(graph, args)?;
        ensure!(args.len() == 1, "medical change takes one argument");
        let value = crate::bulk_service::integer(
            graph.nodes.get(args[0]).context("medical change argument")?,
        )?;
        return Ok(if name == b"SetHomeStation" {
            Action::SetHome(u64::try_from(value)?)
        } else {
            Action::SetClone(u32::try_from(value)?)
        });
    }
    ensure!(
        tuple(graph, args)?.is_empty(),
        "station office reads take no arguments"
    );
    match name {
        b"GetCorporateStationOffice" => Ok(Action::Own),
        b"GetStationOffices" => Ok(Action::All),
        b"GetNumberOfUnrentedOffices" => Ok(Action::Available),
        b"GetPotentialHomeStations" => Ok(Action::PotentialHomes),
        _ => bail!("unsupported station office read"),
    }
}
use crucysian_protocol::push;
fn empty_offices(limits: Limits) -> Result<Graph> {
    let mut graph = Graph {
        root: 0,
        nodes: vec![],
    };
    let class = push(&mut graph, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut columns = vec![];
    for (name, kind) in [
        (b"corporationID".as_slice(), 3),
        (b"itemID".as_slice(), 20),
        (b"officeFolderID".as_slice(), 20),
    ] {
        let name = push(&mut graph, Value::Bytes(name.to_vec()));
        let kind = push(&mut graph, Value::Int(kind));
        columns.push(push(&mut graph, Value::Tuple(vec![name, kind])));
    }
    let columns = push(&mut graph, Value::Tuple(columns));
    let args = push(&mut graph, Value::Tuple(vec![columns]));
    let data = push(&mut graph, Value::Tuple(vec![class, args]));
    let descriptor = push(
        &mut graph,
        Value::Reduce {
            data,
            list: vec![],
            dict: vec![],
        },
    );
    let class = push(&mut graph, Value::Global(b"dbutil.CRowset".to_vec()));
    let class = push(&mut graph, Value::Tuple(vec![class]));
    let header = push(&mut graph, Value::Bytes(b"header".to_vec()));
    let state = push(&mut graph, Value::Dict(vec![(header, descriptor)]));
    let data = push(&mut graph, Value::Tuple(vec![class, state]));
    graph.root = push(
        &mut graph,
        Value::NewObj {
            data,
            list: vec![],
            dict: vec![],
        },
    );
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

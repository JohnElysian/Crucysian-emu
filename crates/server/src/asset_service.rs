//! Personal Assets: the target's global inventory moniker on `charMgr`
//! (00299:393-397), keyed `(charID, const.containerGlobal)`. Every answer comes from
//! the in-memory item index. Snapshots share prepared chunks; encoding still scales
//! with the returned rows. Commit hooks gate reads until a coherent batch is
//! published; cold latency remains acceptance work. The client caches each answer for five minutes
//! (00299:527), so no reply holds a publication fence.
use crate::{
    bindings::{AssetsBinding, BoundService, SessionBinding},
    bound_objects::PendingBoundBatch,
    inventory_descriptor::InventoryDescriptorService,
    item_index::{ItemIndex, PreparedRows, RowSnapshot},
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{clock::filetime_now, compatibility::matches_target_marshal_table};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy,
    exceptions::PublicError,
    object_refs::build_reference,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{
    Storage,
    docked_inventory::{MAX_STATION, MIN_STATION},
};
use std::sync::Arc;

pub const ASSET_METHODS: &[&str] = &["MachoResolveObject", "MachoBindObject"];
/// Target `const.containerGlobal`.
const CONTAINER_GLOBAL: i64 = 10_002;

enum Action {
    Bind,
    Items(Option<u64>),
    Stations,
    Blueprints(Option<i64>),
    /// Corporation assets are outside the selected personal inventory.
    Unavailable,
}

pub struct AssetService {
    storage: Storage,
    index: Arc<ItemIndex>,
    descriptor: Arc<InventoryDescriptorService>,
    factory: Arc<crate::manufacturing::Manufacturing>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl AssetService {
    pub(crate) fn new(
        storage: Storage,
        index: Arc<ItemIndex>,
        descriptor: Arc<InventoryDescriptorService>,
        factory: Arc<crate::manufacturing::Manufacturing>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "assets marshal table mismatch"
        );
        Ok(Self {
            storage,
            index,
            descriptor,
            factory,
            strings,
            limits,
        })
    }
    fn rows(&self, owner: u64, station: Option<u64>) -> Result<Option<RowSnapshot>> {
        Ok(match station {
            Some(station) if (MIN_STATION as u64..MAX_STATION as u64).contains(&station) => {
                Some(self.index.location(owner, station)?)
            }
            Some(_) => None,
            None => Some(self.index.all_stations(owner)?),
        })
    }
    fn stations(&self, owner: u64) -> Result<Graph> {
        let rows = self
            .index
            .stations(owner)?
            .into_iter()
            .map(|(station, count)| Ok(vec![i64::try_from(station)?, i64::try_from(count)?]))
            .collect::<Result<Vec<_>>>()?;
        let mut graph = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        graph.root = crate::jump_clone_service::rowset(
            &mut graph,
            &[b"stationID", b"itemCount"],
            &rows,
            self.limits,
        )?;
        encode_legacy(&graph, self.limits)?;
        Ok(graph)
    }

    fn parse(&self, g: &Graph, method: NodeId, args: NodeId) -> Result<Action> {
        let args = tuple(g, args)?;
        Ok(
            match crate::bulk_service::ascii(g, method, &self.strings)? {
                b"List" if args.is_empty() => Action::Items(None),
                b"ListStationItems" if args.len() == 1 => {
                    Action::Items(Some(u64::try_from(integer(g, args[0])?)?))
                }
                b"ListStations" if args.len() == 2 => {
                    if truth(g, args[1])? {
                        Action::Unavailable
                    } else if truth(g, args[0])? {
                        Action::Blueprints(None)
                    } else {
                        Action::Stations
                    }
                }
                b"ListStationBlueprintItems" if args.len() == 3 => {
                    let station = integer(g, args[0])?;
                    if station != integer(g, args[1])? || truth(g, args[2])?
                        || !(MIN_STATION..MAX_STATION).contains(&station) {
                        Action::Unavailable
                    } else {
                        Action::Blueprints(Some(station))
                    }
                }
                _ => bail!("unsupported assets method"),
            },
        )
    }

    async fn perform(
        &self,
        session: &LoginSession,
        binding: &AssetsBinding,
        action: Action,
    ) -> Result<ServiceReply> {
        binding.validate(session, &self.storage)?;
        let owner = binding.context.profile_arc().character_id;
        Ok(match action {
            Action::Bind => ServiceReply::graph(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::None],
            })),
            Action::Unavailable => ServiceReply::public_error(PublicError::Unavailable),
            Action::Blueprints(station) => self.factory.prints(binding.context.profile(), station).await?,
            Action::Items(station) => match self
                .index
                .read_consistent(owner, || self.rows(owner, station))
                .await?
            {
                Some(rows) => {
                    if rows.rows() >= 1024 {
                        eprintln!(
                            "asset snapshot: owner={owner} station={station:?} rows={} prepared_chunks=true",
                            rows.rows()
                        );
                    }
                    ServiceReply::rows(self.index.plain_reply(rows))
                }
                None => ServiceReply::public_error(PublicError::PermissionDenied),
            },
            Action::Stations => ServiceReply::graph(Arc::new(
                self.index.read_consistent(owner, || self.stations(owner)).await?,
            )),
        })
    }

    async fn service(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> Result<ServiceReply> {
        let g = request.graph();
        let args = tuple(g, request.args())?;
        ensure!(args.len() == 2, "assets binding arity");
        let binding = AssetsBinding::from_session(session)?;
        let key = tuple(g, args[0])?;
        ensure!(key.len() == 2, "assets binding key");
        if integer(g, key[0])? != i64::try_from(binding.context.profile().character_id)?
            || integer(g, key[1])? != CONTAINER_GLOBAL
        {
            return Ok(ServiceReply::public_error(PublicError::Unavailable));
        }
        match crate::bulk_service::ascii(g, request.method(), &self.strings)? {
            b"MachoResolveObject" => Ok(ServiceReply::graph(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
            }))),
            b"MachoBindObject" => {
                let action = if matches!(g.nodes.get(args[1]), Some(Value::None)) {
                    Action::Bind
                } else {
                    let call = request.nested_call(args[1], &self.strings)?;
                    self.parse(call.graph(), call.method(), call.args())?
                };
                let reply = self.perform(session, &binding, action).await?;
                use crate::service_registry::ReplyBody;
                if !matches!(reply.body, ReplyBody::Graph(_) | ReplyBody::Rows(_)) {
                    return Ok(reply);
                }
                let pending = session.bound_objects().reserve_cached(
                    binding.cache_key(),
                    Arc::new(SessionBinding::Assets(AssetsBinding::from_session(
                        session,
                    )?)),
                    session.next_bound_reference_id(filetime_now()?)?,
                )?;
                let batch = PendingBoundBatch::new(vec![pending])?;
                let (object, id) = batch.references().next().context("assets reference")?;
                let wrap = |graph: &mut Graph| -> Result<()> {
                    let result = graph.root;
                    let object_node = graph.nodes.len();
                    graph
                        .nodes
                        .push(Value::Bytes(object.to_string().into_bytes()));
                    let id_node = graph.nodes.len();
                    graph.nodes.push(Value::Int(i64::try_from(id)?));
                    let overlay = build_reference(
                        graph,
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
                    Ok(())
                };
                match reply.body {
                    ReplyBody::Rows(rows) => {
                        let template =
                            self.descriptor.wrapped_rowset_template(self.limits, wrap)?;
                        ServiceReply::bound_rows(
                            PreparedRows {
                                template: Arc::new(template),
                                rows: rows.rows,
                            },
                            batch,
                        )
                    }
                    ReplyBody::Graph(base) => {
                        let mut graph = (*base).clone();
                        wrap(&mut graph)?;
                        encode_legacy(&graph, self.limits)?;
                        ServiceReply::bound(Arc::new(graph), batch)
                    }
                    _ => bail!("assets reply shape"),
                }
            }
            _ => bail!("unsupported assets service method"),
        }
    }
}
fn tuple(g: &Graph, node: NodeId) -> Result<&[NodeId]> {
    match g.nodes.get(node) {
        Some(Value::Tuple(values)) => Ok(values),
        _ => bail!("assets arguments must be a tuple"),
    }
}
fn integer(g: &Graph, node: NodeId) -> Result<i64> {
    crate::bulk_service::integer(g.nodes.get(node).context("assets argument missing")?)
}
fn truth(g: &Graph, node: NodeId) -> Result<bool> {
    match g.nodes.get(node) {
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::Int(value)) => Ok(*value != 0),
        _ => bail!("invalid assets flag"),
    }
}

impl ServiceHandler for AssetService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("assets binding requires reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(self.service(session, request))
    }
}
impl BoundService for AssetService {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let SessionBinding::Assets(binding) = binding else {
                bail!("wrong service for bound assets capability");
            };
            let g = request.graph();
            let action = self.parse(g, request.method(), request.args())?;
            self.perform(session, binding, action).await
        })
    }
}

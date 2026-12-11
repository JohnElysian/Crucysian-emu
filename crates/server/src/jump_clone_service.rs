//! Jump-clone state from the owner's initialized clone authority.
//! Station installation and destruction preserve fees, skills, standing and
//! implant custody. Clone travel remains part of the shared space transfer work.
use crate::{
    bindings::{BoundService, JumpCloneBinding, SessionBinding},
    blocking_work::BlockingWork,
    bound_objects::PendingBoundBatch,
    inventory_service::same_inventory_context,
    login::LoginSession,
    outbound::{OutboundHub, SelectedEvent, SelectedIdentity},
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    clock::filetime_now,
    compatibility::{matches_target_marshal_table, sha256_matches_hex},
};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy,
    object_refs::build_reference,
    pack_dbrow_literals,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{Storage, character_jump_clones::JumpCloneSnapshot};
use std::sync::Arc;

pub const JUMP_CLONE_METHODS: &[&str] = &["MachoResolveObject", "MachoBindObject"];
const GROUP_SOLAR_SYSTEM: i64 = 5;
const GROUP_STATION: i64 = 15;
pub struct JumpCloneService {
    storage: Storage,
    work: BlockingWork,
    types: Arc<InventoryTypeCatalog>,
    outbound: Arc<OutboundHub>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl JumpCloneService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        types: Arc<InventoryTypeCatalog>,
        outbound: Arc<OutboundHub>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings) && types.matches_storage(&storage)?,
            "jump clone authority mismatch"
        );
        Ok(Self {
            storage,
            work,
            types,
            outbound,
            strings,
            limits,
        })
    }
    fn parse_read(
        &self,
        g: &Graph,
        method: NodeId,
        args: NodeId,
        kwargs: Option<NodeId>,
    ) -> Result<bool> {
        keywords(g, kwargs)?;
        let method = crate::bulk_service::ascii(g, method, &self.strings)?;
        ensure!(
            matches!(method, b"GetCloneState" | b"GetPriceForClone"),
            "unsupported jump clone method"
        );
        ensure!(tuple(g, args)?.is_empty(), "clone read takes no arguments");
        Ok(method == b"GetPriceForClone")
    }
    async fn snapshot(
        &self,
        session: &LoginSession,
        binding: &JumpCloneBinding,
        read: bool,
    ) -> Result<(Arc<Graph>, crucysian_storage::CharacterPublicationGuard)> {
        binding.validate(session, &self.storage)?;
        let expected = binding.context.profile_arc();
        let (storage, types, limits) = (self.storage.clone(), Arc::clone(&self.types), self.limits);
        let captured = Arc::clone(&expected);
        let (graph, guard) = self
            .work
            .submit(move || -> Result<_> {
                let snapshot = storage.jump_clone_snapshot(
                    captured.account_id,
                    captured.character_id,
                    captured.context_revision,
                )?;
                ensure!(
                    same_inventory_context(&captured, &snapshot.profile),
                    "jump clone selected context changed"
                );
                ensure!(
                    snapshot.profile.catalog_generation == types.generation()
                        && sha256_matches_hex(
                            &snapshot.profile.catalog_manifest_sha256,
                            types.manifest_sha256()
                        ),
                    "jump clone publication changed"
                );
                for (_, item) in &snapshot.implants {
                    let item_type = types.classify(item.item.type_id)?;
                    ensure!(
                        item_type.category_id == 20 && item_type.group_id != 303,
                        "invalid dormant clone implant type"
                    );
                }
                let graph = if read {
                    project(&snapshot, limits)?
                } else {
                    Graph {
                        root: 0,
                        nodes: vec![Value::None],
                    }
                };
                encode_legacy(&graph, limits)?;
                let (current, guard) = storage
                    .reserve_character_publication(captured.account_id, captured.character_id)?;
                if !same_inventory_context(&captured, &current)
                    || snapshot.profile.data_revision != current.data_revision
                {
                    return Err(crucysian_storage::Error::PublicationBusy.into());
                }
                Ok((Arc::new(graph), guard))
            })?
            .await??;
        binding.validate(session, &self.storage)?;
        Ok((graph, guard))
    }
    async fn service(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> Result<ServiceReply> {
        let binding = JumpCloneBinding::from_session(session)?;
        binding.validate(session, &self.storage)?;
        let g = request.graph();
        keywords(g, request.kwargs())?;
        let args = tuple(g, request.args())?;
        ensure!(args.len() == 2, "jump clone moniker arguments");
        let moniker = tuple(g, args[0])?;
        // The character sheet reads the owner's clones wherever the pilot is.
        // The target selects the solar-system or station moniker (00571:41–45).
        let profile = binding.context.profile();
        let (location, group) = match profile.station_id {
            Some(station) => (station, GROUP_STATION),
            None => (profile.solar_system_id, GROUP_SOLAR_SYSTEM),
        };
        ensure!(
            moniker.len() == 2
                && integer(g, moniker[0])? == i64::try_from(location)?
                && integer(g, moniker[1])? == group,
            "jump clone location moniker differs"
        );
        match crate::bulk_service::ascii(g, request.method(), &self.strings)? {
            b"MachoResolveObject" => {
                ensure!(
                    matches!(integer(g, args[1])?, 0 | 1),
                    "invalid jump clone resolve query"
                );
                let (_, guard) = self.snapshot(session, &binding, false).await?;
                Ok(ServiceReply::guarded_graph(
                    Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
                    }),
                    guard,
                ))
            }
            b"MachoBindObject" => {
                let read = if matches!(g.nodes.get(args[1]), Some(Value::None)) {
                    false
                } else {
                    let call = request.nested_call(args[1], &self.strings)?;
                    let price =
                        self.parse_read(call.graph(), call.method(), call.args(), call.kwargs())?;
                    !price
                };
                let (mut graph, guard) = self.snapshot(session, &binding, read).await?;
                if !read && !matches!(g.nodes.get(args[1]), Some(Value::None)) {
                    graph = Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Float(100_000.0)],
                    });
                }
                let pending = session.bound_objects().reserve_cached(
                    binding.cache_key(),
                    Arc::new(SessionBinding::JumpClone(binding)),
                    session.next_bound_reference_id(filetime_now()?)?,
                )?;
                let batch = PendingBoundBatch::new(vec![pending])?;
                let mut graph = (*graph).clone();
                let result = graph.root;
                let (object, id) = batch
                    .references()
                    .next()
                    .context("jump clone reference absent")?;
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
            _ => bail!("unsupported jump clone service method"),
        }
    }
}
impl ServiceHandler for JumpCloneService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("jump clone requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move { self.service(session, request).await })
    }
}
impl BoundService for JumpCloneService {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let SessionBinding::JumpClone(binding) = binding else {
                bail!("wrong jump clone binding")
            };
            let g = request.graph();
            keywords(g, request.kwargs())?;
            let args = tuple(g, request.args())?;
            match crate::bulk_service::ascii(g, request.method(), &self.strings)? {
                b"GetCloneState" => {
                    ensure!(args.is_empty(), "clone state takes no arguments");
                    let (graph, guard) = self.snapshot(session, binding, true).await?;
                    Ok(ServiceReply::guarded_graph(graph, guard))
                }
                b"GetPriceForClone" => {
                    ensure!(args.is_empty(), "clone quote arity");
                    binding.validate(session, &self.storage)?;
                    Ok(ServiceReply::graph(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Float(100_000.0)],
                    })))
                }
                b"InstallCloneInStation" => {
                    ensure!(args.is_empty(), "clone installation arity");
                    binding.validate(session, &self.storage)?;
                    // Every station has the jump clone facility: the client adds
                    // stationServiceJumpCloneFacility to each station's mask (00736:87).
                    // Standing and skill rules are the storage transaction's.
                    let profile = binding.context.profile_arc();
                    let db = self.storage.clone();
                    let hub = Arc::clone(&self.outbound);
                    let identity = session.outbound_identity();
                    let selected = SelectedIdentity {
                        character_id: profile.character_id,
                        context_revision: profile.context_revision,
                    };
                    let limits = self.limits;
                    let result = self
                        .work
                        .submit(move || {
                            db.install_station_jump_clone(
                                profile.account_id,
                                profile.character_id,
                                profile.context_revision,
                                filetime_now().map_err(|_| {
                                    crucysian_storage::Error::Invalid("clone clock")
                                })?,
                                move |_, balance| {
                                    let events = [
                                        SelectedEvent {
                                            name: "OnJumpCloneCacheInvalidated",
                                            arguments: Arc::new(
                                                crate::wire::Out::Tuple(vec![])
                                                    .graph(limits)
                                                    .map_err(|_| {
                                                        crucysian_storage::Error::Invalid(
                                                            "clone notification",
                                                        )
                                                    })?,
                                            ),
                                        },
                                        SelectedEvent {
                                            name: "OnAccountChange",
                                            arguments: Arc::new(
                                                crate::wire::Out::Tuple(vec![
                                                    "cash".into(),
                                                    (selected.character_id as i64).into(),
                                                    crate::wire::Out::Float(balance as f64 / 100.0),
                                                ])
                                                .graph(limits)
                                                .map_err(|_| {
                                                    crucysian_storage::Error::Invalid(
                                                        "clone wallet notification",
                                                    )
                                                })?,
                                            ),
                                        },
                                    ]
                                    .into_iter()
                                    .map(Arc::new)
                                    .collect::<Vec<_>>();
                                    hub.try_reserve_selected_at(identity, selected, &events)
                                        .map_err(|_| crucysian_storage::Error::PublicationBusy)
                                },
                            )
                        })?
                        .await?;
                    match result {
                        Ok(publication) => {
                            publication.commit();
                            Ok(ServiceReply::graph(Arc::new(Graph {
                                root: 0,
                                nodes: vec![Value::None],
                            })))
                        }
                        Err(crucysian_storage::Error::Refused(key)) => Ok(ServiceReply::user_error(
                            crucysian_protocol::exceptions::UserError::new(
                                crucysian_protocol::exceptions::UserErrorCode::Named(key),
                                crucysian_protocol::exceptions::UserErrorArgs::None,
                            )?,
                        )),
                        Err(crucysian_storage::Error::JumpCloneLimit { have, max }) => {
                            Ok(ServiceReply::user_error(
                                crucysian_protocol::exceptions::UserError::new(
                                    crucysian_protocol::exceptions::UserErrorCode::Named(
                                        "JumpCharStoringMaxClones",
                                    ),
                                    crucysian_protocol::exceptions::UserErrorArgs::Counts {
                                        names: ["have", "max"],
                                        values: [have, max],
                                    },
                                )?,
                            ))
                        }
                        // The client has no message for this standing rule, so it stays
                        // our own text (the 8.0 threshold is CCP's, see docs/SOURCES.md).
                        Err(crucysian_storage::Error::Invalid("jump clone requires standing 8")) => {
                            Ok(ServiceReply::user_error(
                                crucysian_protocol::exceptions::UserError::new(
                                    crucysian_protocol::exceptions::UserErrorCode::CustomInfo,
                                    crucysian_protocol::exceptions::UserErrorArgs::Info(
                                        "Installing a jump clone requires personal or corporation standing of at least 8.0 with this station's owner.",
                                    ),
                                )?,
                            ))
                        }
                        Err(crucysian_storage::Error::InsufficientIsk {
                            balance_minor,
                            amount_minor,
                        }) => Ok(ServiceReply::user_error(
                            crucysian_protocol::exceptions::UserError::new(
                                crucysian_protocol::exceptions::UserErrorCode::NotEnoughMoney,
                                crucysian_protocol::exceptions::UserErrorArgs::InsufficientIsk {
                                    balance_minor,
                                    amount_minor,
                                },
                            )?,
                        )),
                        Err(error) => Err(error.into()),
                    }
                }
                b"DestroyInstalledClone" => {
                    ensure!(args.len() == 1, "clone destruction requires one ID");
                    let clone = integer(g, args[0])?;
                    ensure!(clone > 0, "invalid jump clone ID");
                    binding.validate(session, &self.storage)?;
                    let profile = binding.context.profile_arc();
                    let identity = session.outbound_identity();
                    let expected = SelectedIdentity {
                        character_id: profile.character_id,
                        context_revision: profile.context_revision,
                    };
                    let storage = self.storage.clone();
                    let outbound = Arc::clone(&self.outbound);
                    let publication = self
                        .work
                        .submit(move || -> Result<_> {
                            Ok(storage.destroy_empty_jump_clone(
                                identity.account_id,
                                expected.character_id,
                                expected.context_revision,
                                clone as u64,
                                move || {
                                    let event = Arc::new(SelectedEvent {
                                        name: "OnJumpCloneCacheInvalidated",
                                        arguments: Arc::new(Graph {
                                            root: 0,
                                            nodes: vec![Value::Tuple(vec![])],
                                        }),
                                    });
                                    outbound
                                        .reserve_selected_at(identity, expected, &[event])
                                        .map_err(|_| {
                                            crucysian_storage::Error::Conflict(
                                                "jump clone notification unavailable",
                                            )
                                        })
                                },
                            )?)
                        })?
                        .await??;
                    publication.commit();
                    binding.validate(session, &self.storage)?;
                    Ok(ServiceReply::graph(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::None],
                    })))
                }
                _ => bail!("unsupported bound jump clone method"),
            }
        })
    }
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
    if let Some(n) = node {
        ensure!(
            matches!(g.nodes.get(n),Some(Value::Dict(v)) if v.is_empty()),
            "unexpected keywords"
        );
    }
    Ok(())
}
use crucysian_protocol::push;
pub(crate) fn rowset(
    g: &mut Graph,
    columns: &[&[u8]],
    rows: &[Vec<i64>],
    limits: Limits,
) -> Result<NodeId> {
    let class = push(g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut desc = Vec::new();
    for name in columns {
        let name = push(g, Value::Bytes(name.to_vec()));
        let kind = push(g, Value::Int(20));
        desc.push(push(g, Value::Tuple(vec![name, kind])));
    }
    let desc = push(g, Value::Tuple(desc));
    let args = push(g, Value::Tuple(vec![desc]));
    let ctor = push(g, Value::Tuple(vec![class, args]));
    let descriptor = push(
        g,
        Value::Reduce {
            data: ctor,
            list: vec![],
            dict: vec![],
        },
    );
    let cls = push(g, Value::Global(b"dbutil.CRowset".to_vec()));
    let cls = push(g, Value::Tuple(vec![cls]));
    let key = push(g, Value::Bytes(b"header".to_vec()));
    let state = push(g, Value::Dict(vec![(key, descriptor)]));
    let data = push(g, Value::Tuple(vec![cls, state]));
    let mut encoded = Vec::new();
    for row in rows {
        ensure!(row.len() == columns.len(), "invalid clone row");
        let mut raw = Vec::new();
        for value in row {
            raw.extend_from_slice(&value.to_le_bytes());
        }
        raw.resize(raw.len() + columns.len().div_ceil(8), 0);
        let packed = pack_dbrow_literals(&raw, limits.bytes)?;
        encoded.push(push(
            g,
            Value::DbRow {
                descriptor,
                packed,
                objects: vec![],
            },
        ));
    }
    Ok(push(
        g,
        Value::NewObj {
            data,
            list: encoded,
            dict: vec![],
        },
    ))
}
fn project(snapshot: &JumpCloneSnapshot, limits: Limits) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let clones = snapshot
        .clones
        .iter()
        .map(|x| {
            Ok(vec![
                i64::try_from(x.clone_id)?,
                i64::try_from(x.location_id)?,
            ])
        })
        .collect::<Result<Vec<_>>>()?;
    let implants = snapshot
        .implants
        .iter()
        .map(|(id, item)| Ok(vec![i64::try_from(*id)?, i64::try_from(item.item.type_id)?]))
        .collect::<Result<Vec<_>>>()?;
    let clones = rowset(&mut g, &[b"jumpCloneID", b"locationID"], &clones, limits)?;
    let implants = rowset(&mut g, &[b"jumpCloneID", b"typeID"], &implants, limits)?;
    let last = push(
        &mut g,
        match snapshot.last_jump {
            Some(v) => Value::Int(i64::try_from(v)?),
            None => Value::None,
        },
    );
    let mut fields = Vec::new();
    for (name, value) in [
        (b"clones".as_slice(), clones),
        (b"implants", implants),
        (b"timeLastJump", last),
    ] {
        let key = push(&mut g, Value::Bytes(name.to_vec()));
        fields.push((key, value));
    }
    let state = push(&mut g, Value::Dict(fields));
    let class = push(&mut g, Value::Bytes(b"util.KeyVal".to_vec()));
    g.root = push(&mut g, Value::Instance { class, state });
    encode_legacy(&g, limits)?;
    Ok(g)
}

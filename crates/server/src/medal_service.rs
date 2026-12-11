//! Owned medal reads and recipient visibility changes. Corporate issuance is
//! unavailable until its wallet, roles and fee authority are implemented.
use crate::{
    blocking_work::BlockingWork,
    inventory_service::same_inventory_context,
    login::LoginSession,
    outbound::{OutboundHub, SelectedEvent, SelectedIdentity},
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::{matches_target_marshal_table, sha256_matches_hex};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, pack_dbrow_literals, resolve_bytes, rpc::ServiceRequest,
};
use crucysian_storage::{Storage, character_medals::MedalSnapshot};
use std::sync::Arc;
pub const MEDAL_METHODS: &[&str] = &["GetMedalsReceived", "SetMedalStatus"];

pub struct MedalService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    types: Arc<InventoryTypeCatalog>,
    outbound: Arc<OutboundHub>,
    limits: Limits,
}
impl MedalService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        types: Arc<InventoryTypeCatalog>,
        outbound: Arc<OutboundHub>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings) && types.matches_storage(&storage)?,
            "medal authority mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            types,
            outbound,
            limits,
        })
    }
}
impl ServiceHandler for MedalService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("medal service requires guarded reply") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "medal session authority mismatch"
            );
            let graph = request.graph();
            let method = match graph.nodes.get(request.method()) {
                Some(Value::Unicode(s)) => s.as_bytes(),
                _ => resolve_bytes(graph, request.method(), &self.strings)?,
            };
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs),Some(Value::Dict(v)) if v.is_empty()),
                    "medal method takes no keywords"
                );
            }
            let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
                bail!("invalid medal arguments")
            };
            let selected = session
                .selected_character()?
                .context("medal service requires selected character")?;
            match method {
                b"GetMedalsReceived" => {
                    ensure!(args.len() == 1, "medal lookup requires a character");
                    let character = crate::bulk_service::integer(
                        graph
                            .nodes
                            .get(args[0])
                            .context("missing medal character")?,
                    )?;
                    ensure!(character > 0, "invalid medal character");
                    let character = character as u64;
                    let (storage, expected, types, limits) = (
                        self.storage.clone(),
                        Arc::clone(&selected),
                        Arc::clone(&self.types),
                        self.limits,
                    );
                    let (result, guard, target_guard) = self
                        .work
                        .submit(move || -> Result<_> {
                            let snapshot = storage.medal_snapshot(
                                expected.account_id,
                                expected.character_id,
                                expected.context_revision,
                                character,
                            )?;
                            ensure!(
                                same_inventory_context(&expected, &snapshot.profile),
                                "medal selection changed"
                            );
                            ensure!(
                                snapshot.target_profile.catalog_generation == types.generation()
                                    && sha256_matches_hex(
                                        &snapshot.target_profile.catalog_manifest_sha256,
                                        types.manifest_sha256()
                                    ),
                                "medal publication changed"
                            );
                            let result = Arc::new(medal_pair(&snapshot, limits)?);
                            let target_guard = if snapshot.target_profile.character_id
                                != snapshot.profile.character_id
                            {
                                let target = &snapshot.target_profile;
                                let (current, guard) = storage.reserve_character_publication(
                                    target.account_id,
                                    target.character_id,
                                )?;
                                if !same_inventory_context(target, &current)
                                    || target.data_revision != current.data_revision
                                {
                                    return Err(crucysian_storage::Error::PublicationBusy.into());
                                }
                                Some(guard)
                            } else {
                                None
                            };
                            let (current, guard) = storage.reserve_character_publication(
                                expected.account_id,
                                expected.character_id,
                            )?;
                            if !same_inventory_context(&expected, &current)
                                || snapshot.profile.data_revision != current.data_revision
                            {
                                return Err(crucysian_storage::Error::PublicationBusy.into());
                            }
                            Ok((result, guard, target_guard))
                        })?
                        .await??;
                    ensure!(
                        session
                            .selected_character()?
                            .is_some_and(|p| Arc::ptr_eq(&p, &selected)),
                        "medal selection revoked"
                    );
                    let mut reply = ServiceReply::graph(result);
                    reply._hold = Some(Arc::new((guard, target_guard)));
                    Ok(reply)
                }
                b"SetMedalStatus" => {
                    ensure!(args.len() == 1, "medal status requires a dictionary");
                    let Some(Value::Dict(entries)) = graph.nodes.get(args[0]) else {
                        bail!("invalid medal status dictionary")
                    };
                    ensure!(
                        !entries.is_empty() && entries.len() <= 4096,
                        "invalid medal status size"
                    );
                    let mut changes = Vec::with_capacity(entries.len());
                    for (key, value) in entries {
                        let medal = crate::bulk_service::integer(
                            graph.nodes.get(*key).context("missing medal ID")?,
                        )?;
                        let status = crate::bulk_service::integer(
                            graph.nodes.get(*value).context("missing medal status")?,
                        )?;
                        ensure!(
                            medal > 0 && (1..=3).contains(&status),
                            "invalid medal status"
                        );
                        changes.push((medal as u64, status as u8));
                    }
                    let identity = session.outbound_identity();
                    let expected = SelectedIdentity {
                        character_id: selected.character_id,
                        context_revision: selected.context_revision,
                    };
                    let (storage, outbound) = (self.storage.clone(), Arc::clone(&self.outbound));
                    let publication = self
                        .work
                        .submit(move || -> Result<_> {
                            Ok(storage.set_medal_status(
                                identity.account_id,
                                expected.character_id,
                                expected.context_revision,
                                changes,
                                move || {
                                    let event = Arc::new(SelectedEvent {
                                        name: "OnMedalStatusChanged",
                                        arguments: Arc::new(Graph {
                                            root: 0,
                                            nodes: vec![Value::Tuple(vec![])],
                                        }),
                                    });
                                    outbound
                                        .reserve_selected_at(identity, expected, &[event])
                                        .map_err(|_| {
                                            crucysian_storage::Error::Conflict(
                                                "medal notification unavailable",
                                            )
                                        })
                                },
                            )?)
                        })?
                        .await??;
                    publication.commit();
                    ensure!(
                        session
                            .selected_character()?
                            .is_some_and(|p| Arc::ptr_eq(&p, &selected)),
                        "medal selection revoked"
                    );
                    Ok(ServiceReply::graph(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::None],
                    })))
                }
                _ => bail!("unsupported medal method"),
            }
        })
    }
}
use crucysian_protocol::push;
/// The target's CFilterRowset inherits dict.get(key); util.FilterRowset does not.
fn rowset(
    g: &mut Graph,
    headers: &[(&[u8], i64)],
    rows: Vec<Vec<Value>>,
    limits: Limits,
) -> Result<usize> {
    let descriptor_class = push(g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut columns = Vec::with_capacity(headers.len());
    for (name, kind) in headers {
        let name = push(g, Value::Bytes(name.to_vec()));
        let kind = push(g, Value::Int(*kind));
        columns.push(push(g, Value::Tuple(vec![name, kind])));
    }
    let columns = push(g, Value::Tuple(columns));
    let args = push(g, Value::Tuple(vec![columns]));
    let ctor = push(g, Value::Tuple(vec![descriptor_class, args]));
    let descriptor = push(
        g,
        Value::Reduce {
            data: ctor,
            list: vec![],
            dict: vec![],
        },
    );
    let class = push(g, Value::Global(b"dbutil.CRowset".to_vec()));
    let class = push(g, Value::Tuple(vec![class]));
    let key = push(g, Value::Bytes(b"header".to_vec()));
    let state = push(g, Value::Dict(vec![(key, descriptor)]));
    let data = push(g, Value::Tuple(vec![class, state]));
    let mut encoded = Vec::with_capacity(rows.len());
    for row in rows {
        ensure!(row.len() == headers.len(), "invalid medal row width");
        let mut raw = Vec::with_capacity(headers.len() * 8 + headers.len().div_ceil(8));
        let mut objects = Vec::new();
        for ((_, kind), value) in headers.iter().zip(row) {
            match (*kind, value) {
                (20, Value::Int(value)) => raw.extend_from_slice(&value.to_le_bytes()),
                (130, Value::Unicode(value)) => objects.push(push(g, Value::Unicode(value))),
                _ => bail!("invalid medal cell type"),
            }
        }
        raw.resize(raw.len() + headers.len().div_ceil(8), 0);
        let packed = pack_dbrow_literals(&raw, limits.bytes)?;
        encoded.push(push(
            g,
            Value::DbRow {
                descriptor,
                packed,
                objects,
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
fn medal_pair(snapshot: &MedalSnapshot, limits: Limits) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let awards = snapshot
        .awards
        .iter()
        .map(|a| {
            vec![
                Value::Int(a.medal_id),
                Value::Int(a.status),
                Value::Unicode(a.title.clone()),
                Value::Unicode(a.description.clone()),
                Value::Int(a.issued_filetime),
                Value::Int(a.issuer_id),
                Value::Unicode(a.reason.clone()),
            ]
        })
        .collect();
    let graphics = snapshot
        .graphics
        .iter()
        .map(|a| {
            vec![
                Value::Int(a.medal_id),
                Value::Int(a.part),
                Value::Int(a.layer),
                Value::Unicode(a.graphic.clone()),
                Value::Int(a.color),
            ]
        })
        .collect();
    let awards = rowset(
        &mut g,
        &[
            (b"medalID", 20),
            (b"status", 20),
            (b"title", 130),
            (b"description", 130),
            (b"date", 20),
            (b"issuerID", 20),
            (b"reason", 130),
        ],
        awards,
        limits,
    )?;
    let graphics = rowset(
        &mut g,
        &[
            (b"medalID", 20),
            (b"part", 20),
            (b"layer", 20),
            (b"graphic", 130),
            (b"color", 20),
        ],
        graphics,
        limits,
    )?;
    g.root = push(&mut g, Value::Tuple(vec![awards, graphics]));
    encode_legacy(&g, limits)?;
    Ok(g)
}

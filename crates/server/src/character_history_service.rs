//! Actual employment and CONCORD security-history reads.
use crate::{
    blocking_work::BlockingWork,
    corporation_registry::NpcCorporationCatalog,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy, exceptions::PublicError, rpc::ServiceRequest,
};
use crucysian_storage::{Storage, character_histories::SecurityEvent};
use std::sync::Arc;

pub const EMPLOYMENT_METHODS: &[&str] = &["GetEmploymentRecord"];
pub const SECURITY_HISTORY_METHODS: &[&str] = &["GetStandingTransactions"];
pub struct EmploymentHistoryService {
    storage: Storage,
    work: BlockingWork,
    catalog: Arc<NpcCorporationCatalog>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
pub struct SecurityHistoryService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl EmploymentHistoryService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        catalog: Arc<NpcCorporationCatalog>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "employment marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            catalog,
            strings,
            limits,
        })
    }
}
impl SecurityHistoryService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "security marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            limits,
        })
    }
}
impl ServiceHandler for EmploymentHistoryService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("employment requires selected reply lifecycle") })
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
            let selected = session
                .selected_character()?
                .context("employment requires selection")?;
            let g = request.graph();
            ensure!(
                crate::bulk_service::ascii(g, request.method(), &self.strings)?
                    == b"GetEmploymentRecord",
                "employment method"
            );
            keywords(g, request.kwargs())?;
            let a = tuple(g, request.args())?;
            ensure!(a.len() == 1, "employment arity");
            let target = positive(g, a[0])?;
            let (storage, catalog, limits, expected) = (
                self.storage.clone(),
                Arc::clone(&self.catalog),
                self.limits,
                Arc::clone(&selected),
            );
            let result = self
                .work
                .submit(move || -> Result<_> {
                    let snapshot = storage.employment_history_snapshot(
                        expected.account_id,
                        expected.character_id,
                        expected.context_revision,
                        target,
                    )?;
                    // NPC corporations carry their deletion state in the client's own
                    // catalog; player corporations carry it in their authority row.
                    let deleted = |corporation: u64| -> Result<bool> {
                        if let Some(deleted) = catalog.corporation_deleted(corporation) {
                            return Ok(deleted);
                        }
                        let id = i64::try_from(corporation)?;
                        ensure!(
                            crucysian_domain::ids::is_player_corporation(id),
                            "employment references unsupported corporation deletion authority"
                        );
                        let rows = storage.read_rows(
                            "SELECT deleted FROM player_corporations WHERE corporation_id=?1",
                            vec![rusqlite::types::Value::Integer(id)],
                        )?;
                        match rows.first().and_then(|row| row.first()) {
                            Some(rusqlite::types::Value::Integer(flag)) => Ok(*flag != 0),
                            _ => anyhow::bail!("employment references an unknown player corporation"),
                        }
                    };
                    let mut graph = Graph {
                        root: 0,
                        nodes: vec![],
                    };
                    let class = push(&mut graph, Value::Bytes(b"util.KeyVal".to_vec()));
                    let mut rows = Vec::new();
                    for entry in snapshot.entries {
                        let mut fields = Vec::new();
                        for (name, value) in [
                            (
                                "corporationID",
                                Value::Int(i64::try_from(entry.corporation_id)?),
                            ),
                            ("startDate", Value::Int(i64::try_from(entry.start_date)?)),
                            ("deleted", Value::Bool(deleted(entry.corporation_id)?)),
                        ] {
                            let key = push(&mut graph, Value::Bytes(name.as_bytes().to_vec()));
                            let value = push(&mut graph, value);
                            fields.push((key, value));
                        }
                        let state = push(&mut graph, Value::Dict(fields));
                        rows.push(push(&mut graph, Value::Instance { class, state }));
                    }
                    graph.root = push(&mut graph, Value::List(rows));
                    encode_legacy(&graph, limits)?;
                    let target_guard = if target != expected.character_id {
                        let (now, guard) = storage
                            .reserve_character_publication(snapshot.target.account_id, target)?;
                        ensure!(
                            same_inventory_context(&snapshot.target, &now)
                                && snapshot.target.data_revision == now.data_revision,
                            "employment target changed"
                        );
                        Some(guard)
                    } else {
                        None
                    };
                    let (now, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &now)
                            && same_inventory_context(&snapshot.caller, &now)
                            && now.data_revision == snapshot.caller.data_revision,
                        "employment caller changed"
                    );
                    Ok((Arc::new(graph), guard, target_guard))
                })?
                .await?;
            match result {
                Ok((graph, guard, target_guard)) => {
                    if !session
                        .selected_character()?
                        .is_some_and(|current| Arc::ptr_eq(&selected, &current))
                    {
                        return Ok(ServiceReply::public_error(PublicError::Unavailable));
                    }
                    let mut reply = ServiceReply::guarded_graph(graph, guard);
                    if let Some(target_guard) = target_guard {
                        let selected_hold = reply
                            ._hold
                            .take()
                            .context("employment publication missing")?;
                        reply._hold = Some(Arc::new((selected_hold, target_guard)));
                    }
                    Ok(reply)
                }
                Err(error) => recoverable(error),
            }
        })
    }
}
impl ServiceHandler for SecurityHistoryService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("security history requires selected reply lifecycle") })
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
            let selected = session
                .selected_character()?
                .context("security history requires selection")?;
            let g = request.graph();
            ensure!(
                crate::bulk_service::ascii(g, request.method(), &self.strings)?
                    == b"GetStandingTransactions",
                "security history method"
            );
            keywords(g, request.kwargs())?;
            let a = tuple(g, request.args())?;
            ensure!(a.len() == 6, "standing transaction arity");
            // This authority covers incoming personal NPC relationships only.
            let from = optional(g, a[0])?.map(u32::try_from).transpose()?;
            let direction = u8::try_from(integer(g, a[2])?)?;
            ensure!(
                positive(g, a[1])? == selected.character_id
                    && direction <= 1
                    && from.is_none_or(crucysian_domain::ids::is_npc),
                "standing history authority unavailable"
            );
            let before = optional(g, a[3])?;
            let event_type = optional(g, a[4])?.map(u32::try_from).transpose()?;
            let time = optional(g, a[5])?;
            let (storage, expected, limits) =
                (self.storage.clone(), Arc::clone(&selected), self.limits);
            let result = self
                .work
                .submit(move || -> Result<_> {
                    let snapshot = storage.security_history_snapshot(
                        expected.account_id,
                        expected.character_id,
                        expected.context_revision,
                        from,
                        direction,
                        before,
                        event_type,
                        time,
                    )?;
                    let graph = security_graph(&snapshot.events, expected.character_id, limits)?;
                    let (now, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &now)
                            && same_inventory_context(&snapshot.profile, &now)
                            && now.data_revision == snapshot.profile.data_revision,
                        "security history changed"
                    );
                    Ok((Arc::new(graph), guard))
                })?
                .await?;
            match result {
                Ok((graph, guard)) => {
                    if !session
                        .selected_character()?
                        .is_some_and(|current| Arc::ptr_eq(&selected, &current))
                    {
                        return Ok(ServiceReply::public_error(PublicError::Unavailable));
                    }
                    Ok(ServiceReply::guarded_graph(graph, guard))
                }
                Err(error) => recoverable(error),
            }
        })
    }
}
fn security_graph(events: &[SecurityEvent], character: u64, limits: Limits) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let class = push(&mut g, Value::Bytes(b"util.KeyVal".to_vec()));
    let mut rows = Vec::new();
    for e in events {
        let opt = |v: Option<u64>| -> Result<Value> {
            Ok(match v {
                Some(v) => Value::Int(i64::try_from(v)?),
                None => Value::None,
            })
        };
        let fields = [
            ("eventID", Value::Int(i64::try_from(e.event_id)?)),
            ("eventDateTime", Value::Int(i64::try_from(e.occurred)?)),
            ("eventTypeID", Value::Int(i64::from(e.event_type))),
            ("fromID", Value::Int(i64::try_from(e.from_id)?)),
            ("toID", Value::Int(i64::try_from(character)?)),
            ("modification", Value::Float(e.modification)),
            ("int_1", opt(e.int_1)?),
            ("int_2", opt(e.int_2)?),
            ("int_3", opt(e.int_3)?),
            ("msg", Value::Unicode(e.message.clone())),
        ];
        let mut pairs = Vec::new();
        for (name, value) in fields {
            let key = push(&mut g, Value::Bytes(name.as_bytes().to_vec()));
            let value = push(&mut g, value);
            pairs.push((key, value));
        }
        let state = push(&mut g, Value::Dict(pairs));
        rows.push(push(&mut g, Value::Instance { class, state }));
    }
    g.root = push(&mut g, Value::List(rows));
    encode_legacy(&g, limits)?;
    Ok(g)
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
fn positive(g: &Graph, node: NodeId) -> Result<u64> {
    let value = integer(g, node)?;
    ensure!(value > 0, "invalid identity");
    Ok(value as u64)
}
fn optional(g: &Graph, node: NodeId) -> Result<Option<u64>> {
    match g.nodes.get(node) {
        Some(Value::None) => Ok(None),
        Some(_) => Ok(Some(positive(g, node)?)),
        None => bail!("missing optional value"),
    }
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
use crucysian_protocol::push;

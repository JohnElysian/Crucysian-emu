//! Personal insurance, bound to the selected account and current station.
use crate::{
    bindings::{BoundService, InsuranceBinding, SessionBinding},
    blocking_work::BlockingWork,
    bound_objects::PendingBoundBatch,
    insurance_catalog::InsuranceCatalog,
    inventory_service::same_inventory_context,
    login::LoginSession,
    outbound::{OutboundHub, SelectedIdentity},
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    clock::filetime_now, compatibility::matches_target_marshal_table, insurance::InsurancePrice,
};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    object_refs::build_reference,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{
    Storage,
    insurance::{InsuranceContract, InsuranceRequest},
};
use std::{collections::BTreeMap, sync::Arc};

pub const INSURANCE_METHODS: &[&str] = &[
    "MachoResolveObject",
    "MachoBindObject",
    "GetContractForShip",
    "GetInsurancePrice",
    "GetContracts",
];
pub struct InsuranceService {
    storage: Storage,
    work: BlockingWork,
    catalog: Arc<InsuranceCatalog>,
    outbound: Arc<OutboundHub>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
#[derive(Clone, Copy)]
enum MutationOutcome {
    Completed,
    Existing,
    Insufficient(i64, i64),
}

#[derive(Clone, Copy)]
enum Action {
    Context,
    Contract(u64),
    Price(u32),
    Contracts,
    /// Insuring a corporation-owned ship: contracts are owned by characters only.
    Corporate,
    /// The corporation's insurance contracts, which the window asks for whenever the
    /// pilot holds an accountant role (00666:93).
    CorporateContracts,
    Purchase(u64, f64, bool),
    Cancel(u64),
}
impl InsuranceService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        catalog: Arc<InsuranceCatalog>,
        outbound: Arc<OutboundHub>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "insurance marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            catalog,
            outbound,
            strings,
            limits,
        })
    }
    fn parse(
        &self,
        g: &Graph,
        method: NodeId,
        args: NodeId,
        kwargs: Option<NodeId>,
    ) -> Result<Action> {
        let Some(Value::Tuple(args)) = g.nodes.get(args) else {
            bail!("insurance arguments")
        };
        let mut kw = BTreeMap::new();
        if let Some(n) = kwargs {
            let Some(Value::Dict(items)) = g.nodes.get(n) else {
                bail!("insurance keywords")
            };
            ensure!(items.len() <= 4, "insurance keyword count");
            for &(k, v) in items {
                ensure!(
                    kw.insert(crate::bulk_service::ascii(g, k, &self.strings)?, v)
                        .is_none(),
                    "duplicate insurance keyword"
                );
            }
        }
        let name = crate::bulk_service::ascii(g, method, &self.strings)?;
        let names: &[&[u8]] = match name {
            b"GetContractForShip" => &[b"itemID"],
            b"GetInsurancePrice" => &[b"typeID"],
            b"GetContracts" => &[b"isCorp"],
            b"InsureShip" => &[b"itemID", b"amount", b"isCorpItem", b"voidOld"],
            b"UnInsureShip" => &[b"itemID"],
            _ => bail!("unsupported insurance method"),
        };
        ensure!(args.len() <= names.len(), "insurance argument count");
        let mut v = Vec::new();
        for (i, n) in names.iter().enumerate() {
            let key = kw.remove(*n);
            ensure!(
                i >= args.len() || key.is_none(),
                "duplicate insurance argument"
            );
            v.push(args.get(i).copied().or(key));
        }
        ensure!(kw.is_empty(), "unknown insurance keyword");
        let num = |n: Option<NodeId>| -> Result<u64> {
            let n = n.context("missing insurance argument")?;
            let v =
                crate::bulk_service::integer(g.nodes.get(n).context("missing insurance node")?)?;
            ensure!(v > 0, "invalid insurance identity");
            Ok(v as u64)
        };
        let flag = |n: Option<NodeId>| -> Result<bool> {
            match n.map(|n| g.nodes.get(n)) {
                None
                | Some(Some(Value::None))
                | Some(Some(Value::Bool(false)))
                | Some(Some(Value::Int(0))) => Ok(false),
                Some(Some(Value::Bool(true))) | Some(Some(Value::Int(1))) => Ok(true),
                _ => bail!("invalid insurance flag"),
            }
        };
        Ok(match name {
            b"GetContractForShip" => Action::Contract(num(v[0])?),
            b"GetInsurancePrice" => Action::Price(u32::try_from(num(v[0])?)?),
            b"GetContracts" => {
                if flag(v[0])? {
                    Action::CorporateContracts
                } else {
                    Action::Contracts
                }
            }
            b"UnInsureShip" => Action::Cancel(num(v[0])?),
            b"InsureShip" => {
                let id = num(v[0])?;
                let quote = match g.nodes.get(v[1].context("missing quote")?) {
                    Some(Value::Float(v)) => *v,
                    Some(Value::Int(v)) => *v as f64,
                    _ => bail!("invalid insurance quote"),
                };
                if flag(v[2])? {
                    Action::Corporate
                } else {
                    Action::Purchase(id, quote, flag(v[3])?)
                }
            }
            _ => unreachable!(),
        })
    }
    async fn projected(
        &self,
        session: &LoginSession,
        binding: &InsuranceBinding,
        action: Action,
    ) -> Result<ServiceReply> {
        binding.validate(session, &self.storage)?;
        if matches!(action, Action::Corporate) {
            return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
        }
        // Contracts belong to characters, so a corporation holds none: the true answer is
        // the empty list, in the same shape as a pilot's.
        if matches!(action, Action::CorporateContracts) {
            return Ok(ServiceReply::graph(Arc::new(contracts_graph(&[]))));
        }
        // A catalog read: the window asks once per type, so it stays off the writer.
        // No price means uninsurable, and the target client lists only prices above
        // zero (00666:89); purchase still refuses an unpriced hull.
        if let Action::Price(type_id) = action {
            let price = match self.catalog.publication().price(type_id) {
                Some(InsurancePrice::Positive(cents)) => cents as f64 / 100.0,
                Some(InsurancePrice::ExplicitZero) | None => 0.0,
            };
            return Ok(ServiceReply::graph(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::Float(price)],
            })));
        }
        let expected = binding.context.profile_arc();
        let captured = Arc::clone(&expected);
        let request = InsuranceRequest {
            account_id: expected.account_id,
            character_id: expected.character_id,
            expected_context_revision: expected.context_revision,
            station_id: expected.docked_station()?,
            now_filetime: filetime_now()?,
        };
        let (storage, catalog, hub, limits) = (
            self.storage.clone(),
            Arc::clone(&self.catalog),
            Arc::clone(&self.outbound),
            self.limits,
        );
        let identity = session.outbound_identity();
        let selected = SelectedIdentity {
            character_id: expected.character_id,
            context_revision: expected.context_revision,
        };
        if matches!(action, Action::Purchase(..) | Action::Cancel(..)) {
            let result=self.work.submit(move || -> Result<MutationOutcome> {
                let lease_hub = Arc::clone(&hub);
                let reserve = move || lease_hub.try_reserve_selected_at(identity,selected,&[]).map_err(|_|crucysian_storage::Error::Conflict("insurance selected lease ended"));
                match action {
                    Action::Purchase(ship,quote,replace) => {
                        let pubhub=Arc::clone(&hub);
                        let result=storage.purchase_personal_insurance(request,ship,quote,replace,catalog.publication(),move |purchase| {
                            let actor=reserve()?;
                            let event=crate::wallet_transfer_service::balance_event(purchase.profile.character_id,purchase.balance_minor,limits).map_err(|e|crucysian_storage::Error::Integrity(format!("insurance balance event: {e:#}")))?;
                            let publication=pubhub.try_reserve_characters_selected(&[purchase.profile.character_id],(identity,selected),move |_| Ok(Arc::clone(&event))).map_err(|_|crucysian_storage::Error::Conflict("insurance publication unavailable"))?;
                            Ok((actor,publication))
                        });
                        match result { Ok(commit)=>{commit.reservation.1.commit(); drop(commit.reservation.0); Ok(MutationOutcome::Completed)}, Err(crucysian_storage::Error::InsufficientIsk{balance_minor,amount_minor})=>Ok(MutationOutcome::Insufficient(balance_minor,amount_minor)), Err(crucysian_storage::Error::InsuranceRejected(crucysian_domain::insurance::InsuranceRejection::ExistingContract))=>Ok(MutationOutcome::Existing), Err(e)=>Err(e.into()) }
                    }
                    Action::Cancel(ship) => { let (_,lease)=storage.cancel_personal_insurance(request,ship,move |_|reserve())?; drop(lease); Ok(MutationOutcome::Completed) }
                    _=>unreachable!(),
                }
            })?.await??;
            match result {
                MutationOutcome::Completed => {}
                MutationOutcome::Existing => {
                    binding.validate(session, &self.storage)?;
                    return Ok(ServiceReply::user_error(UserError::new(
                        UserErrorCode::InsuranceAlreadyInsured,
                        UserErrorArgs::InsuranceOwner {
                            owner_id: expected.character_id,
                        },
                    )?));
                }
                MutationOutcome::Insufficient(balance_minor, amount_minor) => {
                    binding.validate(session, &self.storage)?;
                    return Ok(ServiceReply::user_error(UserError::new(
                        UserErrorCode::NotEnoughMoney,
                        UserErrorArgs::InsufficientIsk {
                            balance_minor,
                            amount_minor,
                        },
                    )?));
                }
            }
            return Ok(ServiceReply::graph(Arc::new(none())));
        }
        let (graph, guard) = self
            .work
            .submit(move || -> Result<_> {
                // Reads can expire contracts, so keep selected authority reserved over SQL commit.
                let lease = hub
                    .try_reserve_selected_at(identity, selected, &[])
                    .map_err(|_| {
                        crucysian_storage::Error::Conflict("insurance selected lease ended")
                    })?;
                let (profile, graph) = match action {
                    Action::Contract(id) => {
                        let s = storage.insurance_contract_for_ship(request, id)?;
                        (s.profile, contract_graph(s.contract.as_ref()))
                    }
                    Action::Context | Action::Contracts => {
                        let s = storage.insurance_contracts(request, catalog.publication())?;
                        let graph = match action {
                            Action::Contracts => contracts_graph(&s.contracts),
                            _ => none(),
                        };
                        (s.profile, graph)
                    }
                    _ => unreachable!(),
                };
                ensure!(
                    same_inventory_context(&captured, &profile),
                    "insurance context changed"
                );
                encode_legacy(&graph, limits)?;
                let (current, guard) = storage
                    .reserve_character_publication(captured.account_id, captured.character_id)?;
                if !same_inventory_context(&captured, &current)
                    || current.data_revision != profile.data_revision
                {
                    return Err(crucysian_storage::Error::PublicationBusy.into());
                }
                drop(lease);
                Ok((Arc::new(graph), guard))
            })?
            .await??;
        binding.validate(session, &self.storage)?;
        Ok(ServiceReply::guarded_graph(graph, guard))
    }
    async fn service(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> Result<ServiceReply> {
        let binding = InsuranceBinding::from_session(session)?;
        let g = request.graph();
        match crate::bulk_service::ascii(g, request.method(), &self.strings)? {
            b"MachoResolveObject" | b"MachoBindObject" => {
                if let Some(n) = request.kwargs() {
                    ensure!(
                        matches!(g.nodes.get(n),Some(Value::Dict(v)) if v.is_empty()),
                        "insurance binding keywords"
                    );
                }
                let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
                    bail!("insurance binding arguments")
                };
                ensure!(
                    args.len() == 2
                        && crate::bulk_service::integer(
                            g.nodes.get(args[0]).context("insurance station")?
                        )? == i64::try_from(binding.context.profile().docked_station()?)?,
                    "insurance station mismatch"
                );
                if crate::bulk_service::ascii(g, request.method(), &self.strings)?
                    == b"MachoResolveObject"
                {
                    ensure!(
                        matches!(
                            crate::bulk_service::integer(
                                g.nodes.get(args[1]).context("insurance resolve")?
                            )?,
                            0 | 1
                        ),
                        "insurance resolve flag"
                    );
                    let mut reply = self.projected(session, &binding, Action::Context).await?;
                    reply.body = crate::service_registry::ReplyBody::Graph(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
                    }));
                    return Ok(reply);
                }
                let action = if matches!(g.nodes.get(args[1]), Some(Value::None)) {
                    Action::Context
                } else {
                    let c = request.nested_call(args[1], &self.strings)?;
                    self.parse(c.graph(), c.method(), c.args(), c.kwargs())?
                };
                // Reserve the bound capability and prove a successful mutation
                // reply can be encoded before allowing its transaction to commit.
                let pending = session.bound_objects().reserve_cached(
                    binding.cache_key(),
                    Arc::new(SessionBinding::Insurance(InsuranceBinding {
                        context: crate::bindings::SelectedContext::from_profile(
                            binding.context.profile_arc(),
                        ),
                    })),
                    session.next_bound_reference_id(filetime_now()?)?,
                )?;
                let batch = PendingBoundBatch::new(vec![pending])?;
                let mutation = matches!(action, Action::Purchase(..) | Action::Cancel(..));
                let prepared = if mutation {
                    Some(bind_graph(none(), &batch, &self.strings, self.limits)?)
                } else {
                    None
                };
                let reply = self.projected(session, &binding, action).await?;
                let crate::service_registry::ReplyBody::Graph(base) = &reply.body else {
                    return Ok(reply);
                };
                let graph = match prepared {
                    Some(graph) => graph,
                    None => bind_graph((**base).clone(), &batch, &self.strings, self.limits)?,
                };
                let mut bound = ServiceReply::bound(Arc::new(graph), batch)?;
                bound._hold = reply._hold;
                Ok(bound)
            }
            _ => {
                let action = self.parse(g, request.method(), request.args(), request.kwargs())?;
                ensure!(
                    !matches!(action, Action::Purchase(..) | Action::Cancel(..)),
                    "insurance mutation requires station binding"
                );
                self.projected(session, &binding, action).await
            }
        }
    }
}
impl ServiceHandler for InsuranceService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("insurance requires selected reply lifecycle") })
    }
    fn call_reply<'a>(&'a self, s: &'a LoginSession, r: &'a ServiceRequest) -> ReplyFuture<'a> {
        Box::pin(async move { self.service(s, r).await.or_else(recoverable) })
    }
}
impl BoundService for InsuranceService {
    fn call_bound<'a>(
        &'a self,
        s: &'a LoginSession,
        b: &'a SessionBinding,
        r: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let SessionBinding::Insurance(b) = b else {
                return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
            };
            let action = self.parse(r.graph(), r.method(), r.args(), r.kwargs())?;
            self.projected(s, b, action).await.or_else(recoverable)
        })
    }
}
fn bind_graph(
    mut graph: Graph,
    batch: &PendingBoundBatch<SessionBinding>,
    strings: &[Vec<u8>],
    limits: Limits,
) -> Result<Graph> {
    let result = graph.root;
    let (object, id) = batch
        .references()
        .next()
        .context("insurance reference absent")?;
    let object_node = graph.nodes.len();
    graph
        .nodes
        .push(Value::Bytes(object.to_string().into_bytes()));
    let id_node = graph.nodes.len();
    graph.nodes.push(Value::Int(i64::try_from(id)?));
    let overlay = build_reference(&graph, object_node, None, id_node, strings, limits, 8)?;
    graph.nodes.extend(overlay.nodes);
    graph.root = graph.nodes.len();
    graph.nodes.push(Value::Tuple(vec![overlay.root, result]));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
fn none() -> Graph {
    Graph {
        root: 0,
        nodes: vec![Value::None],
    }
}
use crucysian_protocol::push;
fn contract_row(g: &mut Graph, c: &InsuranceContract) -> usize {
    let mut fields = Vec::new();
    for (name, value) in [
        (b"shipID".as_slice(), Value::Int(c.ship_id as i64)),
        (b"ownerID", Value::Int(c.owner_id as i64)),
        (b"startDate", Value::Int(c.start_filetime as i64)),
        (b"endDate", Value::Int(c.end_filetime as i64)),
        (
            b"fraction",
            Value::Float(f64::from(c.fraction_tenths) / 10.0),
        ),
    ] {
        let key = push(g, Value::Bytes(name.to_vec()));
        let value = push(g, value);
        fields.push((key, value));
    }
    let state = push(g, Value::Dict(fields));
    let class = push(g, Value::Bytes(b"util.KeyVal".to_vec()));
    push(g, Value::Instance { class, state })
}
fn contract_graph(c: Option<&InsuranceContract>) -> Graph {
    let mut g = none();
    if let Some(c) = c {
        g.root = contract_row(&mut g, c);
    }
    g
}
fn contracts_graph(contracts: &[InsuranceContract]) -> Graph {
    let mut g = none();
    let rows = contracts.iter().map(|c| contract_row(&mut g, c)).collect();
    g.root = push(&mut g, Value::List(rows));
    g
}

fn recoverable(error: anyhow::Error) -> Result<ServiceReply> {
    use crucysian_domain::insurance::InsuranceRejection as R;
    let public = match error.downcast_ref::<crucysian_storage::Error>() {
        Some(crucysian_storage::Error::InsuranceRejected(R::UnknownPrice | R::UnknownOrigin)) => {
            Some(PublicError::Unavailable)
        }
        Some(crucysian_storage::Error::InsuranceRejected(
            R::Ineligible | R::InvalidQuote | R::NoActiveContract,
        )) => Some(PublicError::BadRequest),
        Some(crucysian_storage::Error::InsuranceRejected(R::InvalidShip)) => {
            Some(PublicError::PermissionDenied)
        }
        Some(crucysian_storage::Error::Conflict(_)) => Some(PublicError::Busy),
        _ => None,
    };
    if let Some(public) = public {
        Ok(ServiceReply::public_error(public))
    } else {
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{decode, resolve_bytes};

    #[test]
    fn contract_projection_has_target_consumed_attributes() -> Result<()> {
        let contract = InsuranceContract {
            contract_id: 1,
            ship_id: 42,
            type_id: 10,
            owner_id: 99,
            start_filetime: 100,
            end_filetime: 200,
            fraction_tenths: 7,
        };
        let list = contracts_graph(&[contract]);
        let graph = decode(&encode_legacy(&list, Limits::default())?, Limits::default())?;
        let Value::List(rows) = &graph.nodes[graph.root] else {
            bail!("expected insurance list")
        };
        assert_eq!(rows.len(), 1);
        let Value::Instance { class, state } = graph.nodes[rows[0]] else {
            bail!("expected contract instance")
        };
        assert_eq!(resolve_bytes(&graph, class, &[])?, b"util.KeyVal");
        let Value::Dict(fields) = &graph.nodes[state] else {
            bail!("expected contract attributes")
        };
        let names = fields
            .iter()
            .map(|(key, _)| resolve_bytes(&graph, *key, &[]).map(|s| s.to_vec()))
            .collect::<crucysian_protocol::Result<Vec<_>>>()?;
        assert_eq!(
            names,
            [
                b"shipID".to_vec(),
                b"ownerID".to_vec(),
                b"startDate".to_vec(),
                b"endDate".to_vec(),
                b"fraction".to_vec()
            ]
        );
        assert!(matches!(contract_graph(None).nodes[0], Value::None));
        Ok(())
    }
}

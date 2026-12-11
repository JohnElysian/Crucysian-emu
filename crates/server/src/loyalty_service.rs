//! Loyalty point balances, the LP Store and the Noble Exchange's read path. The
//! real offer catalogs are server-side data that neither the client nor the static
//! export carries, so the LP Store sells two placeholder offers
//! until a catalog is chosen, and the Noble Exchange truthfully offers nothing.
use crate::{
    blocking_work::BlockingWork,
    inventory_descriptor::InventoryDescriptorService,
    item_packaging_service::{IX_FLAG, IX_LOCATION, item_event},
    login::LoginSession,
    outbound::{OutboundHub, SelectedEvent, SelectedIdentity},
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{clock::filetime_now, compatibility::matches_target_marshal_table};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    rpc::ServiceRequest,
};
use crucysian_storage::{
    Error as StorageError, Storage,
    station_services::{LoyaltyOffer, StationServiceRequest},
};
use std::sync::Arc;

pub const LOYALTY_METHODS: &[&str] = &[
    "GetLPsForCharacter",
    "GetLPForCharacterCorp",
    "GetLPExchangeRates",
    "GetAvailableOffersFromCorp",
    "TakeOffer",
];
pub const STORE_METHODS: &[&str] = &["GetAvailableOffers", "AcceptOffer"];
const RIFTER: u32 = 587;
const COCKROACH: u32 = 11019;
const DEMO_OFFERS: [(i64, LoyaltyOffer); 2] = [
    (
        1,
        LoyaltyOffer {
            type_id: RIFTER,
            quantity: 1,
            lp_cost: 42_069,
            isk_minor: 6_942_000,
        },
    ),
    (
        2,
        LoyaltyOffer {
            type_id: COCKROACH,
            quantity: 1,
            lp_cost: 69_420,
            isk_minor: 4_206_900,
        },
    ),
];

pub struct LoyaltyService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    hub: Arc<OutboundHub>,
    descriptor: Arc<InventoryDescriptorService>,
    types: Arc<InventoryTypeCatalog>,
    concord_rates: Arc<Graph>,
}
impl LoyaltyService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        hub: Arc<OutboundHub>,
        descriptor: Arc<InventoryDescriptorService>,
        types: Arc<InventoryTypeCatalog>,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "loyalty marshal table mismatch"
        );
        // Local economic seed shared with ExchangeConcordLP. The historical
        // server-side rate catalog was not shipped with this client.
        let corporations = storage.read_rows(
            crucysian_storage::misc_records::queries::CONCORD_EXCHANGE_RATES,
            Vec::new(),
        )?;
        let mut graph = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        let mut destinations = Vec::with_capacity(corporations.len());
        for row in corporations {
            let [
                rusqlite::types::Value::Integer(corporation),
                rusqlite::types::Value::Integer(numerator),
                rusqlite::types::Value::Integer(denominator),
            ] = row.as_slice()
            else {
                bail!("LP exchange authority");
            };
            let key = graph.nodes.len();
            graph.nodes.push(Value::Int(*corporation));
            let value = graph.nodes.len();
            graph
                .nodes
                .push(Value::Float(*numerator as f64 / *denominator as f64));
            destinations.push((key, value));
        }
        let from = graph.nodes.len();
        graph.nodes.push(Value::Int(1_000_125));
        let to = graph.nodes.len();
        graph.nodes.push(Value::Dict(destinations));
        graph.root = graph.nodes.len();
        graph.nodes.push(Value::Dict(vec![(from, to)]));
        encode_legacy(&graph, limits)?;
        let concord_rates = Arc::new(graph);
        Ok(Self {
            concord_rates,
            storage,
            work,
            strings,
            limits,
            hub,
            descriptor,
            types,
        })
    }
    async fn take_offer(
        &self,
        session: &LoginSession,
        g: &Graph,
        args: &[NodeId],
    ) -> Result<ServiceReply> {
        ensure!(args.len() == 2, "offer arguments");
        let number = |node: NodeId| -> Result<i64> {
            crate::bulk_service::integer(g.nodes.get(node).context("offer argument")?)
        };
        let corporation = u64::try_from(number(args[0])?)?;
        let offer_id = number(args[1])?;
        let Some((_, offer)) = DEMO_OFFERS.iter().find(|(id, _)| *id == offer_id).copied() else {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        };
        let selected = session
            .selected_character()?
            .context("the LP store requires a selected character")?;
        let request = StationServiceRequest {
            account_id: selected.account_id,
            character_id: selected.character_id,
            expected_context_revision: selected.context_revision,
            station_id: selected.docked_station()?,
            now_filetime: filetime_now()?,
        };
        let identity = session.outbound_identity();
        let selected_identity = SelectedIdentity {
            character_id: selected.character_id,
            context_revision: selected.context_revision,
        };
        let (storage, hub, descriptor, types, limits) = (
            self.storage.clone(),
            Arc::clone(&self.hub),
            Arc::clone(&self.descriptor),
            Arc::clone(&self.types),
            self.limits,
        );
        let character = selected.character_id;
        let outcome = self
            .work
            .submit(move || {
                storage
                    .take_loyalty_offer(request, corporation, offer, move |purchase| {
                        let events = (|| -> Result<Vec<Arc<SelectedEvent>>> {
                            Ok(vec![
                                item_event(
                                    std::slice::from_ref(&purchase.item),
                                    &[(IX_LOCATION, None), (IX_FLAG, None)],
                                    &descriptor,
                                    &types,
                                    limits,
                                )?,
                                crate::wallet_transfer_service::balance_event(
                                    character,
                                    purchase.balance_minor,
                                    limits,
                                )?,
                                lp_change_event(corporation, limits)?,
                            ])
                        })()
                        .map_err(|_| StorageError::Invalid("offer notification failed"))?;
                        hub.try_reserve_selected_at(identity, selected_identity, &events)
                            .map_err(|_| StorageError::PublicationBusy)
                    })
                    .map(|commit| commit.reservation.commit())
            })?
            .await?;
        Ok(match outcome {
            Ok(()) => ServiceReply::graph(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::Bool(true)],
            })),
            Err(StorageError::InsufficientIsk {
                balance_minor,
                amount_minor,
            }) => ServiceReply::user_error(UserError::new(
                UserErrorCode::NotEnoughMoney,
                UserErrorArgs::InsufficientIsk {
                    balance_minor,
                    amount_minor,
                },
            )?),
            // The stock window disables Accept when points fall short or the store
            // is another corporation's, so only a stale or crafted request lands here.
            Err(StorageError::Invalid(_) | StorageError::NotFound) => {
                ServiceReply::public_error(PublicError::BadRequest)
            }
            Err(error) => return Err(error.into()),
        })
    }
    async fn reply(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> Result<ServiceReply> {
        let g = request.graph();
        let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
            bail!("loyalty arguments")
        };
        let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
        let corporation = match method {
            b"GetLPExchangeRates" => {
                ensure!(args.is_empty(), "LP exchange rates take no arguments");
                return Ok(ServiceReply::graph(Arc::clone(&self.concord_rates)));
            }
            b"GetAvailableOffersFromCorp" => {
                return Ok(ServiceReply::graph(Arc::new(demo_offers(self.limits)?)));
            }
            b"TakeOffer" => return self.take_offer(session, g, args).await,
            b"GetLPsForCharacter" => None,
            b"GetLPForCharacterCorp" => {
                ensure!(args.len() == 1, "loyalty corporation argument");
                Some(u64::try_from(crate::bulk_service::integer(
                    g.nodes.get(args[0]).context("loyalty corporation")?,
                )?)?)
            }
            _ => bail!("unsupported loyalty method"),
        };
        let selected = session
            .selected_character()?
            .context("loyalty points require a selected character")?;
        let service_request = StationServiceRequest {
            account_id: selected.account_id,
            character_id: selected.character_id,
            expected_context_revision: selected.context_revision,
            station_id: selected.docked_station()?,
            now_filetime: filetime_now()?,
        };
        let (storage, limits) = (self.storage.clone(), self.limits);
        let (graph, guard) = self
            .work
            .submit(move || -> Result<_> {
                let snapshot = storage.loyalty_snapshot(service_request, corporation)?;
                let graph = if corporation.is_some() {
                    Graph {
                        root: 0,
                        nodes: vec![Value::Int(
                            snapshot.balances.first().map_or(0, |(_, amount)| *amount),
                        )],
                    }
                } else {
                    let mut graph = Graph {
                        root: 0,
                        nodes: Vec::with_capacity(snapshot.balances.len() * 3 + 1),
                    };
                    let mut rows = Vec::with_capacity(snapshot.balances.len());
                    for (corporation, amount) in &snapshot.balances {
                        let corporation_node = graph.nodes.len();
                        graph.nodes.push(Value::Int(i64::try_from(*corporation)?));
                        let amount_node = graph.nodes.len();
                        graph.nodes.push(Value::Int(*amount));
                        rows.push(graph.nodes.len());
                        graph
                            .nodes
                            .push(Value::Tuple(vec![corporation_node, amount_node]));
                    }
                    graph.root = graph.nodes.len();
                    graph.nodes.push(Value::List(rows));
                    graph
                };
                encode_legacy(&graph, limits)?;
                let (current, guard) = storage.reserve_character_publication(
                    service_request.account_id,
                    service_request.character_id,
                )?;
                ensure!(
                    current.data_revision == snapshot.profile.data_revision,
                    "loyalty balances changed before publication"
                );
                Ok((Arc::new(graph), guard))
            })?
            .await??;
        Ok(ServiceReply::guarded_graph(graph, guard))
    }
}
/// Stock clients refetch their balances on this and ignore its argument.
pub(crate) fn lp_change_event(corporation: u64, limits: Limits) -> Result<Arc<SelectedEvent>> {
    let graph = Graph {
        root: 1,
        nodes: vec![
            Value::Int(i64::try_from(corporation)?),
            Value::Tuple(vec![0]),
        ],
    };
    encode_legacy(&graph, limits)?;
    Ok(Arc::new(SelectedEvent {
        name: "OnLPChange",
        arguments: Arc::new(graph),
    }))
}
fn demo_offers(limits: Limits) -> Result<Graph> {
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let push = |graph: &mut Graph, value: Value| {
        graph.nodes.push(value);
        graph.nodes.len() - 1
    };
    let mut offers = Vec::with_capacity(DEMO_OFFERS.len());
    for (offer_id, offer) in DEMO_OFFERS {
        let required = push(&mut graph, Value::List(vec![]));
        let mut fields = Vec::with_capacity(6);
        for (name, value) in [
            (b"offerID".as_slice(), Value::Int(offer_id)),
            (b"typeID", Value::Int(i64::from(offer.type_id))),
            (b"qty", Value::Int(i64::from(offer.quantity))),
            (b"lpCost", Value::Int(offer.lp_cost)),
            (b"iskCost", Value::Float(offer.isk_minor as f64 / 100.0)),
        ] {
            let key = push(&mut graph, Value::Bytes(name.to_vec()));
            let value = push(&mut graph, value);
            fields.push((key, value));
        }
        let key = push(&mut graph, Value::Bytes(b"reqItems".to_vec()));
        fields.push((key, required));
        let class = push(&mut graph, Value::Bytes(b"util.KeyVal".to_vec()));
        let state = push(&mut graph, Value::Dict(fields));
        offers.push(push(&mut graph, Value::Instance { class, state }));
    }
    graph.root = push(&mut graph, Value::List(offers));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
impl ServiceHandler for LoyaltyService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("loyalty reads require reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move { self.reply(session, request).await })
    }
}

/// The Noble Exchange. `OfferNotAvailableNow` is the target's refusal of an offer
/// the store does not hold, and the client refreshes its list when it sees it.
pub struct StoreService {
    strings: Arc<[Vec<u8>]>,
}
impl StoreService {
    pub fn new(strings: Arc<[Vec<u8>]>) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "store marshal table mismatch"
        );
        Ok(Self { strings })
    }
}
impl ServiceHandler for StoreService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("store requires reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        _: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            Ok(
                match crate::bulk_service::ascii(request.graph(), request.method(), &self.strings)?
                {
                    b"GetAvailableOffers" => ServiceReply::graph(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Dict(vec![])],
                    })),
                    b"AcceptOffer" => ServiceReply::user_error(UserError::new(
                        UserErrorCode::StoreOfferNotAvailable,
                        UserErrorArgs::None,
                    )?),
                    _ => bail!("unsupported store method"),
                },
            )
        })
    }
}

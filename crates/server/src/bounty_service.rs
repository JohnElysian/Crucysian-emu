//! Real positive-bounty ranking with the target's two-hour reporting cache.
use crate::{
    blocking_work::BlockingWork,
    character_details::CurrencyMinor,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{clock::filetime_now, compatibility::matches_target_marshal_table};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    rpc::ServiceRequest,
};
use crucysian_storage::{
    Storage,
    world_reports::{REPORT_CACHE_SECONDS, ReportPolicy, ReportReadRequest, TopBounty},
};
use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub const BOUNTY_METHODS: &[&str] = &["GetTopBounties", "AddToBounty"];
pub type OnlineCharacters = dyn Fn() -> Result<BTreeSet<u64>> + Send + Sync;
struct CachedRanking {
    prepared: Instant,
    rows: Arc<[TopBounty]>,
}
pub struct BountyService {
    storage: Storage,
    work: BlockingWork,
    online: Arc<OnlineCharacters>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    policy: ReportPolicy,
    cache: Mutex<Option<CachedRanking>>,
    hub: Arc<crate::outbound::OutboundHub>,
}
impl BountyService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        online: Arc<OnlineCharacters>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        policy: ReportPolicy,
        hub: Arc<crate::outbound::OutboundHub>,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "bounty marshal string table mismatch"
        );
        ensure!(
            policy.max_rows() <= limits.container_items,
            "bounty report container bound"
        );
        ensure!(
            policy
                .max_rows()
                .checked_mul(11)
                .and_then(|n| n.checked_add(1))
                .is_some_and(|n| n <= limits.nodes)
                && limits.container_items >= 4,
            "bounty graph node bound"
        );
        Ok(Self {
            storage,
            work,
            online,
            strings,
            limits,
            policy,
            cache: Mutex::new(None),
            hub,
        })
    }
    /// Stock `AddToBounty(charID, amount)`. The two-hour ranking cache is the
    /// target's reporting period, so a new bounty appears there at its next read.
    async fn add_to_bounty(
        &self,
        session: &LoginSession,
        selected: Arc<crucysian_storage::CharacterStateSnapshot>,
        request: &ServiceRequest,
    ) -> Result<ServiceReply> {
        let graph = request.graph();
        let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
            bail!("bounty arguments")
        };
        ensure!(args.len() == 2, "bounty argument count");
        let target = u64::try_from(crate::bulk_service::integer(
            graph.nodes.get(args[0]).context("bounty target")?,
        )?)?;
        let amount = match graph.nodes.get(args[1]) {
            Some(Value::Float(value)) if value.is_finite() && *value > 0.0 => *value,
            Some(Value::Int(value)) if *value > 0 => *value as f64,
            _ => bail!("invalid bounty amount"),
        };
        let amount_minor = (amount * 100.0).round() as i64;
        let (storage, hub, limits) = (
            self.storage.clone(),
            Arc::clone(&self.hub),
            self.limits,
        );
        let identity = session.outbound_identity();
        let selected_identity = crate::outbound::SelectedIdentity {
            character_id: selected.character_id,
            context_revision: selected.context_revision,
        };
        let service_request = crucysian_storage::station_services::StationServiceRequest {
            account_id: selected.account_id,
            character_id: selected.character_id,
            expected_context_revision: selected.context_revision,
            station_id: selected.docked_station()?,
            now_filetime: filetime_now()?,
        };
        let character = selected.character_id;
        let outcome = self
            .work
            .submit(move || {
                storage
                    .add_character_bounty(service_request, target, amount_minor, move |balance| {
                        let event =
                            crate::wallet_transfer_service::balance_event(character, balance, limits)
                                .map_err(|_| {
                                    crucysian_storage::Error::Invalid("bounty balance event")
                                })?;
                        hub.try_reserve_characters_selected(
                            &[character],
                            (identity, selected_identity),
                            move |_| Ok(Arc::clone(&event)),
                        )
                        .map_err(|_| crucysian_storage::Error::PublicationBusy)
                    })
                    .map(|charge| charge.reservation.commit())
            })?
            .await?;
        Ok(match outcome {
            Ok(()) => ServiceReply::graph(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::None],
            })),
            Err(crucysian_storage::Error::InsufficientIsk {
                balance_minor,
                amount_minor,
            }) => ServiceReply::user_error(UserError::new(
                UserErrorCode::NotEnoughMoney,
                UserErrorArgs::InsufficientIsk {
                    balance_minor,
                    amount_minor,
                },
            )?),
            Err(crucysian_storage::Error::Invalid(_) | crucysian_storage::Error::NotFound) => {
                ServiceReply::public_error(PublicError::BadRequest)
            }
            Err(error) => return Err(error.into()),
        })
    }
}
impl ServiceHandler for BountyService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("bounty read requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "bounty session authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("bounty report requires selected character")?;
            let graph = request.graph();
            if crate::bulk_service::ascii(graph, request.method(), &self.strings)? == b"AddToBounty"
            {
                return self.add_to_bounty(session, selected, request).await;
            }
            ensure!(
                crate::bulk_service::ascii(graph, request.method(), &self.strings)?
                    == b"GetTopBounties",
                "unsupported bounty method"
            );
            ensure!(
                matches!(graph.nodes.get(request.args()),Some(Value::Tuple(a)) if a.is_empty()),
                "top bounties takes no arguments"
            );
            if let Some(node) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(node),Some(Value::Dict(a)) if a.is_empty()),
                    "top bounties takes no keywords"
                );
            }
            // Async single-flight preparation never blocks a network/tick thread.
            // Only ranking facts are delayed; online status is observed afresh.
            let rows = {
                let mut cache = self.cache.lock().await;
                if cache.as_ref().is_none_or(|value| {
                    value.prepared.elapsed() >= Duration::from_secs(REPORT_CACHE_SECONDS)
                }) {
                    let storage = self.storage.clone();
                    let expected = Arc::clone(&selected);
                    let max = self.policy.max_rows();
                    let snapshot = self
                        .work
                        .submit(move || {
                            storage.top_bounties_snapshot(
                                ReportReadRequest {
                                    account_id: expected.account_id,
                                    character_id: expected.character_id,
                                    expected_context_revision: expected.context_revision,
                                    now_filetime: filetime_now().map_err(|_| {
                                        crucysian_storage::Error::Invalid("bounty report clock")
                                    })?,
                                },
                                max,
                            )
                        })?
                        .await??;
                    ensure!(
                        same_inventory_context(&selected, &snapshot.profile),
                        "bounty report selected context changed"
                    );
                    *cache = Some(CachedRanking {
                        prepared: Instant::now(),
                        rows: snapshot.rows.into(),
                    });
                }
                Arc::clone(&cache.as_ref().expect("prepared ranking").rows)
            };
            let (storage, expected, online, limits) = (
                self.storage.clone(),
                Arc::clone(&selected),
                Arc::clone(&self.online),
                self.limits,
            );
            let (reply, guard) = self
                .work
                .submit(move || -> Result<_> {
                    let online = online()?;
                    let graph = Arc::new(project(&rows, &online, limits)?);
                    let (current, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &current),
                        "bounty selected context changed before publication"
                    );
                    Ok((graph, guard))
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|current| Arc::ptr_eq(&current, &selected)),
                "bounty selection revoked during preparation"
            );
            Ok(ServiceReply::guarded_graph(reply, guard))
        })
    }
}
fn project(rows: &[TopBounty], online: &BTreeSet<u64>, limits: Limits) -> Result<Graph> {
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let amount = CurrencyMinor {
            minor_units: row.minor_units,
            minor_units_per_unit: 100,
        }
        .display_amount()?;
        let mut fields = Vec::new();
        for (name, value) in [
            (
                b"characterID".as_slice(),
                Value::Int(i64::from(i32::try_from(row.character_id)?)),
            ),
            (b"ownerName", Value::Unicode(row.owner_name.clone())),
            (b"bounty", Value::Float(amount)),
            (b"online", Value::Bool(online.contains(&row.character_id))),
        ] {
            let key = graph.nodes.len();
            graph.nodes.push(Value::Bytes(name.to_vec()));
            let value_id = graph.nodes.len();
            graph.nodes.push(value);
            fields.push((key, value_id));
        }
        let class = graph.nodes.len();
        graph.nodes.push(Value::Bytes(b"util.KeyVal".to_vec()));
        let state = graph.nodes.len();
        graph.nodes.push(Value::Dict(fields));
        let item = graph.nodes.len();
        graph.nodes.push(Value::Instance { class, state });
        items.push(item);
    }
    graph.root = graph.nodes.len();
    graph.nodes.push(Value::List(items));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

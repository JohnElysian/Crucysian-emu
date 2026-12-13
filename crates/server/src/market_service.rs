//! Build 360229 marketProxy projection. The child service supplies market data;
//! the game host remains the authority for selection, item custody and wallets.
use crate::{
    blocking_work::BlockingWork,
    inventory_descriptor::InventoryDescriptorService,
    login::LoginSession,
    outbound::{OutboundHub, OutboundIdentity, SelectedEvent, SelectedIdentity},
    service_registry::{
        HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply, cached_method_reply,
    },
    static_catalog::InventoryTypeCatalog,
    wire::{Cell, Kind},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::clock::{FILETIME_DAY, FILETIME_SECOND, filetime_now};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    pack_dbrow_literals, push,
    rpc::ServiceRequest,
};
use crucysian_storage::{
    Error as StorageError, Storage,
    market::{
        MAX_REMOTE_JUMPS, MAX_TRADE_MINOR, NewOrder, PilotChange, Reach, Side, Traded, Trader,
        TransactionFilter,
    },
};
use market_common::{
    HistoryResponse, OrderBookResponse, OrderRow, OwnerOrderRow, SummaryRow, crucible::MarketFacts,
};
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

pub const METHODS: &[&str] = &[
    "GetMarketGroups",
    "GetOrders",
    "GetRegionBest",
    "GetStationAsks",
    "GetSystemAsks",
    "GetOldPriceHistory",
    "GetNewPriceHistory",
    "GetCharOrders",
    "GetCorporationOrders",
    "StartupCheck",
    "PlaceCharOrder",
    "ModifyCharOrder",
    "CancelCharOrder",
    "CharGetNewTransactions",
    "CharGetTransactions",
];

/// `OnOwnOrderChanged`'s reasons; the client tells only an expiry apart (00209:243).
const ORDER_ADDED: &[u8] = b"Add";
const ORDER_CHANGED: &[u8] = b"Modify";
const ORDER_CANCELLED: &[u8] = b"Del";
const ORDER_EXPIRED: &[u8] = b"Expiry";

/// The stargate network, for how many jumps lie between two systems.
pub struct JumpMap(HashMap<u32, Vec<u32>>);
impl JumpMap {
    pub fn load(storage: &Storage) -> Result<Self> {
        let mut neighbours = HashMap::<u32, Vec<u32>>::new();
        for (from, to) in storage.jump_links()? {
            neighbours.entry(from).or_default().push(to);
        }
        Ok(Self(neighbours))
    }
    /// The jumps from a system to every one a trade may reach.
    fn reach(&self, system: u32) -> Reach {
        let mut reach = HashMap::from([(system, 0)]);
        let mut frontier = VecDeque::from([(system, 0)]);
        while let Some((from, jumps)) = frontier.pop_front() {
            if jumps == MAX_REMOTE_JUMPS {
                break;
            }
            for &to in self.0.get(&from).into_iter().flatten() {
                if let std::collections::hash_map::Entry::Vacant(entry) = reach.entry(to) {
                    entry.insert(jumps + 1);
                    frontier.push_back((to, jumps + 1));
                }
            }
        }
        Arc::new(reach)
    }
}

/// What a pilot asks of the market.
enum Act {
    Place(NewOrder),
    Modify { order: i64, price_minor: i64 },
    Cancel { order: i64 },
}
impl Act {
    fn reason(&self) -> &'static [u8] {
        match self {
            Self::Place(_) => ORDER_ADDED,
            Self::Modify { .. } => ORDER_CHANGED,
            Self::Cancel { .. } => ORDER_CANCELLED,
        }
    }
}

pub struct MarketService {
    pub storage: Storage,
    pub client: Arc<market_common::rpc::Client>,
    pub groups: Arc<Graph>,
    pub work: BlockingWork,
    pub hub: Arc<OutboundHub>,
    pub descriptor: Arc<InventoryDescriptorService>,
    pub types: Arc<InventoryTypeCatalog>,
    pub strings: Arc<[Vec<u8>]>,
    pub limits: Limits,
    pub auto_replenish: bool,
    pub jumps: Arc<JumpMap>,
}

impl ServiceHandler for MarketService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("market requires the reply lifecycle") })
    }

    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let profile = session
                .selected_character()?
                .context("Select a pilot to use the market")?;
            let region = u32::try_from(profile.region_id)?;
            let g = request.graph();
            let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            };
            if request.kwargs().is_some_and(
                |key| !matches!(g.nodes.get(key), Some(Value::Dict(entries)) if entries.is_empty()),
            ) {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            }
            let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
            let limit = self.limits;
            let read_type = |node: NodeId| -> Result<u32> { Ok(u32::try_from(integer(g, node)?)?) };
            let graph = match (method, args.as_slice()) {
                (b"GetMarketGroups", []) => {
                    return Ok(ServiceReply::graph(Arc::clone(&self.groups)));
                }
                (b"StartupCheck", []) => {
                    let _: () = self.client.query("StartupCheck", json!(null)).await?;
                    none()
                }
                (b"GetOrders", [id]) => {
                    let book: OrderBookResponse = self
                        .client
                        .query(
                            "GetOrders",
                            json!({"region_id":region,"type_id":read_type(*id)?}),
                        )
                        .await?;
                    return self
                        .work
                        .submit({
                            let held = request.held_checksum();
                            move || {
                                cached_method_reply(
                                    held,
                                    &order_book(&book, limit)?,
                                    "always",
                                    limit,
                                )
                            }
                        })?
                        .await?;
                }
                (b"GetRegionBest" | b"GetSystemAsks" | b"GetStationAsks", []) => {
                    let (rpc, params) = match method {
                        b"GetRegionBest" => ("GetRegionBest", json!({"region_id":region})),
                        b"GetSystemAsks" => (
                            "GetSystemAsks",
                            json!({"solar_system_id":profile.solar_system_id}),
                        ),
                        _ => {
                            let Some(station) = profile.station_id else {
                                return refusal("Dock before looking up station orders.");
                            };
                            ("GetStationAsks", json!({"station_id":station}))
                        }
                    };
                    let rows: Vec<SummaryRow> = self.client.query(rpc, params).await?;
                    self.work.submit(move || summary(&rows, limit))?.await??
                }
                (b"GetOldPriceHistory" | b"GetNewPriceHistory", [id]) => {
                    let data: HistoryResponse = self
                        .client
                        .query("GetHistory", json!({"type_id":read_type(*id)?}))
                        .await?;
                    let is_old = method == b"GetOldPriceHistory";
                    self.work
                        .submit(move || history(&data, is_old, limit))?
                        .await??
                }
                (b"GetCharOrders" | b"GetCorporationOrders", []) => {
                    let corp = method == b"GetCorporationOrders";
                    let owner = if corp {
                        profile.corporation_id
                    } else {
                        profile.character_id
                    };
                    let rows: Vec<OwnerOrderRow> = self
                        .client
                        .query("GetOwnerOrders", json!({"owner_id":owner,"is_corp":corp}))
                        .await?;
                    self.work
                        .submit(move || owner_orders(&rows, limit))?
                        .await??
                }
                (
                    b"PlaceCharOrder",
                    [
                        station,
                        type_id,
                        price,
                        quantity,
                        bid,
                        range,
                        item,
                        minimum,
                        duration,
                        corporate,
                        _located,
                    ],
                ) => {
                    if truth(g, *corporate)? {
                        return refusal("Trade with your own wallet: corporation orders aren't open yet.");
                    }
                    let side = if truth(g, *bid)? {
                        Side::Buy { range: i32::try_from(integer(g, *range)?)? }
                    } else {
                        Side::Sell { item: u64::try_from(integer(g, *item)?)? }
                    };
                    let order = NewOrder {
                        station: u64::try_from(integer(g, *station)?)?,
                        type_id: read_type(*type_id)?,
                        quantity: u32::try_from(integer(g, *quantity)?)?,
                        price_minor: price_minor(g, *price)?,
                        side,
                        min_volume: u32::try_from(integer(g, *minimum)?)?,
                        duration: u32::try_from(integer(g, *duration)?)?,
                    };
                    return self.act(session, &profile, Act::Place(order)).await;
                }
                // The rest of a change's arguments are the order as the client last saw it.
                (b"ModifyCharOrder", [order, price, _bid, _station, _system, _old, _range, _volume, _issued]) => {
                    let act = Act::Modify { order: integer(g, *order)?, price_minor: price_minor(g, *price)? };
                    return self.act(session, &profile, act).await;
                }
                (b"CancelCharOrder", [order, _region]) => {
                    let act = Act::Cancel { order: integer(g, *order)? };
                    return self.act(session, &profile, act).await;
                }
                (b"CharGetNewTransactions", filters) => {
                    self.transactions(g, profile.character_id, None, filters).await?
                }
                (b"CharGetTransactions", [last, filters @ ..]) => {
                    let last = integer(g, *last)?;
                    self.transactions(g, profile.character_id, Some(last), filters).await?
                }
                _ => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
            };
            Ok(ServiceReply::graph(Arc::new(graph)))
        })
    }
}
impl MarketService {
    async fn act(
        &self,
        session: &LoginSession,
        profile: &crucysian_storage::CharacterStateSnapshot,
        act: Act,
    ) -> Result<ServiceReply> {
        let db = self.storage.clone();
        let hub = Arc::clone(&self.hub);
        let descriptor = Arc::clone(&self.descriptor);
        let types = Arc::clone(&self.types);
        let jumps = Arc::clone(&self.jumps);
        let limits = self.limits;
        let identity = OutboundIdentity {
            session_id: session.session_id(),
            client_id: session.client_id(),
            account_id: session.account().id,
        };
        let (character, revision, account) =
            (profile.character_id, profile.context_revision, profile.account_id);
        let auto_replenish = self.auto_replenish;
        let selected = SelectedIdentity {
            character_id: character,
            context_revision: revision,
        };
        let result = self
            .work
            .submit(move || {
                let system = match &act {
                    Act::Place(order) => Some(db.market_station_system(order.station)?),
                    Act::Modify { order, .. } => Some(db.market_order_system(*order, character)?),
                    Act::Cancel { .. } => None,
                };
                let trader = Trader {
                    account,
                    character,
                    revision,
                    reach: system.map(|system| jumps.reach(system)).unwrap_or_default(),
                    auto_replenish,
                    at: filetime_now().map_err(|_| StorageError::Invalid("the clock is wrong"))?,
                };
                let reason = act.reason();
                let telling = Arc::clone(&hub);
                let prepare = move |traded: &Traded| {
                    let mut told = Vec::with_capacity(traded.pilots.len());
                    for pilot in &traded.pilots {
                        let reason = if pilot.margin_cancelled {
                            ORDER_CANCELLED
                        } else {
                            reason
                        };
                        let events =
                            trade_events(traded, pilot, reason, &descriptor, &types, limits)
                                .map_err(|error| {
                                    StorageError::Integrity(format!("Market event: {error}"))
                                })?;
                        told.push((pilot.character, events));
                    }
                    // A zero-fill seller gets the stale quote reply, never an order event.
                    if traded.quote_changed {
                        return Ok((None, told));
                    }
                    let (_, own) = told.remove(0);
                    let reserved = telling
                        .reserve_selected_at(identity, selected, &own)
                        .map_err(|_| StorageError::Conflict("market publication unavailable"))?;
                    Ok((Some(reserved), told))
                };
                let done = match act {
                    Act::Place(order) => db.place_market_order(trader, order, prepare),
                    Act::Modify { order, price_minor } => db.modify_market_order(trader, order, price_minor, prepare),
                    Act::Cancel { order } => db.cancel_market_order(trader, order, prepare),
                };
                done.and_then(|(reserved, told)| {
                    let result = reserved
                        .ok_or(StorageError::Conflict("quoted order changed"))
                        .map(|publication| publication.commit());
                    for (character, events) in told {
                        for event in events {
                            hub.notify_online(&[character], &event);
                        }
                    }
                    result
                })
            })?
            .await?;
        match result {
            Ok(()) => Ok(ServiceReply::graph(Arc::new(none()))),
            Err(StorageError::InsufficientIsk {
                balance_minor,
                amount_minor,
            }) => Ok(ServiceReply::user_error(UserError::new(
                UserErrorCode::NotEnoughMoney,
                UserErrorArgs::InsufficientIsk {
                    balance_minor,
                    amount_minor,
                },
            )?)),
            Err(StorageError::NotFound | StorageError::Conflict(_)) => {
                refusal("The order or item changed. Refresh the market and try again.")
            }
            Err(StorageError::Invalid(reason)) => refusal(reason),
            Err(error) => Err(error.into()),
        }
    }

    /// The wallet's Transactions page (00105:1708-1718): what a pilot bought and sold.
    async fn transactions(
        &self,
        g: &Graph,
        character: u64,
        before: Option<i64>,
        filters: &[NodeId],
    ) -> Result<Graph> {
        let &[sell_buy, type_id, client, quantity, from, most, least] = filters else {
            bail!("unexpected market transaction filters");
        };
        let given = |node: NodeId| -> Result<Option<i64>> {
            match g.nodes.get(node) {
                Some(Value::None) => Ok(None),
                _ => integer(g, node).map(Some),
            }
        };
        let price = |node: NodeId| -> Result<Option<i64>> { Ok(given(node)?.map(|isk| isk.saturating_mul(100))) };
        let filter = TransactionFilter {
            before,
            bought: given(sell_buy)?.map(|buys| buys != 0),
            type_id: given(type_id)?,
            client: given(client)?,
            quantity: given(quantity)?,
            from: given(from)?,
            max_price_minor: price(most)?,
            min_price_minor: price(least)?,
        };
        let (db, limits) = (self.storage.clone(), self.limits);
        self.work
            .submit(move || {
                let rows = db
                    .market_transactions(character, filter)?
                    .into_iter()
                    .map(|row| {
                        vec![
                            Cell::Int(row.id),
                            Cell::Int(row.at),
                            Cell::Int(row.type_id),
                            Cell::Int(row.quantity),
                            Cell::Float(row.price_minor as f64 / 100.0),
                            Cell::Int(i64::from(row.bought)),
                            Cell::Int(row.client),
                            Cell::Int(row.station),
                            Cell::Int(i64::try_from(character).unwrap_or_default()),
                            Cell::Int(crucysian_domain::ids::MASTER_ACCOUNT_KEY),
                            Cell::Int(0),
                        ]
                    })
                    .collect();
                crate::wire::rows(TRANSACTION_COLUMNS, rows).graph(limits)
            })?
            .await?
    }
}

/// The columns the Transactions page reads (00105:1728-1780).
const TRANSACTION_COLUMNS: crate::wire::Columns = &[
    ("transactionID", Kind::Int),
    ("transactionDate", Kind::Time),
    ("typeID", Kind::Int),
    ("quantity", Kind::Int),
    ("price", Kind::Float),
    ("transactionType", Kind::Int),
    ("clientID", Kind::Int),
    ("stationID", Kind::Int),
    ("characterID", Kind::Int),
    ("keyID", Kind::Int),
    ("corpTransaction", Kind::Int),
];

/// What a pilot's client must hear about a market operation: the goods that moved, their
/// new balance, and that their orders changed.
fn trade_events(
    traded: &Traded,
    pilot: &PilotChange,
    reason: &[u8],
    descriptor: &InventoryDescriptorService,
    types: &InventoryTypeCatalog,
    limits: Limits,
) -> Result<Vec<Arc<SelectedEvent>>> {
    let mut events = crate::item_move_service::move_events(&pilot.moves, descriptor, types, limits)?;
    if let Some(balance) = pilot.balance {
        events.push(crate::wallet_transfer_service::balance_event(pilot.character, balance, limits)?);
    }
    let mut row = none();
    row.nodes.clear();
    let key = push(&mut row, Value::Bytes(b"typeID".to_vec()));
    let value = push(&mut row, Value::Int(i64::from(traded.type_id)));
    let order = keyval(&mut row, vec![(key, value)]);
    let reason = push(&mut row, Value::Bytes(reason.to_vec()));
    let corp = push(&mut row, Value::Bool(false));
    row.root = push(&mut row, Value::Tuple(vec![order, reason, corp]));
    events.push(Arc::new(SelectedEvent {
        name: "OnOwnOrderChanged",
        arguments: Arc::new(row),
    }));
    Ok(events)
}

/// End the orders whose days are up, telling whoever is online.
pub(crate) fn expire_orders(
    storage: &Storage,
    hub: &OutboundHub,
    descriptor: &InventoryDescriptorService,
    types: &InventoryTypeCatalog,
    limits: Limits,
) -> Result<()> {
    for order in storage.expired_market_orders()? {
        let Some(traded) = storage.expire_market_order(order, filetime_now()?)? else {
            continue;
        };
        for pilot in &traded.pilots {
            for event in trade_events(&traded, pilot, ORDER_EXPIRED, descriptor, types, limits)? {
                hub.notify_online(&[pilot.character], &event);
            }
        }
    }
    Ok(())
}

fn integer(g: &Graph, id: NodeId) -> Result<i64> {
    crate::bulk_service::integer(g.nodes.get(id).context("Missing market argument")?)
}
fn truth(g: &Graph, id: NodeId) -> Result<bool> {
    match g.nodes.get(id) {
        Some(Value::Bool(value)) => Ok(*value),
        _ => match integer(g, id)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => bail!("Invalid boolean market argument"),
        },
    }
}
fn price_minor(g: &Graph, id: NodeId) -> Result<i64> {
    let price = match g.nodes.get(id) {
        Some(Value::Float(value)) => *value,
        _ => integer(g, id)? as f64,
    };
    let cents = (price * 100.0).round();
    ensure!(
        cents.is_finite()
            && cents >= 1.0
            && cents <= MAX_TRADE_MINOR as f64
            && cents / 100.0 == price,
        "Invalid market price"
    );
    Ok(cents as i64)
}
fn none() -> Graph {
    Graph {
        root: 0,
        nodes: vec![Value::None],
    }
}
fn refusal(message: &'static str) -> Result<ServiceReply> {
    Ok(ServiceReply::user_error(UserError::new(
        UserErrorCode::CustomInfo,
        UserErrorArgs::Info(message),
    )?))
}

const DB_I4: i64 = 3;
const DB_I8: i64 = 20;
const DB_R8: i64 = 5;
const DB_BOOL: i64 = 11;

fn descriptor(g: &mut Graph, columns: &[(&[u8], i64)]) -> NodeId {
    let fields = columns
        .iter()
        .map(|&(name, kind)| {
            let name = push(g, Value::Bytes(name.to_vec()));
            let kind = push(g, Value::Int(kind));
            push(g, Value::Tuple(vec![name, kind]))
        })
        .collect();
    let fields = push(g, Value::Tuple(fields));
    let args = push(g, Value::Tuple(vec![fields]));
    let class = push(g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let data = push(g, Value::Tuple(vec![class, args]));
    push(
        g,
        Value::Reduce {
            data,
            list: Vec::new(),
            dict: Vec::new(),
        },
    )
}
fn row(g: &mut Graph, header: NodeId, fields: &[Option<i64>], limit: Limits) -> Result<NodeId> {
    // Every field occupies eight bytes. The bitmap covers nullable descriptor columns.
    let mut raw = Vec::with_capacity(fields.len() * 8 + fields.len().div_ceil(8));
    for field in fields {
        raw.extend_from_slice(&field.unwrap_or_default().to_le_bytes());
    }
    let offset = raw.len();
    raw.resize(offset + fields.len().div_ceil(8), 0);
    for (index, field) in fields.iter().enumerate() {
        if field.is_none() {
            raw[offset + index / 8] |= 1 << (index % 8);
        }
    }
    Ok(push(
        g,
        Value::DbRow {
            descriptor: header,
            packed: pack_dbrow_literals(&raw, limit.bytes)?,
            objects: Vec::new(),
        },
    ))
}
fn rowset(
    g: &mut Graph,
    class: &[u8],
    header: NodeId,
    list: Vec<NodeId>,
    dict: Vec<(NodeId, NodeId)>,
) -> NodeId {
    let global = push(g, Value::Global(class.to_vec()));
    let global = push(g, Value::Tuple(vec![global]));
    let name = push(g, Value::Bytes(b"header".to_vec()));
    let state = push(g, Value::Dict(vec![(name, header)]));
    let data = push(g, Value::Tuple(vec![global, state]));
    push(g, Value::NewObj { data, list, dict })
}
fn crows(g: &mut Graph, header: NodeId, rows: Vec<NodeId>) -> NodeId {
    rowset(g, b"dbutil.CRowset", header, rows, Vec::new())
}
fn keyval(g: &mut Graph, fields: Vec<(NodeId, NodeId)>) -> NodeId {
    let class = push(g, Value::Bytes(b"util.KeyVal".to_vec()));
    let state = push(g, Value::Dict(fields));
    push(g, Value::Instance { class, state })
}

pub fn market_groups(facts: &MarketFacts, limit: Limits) -> Result<Graph> {
    use std::collections::BTreeMap;
    let columns: &[(&[u8], i64)] = &[
        (b"marketGroupID", DB_I4),
        (b"parentGroupID", DB_I4),
        (b"marketGroupNameID", DB_I4),
        (b"descriptionID", DB_I4),
        (b"iconID", DB_I4),
        (b"hasTypes", DB_BOOL),
    ];
    let mut g = none();
    let header = descriptor(&mut g, columns);
    let mut buckets = BTreeMap::<Option<u32>, Vec<NodeId>>::new();
    for market_common::crucible::MarketGroup(id, parent, name, desc, icon, leaf) in
        facts.groups.iter().copied()
    {
        // The stock icon loader accepts an exact Python int as a graphic ID.
        // The packed DBRow puts the hasTypes value bit before the six null bits.
        let mut raw = [0u8; 21];
        raw[20] = u8::from(leaf);
        for (index, id) in [Some(id), parent, Some(name), Some(desc), icon]
            .into_iter()
            .enumerate()
        {
            if let Some(id) = id {
                let offset = index * 4;
                raw[offset..offset + 4].copy_from_slice(&i32::try_from(id)?.to_le_bytes());
            } else {
                raw[20] |= 1 << (index + 1);
            }
        }
        let item = push(
            &mut g,
            Value::DbRow {
                descriptor: header,
                packed: pack_dbrow_literals(&raw, limit.bytes)?,
                objects: Vec::new(),
            },
        );
        buckets.entry(parent).or_default().push(item);
    }
    let mut groups = Vec::with_capacity(buckets.len());
    for (parent, items) in buckets {
        let key = push(
            &mut g,
            parent.map_or(Value::None, |parent| Value::Int(parent.into())),
        );
        let group = crows(&mut g, header, items);
        groups.push((key, group));
    }
    g.root = rowset(&mut g, b"dbutil.CFilterRowset", header, Vec::new(), groups);
    Ok(g)
}

const ORDER_COLUMNS: &[(&[u8], i64)] = &[
    (b"price", DB_R8),
    (b"volRemaining", DB_I8),
    (b"typeID", DB_I8),
    (b"range", DB_I8),
    (b"orderID", DB_I8),
    (b"volEntered", DB_I8),
    (b"minVolume", DB_I8),
    (b"bid", DB_I8),
    (b"issueDate", DB_I8),
    (b"duration", DB_I8),
    (b"stationID", DB_I8),
    (b"regionID", DB_I8),
    (b"solarSystemID", DB_I8),
    (b"constellationID", DB_I8),
    (b"jumps", DB_I8),
];
fn order_fields(order: &OrderRow) -> Result<[i64; 15]> {
    let unix = market_common::unix_timestamp(&order.issued_at)?;
    let issue_date = (unix + 11_644_473_600) * FILETIME_SECOND as i64;
    Ok([
        order.price.to_bits() as i64,
        i64::try_from(order.vol_remaining)?,
        order.type_id.into(),
        order.range_value.into(),
        order.order_id,
        i64::try_from(order.vol_entered)?,
        i64::try_from(order.min_volume)?,
        i64::from(order.bid),
        issue_date,
        order.duration_days.into(),
        i64::try_from(order.station_id)?,
        order.region_id.into(),
        order.solar_system_id.into(),
        order.constellation_id.into(),
        0,
    ])
}
fn order_book(book: &OrderBookResponse, limit: Limits) -> Result<Graph> {
    let mut g = none();
    let header = descriptor(&mut g, ORDER_COLUMNS);
    let mut sides = Vec::with_capacity(2);
    for orders in [&book.sells, &book.buys] {
        let mut rows = Vec::with_capacity(orders.len());
        for order in orders {
            rows.push(row(&mut g, header, &order_fields(order)?.map(Some), limit)?);
        }
        sides.push(crows(&mut g, header, rows));
    }
    g.root = push(&mut g, Value::Tuple(sides));
    Ok(g)
}
fn owner_orders(rows: &[OwnerOrderRow], limit: Limits) -> Result<Graph> {
    let mut g = none();
    let mut columns = ORDER_COLUMNS.to_vec();
    columns.extend([
        (b"charID".as_slice(), DB_I8),
        (b"escrow".as_slice(), DB_R8),
        (b"orderState".as_slice(), DB_I8),
        (b"accountKey".as_slice(), DB_I8),
    ]);
    let header = descriptor(&mut g, &columns);
    let mut items = Vec::new();
    for record in rows.iter().filter(|row| row.state == "open") {
        let o = &record.row;
        let mut fields = order_fields(o)?.map(Some).to_vec();
        fields.extend([
            Some(i64::try_from(record.owner_id)?),
            Some(record.escrow.to_bits() as i64),
            Some(0),
            Some(crucysian_domain::ids::MASTER_ACCOUNT_KEY),
        ]);
        items.push(row(&mut g, header, &fields, limit)?);
    }
    g.root = crows(&mut g, header, items);
    Ok(g)
}
fn summary(rows: &[SummaryRow], limit: Limits) -> Result<Graph> {
    let mut g = none();
    let header = descriptor(
        &mut g,
        &[
            (b"typeID", DB_I8),
            (b"price", DB_R8),
            (b"volRemaining", DB_I8),
            (b"stationID", DB_I8),
        ],
    );
    let mut groups = Vec::new();
    for quote in rows {
        if let (Some(price), Some(station)) = (quote.best_ask_price, quote.best_ask_station_id) {
            let key = push(&mut g, Value::Int(i64::from(quote.type_id)));
            let item = row(
                &mut g,
                header,
                &[
                    Some(quote.type_id.into()),
                    Some(price.to_bits() as i64),
                    Some(i64::try_from(quote.total_ask_quantity)?),
                    Some(i64::try_from(station)?),
                ],
                limit,
            )?;
            groups.push((key, item));
        }
    }
    g.root = push(&mut g, Value::Dict(groups));
    Ok(g)
}
fn history(history: &HistoryResponse, is_old: bool, limit: Limits) -> Result<Graph> {
    let mut g = none();
    let header = descriptor(
        &mut g,
        &[
            (b"historyDate", DB_I8),
            (b"lowPrice", DB_R8),
            (b"highPrice", DB_R8),
            (b"avgPrice", DB_R8),
            (b"volume", DB_I8),
            (b"orders", DB_I8),
        ],
    );
    let cutoff = i64::try_from(filetime_now()?.saturating_sub(5 * FILETIME_DAY))?;
    let mut rows = Vec::new();
    for record in &history.rows {
        let unix = market_common::unix_timestamp(&format!("{}T00:00:00Z", record.day))?;
        let date = (unix + 11_644_473_600) * FILETIME_SECOND as i64;
        if (date < cutoff) != is_old {
            continue;
        }
        rows.push(row(
            &mut g,
            header,
            &[
                Some(date),
                Some(record.low_price.to_bits() as i64),
                Some(record.high_price.to_bits() as i64),
                Some(record.avg_price.to_bits() as i64),
                Some(i64::try_from(record.volume)?),
                Some(i64::from(record.order_count)),
            ],
            limit,
        )?);
    }
    g.root = crows(&mut g, header, rows);
    Ok(g)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{DbCell, dbrow_cells, decode, encode_legacy, resolve_bytes};
    use market_common::crucible::MarketGroup;

    #[test]
    fn market_group_icons_decode_as_python_ints() -> Result<()> {
        let facts = MarketFacts {
            build: 360229,
            groups: vec![
                MarketGroup(2, None, 65130, 64056, Some(2703), false),
                MarketGroup(204, Some(2), 65591, 64517, None, true),
            ],
            station_operations: Vec::new(),
            npc_trades: Vec::new(),
        };
        let limits = Limits::default();
        let groups = market_groups(&facts, limits)?;
        let groups = decode(&encode_legacy(&groups, limits)?, limits)?;
        let Value::NewObj { dict, .. } = &groups.nodes[groups.root] else {
            panic!("Expected market buckets by parent group");
        };
        assert!(matches!(groups.nodes[dict[0].0], Value::None));
        assert!(matches!(groups.nodes[dict[1].0], Value::Int(2)));
        let Value::NewObj { list, .. } = &groups.nodes[dict[0].1] else {
            panic!("Expected a market group rowset");
        };
        let (columns, cells) = dbrow_cells(&groups, list[0])?;
        assert_eq!(resolve_bytes(&groups, columns[4].name, &[])?, b"iconID");
        assert_eq!(columns[4].db_type, DB_I4);
        assert_eq!(cells[1], DbCell::Null);
        assert_eq!(cells[4], DbCell::Signed(2703));
        assert_eq!(cells[5], DbCell::Boolean(false));
        let Value::NewObj { list, .. } = &groups.nodes[dict[1].1] else {
            panic!("Expected a market group rowset");
        };
        let (_, cells) = dbrow_cells(&groups, list[0])?;
        assert_eq!(cells[1], DbCell::Signed(2));
        assert_eq!(cells[4], DbCell::Null);
        assert_eq!(cells[5], DbCell::Boolean(true));
        Ok(())
    }
}

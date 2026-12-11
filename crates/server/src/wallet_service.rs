//! Personal wallet startup/balance/journal reads; amounts remain canonical SQL
//! integer minor units. Market and corporation-wallet operations are separate.
use crate::{
    blocking_work::BlockingWork,
    bulk_service::BulkBaseline,
    character_details::CurrencyMinor,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    compatibility::matches_target_marshal_table,
    ids::{AUR_ACCOUNT_KEY, CASH_ACCOUNT_KEYS, MASTER_ACCOUNT_KEY, cash_balance_name},
};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy, exceptions::PublicError, pack_dbrow_literals,
    rpc::ServiceRequest,
};
use crucysian_storage::{
    Storage,
    wallet_reads::{WalletJournalQuery, WalletReadRequest, WalletReadSnapshot},
};
use std::{collections::BTreeMap, sync::Arc};

pub const WALLET_METHODS: &[&str] = &["GetCashBalance", "GetKeyMap", "GetEntryTypes", "GetJournal"];
pub const BILL_TYPE_METHODS: &[&str] = &["GetBillTypes"];
pub struct WalletService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    keys: Arc<Graph>,
    types: Arc<Graph>,
    _baseline: Arc<BulkBaseline>,
    corporate: Option<Arc<crate::rpc::Docked<crate::corporation_domain::CorporationDomain>>>,
}
impl WalletService {
    /// The corporate branches of these methods are that corporation's business.
    pub(crate) fn with_corporate(
        mut self,
        corporate: Arc<crate::rpc::Docked<crate::corporation_domain::CorporationDomain>>,
    ) -> Self {
        self.corporate = Some(corporate);
        self
    }
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        baseline: Arc<BulkBaseline>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings) && baseline.proof()?.uses_storage(&storage),
            "wallet target/static authority mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            limits,
            keys: Arc::new(key_map(limits)?),
            types: Arc::new(entry_types(limits)?),
            _baseline: baseline,
            corporate: None,
        })
    }
}
#[derive(Clone, Copy)]
enum Operation {
    Keys,
    Types,
    Balance(u32),
    Journal(WalletJournalQuery),
    Corporation,
}
impl ServiceHandler for WalletService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("wallet read requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "wallet account authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("wallet requires selected character")?;
            let operation = parse(request, &self.strings)?;
            match operation {
                Operation::Keys => return Ok(ServiceReply::graph(Arc::clone(&self.keys))),
                Operation::Types => return Ok(ServiceReply::graph(Arc::clone(&self.types))),
                Operation::Corporation => {
                    let Some(corporate) = &self.corporate else {
                        return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
                    };
                    let g = request.graph();
                    let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
                    let args = crate::wire::Args::read(g, request.args(), request.kwargs(), &self.strings)?;
                    return corporate
                        .run(session, String::from_utf8_lossy(method).into_owned(), args, 0)
                        .await;
                }
                _ => {}
            }
            let (storage, expected, limits) =
                (self.storage.clone(), Arc::clone(&selected), self.limits);
            let (reply, guard) = self
                .work
                .submit(move || -> Result<_> {
                    let journal = match operation {
                        Operation::Journal(query) => Some(query),
                        _ => None,
                    };
                    let snapshot = storage.wallet_read_snapshot(
                        WalletReadRequest {
                            account_id: expected.account_id,
                            character_id: expected.character_id,
                            expected_context_revision: expected.context_revision,
                        },
                        journal,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &snapshot.profile),
                        "wallet selected context changed"
                    );
                    let graph = match operation {
                        Operation::Balance(key) => balance(&snapshot, key)?,
                        Operation::Journal(query) => {
                            journal_rows(&snapshot, query.account_key, limits)?
                        }
                        _ => bail!("invalid wallet read dispatch"),
                    };
                    encode_legacy(&graph, limits)?;
                    let (current, guard) = storage.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    if !same_inventory_context(&expected, &current)
                        || current.data_revision != snapshot.profile.data_revision
                    {
                        return Err(crucysian_storage::Error::PublicationBusy.into());
                    }
                    Ok((Arc::new(graph), guard))
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|current| Arc::ptr_eq(&current, &selected)),
                "wallet selected control revoked"
            );
            Ok(ServiceReply::guarded_graph(reply, guard))
        })
    }
}
fn parse(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<Operation> {
    let g = request.graph();
    let method = crate::bulk_service::ascii(g, request.method(), strings)?;
    let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
        bail!("wallet argument tuple")
    };
    let mut keywords = BTreeMap::new();
    if let Some(kwargs) = request.kwargs() {
        let Some(Value::Dict(items)) = g.nodes.get(kwargs) else {
            bail!("wallet keyword dictionary")
        };
        ensure!(items.len() <= 6, "wallet keyword count");
        for &(key, value) in items {
            let name = crate::bulk_service::ascii(g, key, strings)?;
            ensure!(
                keywords.insert(name, value).is_none(),
                "duplicate wallet keyword"
            );
        }
    }
    match method {
        b"GetKeyMap" | b"GetEntryTypes" => {
            ensure!(
                args.is_empty() && keywords.is_empty(),
                "wallet static read takes no arguments"
            );
            Ok(if method == b"GetKeyMap" {
                Operation::Keys
            } else {
                Operation::Types
            })
        }
        b"GetCashBalance" => {
            let values = arguments(
                args,
                keywords,
                [b"corpAccount".as_slice(), b"accountKey".as_slice()],
            )?;
            let corp = values[0]
                .map(|n| boolean(g, n))
                .transpose()?
                .unwrap_or(false);
            let key = values[1]
                .map(|n| optional_number(g, n))
                .transpose()?
                .flatten()
                .unwrap_or(MASTER_ACCOUNT_KEY as u64);
            if corp {
                return Ok(Operation::Corporation);
            }
            ensure!(personal_key(key), "personal wallet account key");
            Ok(Operation::Balance(u32::try_from(key)?))
        }
        b"GetJournal" => {
            let values = arguments(
                args,
                keywords,
                [
                    b"accountKey".as_slice(),
                    b"fromDate".as_slice(),
                    b"entryTypeID".as_slice(),
                    b"corpAccount".as_slice(),
                    b"transactionID".as_slice(),
                    b"rev".as_slice(),
                ],
            )?;
            let key = number(g, values[0].context("wallet journal requires account key")?)?;
            let corp = values[3]
                .map(|n| boolean(g, n))
                .transpose()?
                .unwrap_or(false);
            if corp {
                return Ok(Operation::Corporation);
            }
            ensure!(personal_key(key), "personal wallet journal key");
            let from = values[1]
                .map(|n| optional_number(g, n))
                .transpose()?
                .flatten();
            // UI supplies a UTC calendar date. Include the selected day using
            // an exclusive next-midnight boundary, not a fabricated event date.
            const DAY: u64 = crucysian_domain::clock::FILETIME_DAY;
            let before_filetime = from
                .map(|date| {
                    (date / DAY)
                        .checked_add(1)
                        .and_then(|day| day.checked_mul(DAY))
                        .context("wallet date range")
                })
                .transpose()?;
            let entry_type_id = values[2]
                .map(|n| optional_number(g, n))
                .transpose()?
                .flatten()
                .map(u32::try_from)
                .transpose()?;
            let transaction_id = values[4]
                .map(|n| optional_number(g, n))
                .transpose()?
                .flatten();
            let reverse = values[5]
                .map(|n| boolean(g, n))
                .transpose()?
                .unwrap_or(false);
            Ok(Operation::Journal(WalletJournalQuery {
                account_key: u32::try_from(key)?,
                before_filetime,
                entry_type_id,
                transaction_id,
                reverse,
            }))
        }
        _ => bail!("unsupported wallet method"),
    }
}
fn arguments<const N: usize>(
    args: &[NodeId],
    mut kwargs: BTreeMap<&[u8], NodeId>,
    names: [&[u8]; N],
) -> Result<[Option<NodeId>; N]> {
    ensure!(args.len() <= N, "wallet argument count");
    let mut values = [None; N];
    for (index, name) in names.iter().enumerate() {
        let keyword = kwargs.remove::<[u8]>(name);
        ensure!(
            index >= args.len() || keyword.is_none(),
            "duplicate wallet positional/keyword argument"
        );
        values[index] = args.get(index).copied().or(keyword);
    }
    ensure!(kwargs.is_empty(), "unknown wallet keyword");
    Ok(values)
}
/// A pilot's own wallets: ISK in the first cash key, and Aurum.
fn personal_key(key: u64) -> bool {
    i64::try_from(key).is_ok_and(|key| key == MASTER_ACCOUNT_KEY || key == AUR_ACCOUNT_KEY)
}
fn number(g: &Graph, n: NodeId) -> Result<u64> {
    let value = g.nodes.get(n).context("wallet numeric node")?;
    Ok(u64::try_from(crate::bulk_service::integer(value)?)?)
}
fn optional_number(g: &Graph, n: NodeId) -> Result<Option<u64>> {
    if matches!(g.nodes.get(n), Some(Value::None)) {
        Ok(None)
    } else {
        Ok(Some(number(g, n)?))
    }
}
fn boolean(g: &Graph, n: NodeId) -> Result<bool> {
    if let Some(Value::Bool(value)) = g.nodes.get(n) {
        return Ok(*value);
    }
    match number(g, n)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => bail!("wallet flag must be zero or one"),
    }
}
fn balance(snapshot: &WalletReadSnapshot, key: u32) -> Result<Graph> {
    let value = match i64::from(key) {
        MASTER_ACCOUNT_KEY => CurrencyMinor {
            minor_units: snapshot.isk_minor_units,
            minor_units_per_unit: snapshot.isk_scale,
        },
        AUR_ACCOUNT_KEY => CurrencyMinor {
            minor_units: snapshot.aur_minor_units,
            minor_units_per_unit: snapshot.aur_scale,
        },
        _ => bail!("unsupported personal wallet denomination"),
    }
    .display_amount()?;
    Ok(Graph {
        root: 0,
        nodes: vec![Value::Float(value)],
    })
}

pub struct BillTypeService {
    storage: Storage,
    strings: Arc<[Vec<u8>]>,
    reply: Arc<Graph>,
    _baseline: Arc<BulkBaseline>,
}
impl BillTypeService {
    /// Preserve the six original target DBRows and their complete descriptor.
    pub fn new(
        storage: Storage,
        baseline: Arc<BulkBaseline>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings) && baseline.proof()?.uses_storage(&storage),
            "bill type authority mismatch"
        );
        let native = baseline.proof()?.load_verified_source(6400004, 64 * 1024)?;
        ensure!(
            native.source().rows == 6 && native.columns().iter().any(|c| c.name == "billTypeID"),
            "target bill type source shape"
        );
        let (base, extra, root) = native.fragment(0..6, 6)?.into_overlay();
        let mut graph = base.graph().clone();
        graph.nodes.extend(extra);
        graph.root = root;
        encode_legacy(&graph, limits)?;
        Ok(Self {
            storage,
            strings,
            reply: Arc::new(graph),
            _baseline: baseline,
        })
    }
}
impl ServiceHandler for BillTypeService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "bill type account authority mismatch"
            );
            let g = request.graph();
            ensure!(
                crate::bulk_service::ascii(g, request.method(), &self.strings)? == b"GetBillTypes",
                "unsupported bill type method"
            );
            ensure!(
                matches!(g.nodes.get(request.args()),Some(Value::Tuple(args)) if args.is_empty()),
                "bill type read takes no arguments"
            );
            if let Some(n) = request.kwargs() {
                ensure!(
                    matches!(g.nodes.get(n),Some(Value::Dict(args)) if args.is_empty()),
                    "bill type read takes no keywords"
                );
            }
            Ok(Arc::clone(&self.reply))
        })
    }
}

use crucysian_protocol::push;
fn rowset(
    columns: &[(&[u8], i64)],
    rows: impl IntoIterator<Item = (Vec<u8>, Vec<Value>)>,
    limits: Limits,
) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let class = push(&mut g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let fields = columns
        .iter()
        .map(|(name, kind)| {
            let name = push(&mut g, Value::Bytes(name.to_vec()));
            let kind = push(&mut g, Value::Int(*kind));
            push(&mut g, Value::Tuple(vec![name, kind]))
        })
        .collect();
    let fields = push(&mut g, Value::Tuple(fields));
    let args = push(&mut g, Value::Tuple(vec![fields]));
    let data = push(&mut g, Value::Tuple(vec![class, args]));
    let descriptor = push(
        &mut g,
        Value::Reduce {
            data,
            list: vec![],
            dict: vec![],
        },
    );
    let class = push(&mut g, Value::Global(b"dbutil.CRowset".to_vec()));
    let class = push(&mut g, Value::Tuple(vec![class]));
    let key = push(&mut g, Value::Bytes(b"header".to_vec()));
    let state = push(&mut g, Value::Dict(vec![(key, descriptor)]));
    let data = push(&mut g, Value::Tuple(vec![class, state]));
    let mut list = Vec::new();
    for (raw, objects) in rows {
        let packed = pack_dbrow_literals(&raw, 256)?;
        let objects = objects.into_iter().map(|v| push(&mut g, v)).collect();
        list.push(push(
            &mut g,
            Value::DbRow {
                descriptor,
                packed,
                objects,
            },
        ));
    }
    g.root = push(
        &mut g,
        Value::NewObj {
            data,
            list,
            dict: vec![],
        },
    );
    encode_legacy(&g, limits)?;
    Ok(g)
}
/// The first cash division's name message; the other six follow it in key order.
const CASH_DIVISION_NAME_MESSAGE: i64 = 59917;
fn key_map(limits: Limits) -> Result<Graph> {
    // Only the seven cash divisions are returned: the target zips this rowset
    // to its seven corporation-wallet labels and takes row zero for personal ISK.
    rowset(
        &[(b"keyID", 3), (b"keyName", 130), (b"keyNameID", 3)],
        CASH_ACCOUNT_KEYS.map(|key| {
            let message = CASH_DIVISION_NAME_MESSAGE + key - MASTER_ACCOUNT_KEY;
            let mut raw = vec![0u8; 9];
            raw[..4].copy_from_slice(&(key as u32).to_le_bytes());
            raw[4..8].copy_from_slice(&(message as u32).to_le_bytes());
            let name = cash_balance_name(key).expect("every CASH_ACCOUNT_KEYS key is a cash key");
            (raw, vec![Value::Unicode(name)])
        }),
        limits,
    )
}
/// Target `const.ref*` from 1 to `refPlexConversion` take consecutive names from
/// localization message 59792 upward, checked against the client's own archive.
const ENTRY_NAME_BASE: u32 = 59_792;
const LAST_CONSECUTIVE_ENTRY: u32 = 108;
/// `refAurumTokenConversion` sits outside that block.
const AURUM_TOKEN_ENTRY: (u32, u32) = (111, 261_457);
/// The wallet drops any journal row whose type is missing here (00105:1448), so
/// this is the target's whole list and not only the types in use today. The client
/// replaces each name from its message ID (00989:71-74), so none is sent.
fn entry_types(limits: Limits) -> Result<Graph> {
    let rows = (1..=LAST_CONSECUTIVE_ENTRY)
        .map(|id| (id, ENTRY_NAME_BASE + id))
        .chain([AURUM_TOKEN_ENTRY])
        .map(|(id, name_id)| {
            let mut raw = vec![0u8; 9];
            raw[..4].copy_from_slice(&id.to_le_bytes());
            raw[4..8].copy_from_slice(&name_id.to_le_bytes());
            (raw, vec![Value::Unicode(String::new())])
        });
    rowset(
        &[
            (b"entryTypeID", 3),
            (b"entryTypeName", 130),
            (b"entryTypeNameID", 3),
        ],
        rows,
        limits,
    )
}

fn journal_rows(snapshot: &WalletReadSnapshot, account_key: u32, limits: Limits) -> Result<Graph> {
    let (scale, currency) = match i64::from(account_key) {
        MASTER_ACCOUNT_KEY => (snapshot.isk_scale, 0_i32),
        AUR_ACCOUNT_KEY => (snapshot.aur_scale, 1_i32),
        _ => bail!("unsupported journal currency"),
    };
    let mut rows = Vec::with_capacity(snapshot.entries.len());
    for entry in &snapshot.entries {
        let amount = CurrencyMinor {
            minor_units: entry.delta_minor_units,
            minor_units_per_unit: scale,
        }
        .display_amount()?;
        let balance = CurrencyMinor {
            minor_units: entry.balance_after,
            minor_units_per_unit: scale,
        }
        .display_amount()?;
        let mut raw = vec![0u8; 58];
        raw[..8].copy_from_slice(&i64::try_from(entry.transaction_id)?.to_le_bytes());
        raw[8..16].copy_from_slice(&i64::try_from(entry.transaction_filetime)?.to_le_bytes());
        if let Some(reference) = entry.reference_id {
            raw[16..24].copy_from_slice(&i64::try_from(reference)?.to_le_bytes());
        } else {
            raw[56] |= 1 << 5;
        }
        raw[24..32].copy_from_slice(&amount.to_le_bytes());
        raw[32..40].copy_from_slice(&balance.to_le_bytes());
        raw[40..44].copy_from_slice(&i32::try_from(entry.entry_type_id)?.to_le_bytes());
        raw[44..48].copy_from_slice(&i32::try_from(entry.owner_id1)?.to_le_bytes());
        raw[48..52].copy_from_slice(&i32::try_from(entry.owner_id2)?.to_le_bytes());
        // Target constants: creditsISK=0, creditsAURUM=1.
        raw[52..56].copy_from_slice(&currency.to_le_bytes());
        let description = if let Some(description) = &entry.description {
            Value::Unicode(description.clone())
        } else {
            raw[57] |= 1;
            Value::None
        };
        rows.push((raw, vec![description]));
    }
    rowset(
        &[
            (b"transactionID", 20),
            (b"transactionDate", 64),
            (b"entryTypeID", 3),
            (b"ownerID1", 3),
            (b"ownerID2", 3),
            (b"referenceID", 20),
            (b"amount", 5),
            (b"balance", 5),
            (b"description", 130),
            (b"currency", 3),
        ],
        rows,
        limits,
    )
}

//! Local, bounded client exception collection using the target alert protocol.
//! Diagnostic state is process-local; it is never authoritative gameplay state.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest, unpack_macho,
};
use crucysian_storage::Storage;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

pub const CLIENT_ALERT_METHODS: &[&str] = &[
    "BeanCount",
    "SendClientStackTraceAlert",
    "BeanDelivery",
    "GetLogModeForError",
    "GroupBeanDelivery",
];
const MAX_ERRORS: usize = 1024;
const MAX_TEXT: usize = 128 * 1024;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_BATCH: usize = MAX_ERRORS;
const MAX_EMPTY_GROUP_COMPRESSED: usize = 128;

#[derive(Default)]
struct Alerts {
    errors: BTreeMap<(u64, i64), ClientException>,
    by_id: BTreeMap<i64, (u64, i64)>,
    bytes: usize,
    next_id: i64,
}

/// First actual trace and subsequent reported occurrences, available to local
/// developer tooling without exposing an HTTP endpoint or forwarding to CCP.
#[derive(Clone)]
pub struct ClientException {
    pub error_id: i64,
    pub account_id: u64,
    pub stack_label: Vec<u8>,
    pub trace: Vec<u8>,
    pub mode: Vec<u8>,
    pub next_error_key_hash: Option<i64>,
    pub occurrences: u64,
    pub last_report_filetime: u64,
}

pub struct ClientAlertService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    alerts: Arc<Mutex<Alerts>>,
}
impl ClientAlertService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "alert marshal table mismatch"
        );
        // IDs cannot exceed the retained-record cap because they are never
        // recycled. Validate the largest mutating reply before collection can
        // change state, including with unusually small configured wire limits.
        encode_legacy(&mode_reply(Some(MAX_ERRORS as i64)), limits)?;
        Ok(Self {
            storage,
            work,
            strings,
            limits,
            alerts: Arc::new(Mutex::new(Alerts::default())),
        })
    }
    /// Copy on an explicitly admitted worker, not on a render or simulation tick.
    pub fn snapshot(&self) -> Result<Vec<ClientException>> {
        Ok(self
            .alerts
            .lock()
            .map_err(|_| anyhow::anyhow!("client alert authority unavailable"))?
            .errors
            .values()
            .cloned()
            .collect())
    }
}

enum Operation {
    Count(i64),
    Trace {
        hash: i64,
        label: Vec<u8>,
        trace: Vec<u8>,
        mode: Vec<u8>,
        next_error_key_hash: Option<i64>,
    },
    Delivery(Vec<(i64, u64, u64)>),
    Modes(Vec<(i64, i64, Vec<u8>)>),
    Groups(Vec<u8>),
}
impl ServiceHandler for ClientAlertService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "client alert authority mismatch"
            );
            let operation = parse(request, &self.strings)?;
            let alerts = Arc::clone(&self.alerts);
            let account = session.account().id;
            let limits = self.limits;
            let reply = self
                .work
                .submit(move || -> Result<Graph> {
                    let now = crate::clock::filetime_now()?;
                    let mut alerts = alerts
                        .lock()
                        .map_err(|_| anyhow::anyhow!("client alert authority unavailable"))?;
                    let graph = apply(&mut alerts, account, operation, now)?;
                    encode_legacy(&graph, limits)?;
                    Ok(graph)
                })?
                .await??;
            Ok(Arc::new(reply))
        })
    }
}

fn apply(alerts: &mut Alerts, account: u64, operation: Operation, now: u64) -> Result<Graph> {
    match operation {
        Operation::Count(hash) => Ok(mode_reply(
            alerts.errors.get(&(account, hash)).map(|e| e.error_id),
        )),
        Operation::Trace {
            hash,
            label,
            trace,
            mode,
            next_error_key_hash,
        } => {
            let key = (account, hash);
            if let Some(error) = alerts.errors.get_mut(&key) {
                ensure!(
                    error.stack_label == label,
                    "client exception hash collision"
                );
                error.occurrences = error
                    .occurrences
                    .checked_add(1)
                    .context("client exception counter overflow")?;
                error.last_report_filetime = now;
                return Ok(mode_reply(Some(error.error_id)));
            }
            let bytes = std::mem::size_of::<ClientException>()
                .checked_add(label.len())
                .and_then(|n| n.checked_add(trace.len()))
                .and_then(|n| n.checked_add(mode.len()))
                .context("client exception size overflow")?;
            let total = alerts
                .bytes
                .checked_add(bytes)
                .context("client exception budget overflow")?;
            ensure!(
                alerts.errors.len() < MAX_ERRORS && total <= MAX_BYTES,
                "client exception collection is full"
            );
            let id = alerts
                .next_id
                .checked_add(1)
                .context("client exception ID exhausted")?;
            alerts.errors.insert(
                key,
                ClientException {
                    error_id: id,
                    account_id: account,
                    stack_label: label,
                    trace,
                    mode,
                    next_error_key_hash,
                    occurrences: 1,
                    last_report_filetime: now,
                },
            );
            alerts.by_id.insert(id, key);
            alerts.next_id = id;
            alerts.bytes = total;
            Ok(mode_reply(Some(id)))
        }
        Operation::Delivery(delivery) => {
            // Validate the complete batch before changing a counter. IDs belong
            // to actual retained traces from this authenticated account.
            let mut updates = Vec::with_capacity(delivery.len());
            for (id, count, time) in delivery {
                let key = alerts
                    .by_id
                    .get(&id)
                    .filter(|key| key.0 == account)
                    .context("unknown client exception ID")?;
                let error = alerts
                    .errors
                    .get(key)
                    .context("client exception index mismatch")?;
                let count = error
                    .occurrences
                    .checked_add(count)
                    .context("client exception counter overflow")?;
                updates.push((*key, count, now.min(error.last_report_filetime.max(time))));
            }
            for (key, count, time) in updates {
                let error = alerts
                    .errors
                    .get_mut(&key)
                    .context("client exception disappeared")?;
                error.occurrences = count;
                error.last_report_filetime = time;
            }
            Ok(Graph {
                root: 0,
                nodes: vec![Value::None],
            })
        }
        Operation::Modes(modes) => {
            let mut graph = Graph {
                root: 0,
                nodes: vec![],
            };
            let mut changes = Vec::new();
            for (hash, id, mode) in modes {
                if let Some(error) = alerts.errors.get(&(account, hash)) {
                    ensure!(error.error_id == id, "client exception ID mismatch");
                    if mode != b"B" {
                        let k = push(&mut graph, Value::Int(hash));
                        let v = push(&mut graph, Value::Bytes(b"B".to_vec()));
                        changes.push((k, v));
                    }
                }
            }
            let changes = push(&mut graph, Value::Dict(changes));
            // This service selects batched counting, never detail-group mode;
            // consequently it has no detailed-user flooding classifications.
            let flooded = push(&mut graph, Value::List(vec![]));
            graph.root = push(&mut graph, Value::Tuple(vec![changes, flooded]));
            Ok(graph)
        }
        Operation::Groups(compressed) => {
            // 00303.py CompressGroupBeans uses zlib.compress(yaml.dump(...)).
            // The client sends this even when batched B mode produces no
            // detailed groups. Parse only the exact target empty-map encoding;
            // never invoke a YAML object loader or acknowledge nonempty data.
            ensure!(
                compressed.len() >= 2
                    && compressed[0] & 0x0f == 8
                    && compressed[0] >> 4 <= 7
                    && (u16::from(compressed[0]) * 256 + u16::from(compressed[1])) % 31 == 0,
                "client grouped report requires zlib"
            );
            let yaml = unpack_macho(&compressed, 3)?;
            ensure!(
                yaml == b"{}\n",
                "nonempty client grouped logging is unsupported in batched mode"
            );
            Ok(Graph {
                root: 0,
                nodes: vec![Value::None],
            })
        }
    }
}
use crucysian_protocol::push;
fn mode_reply(id: Option<i64>) -> Graph {
    Graph {
        root: 2,
        nodes: vec![
            id.map(Value::Int).unwrap_or(Value::None),
            if id.is_some() {
                Value::Bytes(b"B".to_vec())
            } else {
                Value::None
            },
            Value::Tuple(vec![0, 1]),
        ],
    }
}
fn text(graph: &Graph, id: NodeId, strings: &[Vec<u8>], max: usize) -> Result<Vec<u8>> {
    let text = match graph.nodes.get(id) {
        Some(Value::Unicode(text)) => text.as_bytes(),
        _ => resolve_bytes(graph, id, strings)?,
    };
    ensure!(text.len() <= max, "client exception text exceeds limit");
    Ok(text.to_vec())
}
fn integer(graph: &Graph, id: NodeId) -> Result<i64> {
    crate::bulk_service::integer(
        graph
            .nodes
            .get(id)
            .context("missing client exception integer")?,
    )
}
fn parse(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<Operation> {
    let graph = request.graph();
    let method = text(graph, request.method(), strings, 64)?;
    if let Some(kwargs) = request.kwargs() {
        ensure!(
            matches!(graph.nodes.get(kwargs), Some(Value::Dict(k)) if k.is_empty()),
            "client alert takes no keywords"
        );
    }
    let args = match graph.nodes.get(request.args()) {
        Some(Value::Tuple(args)) => args,
        _ => bail!("client alert arguments required"),
    };
    match method.as_slice() {
        b"BeanCount" => {
            ensure!(args.len() == 1, "BeanCount argument count");
            Ok(Operation::Count(integer(graph, args[0])?))
        }
        b"SendClientStackTraceAlert" => {
            ensure!((3..=4).contains(&args.len()), "client trace argument count");
            let stack = match graph.nodes.get(args[0]) {
                Some(Value::Tuple(v)) | Some(Value::List(v)) if v.len() == 2 => v,
                _ => bail!("client stack identity required"),
            };
            let hash = integer(graph, stack[0])?;
            let label = text(graph, stack[1], strings, 4096)?;
            let trace = text(graph, args[1], strings, MAX_TEXT)?;
            let mode = text(graph, args[2], strings, 64)?;
            let next_error_key_hash =
                if args.len() == 4 && !matches!(graph.nodes.get(args[3]), Some(Value::None)) {
                    Some(integer(graph, args[3])?)
                } else {
                    None
                };
            Ok(Operation::Trace {
                hash,
                label,
                trace,
                mode,
                next_error_key_hash,
            })
        }
        b"GroupBeanDelivery" => {
            ensure!(args.len() == 1, "client grouped report argument count");
            let compressed = resolve_bytes(graph, args[0], strings)?;
            ensure!(
                !compressed.is_empty() && compressed.len() <= MAX_EMPTY_GROUP_COMPRESSED,
                "client grouped report exceeds bound"
            );
            Ok(Operation::Groups(compressed.to_vec()))
        }
        b"BeanDelivery" | b"GetLogModeForError" => {
            ensure!(args.len() == 1, "client alert batch argument count");
            let pairs = match graph.nodes.get(args[0]) {
                Some(Value::Dict(pairs)) if pairs.len() <= MAX_BATCH => pairs,
                _ => bail!("bounded client alert dictionary required"),
            };
            let mut seen = std::collections::BTreeSet::new();
            let mut delivery = Vec::new();
            let mut modes = Vec::new();
            for &(key, value) in pairs {
                let values = match graph.nodes.get(value) {
                    Some(Value::Tuple(v)) if v.len() == 2 => v,
                    _ => bail!("client alert pair required"),
                };
                if method == b"BeanDelivery" {
                    let id = integer(graph, key)?;
                    let count = integer(graph, values[0])?;
                    let time = integer(graph, values[1])?;
                    ensure!(
                        id > 0 && count > 0 && time > 0 && seen.insert(id.to_le_bytes().to_vec()),
                        "invalid or repeated client alert count"
                    );
                    delivery.push((id, count as u64, time as u64));
                } else {
                    let hash = integer(graph, key)?;
                    ensure!(
                        seen.insert(hash.to_le_bytes().to_vec()),
                        "repeated client exception hash"
                    );
                    modes.push((
                        hash,
                        integer(graph, values[0])?,
                        text(graph, values[1], strings, 1)?,
                    ));
                }
            }
            if method == b"BeanDelivery" {
                Ok(Operation::Delivery(delivery))
            } else {
                Ok(Operation::Modes(modes))
            }
        }
        _ => bail!("unsupported client alert method"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::decode;

    fn trace(hash: i64) -> Operation {
        Operation::Trace {
            hash,
            label: b"actual stack label".to_vec(),
            trace: b"actual exception traceback".to_vec(),
            mode: b"Error".to_vec(),
            next_error_key_hash: None,
        }
    }
    fn roundtrip(graph: &Graph) -> Result<Graph> {
        Ok(decode(
            &encode_legacy(graph, Limits::default())?,
            Limits::default(),
        )?)
    }
    fn pair(graph: &Graph) -> (&Value, &Value) {
        let Value::Tuple(fields) = &graph.nodes[graph.root] else {
            panic!("expected alert result tuple")
        };
        (&graph.nodes[fields[0]], &graph.nodes[fields[1]])
    }
    #[test]
    fn native_bean_delivery_accepts_python_long_filetime_without_losing_precision() -> Result<()> {
        // Observed native call 602 carried this exact FILETIME as Python long.
        let timestamp = 134_381_181_503_617_695_i64;
        let mut graph = Graph {
            root: 6,
            nodes: vec![
                Value::Bytes(b"BeanDelivery".to_vec()),
                Value::Int(1),
                Value::Int(6),
                Value::Long(timestamp.to_le_bytes().to_vec()),
                Value::Tuple(vec![2, 3]),
                Value::Dict(vec![(1, 4)]),
                Value::Tuple(vec![5]),
            ],
        };
        let payload = crucysian_protocol::rpc::build_service_request_payload(
            &graph,
            0,
            6,
            None,
            &[],
            Limits::default(),
        )?;
        graph.nodes.extend(payload.nodes);
        graph.root = payload.root;
        let request = ServiceRequest::decode(&graph, graph.root, &[], Limits::default())?;
        let mut alerts = Alerts::default();
        apply(&mut alerts, 7, trace(17), (timestamp - 1) as u64)?;
        let reply = apply(
            &mut alerts,
            7,
            parse(&request, &[])?,
            (timestamp + 1) as u64,
        )?;
        assert!(matches!(reply.nodes[reply.root], Value::None));
        assert_eq!(alerts.errors[&(7, 17)].occurrences, 7);
        assert_eq!(
            alerts.errors[&(7, 17)].last_report_filetime,
            timestamp as u64
        );
        assert!(
            integer(
                &Graph {
                    root: 0,
                    nodes: vec![Value::Float(timestamp as f64)]
                },
                0
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn native_negative_hash_collects_real_trace_and_counts_without_cross_account_updates()
    -> Result<()> {
        let request = crate::character_service::tests::request(
            "BeanCount",
            vec![Value::Int(-532_466_119)],
            false,
        )?;
        let mut alerts = Alerts::default();
        let unknown = roundtrip(&apply(&mut alerts, 7, parse(&request, &[])?, 100)?)?;
        assert_eq!(pair(&unknown), (&Value::None, &Value::None));
        let registered = roundtrip(&apply(&mut alerts, 7, trace(-532_466_119), 100)?)?;
        assert_eq!(
            pair(&registered),
            (&Value::Int(1), &Value::Bytes(b"B".to_vec()))
        );
        let counted = apply(&mut alerts, 7, parse(&request, &[])?, 110)?;
        assert_eq!(pair(&counted), pair(&registered));
        apply(&mut alerts, 7, Operation::Delivery(vec![(1, 20, 105)]), 110)?;
        assert_eq!(alerts.errors[&(7, -532_466_119)].occurrences, 21);
        assert_eq!(alerts.errors[&(7, -532_466_119)].last_report_filetime, 105);
        assert!(apply(&mut alerts, 8, Operation::Delivery(vec![(1, 1, 110)]), 110).is_err());
        assert!(
            apply(
                &mut alerts,
                7,
                Operation::Delivery(vec![(1, 2, 110), (99, 2, 110)]),
                110
            )
            .is_err()
        );
        assert_eq!(alerts.errors[&(7, -532_466_119)].occurrences, 21);
        assert_eq!(
            alerts.errors[&(7, -532_466_119)].trace,
            b"actual exception traceback"
        );
        Ok(())
    }
    #[test]
    fn full_collection_refuses_new_trace_without_replacing_previous_evidence() -> Result<()> {
        let mut alerts = Alerts::default();
        for hash in 0..MAX_ERRORS as i64 {
            apply(&mut alerts, 7, trace(hash), 100)?;
        }
        let before = (alerts.next_id, alerts.bytes);
        assert!(apply(&mut alerts, 7, trace(MAX_ERRORS as i64), 100).is_err());
        assert_eq!((alerts.next_id, alerts.bytes), before);
        assert_eq!(alerts.errors.len(), MAX_ERRORS);
        let repeated = apply(&mut alerts, 7, trace(0), 110)?;
        assert_eq!(repeated.nodes[0], Value::Int(1));
        assert_eq!(alerts.errors[&(7, 0)].occurrences, 2);
        Ok(())
    }
    #[test]
    fn batched_client_empty_group_delivery_is_validated_without_loading_yaml_objects() -> Result<()>
    {
        // Independently generated Python zlib.compress(b"{}\n"). Target
        // PyYAML's default empty mapping is flow braces plus one newline.
        let empty = vec![120, 156, 171, 174, 229, 2, 0, 2, 120, 1, 3];
        let request = crate::character_service::tests::request(
            "GroupBeanDelivery",
            vec![Value::Bytes(empty.clone())],
            false,
        )?;
        let mut alerts = Alerts::default();
        let reply = apply(&mut alerts, 7, parse(&request, &[])?, 100)?;
        assert!(matches!(reply.nodes[reply.root], Value::None));
        let mut trailing = empty.clone();
        trailing.push(0);
        for invalid in [
            empty[..empty.len() - 1].to_vec(),
            trailing,
            vec![
                120, 156, 171, 54, 180, 82, 48, 170, 229, 2, 0, 7, 198, 1, 192,
            ], // {1: 2}\n
            vec![
                120, 156, 83, 80, 24, 5, 163, 96, 20, 12, 119, 0, 0, 116, 180, 125, 1,
            ], // 1000 spaces
            b"{}\n".to_vec(),
        ] {
            let request = crate::character_service::tests::request(
                "GroupBeanDelivery",
                vec![Value::Bytes(invalid)],
                false,
            )?;
            assert!(apply(&mut alerts, 7, parse(&request, &[])?, 100).is_err());
        }
        assert!(alerts.errors.is_empty() && alerts.bytes == 0 && alerts.next_id == 0);
        Ok(())
    }
}

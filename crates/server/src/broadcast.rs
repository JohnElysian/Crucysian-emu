//! Prepared target-build GPCS broadcast notifications with recipient binding.
//! Wrapper evidence is recorded in CHARACTER_SESSION_EVIDENCE.md.
use anyhow::{Result, ensure};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, encode_legacy_overlay, marshal_int,
    macho::{Address, Body, Packet},
    overlay::substitute_integers,
};
use std::sync::Arc;

const CLIENT_PLACEHOLDER: i64 = i64::MIN;
const ACCOUNT_PLACEHOLDER: i64 = i64::MIN + 1;
const MAX_EVENT_BYTES: usize = 256;

/// One immutable serialized event shared by every intended recipient: the frame is
/// encoded ONCE, and each recipient's copy is the constant byte runs around its two
/// own integers (client and account ID), spliced in with the encoder's own minimal
/// integer form. The result is byte-identical to encoding the whole frame per
/// recipient, at the cost of a copy. The unbound frame is never sent.
pub struct PreparedBroadcast {
    /// The frame's bytes before, between and after the two recipient integers.
    segments: [Vec<u8>; 3],
    /// Which recipient integer fills each gap, in stream order.
    order: [Recipient; 2],
    retained_heap_bytes: usize,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Recipient {
    Client,
    Account,
}
/// Two probes per recipient integer, every byte different, all outside the I4 range,
/// so the only bytes that differ between the two probe encodings are those integers.
const PROBES: [(i64, i64); 2] = [
    (0x1111_1111_1111_1111, 0x3333_3333_3333_3333),
    (0x2222_2222_2222_2222, 0x4444_4444_4444_4444),
];
/// The marshal opcode of an eight-byte integer, which every probe takes.
const INT64_OPCODE: u8 = 3;
impl PreparedBroadcast {
    pub fn new(
        event_name: &str,
        args: Arc<Graph>,
        proxy_node_id: u64,
        table: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            !event_name.is_empty()
                && event_name.len() <= MAX_EVENT_BYTES
                && !event_name.bytes().any(|byte| byte.is_ascii_control()),
            "invalid broadcast event name"
        );
        let proxy = positive_integer(proxy_node_id)?;
        ensure!(
            matches!(args.nodes.get(args.root), Some(Value::Tuple(_))),
            "broadcast arguments must be a tuple"
        );
        ensure!(
            args.nodes.len() <= limits.nodes,
            "broadcast argument node budget"
        );
        for value in &args.nodes {
            if let Value::StringTable(index) = value {
                ensure!(
                    *index > 0 && usize::from(*index) <= table.len(),
                    "broadcast argument string-table reference"
                );
            }
        }
        // BroadcastStuff (1,args), then ServiceCall (0,payload). ObjectCall saves
        // this complete inner value once, using a genuine Blue MarshalStream.
        let offset = args.nodes.len();
        let service_root = offset
            .checked_add(3)
            .ok_or_else(|| anyhow::anyhow!("broadcast node budget"))?;
        let wrappers = [
            Value::Int(1),
            Value::Tuple(vec![offset, args.root]),
            Value::Int(0),
            Value::Tuple(vec![offset + 2, offset + 1]),
        ];
        let stream = encode_legacy_overlay(&args, &wrappers, service_root, limits)?;
        let mut graph = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        let none = push(&mut graph, Value::None);
        let client = push(&mut graph, Value::Int(CLIENT_PLACEHOLDER));
        let account = push(&mut graph, Value::Int(ACCOUNT_PLACEHOLDER));
        let proxy = push(&mut graph, Value::Int(proxy));
        let event = push(&mut graph, Value::Bytes(event_name.as_bytes().to_vec()));
        let recipients = push(&mut graph, Value::List(vec![client]));
        let client_id = push(&mut graph, Value::Bytes(b"clientID".to_vec()));
        let zero = push(&mut graph, Value::Int(0));
        let stream = push(&mut graph, Value::Stream(stream));
        let payload = push(&mut graph, Value::Tuple(vec![zero, stream]));
        let oob = push(&mut graph, Value::Dict(vec![]));
        graph.root = Packet {
            source: Address::Node {
                node_id: proxy,
                service: none,
                call_id: none,
            },
            destination: Address::Broadcast {
                broadcast_id: event,
                narrowcast: recipients,
                id_type: client_id,
            },
            user_id: account,
            body: Body::Notification {
                payload: Some(payload),
            },
            oob,
            context_key: none,
        }
        .append(&mut graph, &table, limits)?;
        ensure!(
            args.nodes
                .len()
                .checked_add(wrappers.len())
                .and_then(|count| count.checked_add(graph.nodes.len()))
                .is_some_and(|count| count <= limits.nodes),
            "aggregate broadcast node budget"
        );
        // Both placeholders have the widest signed-integer encoding. Validation
        // checks the complete private template, but its bytes are never emitted.
        encode_legacy(&graph, limits)?;
        let probe = |(c, a): (i64, i64)| -> Result<Vec<u8>> {
            let bound = substitute_integers(&graph, &[(client, c), (account, a)], limits)?;
            Ok(encode_legacy_overlay(&graph, &bound.nodes, bound.root, limits)?)
        };
        let (first, second) = (probe(PROBES[0])?, probe(PROBES[1])?);
        ensure!(first.len() == second.len(), "broadcast probe lengths differ");
        // The differing bytes are exactly the two eight-byte integers.
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for (at, (x, y)) in first.iter().zip(&second).enumerate() {
            if x != y {
                match runs.last_mut() {
                    Some((_, end)) if *end == at => *end += 1,
                    _ => runs.push((at, at + 1)),
                }
            }
        }
        ensure!(
            runs.len() == 2
                && runs.iter().all(|(start, end)| {
                    end - start == 8 && *start > 0 && first[start - 1] == INT64_OPCODE
                }),
            "broadcast recipient integers not found"
        );
        let slot = |(start, end): (usize, usize)| -> Result<Recipient> {
            let value = i64::from_le_bytes(first[start..end].try_into()?);
            if value == PROBES[0].0 {
                Ok(Recipient::Client)
            } else if value == PROBES[0].1 {
                Ok(Recipient::Account)
            } else {
                anyhow::bail!("broadcast recipient integer unknown")
            }
        };
        let order = [slot(runs[0])?, slot(runs[1])?];
        ensure!(order[0] != order[1], "broadcast recipient integers repeat");
        // Each run starts one byte early, at its opcode.
        let segments = [
            first[..runs[0].0 - 1].to_vec(),
            first[runs[0].1..runs[1].0 - 1].to_vec(),
            first[runs[1].1..].to_vec(),
        ];
        let retained_heap_bytes = segments
            .iter()
            .map(Vec::capacity)
            .sum::<usize>()
            .checked_add(std::mem::size_of::<Self>())
            .ok_or_else(|| anyhow::anyhow!("broadcast retained-heap budget"))?;
        let prepared = Self {
            segments,
            order,
            retained_heap_bytes,
        };
        // Proof on every preparation: splicing the other probe reproduces its full
        // encoding byte for byte.
        ensure!(
            prepared.splice(PROBES[1].0, PROBES[1].1, limits)? == second,
            "broadcast splice differs from a full encoding"
        );
        Ok(prepared)
    }

    pub fn encode(&self, client_id: u64, account_id: u64, limits: Limits) -> Result<Vec<u8>> {
        self.splice(positive_integer(client_id)?, positive_integer(account_id)?, limits)
    }
    fn splice(&self, client: i64, account: i64, limits: Limits) -> Result<Vec<u8>> {
        let value = |slot: Recipient| match slot {
            Recipient::Client => marshal_int(client),
            Recipient::Account => marshal_int(account),
        };
        let ((first, first_len), (second, second_len)) = (value(self.order[0]), value(self.order[1]));
        let total = self.segments.iter().map(Vec::len).sum::<usize>() + first_len + second_len;
        ensure!(total <= limits.bytes, "broadcast frame exceeds the byte limit");
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&self.segments[0]);
        out.extend_from_slice(&first[..first_len]);
        out.extend_from_slice(&self.segments[1]);
        out.extend_from_slice(&second[..second_len]);
        out.extend_from_slice(&self.segments[2]);
        Ok(out)
    }
    /// Owned buffer capacities; caller queue tokens charge this even when several
    /// recipients share the same Arc. Arguments/table are released after preparation
    /// and therefore contribute no retained allocation here.
    pub fn retained_heap_bytes(&self) -> usize {
        self.retained_heap_bytes
    }
}
fn positive_integer(value: u64) -> Result<i64> {
    ensure!(value > 0, "zero broadcast identity");
    Ok(i64::try_from(value)?)
}
use crucysian_protocol::push;

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::NodeId;
    use crucysian_protocol::{decode, resolve_bytes};

    fn tuple(graph: &Graph, id: NodeId) -> &[NodeId] {
        let Value::Tuple(items) = &graph.nodes[id] else {
            panic!("expected tuple")
        };
        items
    }
    fn integer(graph: &Graph, id: NodeId) -> i64 {
        let Value::Int(value) = graph.nodes[id] else {
            panic!("expected integer")
        };
        value
    }
    fn arguments() -> Arc<Graph> {
        Arc::new(Graph {
            root: 2,
            nodes: vec![
                Value::Int(77),
                Value::Unicode("message".into()),
                Value::Tuple(vec![0, 1]),
            ],
        })
    }
    fn decode_layers(bytes: &[u8], client: i64, account: i64) -> Result<Graph> {
        let graph = decode(bytes, Limits::default())?;
        let packet = Packet::view(&graph, graph.root, &[])?;
        let Address::Node {
            node_id,
            service,
            call_id,
        } = packet.source
        else {
            panic!("node source")
        };
        assert_eq!(integer(&graph, node_id), 42);
        assert_eq!(graph.nodes[service], Value::None);
        assert_eq!(graph.nodes[call_id], Value::None);
        let Address::Broadcast {
            broadcast_id,
            narrowcast,
            id_type,
        } = packet.destination
        else {
            panic!("broadcast destination")
        };
        assert_eq!(resolve_bytes(&graph, broadcast_id, &[])?, b"OnLSC");
        assert_eq!(resolve_bytes(&graph, id_type, &[])?, b"clientID");
        let Value::List(recipients) = &graph.nodes[narrowcast] else {
            panic!("narrowcast")
        };
        assert_eq!(recipients.len(), 1);
        assert_eq!(integer(&graph, recipients[0]), client);
        assert_eq!(integer(&graph, packet.user_id), account);
        assert_eq!(graph.nodes[packet.oob], Value::Dict(vec![]));
        assert_eq!(graph.nodes[packet.context_key], Value::None);
        let Body::Notification {
            payload: Some(payload),
        } = packet.body
        else {
            panic!("notification12")
        };
        let outer = tuple(&graph, payload);
        assert_eq!(outer.len(), 2);
        assert_eq!(integer(&graph, outer[0]), 0);
        let Value::Stream(bytes) = &graph.nodes[outer[1]] else {
            panic!("ObjectCall MarshalStream")
        };
        let inner = decode(bytes, Limits::default())?;
        let service = tuple(&inner, inner.root);
        assert_eq!(service.len(), 2);
        assert_eq!(integer(&inner, service[0]), 0);
        let broadcast = tuple(&inner, service[1]);
        assert_eq!(broadcast.len(), 2);
        assert_eq!(integer(&inner, broadcast[0]), 1);
        let args = tuple(&inner, broadcast[1]);
        assert_eq!(integer(&inner, args[0]), 77);
        assert_eq!(inner.nodes[args[1]], Value::Unicode("message".into()));
        Ok(graph)
    }

    #[test]
    fn exact_target_layers_bind_two_audiences_without_retaining_input_graphs() -> Result<()> {
        let args = arguments();
        let weak_args = Arc::downgrade(&args);
        let table: Arc<[Vec<u8>]> = Arc::from([b"table-entry".to_vec()]);
        let weak_table = Arc::downgrade(&table);
        let prepared = PreparedBroadcast::new("OnLSC", args, 42, table, Limits::default())?;
        assert!(weak_args.upgrade().is_none());
        assert!(weak_table.upgrade().is_none());
        let first = prepared.encode(10_000_000_042, 7, Limits::default())?;
        let second = prepared.encode(20_000_000_042, 8, Limits::default())?;
        decode_layers(&first, 10_000_000_042, 7)?;
        decode_layers(&second, 20_000_000_042, 8)?;
        assert_ne!(first, second);
        assert!(prepared.retained_heap_bytes() >= first.len());
        assert!(prepared.encode(0, 7, Limits::default()).is_err());
        assert!(prepared.encode(1, 0, Limits::default()).is_err());
        assert!(prepared.encode(u64::MAX, 7, Limits::default()).is_err());
        assert!(
            prepared
                .encode(
                    1,
                    7,
                    Limits {
                        bytes: 16,
                        ..Limits::default()
                    }
                )
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn independently_spelled_source_wrappers_require_stream_and_bounded_aggregate_shape()
    -> Result<()> {
        // This literal grammar is independent of PreparedBroadcast's builder:
        // ObjectCall(0, Save(ServiceCall(0, BroadcastStuff(1, args)))).
        let prepared =
            PreparedBroadcast::new("OnLSC", arguments(), 42, Arc::from([]), Limits::default())?;
        let wire = prepared.encode(123, 9, Limits::default())?;
        let outer = decode(&wire, Limits::default())?;
        let packet = Packet::view(&outer, outer.root, &[])?;
        let Body::Notification {
            payload: Some(payload),
        } = packet.body
        else {
            panic!("notification")
        };
        let envelope = tuple(&outer, payload);
        let Value::Stream(bytes) = &outer.nodes[envelope[1]] else {
            panic!("must be MarshalStream, not a Bytes/global wrapper")
        };
        let literal = Graph {
            root: 6,
            nodes: vec![
                Value::Int(0),
                Value::Int(1),
                Value::Int(77),
                Value::Unicode("message".into()),
                Value::Tuple(vec![2, 3]),
                Value::Tuple(vec![1, 4]),
                Value::Tuple(vec![0, 5]),
            ],
        };
        assert_eq!(*bytes, encode_legacy(&literal, Limits::default())?);
        assert!(
            PreparedBroadcast::new("", arguments(), 42, Arc::from([]), Limits::default()).is_err()
        );
        assert!(
            PreparedBroadcast::new("OnLSC", arguments(), 0, Arc::from([]), Limits::default())
                .is_err()
        );
        assert!(
            PreparedBroadcast::new(
                "OnLSC",
                arguments(),
                42,
                Arc::from([]),
                Limits {
                    nodes: 12,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        let table_ref = Arc::new(Graph {
            root: 1,
            nodes: vec![Value::StringTable(1), Value::Tuple(vec![0])],
        });
        assert!(
            PreparedBroadcast::new("OnLSC", table_ref, 42, Arc::from([]), Limits::default())
                .is_err()
        );
        Ok(())
    }
}

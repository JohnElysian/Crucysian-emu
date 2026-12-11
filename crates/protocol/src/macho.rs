//! Provisional target-build Macho packet and address *graph* views.
//!
//! Field order and message constants come from the target client's packet and
//! address `__getstate__` descriptors. Blue `Marshal.cpp` at the recorded 2014
//! revision reads and writes legacy instances as a GUID string followed by
//! state. The newer checkout's disabled writer is not that historical revision.
//! Client captures and native interoperability are still required. No class is
//! imported or instantiated and service payloads remain opaque graph nodes.
use crate::{Error, Graph, Limits, NodeId, Result, Value, resolve_bytes};

pub const ERROR_UNMACHO_DESTINATION: i64 = 0;
pub const ERROR_UNMACHO_CHANNEL: i64 = 1;
pub const ERROR_WRAPPED_EXCEPTION: i64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Address {
    Node {
        node_id: NodeId,
        service: NodeId,
        call_id: NodeId,
    },
    Client {
        client_id: NodeId,
        call_id: NodeId,
        service: NodeId,
    },
    Broadcast {
        broadcast_id: NodeId,
        narrowcast: NodeId,
        id_type: NodeId,
    },
    Any {
        service: NodeId,
        call_id: NodeId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Body {
    /// `None` means the optional body field is absent; `Some` can point to a
    /// `Value::None`, preserving the distinction.
    CallRequest {
        payload: Option<NodeId>,
    },
    CallResponse {
        payload: NodeId,
    },
    PingRequest {
        times: NodeId,
    },
    PingResponse {
        times: NodeId,
    },
    /// The optional payload remains an opaque node, including an explicit None.
    Notification {
        payload: Option<NodeId>,
    },
    /// The payload remains opaque. In particular wrapped exceptions require a
    /// separately evidenced sanitized exception stream, not a plain message.
    ErrorResponse {
        original_command: NodeId,
        code: NodeId,
        payload: NodeId,
    },
    SessionChange {
        sid: NodeId,
        change: NodeId,
        nodes_of_interest: Option<NodeId>,
    },
    SessionInitial {
        sid: NodeId,
        session_type: NodeId,
        initial_state: NodeId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    pub source: Address,
    pub destination: Address,
    pub user_id: NodeId,
    pub body: Body,
    pub oob: NodeId,
    pub context_key: NodeId,
}

fn value(graph: &Graph, id: NodeId) -> Result<&Value> {
    graph
        .nodes
        .get(id)
        .ok_or(Error::Invalid("invalid graph node"))
}
fn tuple(graph: &Graph, id: NodeId) -> Result<&[NodeId]> {
    match value(graph, id)? {
        Value::Tuple(values) => Ok(values),
        _ => Err(Error::Invalid("expected tuple")),
    }
}
fn instance<'a>(graph: &'a Graph, id: NodeId, table: &'a [Vec<u8>]) -> Result<(&'a [u8], NodeId)> {
    match value(graph, id)? {
        Value::Instance { class, state } => Ok((resolve_bytes(graph, *class, table)?, *state)),
        _ => Err(Error::Invalid("expected legacy instance")),
    }
}
fn integer(graph: &Graph, id: NodeId, nullable: bool) -> Result<()> {
    match value(graph, id)? {
        Value::Int(_) | Value::Long(_) => Ok(()),
        Value::None if nullable => Ok(()),
        _ => Err(Error::Invalid("expected integer")),
    }
}
fn text_or_none(graph: &Graph, id: NodeId, table: &[Vec<u8>]) -> Result<()> {
    match value(graph, id)? {
        Value::None | Value::Bytes(_) | Value::Unicode(_) | Value::UnicodeUnits(_) => Ok(()),
        Value::StringTable(_) => {
            resolve_bytes(graph, id, table)?;
            Ok(())
        }
        _ => Err(Error::Invalid("expected text or None")),
    }
}
fn arity(items: &[NodeId], min: usize, max: usize) -> Result<()> {
    if (min..=max).contains(&items.len()) {
        Ok(())
    } else {
        Err(Error::Invalid("invalid packet arity"))
    }
}
fn int_value(graph: &Graph, id: NodeId) -> Result<i64> {
    match value(graph, id)? {
        Value::Int(n) => Ok(*n),
        _ => Err(Error::Invalid("expected integer discriminator")),
    }
}

impl Address {
    /// Inspect a `macho.MachoAddress` instance without resolving or executing it.
    pub fn view(graph: &Graph, id: NodeId, table: &[Vec<u8>]) -> Result<Self> {
        let (class, state) = instance(graph, id, table)?;
        if class != b"macho.MachoAddress" {
            return Err(Error::Invalid("unknown address class"));
        }
        let v = tuple(graph, state)?;
        let Some(&tag) = v.first() else {
            return Err(Error::Invalid("empty address"));
        };
        match int_value(graph, tag)? {
            1 => {
                arity(v, 4, 4)?;
                let a = Self::Node {
                    node_id: v[1],
                    service: v[2],
                    call_id: v[3],
                };
                a.validate(graph, table)?;
                Ok(a)
            }
            2 => {
                arity(v, 4, 4)?;
                let a = Self::Client {
                    client_id: v[1],
                    call_id: v[2],
                    service: v[3],
                };
                a.validate(graph, table)?;
                Ok(a)
            }
            4 => {
                arity(v, 4, 4)?;
                let a = Self::Broadcast {
                    broadcast_id: v[1],
                    narrowcast: v[2],
                    id_type: v[3],
                };
                a.validate(graph, table)?;
                Ok(a)
            }
            8 => {
                arity(v, 3, 3)?;
                let a = Self::Any {
                    service: v[1],
                    call_id: v[2],
                };
                a.validate(graph, table)?;
                Ok(a)
            }
            _ => Err(Error::Invalid("unknown address type")),
        }
    }
    fn validate(self, graph: &Graph, table: &[Vec<u8>]) -> Result<()> {
        match self {
            Self::Node {
                node_id,
                service,
                call_id,
            }
            | Self::Client {
                client_id: node_id,
                service,
                call_id,
            } => {
                integer(graph, node_id, true)?;
                text_or_none(graph, service, table)?;
                integer(graph, call_id, true)
            }
            Self::Any { service, call_id } => {
                text_or_none(graph, service, table)?;
                integer(graph, call_id, true)
            }
            Self::Broadcast {
                broadcast_id,
                narrowcast,
                id_type,
            } => {
                text_or_none(graph, broadcast_id, table)?;
                match value(graph, narrowcast)? {
                    Value::List(_) | Value::Tuple(_) => {}
                    _ => return Err(Error::Invalid("invalid narrowcast")),
                }
                text_or_none(graph, id_type, table)
            }
        }
    }
}

impl Packet {
    /// View an instance in the original graph. Payload and identity node IDs
    /// remain valid only for that graph and are never narrowed or copied.
    pub fn view(graph: &Graph, id: NodeId, table: &[Vec<u8>]) -> Result<Self> {
        let (class, state) = instance(graph, id, table)?;
        let v = tuple(graph, state)?;
        arity(v, 7, 7)?;
        let command = int_value(graph, v[0])?;
        let source = Address::view(graph, v[1], table)?;
        let destination = Address::view(graph, v[2], table)?;
        integer(graph, v[3], true)?;
        let items = tuple(graph, v[4])?;
        let body = match (class, command) {
            (b"macho.CallReq", 6) => {
                arity(items, 0, 1)?;
                Body::CallRequest {
                    payload: items.first().copied(),
                }
            }
            (b"macho.CallRsp", 7) => {
                arity(items, 1, 1)?;
                Body::CallResponse { payload: items[0] }
            }
            (b"macho.PingReq", 20) => {
                arity(items, 1, 1)?;
                Body::PingRequest { times: items[0] }
            }
            (b"macho.PingRsp", 21) => {
                arity(items, 1, 1)?;
                Body::PingResponse { times: items[0] }
            }
            (b"macho.Notification", 12) => {
                arity(items, 0, 1)?;
                Body::Notification {
                    payload: items.first().copied(),
                }
            }
            (b"macho.ErrorResponse", 15) => {
                arity(items, 3, 3)?;
                integer(graph, items[0], false)?;
                integer(graph, items[1], false)?;
                Body::ErrorResponse {
                    original_command: items[0],
                    code: items[1],
                    payload: items[2],
                }
            }
            (b"macho.SessionChangeNotification", 16) => {
                arity(items, 2, 3)?;
                integer(graph, items[0], false)?;
                Body::SessionChange {
                    sid: items[0],
                    change: items[1],
                    nodes_of_interest: items.get(2).copied(),
                }
            }
            (b"macho.SessionInitialStateNotification", 18) => {
                arity(items, 3, 3)?;
                integer(graph, items[0], false)?;
                integer(graph, items[1], false)?;
                Body::SessionInitial {
                    sid: items[0],
                    session_type: items[1],
                    initial_state: items[2],
                }
            }
            _ => return Err(Error::Invalid("unsupported packet class or command")),
        };
        for &item in items {
            value(graph, item)?;
        }
        match value(graph, v[5])? {
            Value::None | Value::Dict(_) => {}
            _ => return Err(Error::Invalid("invalid packet out-of-band data")),
        }
        value(graph, v[6])?;
        Ok(Self {
            source,
            destination,
            user_id: v[3],
            body,
            oob: v[5],
            context_key: v[6],
        })
    }

    /// Append an inert instance and its envelope to an existing graph. Returns
    /// its node ID without changing the graph root. Failure rolls back additions.
    pub fn append(self, graph: &mut Graph, table: &[Vec<u8>], limits: Limits) -> Result<NodeId> {
        let start = graph.nodes.len();
        let result = (|| {
            self.source.validate(graph, table)?;
            self.destination.validate(graph, table)?;
            integer(graph, self.user_id, true)?;
            value(graph, self.oob)?;
            value(graph, self.context_key)?;
            match self.body {
                Body::CallRequest { payload } | Body::Notification { payload } => {
                    if let Some(payload) = payload {
                        value(graph, payload)?;
                    }
                }
                Body::CallResponse { payload } => {
                    value(graph, payload)?;
                }
                Body::PingRequest { times } | Body::PingResponse { times } => {
                    value(graph, times)?;
                }
                Body::ErrorResponse {
                    original_command,
                    code,
                    payload,
                } => {
                    integer(graph, original_command, false)?;
                    integer(graph, code, false)?;
                    value(graph, payload)?;
                }
                Body::SessionChange {
                    sid,
                    change,
                    nodes_of_interest,
                } => {
                    integer(graph, sid, false)?;
                    value(graph, change)?;
                    if let Some(nodes) = nodes_of_interest {
                        value(graph, nodes)?;
                    }
                }
                Body::SessionInitial {
                    sid,
                    session_type,
                    initial_state,
                } => {
                    integer(graph, sid, false)?;
                    integer(graph, session_type, false)?;
                    value(graph, initial_state)?;
                }
            }
            let source = append_address(graph, self.source, limits)?;
            let destination = append_address(graph, self.destination, limits)?;
            let (guid, command, values): (&[u8], i64, Vec<NodeId>) = match self.body {
                Body::CallRequest { payload } => {
                    (b"macho.CallReq", 6, payload.into_iter().collect())
                }
                Body::CallResponse { payload } => (b"macho.CallRsp", 7, vec![payload]),
                Body::PingRequest { times } => (b"macho.PingReq", 20, vec![times]),
                Body::PingResponse { times } => (b"macho.PingRsp", 21, vec![times]),
                Body::Notification { payload } => {
                    (b"macho.Notification", 12, payload.into_iter().collect())
                }
                Body::ErrorResponse {
                    original_command,
                    code,
                    payload,
                } => (
                    b"macho.ErrorResponse",
                    15,
                    vec![original_command, code, payload],
                ),
                Body::SessionChange {
                    sid,
                    change,
                    nodes_of_interest,
                } => {
                    let mut values = vec![sid, change];
                    values.extend(nodes_of_interest);
                    (b"macho.SessionChangeNotification", 16, values)
                }
                Body::SessionInitial {
                    sid,
                    session_type,
                    initial_state,
                } => (
                    b"macho.SessionInitialStateNotification",
                    18,
                    vec![sid, session_type, initial_state],
                ),
            };
            let class = push(graph, Value::Bytes(guid.to_vec()), limits)?;
            let command = push(graph, Value::Int(command), limits)?;
            let body = push(graph, Value::Tuple(values), limits)?;
            let state = push(
                graph,
                Value::Tuple(vec![
                    command,
                    source,
                    destination,
                    self.user_id,
                    body,
                    self.oob,
                    self.context_key,
                ]),
                limits,
            )?;
            let id = push(graph, Value::Instance { class, state }, limits)?;
            Self::view(graph, id, table)?;
            Ok(id)
        })();
        if result.is_err() {
            graph.nodes.truncate(start);
        }
        result
    }
}

fn push(graph: &mut Graph, value: Value, limits: Limits) -> Result<NodeId> {
    if graph.nodes.len() >= limits.nodes {
        return Err(Error::Limit("nodes"));
    }
    match &value {
        Value::Bytes(v) if v.len() > limits.bytes => return Err(Error::Limit("bytes")),
        Value::Tuple(v) if v.len() > limits.container_items => {
            return Err(Error::Limit("container items"));
        }
        _ => {}
    }
    let id = graph.nodes.len();
    graph.nodes.push(value);
    Ok(id)
}
fn append_address(graph: &mut Graph, address: Address, limits: Limits) -> Result<NodeId> {
    let (tag, fields) = match address {
        Address::Node {
            node_id,
            service,
            call_id,
        } => (1, vec![node_id, service, call_id]),
        Address::Client {
            client_id,
            call_id,
            service,
        } => (2, vec![client_id, call_id, service]),
        Address::Broadcast {
            broadcast_id,
            narrowcast,
            id_type,
        } => (4, vec![broadcast_id, narrowcast, id_type]),
        Address::Any { service, call_id } => (8, vec![service, call_id]),
    };
    let class = push(graph, Value::Bytes(b"macho.MachoAddress".to_vec()), limits)?;
    let tag = push(graph, Value::Int(tag), limits)?;
    let mut state = vec![tag];
    state.extend(fields);
    let state = push(graph, Value::Tuple(state), limits)?;
    push(graph, Value::Instance { class, state }, limits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode, encode};

    // Hand-written legacy-reader grammar: instance(23), bytes(19), tuple(20),
    // integer(6), None(1), long(47). These fixture bytes are not codec output.
    fn bytes(s: &[u8]) -> Vec<u8> {
        let mut v = vec![19, s.len() as u8];
        v.extend_from_slice(s);
        v
    }
    fn tuple_bytes(items: &[Vec<u8>]) -> Vec<u8> {
        let mut v = vec![20, items.len() as u8];
        for item in items {
            v.extend_from_slice(item);
        }
        v
    }
    fn inst(class: &[u8], state: Vec<u8>) -> Vec<u8> {
        let mut v = vec![23];
        v.extend(bytes(class));
        v.extend(state);
        v
    }
    fn int(v: u8) -> Vec<u8> {
        vec![6, v]
    }
    fn none() -> Vec<u8> {
        vec![1]
    }
    fn address(tag: u8, fields: Vec<Vec<u8>>) -> Vec<u8> {
        let mut entries = vec![int(tag)];
        entries.extend(fields);
        inst(b"macho.MachoAddress", tuple_bytes(&entries))
    }
    fn fixture(guid: &[u8], command: u8, body: Vec<Vec<u8>>) -> Vec<u8> {
        // 0x8000_0000_0000_0001 as a positive Python long, preserving sign byte.
        let high_client_id = vec![47, 9, 1, 0, 0, 0, 0, 0, 0, 128, 0];
        let src = address(2, vec![high_client_id, int(42), none()]);
        let dst = address(1, vec![int(7), bytes(b"machoNet"), none()]);
        let state = tuple_bytes(&[
            int(command),
            src,
            dst,
            int(3),
            tuple_bytes(&body),
            none(),
            none(),
        ]);
        let mut wire = vec![0x7d, 1];
        wire.extend(inst(guid, state));
        wire
    }

    #[test]
    fn source_grammar_preserves_high_bit_identity_and_opaque_payload() -> Result<()> {
        let payload = tuple_bytes(&[int(1), bytes(b"GetInitVals"), tuple_bytes(&[])]);
        let graph = decode(
            &fixture(b"macho.CallReq", 6, vec![payload]),
            Limits::default(),
        )?;
        let packet = Packet::view(&graph, graph.root, &[])?;
        let Address::Client {
            client_id, call_id, ..
        } = packet.source
        else {
            panic!("wrong source")
        };
        assert_eq!(
            graph.nodes[client_id],
            Value::Long(vec![1, 0, 0, 0, 0, 0, 0, 128, 0])
        );
        assert_eq!(graph.nodes[call_id], Value::Int(42));
        let Body::CallRequest { payload: Some(id) } = packet.body else {
            panic!("missing payload")
        };
        assert!(matches!(graph.nodes[id], Value::Tuple(_)));
        Ok(())
    }

    #[test]
    fn rejects_unknown_class_mismatched_command_and_bad_body() -> Result<()> {
        for wire in [
            fixture(b"macho.Unrecognized", 6, vec![]),
            fixture(b"macho.CallReq", 7, vec![]),
            fixture(b"macho.CallRsp", 7, vec![]),
        ] {
            let graph = decode(&wire, Limits::default())?;
            assert!(Packet::view(&graph, graph.root, &[]).is_err());
        }
        Ok(())
    }

    #[test]
    fn ping_descriptors_preserve_times_and_reject_wrong_command_or_arity() -> Result<()> {
        let empty_times = vec![21, 0];
        for (guid, command) in [
            (b"macho.PingReq".as_slice(), 20),
            (b"macho.PingRsp".as_slice(), 21),
        ] {
            let graph = decode(
                &fixture(guid, command, vec![empty_times.clone()]),
                Limits::default(),
            )?;
            let packet = Packet::view(&graph, graph.root, &[])?;
            let times = match packet.body {
                Body::PingRequest { times } | Body::PingResponse { times } => times,
                _ => panic!("Ping descriptor"),
            };
            assert_eq!(graph.nodes[times], Value::List(vec![]));
            let mut extended = graph.clone();
            let id = packet.append(&mut extended, &[], Limits::default())?;
            assert_eq!(Packet::view(&extended, id, &[])?, packet);
        }
        for (guid, command, body) in [
            (b"macho.PingReq".as_slice(), 21, vec![empty_times.clone()]),
            (b"macho.PingRsp".as_slice(), 20, vec![empty_times]),
            (b"macho.PingReq".as_slice(), 20, vec![]),
        ] {
            let graph = decode(&fixture(guid, command, body), Limits::default())?;
            assert!(Packet::view(&graph, graph.root, &[]).is_err());
        }
        Ok(())
    }
    #[test]
    fn notification_source_grammar_preserves_optional_opaque_payload() -> Result<()> {
        // The target's `payload?` descriptor permits omission as well as an
        // explicit None. The third payload is deliberately not interpreted.
        for (body, expected) in [
            (vec![], 0),
            (vec![none()], 1),
            (vec![tuple_bytes(&[int(1), bytes(b"opaque")])], 2),
        ] {
            let mut wire = fixture(b"macho.Notification", 12, body);
            // A dictionary stores value before key in the legacy reader.
            wire.truncate(wire.len() - 2);
            wire.extend([22, 1]);
            wire.extend(int(3));
            wire.extend(bytes(b"OID-"));
            wire.extend(int(42));
            let graph = decode(&wire, Limits::default())?;
            let packet = Packet::view(&graph, graph.root, &[])?;
            assert_eq!(graph.nodes[packet.context_key], Value::Int(42));
            let Value::Dict(oob) = &graph.nodes[packet.oob] else {
                panic!("OOB metadata was not preserved")
            };
            assert_eq!(graph.nodes[oob[0].0], Value::Bytes(b"OID-".to_vec()));
            assert_eq!(graph.nodes[oob[0].1], Value::Int(3));
            let Body::Notification { payload } = packet.body else {
                panic!("wrong packet type")
            };
            match (payload, expected) {
                (None, 0) => {}
                (Some(id), 1) => assert_eq!(graph.nodes[id], Value::None),
                (Some(id), 2) => {
                    let Value::Tuple(fields) = &graph.nodes[id] else {
                        panic!("payload was not preserved")
                    };
                    assert_eq!(graph.nodes[fields[0]], Value::Int(1));
                    assert_eq!(graph.nodes[fields[1]], Value::Bytes(b"opaque".to_vec()));
                }
                _ => panic!("optional payload distinction lost"),
            }
            let mut appended = graph.clone();
            let id = packet.append(&mut appended, &[], Limits::default())?;
            assert_eq!(Packet::view(&appended, id, &[])?, packet);
            appended.root = id;
            let encoded = encode(&appended, Limits::default())?;
            let decoded = decode(&encoded, Limits::default())?;
            let read = Packet::view(&decoded, decoded.root, &[])?;
            assert_eq!(decoded.nodes[read.context_key], Value::Int(42));
            assert!(matches!(decoded.nodes[read.oob], Value::Dict(_)));
        }
        for wire in [
            fixture(b"macho.Notification", 12, vec![none(), none()]),
            fixture(b"macho.Notification", 6, vec![none()]),
            fixture(b"macho.CallReq", 12, vec![none()]),
        ] {
            let graph = decode(&wire, Limits::default())?;
            assert!(Packet::view(&graph, graph.root, &[]).is_err());
        }
        Ok(())
    }

    #[test]
    fn source_grammar_reads_session_and_response_shapes() -> Result<()> {
        let examples = [
            (b"macho.CallRsp".as_slice(), 7, vec![none()]),
            (
                b"macho.SessionChangeNotification".as_slice(),
                16,
                vec![int(11), tuple_bytes(&[int(1), none()])],
            ),
            (
                b"macho.SessionChangeNotification".as_slice(),
                16,
                vec![int(11), tuple_bytes(&[int(1), none()]), none()],
            ),
            (
                b"macho.SessionInitialStateNotification".as_slice(),
                18,
                vec![int(11), int(5), none()],
            ),
        ];
        for (class, command, body) in examples {
            let graph = decode(&fixture(class, command, body), Limits::default())?;
            let packet = Packet::view(&graph, graph.root, &[])?;
            match (command, packet.body) {
                (7, Body::CallResponse { payload }) => {
                    assert_eq!(graph.nodes[payload], Value::None)
                }
                (16, Body::SessionChange { sid, .. }) => {
                    assert_eq!(graph.nodes[sid], Value::Int(11))
                }
                (18, Body::SessionInitial { session_type, .. }) => {
                    assert_eq!(graph.nodes[session_type], Value::Int(5))
                }
                _ => panic!("wrong packet body"),
            }
        }
        Ok(())
    }

    #[test]
    fn error_response_source_grammar_preserves_error_fields_and_opaque_payload() -> Result<()> {
        // Constructed directly from the target descriptor and marshal reader
        // grammar. Payload bytes are intentionally not an exception fixture.
        for code in [0, 1, 2, 99] {
            let payload = if code == 2 {
                tuple_bytes(&[bytes(b"opaque sanitized exception stream")])
            } else {
                bytes(b"unavailable")
            };
            let wire = fixture(b"macho.ErrorResponse", 15, vec![int(6), int(code), payload]);
            let graph = decode(&wire, Limits::default())?;
            let packet = Packet::view(&graph, graph.root, &[])?;
            let Body::ErrorResponse {
                original_command,
                code: code_id,
                payload,
            } = packet.body
            else {
                panic!("wrong packet type")
            };
            assert_eq!(graph.nodes[original_command], Value::Int(6));
            assert_eq!(graph.nodes[code_id], Value::Int(code as i64));
            if code == 2 {
                let Value::Tuple(items) = &graph.nodes[payload] else {
                    panic!("wrapped payload")
                };
                assert_eq!(
                    graph.nodes[items[0]],
                    Value::Bytes(b"opaque sanitized exception stream".to_vec())
                );
            } else {
                assert_eq!(graph.nodes[payload], Value::Bytes(b"unavailable".to_vec()));
            }
            // The client falls back to a generic MachoException for unknown
            // integer codes; this inert view preserves rather than interprets it.
            let mut rebuilt = graph.clone();
            let id = packet.append(&mut rebuilt, &[], Limits::default())?;
            assert_eq!(Packet::view(&rebuilt, id, &[])?, packet);
        }
        for wire in [
            fixture(b"macho.ErrorResponse", 15, vec![int(6), int(2)]),
            fixture(b"macho.ErrorResponse", 15, vec![int(6), none(), none()]),
            fixture(b"macho.ErrorResponse", 15, vec![none(), int(2), none()]),
            fixture(b"macho.ErrorResponse", 7, vec![int(6), int(2), none()]),
        ] {
            let graph = decode(&wire, Limits::default())?;
            assert!(Packet::view(&graph, graph.root, &[]).is_err());
        }
        Ok(())
    }

    #[test]
    fn address_fixture_supports_any_and_broadcast() -> Result<()> {
        let any = address(8, vec![bytes(b"charUnboundMgr"), int(7)]);
        let broadcast = address(
            4,
            vec![bytes(b"OnEvent"), vec![21, 1, 6, 5], bytes(b"clientID")],
        );
        for (raw, expected_type) in [(any, 8), (broadcast, 4)] {
            let mut wire = vec![0x7d, 1];
            wire.extend(raw);
            let graph = decode(&wire, Limits::default())?;
            assert!(matches!(
                (expected_type, Address::view(&graph, graph.root, &[])?),
                (8, Address::Any { .. }) | (4, Address::Broadcast { .. })
            ));
        }
        Ok(())
    }

    #[test]
    fn rejects_global_guid_and_missing_graph_nodes() -> Result<()> {
        let mut wire = fixture(b"macho.CallReq", 6, vec![]);
        // Global-object tag 2 is not the GUID string required by the legacy reader.
        wire[3] = 2;
        let graph = decode(&wire, Limits::default())?;
        assert!(Packet::view(&graph, graph.root, &[]).is_err());
        let malformed = Graph {
            root: 0,
            nodes: vec![Value::Instance { class: 1, state: 2 }],
        };
        assert!(Packet::view(&malformed, malformed.root, &[]).is_err());
        Ok(())
    }

    #[test]
    fn supports_symbolic_guid_only_with_verified_table() -> Result<()> {
        let mut wire = fixture(b"macho.CallReq", 6, vec![]);
        // Replace the literal root class with a one-based symbolic table entry.
        let prefix = 3; // 0x7d, version, instance token
        let old_end = prefix + 2 + b"macho.CallReq".len();
        wire.splice(prefix..old_end, [17, 1]);
        let graph = decode(&wire, Limits::default())?;
        assert!(Packet::view(&graph, graph.root, &[]).is_err());
        assert!(Packet::view(&graph, graph.root, &[b"macho.CallReq".to_vec()]).is_ok());
        Ok(())
    }

    #[test]
    fn builder_preserves_original_nodes_and_rolls_back_failures() -> Result<()> {
        let mut graph = Graph {
            root: 0,
            nodes: vec![
                Value::None,
                Value::Long(vec![0, 0, 0, 0, 0, 0, 0, 128, 0]),
                Value::Int(8),
                Value::Bytes(b"machoNet".to_vec()),
                Value::Tuple(vec![]),
            ],
        };
        let p = Packet {
            source: Address::Client {
                client_id: 1,
                call_id: 2,
                service: 0,
            },
            destination: Address::Any {
                service: 3,
                call_id: 0,
            },
            user_id: 0,
            body: Body::CallRequest { payload: Some(4) },
            oob: 0,
            context_key: 0,
        };
        let root = p.append(&mut graph, &[], Limits::default())?;
        assert_eq!(graph.root, 0);
        assert_eq!(Packet::view(&graph, root, &[])?, p);
        graph.root = root;
        let decoded = decode(&encode(&graph, Limits::default())?, Limits::default())?;
        let read = Packet::view(&decoded, decoded.root, &[])?;
        let Address::Client { client_id, .. } = read.source else {
            panic!("wrong source")
        };
        assert_eq!(
            decoded.nodes[client_id],
            Value::Long(vec![0, 0, 0, 0, 0, 0, 0, 128, 0])
        );
        let before = graph.nodes.len();
        let invalid = Packet {
            body: Body::CallRequest {
                payload: Some(before),
            },
            ..p
        };
        assert!(invalid.append(&mut graph, &[], Limits::default()).is_err());
        assert_eq!(graph.nodes.len(), before);
        let limits = Limits {
            nodes: before + 2,
            ..Limits::default()
        };
        assert!(p.append(&mut graph, &[], limits).is_err());
        assert_eq!(graph.nodes.len(), before);
        Ok(())
    }
}

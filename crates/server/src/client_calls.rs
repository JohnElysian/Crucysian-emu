//! Inert, source-shaped server-to-client call packets. Socket admission and
//! response ownership remain with the authenticated outbound/session owners.
use anyhow::{Context, Result, ensure};
use crucysian_protocol::{
    Graph, Limits, Value, decode, encode_legacy,
    macho::{Address, Body, Packet},
    resolve_bytes,
    rpc::{build_service_request_payload, decode_service_response},
    unpack_macho,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClientMethod {
    ChatInvite,
    AskYesNoQuestion,
}
impl ClientMethod {
    fn name(self) -> &'static [u8] {
        match self {
            Self::ChatInvite => b"ChatInvite",
            Self::AskYesNoQuestion => b"AskYesNoQuestion",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CallIdentity {
    pub proxy: u64,
    pub client: u64,
    pub account: u64,
    pub call_id: u64,
    pub method: ClientMethod,
}
pub(crate) enum Response {
    Value(Graph),
    RemoteError,
}
fn integer(value: &Value) -> Option<u64> {
    match value {
        Value::Int(n) => u64::try_from(*n).ok(),
        Value::Long(bytes)
            if !bytes.is_empty()
                && bytes.last().is_some_and(|n| n & 128 == 0)
                && bytes.iter().skip(8).all(|n| *n == 0) =>
        {
            let mut out = [0u8; 8];
            let len = bytes.len().min(8);
            out[..len].copy_from_slice(&bytes[..len]);
            Some(u64::from_le_bytes(out))
        }
        _ => None,
    }
}
use crucysian_protocol::push;

/// Classify an incoming frame without accepting it as a response. The actual
/// pending entry performs the full address, user and selection comparison.
pub(crate) fn response_id(plain: &[u8], table: &[Vec<u8>], limits: Limits) -> Result<Option<u64>> {
    let raw = unpack_macho(plain, limits.bytes)?;
    let graph = decode(&raw, limits)?;
    let packet = Packet::view(&graph, graph.root, table)?;
    if !matches!(
        packet.body,
        Body::CallResponse { .. } | Body::ErrorResponse { .. }
    ) {
        return Ok(None);
    }
    let Address::Node { call_id, .. } = packet.destination else {
        anyhow::bail!("client-call response destination")
    };
    Ok(Some(
        integer(&graph.nodes[call_id]).context("invalid client-call response ID")?,
    ))
}

/// Packet source/destination and marker wrapping match target 00112:3275–3282,
/// 00764:218–224, 00022:147–158; no client method is dynamically selected.
pub(crate) fn request(
    identity: CallIdentity,
    mut args: Graph,
    table: &[Vec<u8>],
    limits: Limits,
) -> Result<Vec<u8>> {
    for value in [
        identity.proxy,
        identity.client,
        identity.account,
        identity.call_id,
    ] {
        ensure!(
            value > 0 && i64::try_from(value).is_ok(),
            "invalid client-call identity"
        );
    }
    ensure!(
        matches!(args.nodes.get(args.root), Some(Value::Tuple(_))),
        "client-call arguments must be a tuple"
    );
    let method = push(&mut args, Value::Bytes(identity.method.name().to_vec()));
    let overlay = build_service_request_payload(&args, method, args.root, None, table, limits)?;
    let payload = overlay.root;
    args.nodes.extend(overlay.nodes);
    let none = push(&mut args, Value::None);
    let proxy = push(&mut args, Value::Int(identity.proxy as i64));
    let client = push(&mut args, Value::Int(identity.client as i64));
    let account = push(&mut args, Value::Int(identity.account as i64));
    let call = push(&mut args, Value::Int(identity.call_id as i64));
    let service = push(&mut args, Value::Bytes(b"LSC".to_vec()));
    let oob = push(&mut args, Value::Dict(vec![]));
    args.root = Packet {
        source: Address::Node {
            node_id: proxy,
            service: none,
            call_id: call,
        },
        destination: Address::Client {
            client_id: client,
            call_id: none,
            service,
        },
        user_id: account,
        body: Body::CallRequest {
            payload: Some(payload),
        },
        oob,
        context_key: none,
    }
    .append(&mut args, table, limits)?;
    Ok(encode_legacy(&args, limits)?)
}

/// A normal client request is not consumed here. A response must match the
/// exact client, account, proxy, service, and never-reused pending call ID.
pub(crate) fn response(
    plain: &[u8],
    identity: CallIdentity,
    table: &[Vec<u8>],
    limits: Limits,
) -> Result<Option<Response>> {
    let raw = unpack_macho(plain, limits.bytes)?;
    let graph = decode(&raw, limits)?;
    let packet = Packet::view(&graph, graph.root, table)?;
    if !matches!(
        packet.body,
        Body::CallResponse { .. } | Body::ErrorResponse { .. }
    ) {
        return Ok(None);
    }
    let Address::Client {
        client_id,
        call_id,
        service,
    } = packet.source
    else {
        anyhow::bail!("client-call response source")
    };
    let Address::Node {
        node_id,
        service: node_service,
        call_id: destination_call,
    } = packet.destination
    else {
        anyhow::bail!("client-call response destination")
    };
    ensure!(
        integer(&graph.nodes[client_id]) == Some(identity.client)
            && matches!(graph.nodes[call_id], Value::None),
        "client-call response client"
    );
    ensure!(
        resolve_bytes(&graph, service, table)? == b"LSC"
            && matches!(graph.nodes[node_service], Value::None),
        "client-call response service"
    );
    ensure!(
        integer(&graph.nodes[node_id]) == Some(identity.proxy)
            && integer(&graph.nodes[destination_call]) == Some(identity.call_id)
            && integer(&graph.nodes[packet.user_id]) == Some(identity.account),
        "client-call response identity"
    );
    ensure!(
        matches!(graph.nodes[packet.context_key], Value::None),
        "client-call response context"
    );
    match packet.body {
        Body::CallResponse { payload } => {
            let tiny = Limits {
                bytes: 1024,
                nodes: 16,
                depth: 4,
                container_items: 8,
                shared: 8,
            };
            let result = decode_service_response(&graph, payload, table, tiny)
                .context("client-call response payload")?;
            match identity.method {
                ClientMethod::AskYesNoQuestion => ensure!(
                    matches!(result.nodes.get(result.root), Some(Value::Bool(_))),
                    "invalid yes-or-no answer"
                ),
                ClientMethod::ChatInvite => {
                    if !matches!(result.nodes.get(result.root), Some(Value::None)) {
                        let reason = match result.nodes.get(result.root) {
                            Some(Value::Unicode(text)) => text.as_bytes(),
                            _ => resolve_bytes(&result, result.root, table)?,
                        };
                        ensure!(
                            [
                                b"ChtInviteException".as_slice(),
                                b"ChtCannotInviteSelf",
                                b"ChtBlockedBefore",
                                b"ChtRejected",
                                b"ChtAlreadyInvited",
                                b"ChtAlreadyInChannel",
                                b"ChtBlockedNow"
                            ]
                            .contains(&reason),
                            "invalid invite response"
                        );
                    }
                }
            }
            Ok(Some(Response::Value(result)))
        }
        Body::ErrorResponse {
            original_command,
            code,
            ..
        } => {
            ensure!(
                integer(&graph.nodes[original_command]) == Some(6),
                "client-call error original command"
            );
            ensure!(
                integer(&graph.nodes[code]).is_some_and(|value| value <= 2),
                "invalid client-call error code"
            );
            Ok(Some(Response::RemoteError))
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::rpc::{ServiceRequest, build_service_response_payload};
    #[test]
    fn source_shaped_request_and_exact_reply_identity() -> Result<()> {
        exchange(ClientMethod::ChatInvite, Value::None, Value::Bool(true))?;
        exchange(ClientMethod::AskYesNoQuestion, Value::Bool(true), Value::None)?;
        exchange(ClientMethod::AskYesNoQuestion, Value::Bool(false), Value::Int(6))
    }
    /// Call the client and read its answer, and no other answer or call's.
    fn exchange(method: ClientMethod, answer: Value, nonsense: Value) -> Result<()> {
        let limits = Limits::default();
        let identity = CallIdentity {
            proxy: 1,
            client: 10_000_000_001,
            account: 2,
            call_id: 9,
            method,
        };
        let args = Graph {
            root: 1,
            nodes: vec![Value::Int(123), Value::Tuple(vec![0])],
        };
        let wire = request(identity, args, &[], limits)?;
        let graph = decode(&wire, limits)?;
        let packet = Packet::view(&graph, graph.root, &[])?;
        let Body::CallRequest {
            payload: Some(payload),
        } = packet.body
        else {
            anyhow::bail!("request packet")
        };
        let req = ServiceRequest::decode(&graph, payload, &[], limits)?;
        assert_eq!(
            resolve_bytes(req.graph(), req.method(), &[])?,
            method.name()
        );
        let wire = reply(identity, answer.clone(), limits)?;
        let Some(Response::Value(result)) = response(&wire, identity, &[], limits)? else {
            anyhow::bail!("reply")
        };
        assert_eq!(result.nodes[result.root], answer);
        let wrong = CallIdentity {
            call_id: 10,
            ..identity
        };
        assert!(response(&wire, wrong, &[], limits).is_err());
        assert!(response(&reply(identity, nonsense, limits)?, identity, &[], limits).is_err());
        Ok(())
    }
    fn reply(identity: CallIdentity, answer: Value, limits: Limits) -> Result<Vec<u8>> {
        let mut g = Graph {
            root: 0,
            nodes: vec![
                answer,
                Value::Int(identity.client as i64),
                Value::Bytes(b"LSC".to_vec()),
                Value::Int(identity.proxy as i64),
                Value::Int(identity.call_id as i64),
                Value::Int(identity.account as i64),
                Value::None,
            ],
        };
        let payload = build_service_response_payload(&g, 0, limits)?;
        let root = payload.root;
        g.nodes.extend(payload.nodes);
        g.root = Packet {
            source: Address::Client {
                client_id: 1,
                call_id: 6,
                service: 2,
            },
            destination: Address::Node {
                node_id: 3,
                service: 6,
                call_id: 4,
            },
            user_id: 5,
            body: Body::CallResponse { payload: root },
            oob: 6,
            context_key: 6,
        }
        .append(&mut g, &[], limits)?;
        Ok(encode_legacy(&g, limits)?)
    }
}

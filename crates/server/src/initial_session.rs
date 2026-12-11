//! Authenticated session-change notification for the one-node host.
//!
//! This source-derived packet is not a captured native-client fixture. It
//! models only the values in our own authentication acknowledgement and an
//! empty dependant-node set. Send it after the GPS acknowledgement has been
//! written and before consuming the first Macho request.
use crate::login::LoginSession;
use anyhow::{Result, ensure};
use crucysian_domain::roles::ROLE_LOGIN;
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy,
    macho::{Address, Body, Packet},
};

const CLIENT_ID_RADIX: u64 = 10_000_000_000;

/// Construct the authenticated connection's initial change as bounded legacy
/// Blue marshal. The owner must frame and encrypt it with that connection's
/// established session cipher; this function does not perform network I/O.
pub fn notification(session: &LoginSession, proxy_node_id: u64, limits: Limits) -> Result<Vec<u8>> {
    let graph = build(
        Fields {
            session_id: session.session_id(),
            client_id: session.client_id(),
            user_id: session.account().id,
            roles: session.roles().bits(),
            language: session.language(),
            proxy_node_id,
        },
        limits,
    )?;
    Ok(encode_legacy(&graph, limits)?)
}

struct Fields<'a> {
    session_id: u64,
    client_id: u64,
    user_id: u64,
    roles: u64,
    language: &'a str,
    proxy_node_id: u64,
}

fn build(fields: Fields<'_>, limits: Limits) -> Result<Graph> {
    ensure!(
        fields.session_id > 0
            && fields.session_id <= i64::MAX as u64
            && fields.client_id > 0
            && fields.client_id <= i64::MAX as u64
            && fields.user_id > 0
            && fields.user_id <= i64::MAX as u64,
        "invalid authenticated session identity"
    );
    ensure!(
        (1..CLIENT_ID_RADIX).contains(&fields.proxy_node_id)
            && fields.client_id % CLIENT_ID_RADIX == fields.proxy_node_id,
        "client identity does not belong to this proxy"
    );
    ensure!(
        fields.roles & ROLE_LOGIN.bits() != 0,
        "authenticated session lacks login role"
    );
    ensure!(
        !fields.language.is_empty() && fields.language.len() <= 16 && fields.language.is_ascii(),
        "invalid authenticated session language"
    );
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let none = push(&mut graph, Value::None);
    let zero = push(&mut graph, Value::Int(0));
    let node = push(&mut graph, Value::Int(fields.proxy_node_id as i64));
    let client = push(&mut graph, Value::Int(fields.client_id as i64));
    let user = push(&mut graph, Value::Int(fields.user_id as i64));
    let sid = push(&mut graph, Value::Int(fields.session_id as i64));
    let lang = push(
        &mut graph,
        Value::Bytes(fields.language.as_bytes().to_vec()),
    );
    let mut changes = Vec::with_capacity(3);
    for (name, before, after) in [
        (b"userid".as_slice(), none, user),
        (b"languageID".as_slice(), none, lang),
    ] {
        let key = push(&mut graph, Value::Bytes(name.to_vec()));
        let pair = push(&mut graph, Value::Tuple(vec![before, after]));
        changes.push((key, pair));
    }
    if fields.roles != ROLE_LOGIN.bits() {
        let key = push(&mut graph, Value::Bytes(b"role".to_vec()));
        let before = push(&mut graph, unsigned(ROLE_LOGIN.bits()));
        let after = push(&mut graph, unsigned(fields.roles));
        let pair = push(&mut graph, Value::Tuple(vec![before, after]));
        changes.push((key, pair));
    }
    let changes = push(&mut graph, Value::Dict(changes));
    let change = push(&mut graph, Value::Tuple(vec![zero, changes]));
    // This host has no other nodes or session-change subscribers.
    let nodes = push(&mut graph, Value::List(Vec::new()));
    graph.root = Packet {
        source: Address::Node {
            node_id: node,
            service: none,
            call_id: none,
        },
        destination: Address::Client {
            client_id: client,
            call_id: none,
            service: none,
        },
        user_id: user,
        body: Body::SessionChange {
            sid,
            change,
            nodes_of_interest: Some(nodes),
        },
        oob: none,
        context_key: none,
    }
    .append(&mut graph, &[], limits)?;
    Ok(graph)
}

use crucysian_protocol::push;

fn unsigned(value: u64) -> Value {
    if let Ok(value) = i64::try_from(value) {
        Value::Int(value)
    } else {
        let mut bytes = value.to_le_bytes().to_vec();
        bytes.push(0);
        Value::Long(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_domain::roles::ROLE_PLAYER;
    use crucysian_protocol::{decode, resolve_bytes};

    fn fields() -> Fields<'static> {
        Fields {
            session_id: 75,
            client_id: CLIENT_ID_RADIX + 42,
            user_id: 900,
            roles: (ROLE_LOGIN | ROLE_PLAYER).bits(),
            language: "EN",
            proxy_node_id: 42,
        }
    }

    #[test]
    fn authenticated_change_is_target_shape_and_session_values() -> Result<()> {
        let limits = Limits::default();
        let graph = build(fields(), limits)?;
        let graph = decode(&encode_legacy(&graph, limits)?, limits)?;
        let packet = Packet::view(&graph, graph.root, &[])?;
        let Address::Node {
            node_id,
            service,
            call_id,
        } = packet.source
        else {
            panic!("source")
        };
        assert!(matches!(graph.nodes[node_id], Value::Int(42)));
        assert!(matches!(graph.nodes[service], Value::None));
        assert!(matches!(graph.nodes[call_id], Value::None));
        let Address::Client {
            client_id,
            call_id,
            service,
        } = packet.destination
        else {
            panic!("destination")
        };
        assert!(
            matches!(graph.nodes[client_id], Value::Int(n) if n == (CLIENT_ID_RADIX + 42) as i64)
        );
        assert!(matches!(graph.nodes[call_id], Value::None));
        assert!(matches!(graph.nodes[service], Value::None));
        assert!(matches!(graph.nodes[packet.user_id], Value::Int(900)));
        assert!(matches!(graph.nodes[packet.oob], Value::None));
        assert!(matches!(graph.nodes[packet.context_key], Value::None));
        let Body::SessionChange {
            sid,
            change,
            nodes_of_interest,
        } = packet.body
        else {
            panic!("session change")
        };
        assert!(matches!(graph.nodes[sid], Value::Int(75)));
        assert!(matches!(&graph.nodes[nodes_of_interest.unwrap()], Value::List(v) if v.is_empty()));
        let Value::Tuple(items) = &graph.nodes[change] else {
            panic!("change tuple")
        };
        assert_eq!(items.len(), 2);
        assert!(matches!(graph.nodes[items[0]], Value::Int(0)));
        let Value::Dict(entries) = &graph.nodes[items[1]] else {
            panic!("changes")
        };
        assert_eq!(entries.len(), 3);
        let find = |name: &[u8]| -> usize {
            entries
                .iter()
                .find(|(key, _)| resolve_bytes(&graph, *key, &[]).unwrap() == name)
                .unwrap()
                .1
        };
        let Value::Tuple(user) = &graph.nodes[find(b"userid")] else {
            panic!("user change")
        };
        assert!(matches!(graph.nodes[user[0]], Value::None));
        assert!(matches!(graph.nodes[user[1]], Value::Int(900)));
        let Value::Tuple(lang) = &graph.nodes[find(b"languageID")] else {
            panic!("language change")
        };
        assert!(matches!(graph.nodes[lang[0]], Value::None));
        assert_eq!(resolve_bytes(&graph, lang[1], &[])?, b"EN");
        let Value::Tuple(role) = &graph.nodes[find(b"role")] else {
            panic!("role change")
        };
        assert!(matches!(graph.nodes[role[0]], Value::Int(n) if n == ROLE_LOGIN.bits() as i64));
        assert!(
            matches!(graph.nodes[role[1]], Value::Int(n) if n == (ROLE_LOGIN | ROLE_PLAYER).bits() as i64)
        );
        Ok(())
    }

    #[test]
    fn unchanged_role_is_omitted_and_invalid_identity_rejected() -> Result<()> {
        let graph = build(
            Fields {
                roles: ROLE_LOGIN.bits(),
                ..fields()
            },
            Limits::default(),
        )?;
        let packet = Packet::view(&graph, graph.root, &[])?;
        let Body::SessionChange { change, .. } = packet.body else {
            panic!("change")
        };
        let Value::Tuple(items) = &graph.nodes[change] else {
            panic!("change tuple")
        };
        assert!(matches!(&graph.nodes[items[1]], Value::Dict(entries) if entries.len() == 2));
        assert!(
            build(
                Fields {
                    proxy_node_id: 43,
                    ..fields()
                },
                Limits::default()
            )
            .is_err()
        );
        assert!(
            build(
                Fields {
                    user_id: 0,
                    ..fields()
                },
                Limits::default()
            )
            .is_err()
        );
        assert!(
            build(
                Fields {
                    roles: ROLE_PLAYER.bits(),
                    ..fields()
                },
                Limits::default()
            )
            .is_err()
        );
        Ok(())
    }
}

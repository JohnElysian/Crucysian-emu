//! Private, source-shaped dispatcher exercise; this is not a client capture.
//! The caller supplies an already selected login and its prepared authority.
use super::{InventoryBindingKind, InventoryService};
use crate::{
    blocking_work::BlockingWork,
    bound_objects::BoundObjectId,
    dispatch::{DispatchLimits, Dispatcher},
    login::LoginSession,
    service_registry::{
        MethodRegistration, RegistryLimits, ServiceHandler, ServiceRegistration, ServiceRegistry,
    },
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::roles::{ROLE_LOGIN, ROLE_PLAYER};
use crucysian_protocol::{
    DbCell, Graph, Limits, NodeId, Value, dbrow_cells, decode, encode_legacy,
    macho::{Address, Body, Packet},
    object_refs::{
        NestedBudget, OidEntry, OidMetadata, Reference, build_oid_oob, build_release_payload,
        positive_ref_id,
    },
    resolve_bytes,
    rpc::{build_object_request_payload, build_service_request_payload, decode_service_response},
};
use std::{sync::Arc, time::Duration};

#[derive(Clone, Copy)]
struct Identity {
    client: i64,
    account: i64,
    proxy: i64,
}
use crucysian_protocol::push;

fn add_release_entries(
    graph: &mut Graph,
    releases: &[(BoundObjectId, u64)],
) -> Result<Vec<OidEntry>> {
    releases
        .iter()
        .map(|(id, reference)| {
            let object_id = push(graph, Value::Bytes(id.to_string().into_bytes()));
            let ref_id = push(graph, Value::Int(i64::try_from(*reference)?));
            Ok(OidEntry { object_id, ref_id })
        })
        .collect()
}
fn add_release_oob(graph: &mut Graph, entries: &[OidEntry], table: &[Vec<u8>]) -> Result<NodeId> {
    let overlay = build_oid_oob(graph, None, &[], entries, table, Limits::default(), 8)?;
    graph.nodes.extend(overlay.nodes);
    Ok(overlay.root)
}

fn request(
    identity: Identity,
    call: i64,
    station: i64,
    method: &str,
    object: Option<&str>,
    table: &[Vec<u8>],
    releases: &[(BoundObjectId, u64)],
) -> Result<Vec<u8>> {
    let limits = Limits::default();
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let none = push(&mut g, Value::None);
    let client = push(&mut g, Value::Int(identity.client));
    let account = push(&mut g, Value::Int(identity.account));
    let call_id = push(&mut g, Value::Int(call));
    let proxy = push(&mut g, Value::Int(identity.proxy));
    let service = push(&mut g, Value::Bytes(b"invbroker".to_vec()));
    let method_id = push(&mut g, Value::Bytes(method.as_bytes().to_vec()));
    let key = push(&mut g, Value::Bytes(b"machoVersion".to_vec()));
    let one = push(&mut g, Value::Int(1));
    let kwargs = push(&mut g, Value::Dict(vec![(key, one)]));
    let args = if object.is_some() {
        push(&mut g, Value::Tuple(vec![]))
    } else {
        let station = push(&mut g, Value::Int(station));
        let group = push(&mut g, Value::Int(15));
        let binding = push(&mut g, Value::Tuple(vec![station, group]));
        let tail = if method == "MachoResolveObject" {
            push(&mut g, Value::Int(0))
        } else {
            let get = push(&mut g, Value::Bytes(b"GetInventory".to_vec()));
            let hangar = push(&mut g, Value::Int(10004));
            let args = push(&mut g, Value::Tuple(vec![hangar, none]));
            let kwargs = push(&mut g, Value::Dict(vec![]));
            push(&mut g, Value::Tuple(vec![get, args, kwargs]))
        };
        push(&mut g, Value::Tuple(vec![binding, tail]))
    };
    let payload = if let Some(object) = object {
        let object_id = push(&mut g, Value::Bytes(object.as_bytes().to_vec()));
        build_object_request_payload(&g, object_id, method_id, args, Some(kwargs), table, limits)?
    } else {
        build_service_request_payload(&g, method_id, args, Some(kwargs), table, limits)?
    };
    g.nodes.extend(payload.nodes);
    let oob = if releases.is_empty() {
        none
    } else {
        let entries = add_release_entries(&mut g, releases)?;
        add_release_oob(&mut g, &entries, table)?
    };
    let destination = Address::Node {
        node_id: proxy,
        service: if object.is_some() { none } else { service },
        call_id: none,
    };
    g.root = Packet {
        source: Address::Client {
            client_id: client,
            call_id,
            service: none,
        },
        destination,
        user_id: account,
        body: Body::CallRequest {
            payload: Some(payload.root),
        },
        oob,
        context_key: none,
    }
    .append(&mut g, table, limits)?;
    Ok(encode_legacy(&g, limits)?)
}

fn notification(
    identity: Identity,
    releases: &[(BoundObjectId, u64)],
    table: &[Vec<u8>],
) -> Result<Vec<u8>> {
    let limits = Limits::default();
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let none = push(&mut g, Value::None);
    let client = push(&mut g, Value::Int(identity.client));
    let account = push(&mut g, Value::Int(identity.account));
    let proxy = push(&mut g, Value::Int(identity.proxy));
    let key = push(&mut g, Value::Bytes(b"machoVersion".to_vec()));
    let one = push(&mut g, Value::Int(1));
    let kwargs = push(&mut g, Value::Dict(vec![(key, one)]));
    let entries = add_release_entries(&mut g, releases)?;
    let payload = build_release_payload(&g, &entries, Some(kwargs), table, limits, 8)?;
    g.nodes.extend(payload.nodes);
    let oob = add_release_oob(&mut g, &entries, table)?;
    g.root = Packet {
        source: Address::Client {
            client_id: client,
            call_id: none,
            service: none,
        },
        destination: Address::Node {
            node_id: proxy,
            service: none,
            call_id: none,
        },
        user_id: account,
        body: Body::Notification {
            payload: Some(payload.root),
        },
        oob,
        context_key: none,
    }
    .append(&mut g, table, limits)?;
    Ok(encode_legacy(&g, limits)?)
}

fn response(
    bytes: &[u8],
    identity: Identity,
    call: i64,
    object_call: bool,
    table: &[Vec<u8>],
) -> Result<(Graph, Graph, Packet)> {
    let limits = Limits::default();
    let outer = decode(bytes, limits)?;
    let packet = Packet::view(&outer, outer.root, table)?;
    let Address::Node {
        node_id,
        service,
        call_id: source_call,
    } = packet.source
    else {
        anyhow::bail!("unexpected response source")
    };
    ensure!(
        outer.nodes[node_id] == Value::Int(identity.proxy)
            && matches!(outer.nodes[source_call], Value::None),
        "response source route mismatch"
    );
    if object_call {
        ensure!(
            matches!(outer.nodes[service], Value::None),
            "object response has a service route"
        );
    } else {
        ensure!(
            resolve_bytes(&outer, service, table)? == b"invbroker",
            "incorrect service response route"
        );
    }
    let Address::Client {
        client_id, call_id, ..
    } = packet.destination
    else {
        anyhow::bail!("unexpected response destination")
    };
    ensure!(
        outer.nodes[client_id] == Value::Int(identity.client)
            && outer.nodes[call_id] == Value::Int(call),
        "response routing mismatch"
    );
    ensure!(
        outer.nodes[packet.user_id] == Value::Int(identity.account),
        "response authority mismatch"
    );
    ensure!(
        matches!(outer.nodes[packet.context_key], Value::None),
        "unexpected response context"
    );
    let Body::CallResponse { payload } = packet.body else {
        anyhow::bail!("unexpected response packet")
    };
    let inner = decode_service_response(&outer, payload, table, limits)?;
    Ok((outer, inner, packet))
}

fn bind_references(
    outer: &Graph,
    result: &Graph,
    packet: Packet,
    table: &[Vec<u8>],
) -> Result<Vec<(BoundObjectId, u64)>> {
    let oids = OidMetadata::view(outer, packet.oob, table, 8)?;
    ensure!(
        oids.added.len() == 2 && oids.removed.is_empty(),
        "incorrect bind OID metadata"
    );
    let Value::Tuple(refs) = &result.nodes[result.root] else {
        anyhow::bail!("bind result is not a pair")
    };
    ensure!(refs.len() == 2, "bind result has incorrect arity");
    let l = Limits::default();
    let mut budget = NestedBudget::new(l, l.bytes, l.nodes, 1024 * 1024, 128 * 1024, 2)?;
    let mut releases = Vec::new();
    for &node in refs {
        let reference = Reference::decode(result, node, table, &mut budget, 8)?;
        ensure!(
            reference.public_attributes().is_none(),
            "unexpected reference attributes"
        );
        let id = std::str::from_utf8(resolve_bytes(
            reference.graph(),
            reference.object_id(),
            table,
        )?)?;
        let ref_id = positive_ref_id(reference.graph(), reference.ref_id())?;
        let matching = oids
            .added
            .iter()
            .filter(|entry| {
                resolve_bytes(outer, entry.object_id, table).ok() == Some(id.as_bytes())
                    && positive_ref_id(outer, entry.ref_id).ok() == Some(ref_id)
            })
            .count();
        ensure!(matching == 1, "callback and OID metadata disagree");
        releases.push((BoundObjectId::parse(id)?, u64::try_from(ref_id)?));
    }
    ensure!(
        releases[0].0 != releases[1].0,
        "manager and container references must differ"
    );
    Ok(releases)
}

/// In-memory dispatcher test; commit represents the caller's full-write acknowledgement.
#[allow(dead_code)] // The ignored private login fixture calls this when enabled.
pub(crate) async fn exercise(
    session: LoginSession,
    backend: Arc<InventoryService>,
    table: Arc<Vec<Vec<u8>>>,
    work: BlockingWork,
) -> Result<()> {
    let profile = session
        .selected_character()?
        .context("selected private character required")?;
    let identity = Identity {
        client: i64::try_from(session.client_id())?,
        account: i64::try_from(session.account().id)?,
        proxy: i64::try_from(session.proxy_node_id())?,
    };
    let station = i64::try_from(profile.docked_station()?)?;
    let ship = i64::try_from(profile.ship_item_id)?;
    let bound = session.bound_objects();
    let methods = ["GetItemDescriptor", "MachoResolveObject", "MachoBindObject"]
        .into_iter()
        .map(|name| MethodRegistration {
            name: name.into(),
            roles: ROLE_LOGIN | ROLE_PLAYER,
            implementation_revision: [1; 32],
            handler: Arc::clone(&backend) as Arc<dyn ServiceHandler>,
        })
        .collect();
    let registry = Arc::new(ServiceRegistry::new(
        1,
        vec![ServiceRegistration {
            name: "invbroker".into(),
            route: None,
            methods,
        }],
        RegistryLimits {
            services: 1,
            methods_per_service: 3,
            total_methods: 3,
            identifier_bytes: 64,
            route_bytes: 64,
        },
    )?);
    let limits = DispatchLimits {
        max_inflight: 2,
        max_frame_bytes: 8 * 1024 * 1024,
        handler_deadline: Duration::from_secs(10),
        graph: Limits::default(),
        request: Limits::default(),
    };
    let dispatcher = Dispatcher::new(
        registry,
        Arc::clone(&table),
        work,
        u64::try_from(identity.proxy)?,
        limits,
    )?;
    dispatcher.install_inventory(backend)?;
    let mut connection = dispatcher.connection(session)?;

    let mut resolve = connection
        .prepare(request(
            identity,
            1,
            station,
            "MachoResolveObject",
            None,
            &table,
            &[],
        )?)
        .await?;
    let (outer, result, packet) = response(&resolve.take_bytes(), identity, 1, false, &table)?;
    ensure!(
        matches!(result.nodes[result.root], Value::Int(n) if n == identity.proxy),
        "incorrect resolved node"
    );
    ensure!(
        OidMetadata::view(&outer, packet.oob, &table, 8)?
            .added
            .is_empty(),
        "unexpected resolve references"
    );
    resolve.commit();

    let mut bind = connection
        .prepare(request(
            identity,
            2,
            station,
            "MachoBindObject",
            None,
            &table,
            &[],
        )?)
        .await?;
    let (outer, result, packet) = response(&bind.take_bytes(), identity, 2, false, &table)?;
    let previous = bind_references(&outer, &result, packet, &table)?;
    let ids = [previous[0].0, previous[1].0];
    ensure!(
        ids.iter().all(|id| bound.lookup(*id).is_err()),
        "references published before commit"
    );
    bind.commit();
    ensure!(
        bound.lookup(ids[0])?.inventory()?.kind() == InventoryBindingKind::StationManager,
        "manager reference mismatch"
    );
    ensure!(
        bound.lookup(ids[1])?.inventory()?.kind() == InventoryBindingKind::PersonalHangar,
        "container reference mismatch"
    );

    let mut rebind = connection
        .prepare(request(
            identity,
            3,
            station,
            "MachoBindObject",
            None,
            &table,
            &[],
        )?)
        .await?;
    let (outer, result, packet) = response(&rebind.take_bytes(), identity, 3, false, &table)?;
    let releases = bind_references(&outer, &result, packet, &table)?;
    ensure!(
        releases
            .iter()
            .zip(&previous)
            .all(|(new, old)| new.0 == old.0 && new.1 > old.1),
        "rebind did not reuse both objects with newer references"
    );
    ensure!(
        ids.iter().all(|id| bound.lookup(*id).is_ok()),
        "rebind hid an active object before commit"
    );
    rebind.commit();

    let mut list = connection
        .prepare(request(
            identity,
            4,
            station,
            "List",
            Some(&ids[1].to_string()),
            &table,
            &previous,
        )?)
        .await?;
    let (outer, result, packet) = response(&list.take_bytes(), identity, 4, true, &table)?;
    let oids = OidMetadata::view(&outer, packet.oob, &table, 8)?;
    ensure!(
        oids.added.is_empty() && oids.removed.is_empty(),
        "unexpected list references"
    );
    let Value::NewObj { list: rows, .. } = &result.nodes[result.root] else {
        anyhow::bail!("inventory result is not a rowset")
    };
    let mut found = false;
    for &row in rows {
        let (_, cells) = dbrow_cells(&result, row)?;
        if cells.first() == Some(&DbCell::Signed(ship)) {
            ensure!(!found && cells.len() == 9, "invalid or duplicate ship row");
            ensure!(
                cells[2] == DbCell::Signed(i64::try_from(profile.character_id)?)
                    && cells[3] == DbCell::Signed(station),
                "ship ownership or station mismatch"
            );
            ensure!(
                cells[4] == DbCell::Signed(4)
                    && cells[5] == DbCell::Signed(-1)
                    && cells[8] == DbCell::Null,
                "ship inventory fields mismatch"
            );
            found = true;
        }
    }
    ensure!(found, "owned ship missing from station inventory");
    ensure!(
        ids.iter().all(|id| bound.lookup(*id).is_ok()),
        "stale attached OID- removed a rebound object"
    );
    list.commit();
    for _ in 0..2 {
        let mut release = connection
            .prepare(notification(identity, &releases, &table)?)
            .await?;
        ensure!(
            !release.requires_write() && release.take_bytes().is_empty(),
            "release notification must not receive a reply"
        );
        release.commit();
        ensure!(
            ids.iter().all(|id| bound.lookup(*id).is_err()),
            "current release did not remove both references"
        );
    }
    let mut resolve_again = connection
        .prepare(request(
            identity,
            5,
            station,
            "MachoResolveObject",
            None,
            &table,
            &[],
        )?)
        .await?;
    ensure!(
        resolve_again.requires_write(),
        "resolve unexpectedly omitted reply"
    );
    let (_, result, _) = response(&resolve_again.take_bytes(), identity, 5, false, &table)?;
    ensure!(
        matches!(result.nodes[result.root], Value::Int(n) if n == identity.proxy),
        "resolve after release failed"
    );
    resolve_again.commit();
    drop(connection);
    dispatcher.shutdown(Duration::from_secs(10)).await?;
    ensure!(
        ids.iter().all(|id| bound.lookup(*id).is_err()),
        "logout did not revoke bindings"
    );
    Ok(())
}

//! Source-shaped fresh docked-character session notification.
//!
//! This is a packet builder, not character selection or an owner lease. The
//! caller must obtain the profile from the same authenticated storage authority,
//! hold its exclusive live-character lease, and ensure the connection is still
//! in its initial, characterless state. This partial notification is not an
//! assertion that the remaining station services are implemented.
use crate::login::LoginSession;
use anyhow::{Result, ensure};
use crucysian_domain::roles::ROLE_LOGIN;
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy,
    macho::{Address, Body, Packet},
};
use crucysian_storage::characters::CharacterStateSnapshot;

const CLIENT_ID_RADIX: u64 = 10_000_000_000;

/// Encode only the known changes for a fresh session's ordinary docked state.
/// The returned bytes still require the connection's framing and encryption.
pub fn notification(
    session: &LoginSession,
    proxy_node_id: u64,
    profile: &CharacterStateSnapshot,
    limits: Limits,
) -> Result<Vec<u8>> {
    Ok(encode_legacy(
        &notification_graph(session, proxy_node_id, profile, limits)?,
        limits,
    )?)
}

pub fn notification_graph(
    session: &LoginSession,
    proxy_node_id: u64,
    profile: &CharacterStateSnapshot,
    limits: Limits,
) -> Result<Graph> {
    notification_graph_with(session, proxy_node_id, profile, Vec::new(), limits)
}

/// The same change plus attributes only some pilots have, such as corporation roles.
/// Anything absent stays at the client's own default.
pub fn notification_graph_with(
    session: &LoginSession,
    proxy_node_id: u64,
    profile: &CharacterStateSnapshot,
    extra: Vec<(&'static [u8], i64)>,
    limits: Limits,
) -> Result<Graph> {
    ensure!(
        profile.account_id == session.account().id,
        "profile does not belong to authenticated account"
    );
    ensure!(
        profile.ship_owner_id == profile.character_id
            && profile.ship_location_id == profile.station_id.unwrap_or(profile.solar_system_id)
            && profile.ship_quantity == 1,
        "profile does not contain the pilot's own active ship"
    );
    let fields = Fields {
        session_id: session.session_id(),
        client_id: session.client_id(),
        user_id: session.account().id,
        roles: session.roles().bits(),
        proxy_node_id,
        character_id: profile.character_id,
        corporation_id: profile.corporation_id,
        ship_id: profile.ship_item_id,
        station_id: profile.station_id,
        solar_system_id: profile.solar_system_id,
        constellation_id: profile.constellation_id,
        region_id: profile.region_id,
        gender_id: profile.gender_id,
        bloodline_id: profile.bloodline_id,
        race_id: profile.race_id,
    };
    build(fields, &extra, limits)
}

/// One selected-session ship transition; values come from the committed
/// authority transaction. This does not alter location or character identity.
pub(crate) fn ship_change_graph(
    session_id: u64,
    client_id: u64,
    account_id: u64,
    proxy_node_id: u64,
    old_ship: u64,
    new_ship: u64,
    limits: Limits,
) -> Result<Graph> {
    ensure!(
        [
            session_id,
            client_id,
            account_id,
            proxy_node_id,
            old_ship,
            new_ship
        ]
        .into_iter()
        .all(|v| v > 0 && v <= i64::MAX as u64)
            && old_ship != new_ship
            && proxy_node_id < CLIENT_ID_RADIX
            && client_id % CLIENT_ID_RADIX == proxy_node_id,
        "invalid ship session change"
    );
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let none = push(&mut g, Value::None);
    let zero = push(&mut g, Value::Int(0));
    let node = push(&mut g, Value::Int(proxy_node_id as i64));
    let client = push(&mut g, Value::Int(client_id as i64));
    let user = push(&mut g, Value::Int(account_id as i64));
    let sid = push(&mut g, Value::Int(session_id as i64));
    let key = push(&mut g, Value::Bytes(b"shipid".to_vec()));
    let old = push(&mut g, Value::Int(old_ship as i64));
    let new = push(&mut g, Value::Int(new_ship as i64));
    let pair = push(&mut g, Value::Tuple(vec![old, new]));
    let changes = push(&mut g, Value::Dict(vec![(key, pair)]));
    let change = push(&mut g, Value::Tuple(vec![zero, changes]));
    let nodes = push(&mut g, Value::List(Vec::new()));
    g.root = Packet {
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
    .append(&mut g, &[], limits)?;
    encode_legacy(&g, limits)?;
    Ok(g)
}

/// A real docked station relocation; only changed session fields are emitted.
pub(crate) fn docked_relocation_graph(
    session_id: u64,
    client_id: u64,
    account_id: u64,
    proxy_node_id: u64,
    old: &CharacterStateSnapshot,
    new: &CharacterStateSnapshot,
    limits: Limits,
) -> Result<Graph> {
    let (old_station, new_station) = (old.docked_station()?, new.docked_station()?);
    ensure!(
        old.account_id == account_id
            && new.account_id == account_id
            && old.character_id == new.character_id
            && old.ship_item_id == new.ship_item_id
            && old_station != new_station
            && Some(new.ship_location_id) == new.station_id
            && new.context_revision
                == old
                    .context_revision
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("context overflow"))?
            && [
                session_id,
                client_id,
                account_id,
                proxy_node_id,
                old_station,
                new_station,
                old.solar_system_id,
                new.solar_system_id,
                old.constellation_id,
                new.constellation_id,
                old.region_id,
                new.region_id
            ]
            .into_iter()
            .all(|v| v > 0 && v <= i64::MAX as u64)
            && proxy_node_id < CLIENT_ID_RADIX
            && client_id % CLIENT_ID_RADIX == proxy_node_id,
        "invalid docked relocation session change"
    );
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let none = push(&mut g, Value::None);
    let zero = push(&mut g, Value::Int(0));
    let node = push(&mut g, Value::Int(proxy_node_id as i64));
    let client = push(&mut g, Value::Int(client_id as i64));
    let user = push(&mut g, Value::Int(account_id as i64));
    let sid = push(&mut g, Value::Int(session_id as i64));
    let fields: [(&[u8], u64, u64); 6] = [
        (b"stationid", old_station, new_station),
        (b"stationid2", old_station, new_station),
        (b"worldspaceid", old_station, new_station),
        (b"solarsystemid2", old.solar_system_id, new.solar_system_id),
        (
            b"constellationid",
            old.constellation_id,
            new.constellation_id,
        ),
        (b"regionid", old.region_id, new.region_id),
    ];
    let mut pairs = Vec::new();
    for (name, was, is) in fields {
        if was != is {
            let key = push(&mut g, Value::Bytes(name.to_vec()));
            let was = push(&mut g, Value::Int(was as i64));
            let is = push(&mut g, Value::Int(is as i64));
            let pair = push(&mut g, Value::Tuple(vec![was, is]));
            pairs.push((key, pair));
        }
    }
    let changes = push(&mut g, Value::Dict(pairs));
    let change = push(&mut g, Value::Tuple(vec![zero, changes]));
    let nodes = push(&mut g, Value::List(Vec::new()));
    g.root = Packet {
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
    .append(&mut g, &[], limits)?;
    encode_legacy(&g, limits)?;
    Ok(g)
}

/// An undock (station to its solar system) or a dock (back into a station of the
/// same system). The client derives `locationid` from these and adds or removes
/// its ballpark on that change (00582:134-146, 00318:74-84): undocking clears
/// stationid/stationid2/worldspaceid and sets solarsystemid; docking the reverse.
pub(crate) fn space_transition_graph(
    session_id: u64,
    client_id: u64,
    account_id: u64,
    proxy_node_id: u64,
    old: &CharacterStateSnapshot,
    new: &CharacterStateSnapshot,
    limits: Limits,
) -> Result<Graph> {
    ensure!(
        old.account_id == account_id
            && new.account_id == account_id
            && old.character_id == new.character_id
            && old.ship_item_id == new.ship_item_id
            && old.solar_system_id == new.solar_system_id
            && old.is_docked() != new.is_docked()
            && new.context_revision
                == old
                    .context_revision
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("context overflow"))?,
        "invalid space session change"
    );
    let changes = location_changes(old, new)?;
    attribute_change_graph(session_id, client_id, account_id, proxy_node_id, &changes, limits)
}

/// A GM object transfer can change the station and solar-system context together.
pub(crate) fn tr_transition_graph(
    session_id: u64,
    client_id: u64,
    account_id: u64,
    proxy_node_id: u64,
    old: &CharacterStateSnapshot,
    new: &CharacterStateSnapshot,
    limits: Limits,
) -> Result<Graph> {
    ensure!(
        old.account_id == account_id && new.account_id == account_id
            && old.character_id == new.character_id && old.ship_item_id == new.ship_item_id
            && (old.station_id != new.station_id || old.solar_system_id != new.solar_system_id)
            && old.context_revision.checked_add(1) == Some(new.context_revision),
        "invalid TR session change"
    );
    let changes = location_changes(old, new)?;
    attribute_change_graph(session_id, client_id, account_id, proxy_node_id, &changes, limits)
}

/// Pod loss changes both the active capsule and the station context in one
/// session change. `locationid` is derived by the client (00582:134-146).
pub(crate) fn revive_transition_graph(
    session_id: u64,
    client_id: u64,
    account_id: u64,
    proxy_node_id: u64,
    old: &CharacterStateSnapshot,
    new: &CharacterStateSnapshot,
    limits: Limits,
) -> Result<Graph> {
    use crucysian_storage::docked_capsule::CAPSULE_TYPE;
    ensure!(old.account_id == account_id && new.account_id == account_id
        && old.character_id == new.character_id && old.is_in_space() && new.is_docked()
        && old.ship_type_id == CAPSULE_TYPE && new.ship_type_id == CAPSULE_TYPE
        && old.ship_item_id != new.ship_item_id
        && old.context_revision.checked_add(1) == Some(new.context_revision), "invalid revive session change");
    let mut changes = location_changes(old, new)?.to_vec();
    changes.push((b"shipid", Some(i64::try_from(old.ship_item_id)?), Some(i64::try_from(new.ship_item_id)?)));
    attribute_change_graph(session_id, client_id, account_id, proxy_node_id, &changes, limits)
}

fn location_changes(old: &CharacterStateSnapshot, new: &CharacterStateSnapshot) -> Result<[AttributeChange; 7]> {
    let station = |profile: &CharacterStateSnapshot| profile.station_id.map(i64::try_from).transpose();
    let system = |profile: &CharacterStateSnapshot| profile.is_in_space().then(|| i64::try_from(profile.solar_system_id)).transpose();
    let (was, is) = (station(old)?, station(new)?);
    let v = |id| i64::try_from(id).map(Some);
    Ok([
        (b"stationid", was, is),
        (b"stationid2", was, is),
        (b"worldspaceid", was, is),
        (b"solarsystemid", system(old)?, system(new)?),
        (b"solarsystemid2", v(old.solar_system_id)?, v(new.solar_system_id)?),
        (b"constellationid", v(old.constellation_id)?, v(new.constellation_id)?),
        (b"regionid", v(old.region_id)?, v(new.region_id)?),
    ])
}

/// The session change of a stargate jump: the pilot stays in space in the same
/// ship and moves to another solar system, so `solarsystemid`, `solarsystemid2`
/// and, when they change, `constellationid` and `regionid` change; the station
/// fields stay None. Michelle swaps its ballpark on the new `locationid`
/// (00318:74-84), as after an undock.
pub(crate) fn jump_transition_graph(
    session_id: u64,
    client_id: u64,
    account_id: u64,
    proxy_node_id: u64,
    old: &CharacterStateSnapshot,
    new: &CharacterStateSnapshot,
    limits: Limits,
) -> Result<Graph> {
    ensure!(
        old.account_id == account_id
            && new.account_id == account_id
            && old.character_id == new.character_id
            && old.ship_item_id == new.ship_item_id
            && old.is_in_space()
            && new.is_in_space()
            && old.solar_system_id != new.solar_system_id
            && new.context_revision
                == old
                    .context_revision
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("context overflow"))?,
        "invalid jump session change"
    );
    let v = |id: u64| -> Result<Option<i64>> { Ok(Some(i64::try_from(id)?)) };
    let changes: [AttributeChange; 4] = [
        (b"solarsystemid", v(old.solar_system_id)?, v(new.solar_system_id)?),
        (b"solarsystemid2", v(old.solar_system_id)?, v(new.solar_system_id)?),
        (b"constellationid", v(old.constellation_id)?, v(new.constellation_id)?),
        (b"regionid", v(old.region_id)?, v(new.region_id)?),
    ];
    attribute_change_graph(session_id, client_id, account_id, proxy_node_id, &changes, limits)
}

/// One changed session attribute: its name and its old and new values, where
/// `None` is the client's None (for example `allianceid` when leaving an alliance).
pub(crate) type AttributeChange = (&'static [u8], Option<i64>, Option<i64>);

/// A session change carrying only the given attributes, for membership moves that
/// leave the pilot where they are: corporation, roles, alliance, militia and fleet.
/// Unchanged pairs are dropped, and an empty change is refused rather than sent.
pub(crate) fn attribute_change_graph(
    session_id: u64,
    client_id: u64,
    account_id: u64,
    proxy_node_id: u64,
    changes: &[AttributeChange],
    limits: Limits,
) -> Result<Graph> {
    ensure!(
        [session_id, client_id, account_id, proxy_node_id]
            .into_iter()
            .all(|v| v > 0 && v <= i64::MAX as u64)
            && proxy_node_id < CLIENT_ID_RADIX
            && client_id % CLIENT_ID_RADIX == proxy_node_id,
        "invalid session attribute change"
    );
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let none = push(&mut g, Value::None);
    let zero = push(&mut g, Value::Int(0));
    let node = push(&mut g, Value::Int(proxy_node_id as i64));
    let client = push(&mut g, Value::Int(client_id as i64));
    let user = push(&mut g, Value::Int(account_id as i64));
    let sid = push(&mut g, Value::Int(session_id as i64));
    let mut pairs = Vec::new();
    for (name, was, is) in changes {
        if was == is {
            continue;
        }
        let key = push(&mut g, Value::Bytes(name.to_vec()));
        let was = push(&mut g, was.map_or(Value::None, Value::Int));
        let is = push(&mut g, is.map_or(Value::None, Value::Int));
        let pair = push(&mut g, Value::Tuple(vec![was, is]));
        pairs.push((key, pair));
    }
    ensure!(!pairs.is_empty(), "session attribute change has no changes");
    let changes = push(&mut g, Value::Dict(pairs));
    let change = push(&mut g, Value::Tuple(vec![zero, changes]));
    let nodes = push(&mut g, Value::List(Vec::new()));
    g.root = Packet {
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
    .append(&mut g, &[], limits)?;
    encode_legacy(&g, limits)?;
    Ok(g)
}

struct Fields {
    session_id: u64,
    client_id: u64,
    user_id: u64,
    roles: u64,
    proxy_node_id: u64,
    character_id: u64,
    corporation_id: u64,
    ship_id: u64,
    /// None in space, where the session has a solarsystemid instead.
    station_id: Option<u64>,
    solar_system_id: u64,
    constellation_id: u64,
    region_id: u64,
    gender_id: u8,
    bloodline_id: u64,
    race_id: u64,
}

fn build(f: Fields, extra: &[(&'static [u8], i64)], limits: Limits) -> Result<Graph> {
    ensure!(
        [
            f.session_id,
            f.client_id,
            f.user_id,
            f.character_id,
            f.corporation_id,
            f.ship_id,
            f.station_id.unwrap_or(f.solar_system_id),
            f.solar_system_id,
            f.constellation_id,
            f.region_id,
            f.bloodline_id,
            f.race_id
        ]
        .into_iter()
        .all(|id| (1..=i64::MAX as u64).contains(&id)),
        "invalid session or profile identity"
    );
    ensure!(f.gender_id <= 1, "invalid profile gender");
    ensure!(
        f.roles & ROLE_LOGIN.bits() != 0,
        "authenticated session lacks login role"
    );
    ensure!(
        (1..CLIENT_ID_RADIX).contains(&f.proxy_node_id)
            && f.client_id % CLIENT_ID_RADIX == f.proxy_node_id,
        "client identity does not belong to this proxy"
    );
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let none = push(&mut g, Value::None);
    let zero = push(&mut g, Value::Int(0));
    let node = push(&mut g, Value::Int(f.proxy_node_id as i64));
    let client = push(&mut g, Value::Int(f.client_id as i64));
    let user = push(&mut g, Value::Int(f.user_id as i64));
    let sid = push(&mut g, Value::Int(f.session_id as i64));
    // Docked: the source's station branch maps worldspaceid to stationid, and the
    // separate solarsystemid stays None. In space only solarsystemid is set, and
    // the client derives locationid from it (00582:103-110).
    let mut values: Vec<(&[u8], u64)> = vec![
        (b"charid", f.character_id),
        (b"corpid", f.corporation_id),
        (b"shipid", f.ship_id),
    ];
    match f.station_id {
        Some(station) => values.extend([
            (b"stationid".as_slice(), station),
            (b"stationid2", station),
            (b"worldspaceid", station),
        ]),
        None => values.push((b"solarsystemid", f.solar_system_id)),
    }
    values.extend([
        (b"solarsystemid2".as_slice(), f.solar_system_id),
        (b"constellationid", f.constellation_id),
        (b"regionid", f.region_id),
        (b"genderID", u64::from(f.gender_id)),
        (b"bloodlineID", f.bloodline_id),
        (b"raceID", f.race_id),
    ]);
    let mut changes = Vec::with_capacity(values.len());
    for (name, value) in values {
        let key = push(&mut g, Value::Bytes(name.to_vec()));
        let value = push(&mut g, Value::Int(value as i64));
        let pair = push(&mut g, Value::Tuple(vec![none, value]));
        changes.push((key, pair));
    }
    for (name, value) in extra {
        let key = push(&mut g, Value::Bytes(name.to_vec()));
        let value = push(&mut g, Value::Int(*value));
        let pair = push(&mut g, Value::Tuple(vec![none, value]));
        changes.push((key, pair));
    }
    let changes = push(&mut g, Value::Dict(changes));
    let change = push(&mut g, Value::Tuple(vec![zero, changes]));
    // This one-node host has no downstream nodes to notify.
    let nodes = push(&mut g, Value::List(Vec::new()));
    g.root = Packet {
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
    .append(&mut g, &[], limits)?;
    Ok(g)
}

use crucysian_protocol::push;

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{decode, resolve_bytes};
    use std::collections::BTreeMap;

    fn fields() -> Fields {
        Fields {
            session_id: 75,
            client_id: CLIENT_ID_RADIX + 42,
            user_id: 900,
            roles: ROLE_LOGIN.bits(),
            proxy_node_id: 42,
            character_id: 90_000_001,
            corporation_id: 1_000_001,
            ship_id: 100_000_001,
            station_id: Some(60_000_001),
            solar_system_id: 30_000_001,
            constellation_id: 20_000_001,
            region_id: 10_000_001,
            gender_id: 0,
            bloodline_id: 3,
            race_id: 1,
        }
    }

    #[test]
    fn fresh_docked_notification_uses_source_changes_and_routing() -> Result<()> {
        let limits = Limits::default();
        let graph = decode(&encode_legacy(&build(fields(), &[], limits)?, limits)?, limits)?;
        let packet = Packet::view(&graph, graph.root, &[])?;
        assert!(
            matches!(packet.source, Address::Node { node_id, .. } if matches!(graph.nodes[node_id], Value::Int(42)))
        );
        assert!(
            matches!(packet.destination, Address::Client { client_id, .. } if matches!(graph.nodes[client_id], Value::Int(n) if n == (CLIENT_ID_RADIX + 42) as i64))
        );
        assert!(matches!(graph.nodes[packet.user_id], Value::Int(900)));
        let Body::SessionChange {
            sid,
            change,
            nodes_of_interest,
        } = packet.body
        else {
            panic!("not session change")
        };
        assert!(matches!(graph.nodes[sid], Value::Int(75)));
        assert!(matches!(&graph.nodes[nodes_of_interest.unwrap()], Value::List(v) if v.is_empty()));
        let Value::Tuple(tuple) = &graph.nodes[change] else {
            panic!("not change tuple")
        };
        assert_eq!(tuple.len(), 2);
        assert!(matches!(graph.nodes[tuple[0]], Value::Int(0)));
        let Value::Dict(entries) = &graph.nodes[tuple[1]] else {
            panic!("not change dictionary")
        };
        let mut actual = BTreeMap::new();
        for (key, val) in entries {
            let Value::Tuple(pair) = &graph.nodes[*val] else {
                panic!("not before/after")
            };
            assert_eq!(pair.len(), 2);
            assert!(matches!(graph.nodes[pair[0]], Value::None));
            let Value::Int(value) = graph.nodes[pair[1]] else {
                panic!("not integer")
            };
            assert!(
                actual
                    .insert(resolve_bytes(&graph, *key, &[])?.to_vec(), value)
                    .is_none()
            );
        }
        let expected = [
            ("charid", 90_000_001),
            ("corpid", 1_000_001),
            ("shipid", 100_000_001),
            ("stationid", 60_000_001),
            ("stationid2", 60_000_001),
            ("worldspaceid", 60_000_001),
            ("solarsystemid2", 30_000_001),
            ("constellationid", 20_000_001),
            ("regionid", 10_000_001),
            ("genderID", 0),
            ("bloodlineID", 3),
            ("raceID", 1),
        ]
        .into_iter()
        .map(|(k, v)| (k.as_bytes().to_vec(), v))
        .collect();
        assert_eq!(actual, expected);
        Ok(())
    }

    #[test]
    fn relocation_notifies_only_actual_changed_docked_fields() -> Result<()> {
        let fixture = crate::character_service::tests::fixture()?;
        let old = fixture
            .storage
            .character_state_snapshot(fixture.account, fixture.character)?;
        let mut new = old.clone();
        new.station_id = new.station_id.map(|station| station + 1);
        new.ship_location_id = new.station_id.unwrap();
        new.solar_system_id += 1;
        new.context_revision += 1;
        new.data_revision += 1;
        let limits = Limits::default();
        let graph = docked_relocation_graph(
            75,
            CLIENT_ID_RADIX + 42,
            fixture.account,
            42,
            &old,
            &new,
            limits,
        )?;
        let graph = decode(&encode_legacy(&graph, limits)?, limits)?;
        let packet = Packet::view(&graph, graph.root, &[])?;
        let Body::SessionChange { change, .. } = packet.body else {
            panic!("expected session change")
        };
        let Value::Tuple(wrapper) = &graph.nodes[change] else {
            panic!("expected change tuple")
        };
        let Value::Dict(fields) = &graph.nodes[wrapper[1]] else {
            panic!("expected changes")
        };
        let mut values = BTreeMap::new();
        for (key, value) in fields {
            let Value::Tuple(pair) = &graph.nodes[*value] else {
                panic!("expected pair")
            };
            let (Value::Int(was), Value::Int(is)) = (&graph.nodes[pair[0]], &graph.nodes[pair[1]])
            else {
                panic!("expected identities")
            };
            values.insert(resolve_bytes(&graph, *key, &[])?.to_vec(), (*was, *is));
        }
        assert_eq!(values.len(), 4);
        for name in [b"stationid".as_slice(), b"stationid2", b"worldspaceid"] {
            assert_eq!(values[name], (old.station_id.unwrap() as i64, new.station_id.unwrap() as i64));
        }
        assert_eq!(
            values[b"solarsystemid2".as_slice()],
            (old.solar_system_id as i64, new.solar_system_id as i64)
        );
        assert!(!values.contains_key(b"regionid".as_slice()));
        fixture.storage.shutdown()?;
        Ok(())
    }

    #[test]
    fn invalid_fields_and_encoder_limits_fail_closed() {
        let mut f = fields();
        f.gender_id = 2;
        assert!(build(f, &[], Limits::default()).is_err());
        let mut f = fields();
        f.station_id = Some(0);
        assert!(build(f, &[], Limits::default()).is_err());
        let mut f = fields();
        f.proxy_node_id = 43;
        assert!(build(f, &[], Limits::default()).is_err());
        let limits = Limits {
            bytes: 4,
            ..Limits::default()
        };
        assert!(
            build(fields(), &[], limits)
                .and_then(|g| Ok(encode_legacy(&g, limits)?))
                .is_err()
        );
    }
}

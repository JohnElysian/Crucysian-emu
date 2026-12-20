use super::*;
use crate::missions::catalog::{Encounter, Enemy, Pocket, Prop, landing};
use crate::space::keeper::Arrival;
use crucysian_storage::missions::{Agent, Mission, Terms};

fn formation(system: u64) -> (Mission, Arc<Encounter>) {
    let terms = Terms {
        delivery: None,
        mission: 1,
        dungeon: 3,
        targets: 3,
        revision: 1,
        reward: 1,
        bonus: 0,
        points: 1,
        bonus_minutes: 10,
    };
    let agent = Agent {
        distribution: false,
        id: 3012040,
        station: 60003895,
        corporation: 1000035,
        faction: Some(500001),
        system: system as u32,
        level: 1,
    };
    let enemy = |index, wave| Enemy {
        index,
        wave,
        at: [14_000., 0., 0.],
        seed: index.into(),
        acquire: Some(40000.),
        orbit: Some(2500.),
    };
    let gate = Prop {
        ty: 17831,
        installation: None,
        group: 366,
        radius: 12706.,
        at: [0., -1500., 0.],
        rotation: None,
        massive: false,
        exit: true,
        triggered: false,
    };
    let mission = Mission {
        cargo: Default::default(),
        id: 77,
        pilot: 11,
        agent,
        terms,
        expires: i64::MAX,
        bonus_until: 0,
        accepted: true,
        cleared: 0,
        destroyed: Default::default(),
    };
    let plan = Encounter {
        terms,
        name: 1,
        faction: Some(500001),
        pirates: "Guristas",
        pirate_faction: 500010,
        pockets: vec![
            Pocket {
                props: vec![gate],
                enemies: vec![enemy(0, 0), enemy(1, 1)],
            },
            Pocket {
                props: vec![],
                enemies: vec![enemy(2, 0)],
            },
        ],
    };
    (mission, Arc::new(plan))
}

fn park_navy(t: &mut SystemTask) {
    let mut catalog = NpcCatalog::default();
    let mut ship = fixture_entity(24225, false);
    let ty = Arc::get_mut(&mut ship).unwrap();
    ty.owner = Some(1_000_128);
    ty.pirate = true;
    ty.faction = Some("Guristas");
    catalog.belt_rats.insert("Guristas", vec![ship]);
    t.npc_catalog = Arc::new(catalog);
}

#[test]
fn mission_gate_waits_for_ack_waves_and_owner_then_uses_normal_warp() -> Result<()> {
    let (mut t, sent, jobs) = system_with_jobs();
    let (m, plan) = formation(t.statics.system_id());
    park_navy(&mut t);
    let destination = landing(m, 0);
    let home = near_gate(&t, BESIDE_GATE);
    pilot(&mut t, 1001, 11, home);
    pilot(&mut t, 1002, 12, destination);
    assert!(
        t.visit_encounter(1002, m, Arc::clone(&plan), Arrival::Warp(0.))
            .is_err()
    );
    t.visit_encounter(1001, m, Arc::clone(&plan), Arrival::Warp(0.))
        .unwrap();
    let gate = *t.encounters.scenery.keys().next().unwrap();
    // Check the orientation delivered to the real gate model after wire
    // round-trip. Include the 1,500 m vertical offset from the landing point.
    let g = wire::add_balls_chunk(t.park.tick(), &[t.view(gate).unwrap()], t.limits)?;
    let encoded = crucysian_protocol::encode_legacy(&g, t.limits)?;
    let g = crucysian_protocol::decode(&encoded, t.limits)?;
    let Value::Tuple(chunk) = &g.nodes[g.root] else {
        panic!("chunk")
    };
    let Value::List(items) = &g.nodes[chunk[1]] else {
        panic!("slim list")
    };
    let Value::Instance { state, .. } = &g.nodes[items[0]] else {
        panic!("gate")
    };
    let Value::Dict(fields) = &g.nodes[*state] else {
        panic!("gate fields")
    };
    let (_, dir) = fields
        .iter()
        .find(|(k, _)| matches!(&g.nodes[*k], Value::Bytes(b) if b == b"dunDirection"))
        .unwrap();
    let Value::Tuple(components) = &g.nodes[*dir] else {
        panic!("gate direction")
    };
    assert_eq!(components.len(), 3);
    let to = landing(m, 1);
    let from = t.park.ball(gate).unwrap().position;
    let length = (0..3)
        .map(|i| (to[i] - from[i]).powi(2))
        .sum::<f64>()
        .sqrt();
    for (axis, &node) in components.iter().enumerate() {
        let Value::Float(component) = g.nodes[node] else {
            panic!("direction component")
        };
        // Reproduce the third basis vector of the native rotation matrix.
        // The visible launch axis must reach the destination, not its mirror.
        let forward = -component;
        assert!((from[axis] + forward * length - to[axis]).abs() < 1e-3);
    }
    assert!(t.use_acceleration_gate(1002, gate).is_err());
    assert!(t.use_acceleration_gate(1001, gate).is_err());
    for _ in 0..120 {
        t.tick();
        if !t.park.in_warp(1001)
            && t.sees(1001, gate)
            && surface_distance(t.park.ball(1001).unwrap(), destination, 0.) < 1000.
        {
            break;
        }
    }
    assert!(t.sees(1001, gate));
    assert!(t.use_acceleration_gate(1001, gate).is_err());
    let first = *t.entities.by_ball.keys().next().unwrap();
    assert!(t.sees(1001, first));
    assert_eq!(t.entities.by_ball.len(), 1);
    t.apply_combat_damage(first, [1e9; 4], shot(1001))?;
    assert!(t.use_acceleration_gate(1001, gate).is_err());
    t.event_progress(11);
    assert_eq!(t.entities.by_ball.len(), 0);
    after(&mut t, Duration::from_secs(7));
    t.encounter_tick();
    assert_eq!(t.entities.by_ball.len(), 1);
    let second = *t.entities.by_ball.keys().next().unwrap();
    t.apply_combat_damage(second, [1e9; 4], shot(1001))?;
    assert!(t.use_acceleration_gate(1001, gate).is_err());
    t.event_progress(11);
    assert!(t.use_acceleration_gate(1002, gate).is_err());
    let gate_fx = |(name, ids): &(String, Vec<i64>)| name == "OnSpecialFX" && ids == &[gate, 1001];
    assert!(!sent.take(11).iter().any(gate_fx));
    t.use_acceleration_gate(1001, gate).unwrap();
    assert!(sent.take(11).iter().any(gate_fx));
    let last = *t.entities.by_ball.keys().next().unwrap();
    assert!(!t.sees(1001, last));
    for _ in 0..120 {
        t.tick();
        if t.sees(1001, last) && !t.park.in_warp(1001) {
            break;
        }
    }
    assert!(t.sees(1001, last));
    t.apply_combat_damage(last, [1e9; 4], shot(1001))?;
    t.event_progress(11);
    assert_eq!(jobs.3.lock().unwrap().len(), 3);
    assert!(names(&sent.take(11)).contains(&"OnAgentMissionChange"));
    t.leave(1001, None);
    assert!(t.encounters.scenery.is_empty());
    assert!(t.entities.by_ball.is_empty());
    assert_eq!(t.encounters.reserved, 0);
    Ok(())
}

#[test]
fn mission_reconnect_restores_only_the_unlocked_saved_pocket_without_moving() {
    let (mut t, _) = system();
    let (mut m, plan) = formation(t.statics.system_id());
    park_navy(&mut t);
    let mut saved = landing(m, 1);
    saved[0] += 18_000.;
    pilot(&mut t, 1001, 11, saved);
    assert!(
        t.visit_encounter(1001, m, Arc::clone(&plan), Arrival::Reconnect)
            .is_err()
    );
    m.cleared = 3;
    t.visit_encounter(1001, m, Arc::clone(&plan), Arrival::Reconnect)
        .unwrap();
    assert_eq!(t.entities.by_ball.len(), 1);
    assert!(t.encounters.scenery.is_empty());
    assert_eq!(t.park.ball(1001).unwrap().position, saved);
    assert!(!t.park.in_warp(1001));
    t.visit_encounter(1001, m, plan, Arrival::Reconnect)
        .unwrap();
    assert_eq!(t.entities.by_ball.len(), 1);
}

#[test]
fn short_outpost_guard_radius_does_not_silence_a_mission_ship() {
    let (mut t, _) = system();
    let (m, mut plan) = formation(t.statics.system_id());
    // The first Angel Extravaganza outpost is about 22 km from the beacon.
    // The guard radius is 10 km. The fitted test ship can attack at 50 km.
    let enemy = &mut Arc::get_mut(&mut plan).unwrap().pockets[0].enemies[0];
    enemy.acquire = Some(10_000.);
    enemy.at = [-7_931., 19_914., -8_741.];
    park_navy(&mut t);
    pilot(&mut t, 1001, 11, landing(m, 0));
    t.visit_encounter(1001, m, plan, Arrival::Reconnect)
        .unwrap();
    t.flush();
    let defender = *t.entities.by_ball.keys().next().unwrap();
    for _ in 0..35 {
        t.park.evolve();
        t.route_bubbles(Vec::new());
        after(&mut t, Duration::from_secs(1));
        if !t.combat.seats[&defender].cycles.is_empty() {
            break;
        }
    }
    assert!(t.combat.seats[&defender].locks.contains_key(&1001));
    assert!(!t.combat.seats[&defender].cycles.is_empty());
}

#[test]
fn system_nuke_clears_distant_mission_waves_and_advances_without_bounties() {
    let (mut t, _, jobs) = system_with_jobs();
    let (m, plan) = formation(t.statics.system_id());
    park_navy(&mut t);
    pilot(&mut t, 1001, 11, landing(m, 0));
    let elsewhere = near_gate(&t, BESIDE_GATE);
    pilot(&mut t, 1002, 12, elsewhere);
    t.visit_encounter(1001, m, plan, Arrival::Reconnect)
        .unwrap();
    let gate = *t.encounters.scenery.keys().next().unwrap();
    assert!(!t.sees(1002, gate));
    t.npc_command(1001, NpcOperation::Clear).unwrap();
    assert_eq!(t.entities.by_ball.len(), 1);
    for wave in 0..2 {
        assert_eq!(t.entities.by_ball.len(), 1);
        let result = t.npc_command(1002, NpcOperation::Nuke).unwrap();
        assert!(result.starts_with("Destroyed 1 "));
        assert!(t.park.ball(1001).is_some() && t.park.ball(1002).is_some());
        assert!(t.park.ball(gate).is_some());
        assert!(t.entities.by_ball.is_empty());
        assert!(t.use_acceleration_gate(1001, gate).is_err());
        t.event_progress(11);
        after(&mut t, Duration::from_secs(7));
        t.encounter_tick();
        assert_eq!(t.transient_wrecks.len(), wave + 1);
        let corporation = t.ships[&1002].slim.corporation_id;
        for (&id, wreck) in &t.debris {
            assert_eq!(wreck.slim.owner_id, 12);
            assert_eq!(wreck.slim.corporation_id, Some(corporation));
            assert!(wreck.container.is_none() && t.loot_right(12, corporation, id as u64));
            assert!(!t.loot_right(11, 98_000_003, id as u64));
        }
    }
    assert!(t.entities.by_ball.is_empty());
    assert!(jobs.3.lock().unwrap().is_empty());
    t.use_acceleration_gate(1001, gate).unwrap();
    assert_eq!(t.entities.by_ball.len(), 1);
    // Later spawns are outside the earlier command's destruction snapshot.
    assert!(
        t.npc_command(1002, NpcOperation::Nuke)
            .unwrap()
            .starts_with("Destroyed 1 ")
    );
    assert!(
        t.npc_command(1002, NpcOperation::Nuke)
            .unwrap()
            .starts_with("Destroyed 0 ")
    );
}

#[test]
fn previously_cleared_mission_slots_are_never_respawned() {
    let (mut t, _) = system();
    let (mut m, plan) = formation(t.statics.system_id());
    park_navy(&mut t);
    m.cleared = 3;
    pilot(&mut t, 1001, 11, landing(m, 0));
    t.visit_encounter(1001, m, Arc::clone(&plan), Arrival::Approach)
        .unwrap();
    let gate = *t.encounters.scenery.keys().next().unwrap();
    assert!(t.entities.by_ball.is_empty());
    t.use_acceleration_gate(1001, gate).unwrap();
    assert_eq!(t.entities.by_ball.len(), 1);
    t.close_encounter(m.id);
    assert_eq!(t.encounters.reserved, 0);
    assert!(t.entities.by_ball.is_empty());
    assert!(t.park.ball(gate).is_none());
}

/// Real dogma, real encounter placements and the ordinary system combat loop.
pub(in crate::space) fn verify_installations(
    catalog: Arc<NpcCatalog>,
    missions: &crate::missions::catalog::Catalog,
) -> Result<()> {
    use crate::missions::catalog::DEFENCE_GROUP;
    let mut defences = std::collections::BTreeMap::new();
    let mut count = 0;
    let mut guns = 0;
    for plan in missions.encounter_plans() {
        let mut slots = std::collections::BTreeSet::new();
        for prop in plan.pockets.iter().flat_map(|p| &p.props) {
            let Some(slot) = prop.installation else {
                continue;
            };
            assert!(slots.insert(slot));
            let ty = catalog
                .get(prop.ty)
                .unwrap_or_else(|| panic!("missing installation {}", prop.ty));
            assert!(ty.stationary && ty.profile.hull.hull_hp > 0.);
            if prop.group == DEFENCE_GROUP {
                defences.insert(prop.ty, (*prop, plan.pirate_faction));
                guns += 1;
            } else {
                assert!(ty.profile.modules.is_empty());
            }
            count += 1;
        }
    }
    assert_eq!((count, guns, defences.len()), (2783, 452, 41));
    for (ty, (mut prop, faction)) in defences {
        let (mut t, _, jobs) = system_with_jobs();
        t.npc_catalog = Arc::clone(&catalog);
        let (mut m, mut plan) = formation(t.statics.system_id());
        m.cleared = 3;
        // Rocket point defence reaches 10,125 m. Test all profiles at
        // 8 km and separately exercise acquisition beyond rocket range.
        prop.at = [8_000., 0., 0.];
        let p = Arc::get_mut(&mut plan).unwrap();
        p.pirate_faction = faction;
        p.pockets[0].props.push(prop);
        let center = landing(m, 0);
        pilot(&mut t, 1001, 11, center);
        t.visit_encounter(1001, m, Arc::clone(&plan), Arrival::Reconnect)
            .unwrap();
        t.flush();
        let tower = *t.entities.by_ball.keys().next().unwrap();
        let start = t.park.ball(tower).unwrap().position;
        let template = catalog.get(ty).unwrap();
        let required = template
            .profile
            .modules
            .keys()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        assert!(!required.is_empty(), "missing weapon on {}", template.name);
        let mut active = std::collections::BTreeSet::new();
        let mut missile = false;
        for _ in 0..35 {
            t.park.evolve();
            t.route_bubbles(Vec::new());
            after(&mut t, Duration::from_secs(1));
            let seat = &t.combat.seats[&tower];
            for item in seat.cycles.keys() {
                let effect = seat.profile.modules[item].effect.as_ref().unwrap();
                active.insert(u64::from(effect.effect));
            }
            let b = t.park.bubble_of(tower).unwrap();
            missile |= t
                .park
                .bubble_members(b)
                .any(|id| t.missile_slim(id).is_some());
            if active == required {
                break;
            }
        }
        assert!(
            t.combat.seats[&tower].locks.contains_key(&1001),
            "{} failed to lock",
            template.name
        );
        assert_eq!(active, required, "{} failed to engage", template.name);
        assert_eq!(
            missile,
            required.contains(&569),
            "{} launcher",
            template.name
        );
        assert_eq!(start, t.park.ball(tower).unwrap().position);
        assert_eq!(
            t.entities.by_ball[&tower].slim.owner_id,
            catalog.faction_owners[&u64::from(faction)]
        );
        if ty == 16746 {
            t.apply_combat_damage(tower, [1e10; 4], shot(1001))?;
            t.event_progress(11);
            assert!(t.park.ball(tower).is_none());
            let bounties = jobs.3.lock().unwrap();
            assert_eq!(bounties.len(), 1);
            assert_eq!(
                (bounties[0].character_id, bounties[0].amount_minor),
                (11, 7_000_000)
            );
        }
        t.close_encounter(m.id);
        assert!(t.entities.by_ball.is_empty() && t.encounters.scenery.is_empty());
        assert_eq!(t.encounters.reserved, 0);
    }
    {
        let (mut t, _) = system();
        t.npc_catalog = Arc::clone(&catalog);
        let (mut m, mut plan) = formation(t.statics.system_id());
        m.cleared = 3;
        let p = Arc::get_mut(&mut plan).unwrap();
        let rocket = catalog.get(17568).unwrap();
        p.pockets[0].props.push(Prop {
            ty: rocket.id,
            installation: Some(0),
            group: rocket.group,
            radius: rocket.radius,
            at: [25_000., 0., 0.],
            rotation: None,
            massive: true,
            exit: false,
            triggered: false,
        });
        pilot(&mut t, 1001, 11, landing(m, 0));
        t.visit_encounter(1001, m, plan, Arrival::Reconnect)
            .unwrap();
        let gun = *t.entities.by_ball.keys().next().unwrap();
        for _ in 0..25 {
            t.park.evolve();
            t.route_bubbles(Vec::new());
            after(&mut t, Duration::from_secs(1));
            assert!(t.combat.seats[&gun].cycles.is_empty());
        }
        assert!(t.combat.seats[&gun].locks.contains_key(&1001));
    }
    // The exact Vengeance final pocket that exposed this regression.
    let plan = missions
        .encounter_plans()
        .find(|p| p.terms.mission == 1211)
        .unwrap();
    let (mut t, _, jobs) = system_with_jobs();
    t.npc_catalog = catalog;
    let (mut m, _) = formation(t.statics.system_id());
    m.agent.level = 4;
    m.terms = plan.terms;
    m.cleared = (1 << m.terms.targets) - 1;
    pilot(&mut t, 1001, 11, landing(m, 3));
    let at = near_gate(&t, BESIDE_GATE);
    pilot(&mut t, 1002, 12, at);
    t.visit_encounter(1001, m, Arc::clone(plan), Arrival::Reconnect)
        .unwrap();
    assert_eq!(t.entities.by_ball.len(), 7);
    assert_eq!(
        t.entities
            .by_ball
            .values()
            .filter(|e| e.slim.type_id == 16746)
            .count(),
        5
    );
    let mut rubble = crucysian_storage::missions::Installations::default();
    for (&id, e) in &t.entities.by_ball {
        let entities::Kind::Installation { slot, .. } = e.kind else {
            panic!("unexpected ship")
        };
        rubble.insert(slot);
        assert!(t.view(id).unwrap().damage.is_some());
    }
    assert!(
        t.npc_command(1002, NpcOperation::Nuke)
            .unwrap()
            .starts_with("Destroyed 7 ")
    );
    t.event_progress(11);
    assert!(t.entities.by_ball.is_empty());
    assert!(jobs.3.lock().unwrap().is_empty());
    assert_eq!(t.encounters.scenery.len(), 7); // Beacon, five rocks and a cloud.
    assert_eq!(
        t.debris.values().filter(|d| d.slim.owner_id == 12).count(),
        7
    );
    t.close_encounter(m.id);
    m.destroyed = rubble;
    t.visit_encounter(1001, m, Arc::clone(plan), Arrival::Reconnect)
        .unwrap();
    assert!(t.entities.by_ball.is_empty());
    eprintln!(
        "Verified {count} mission installations including {guns} defences, 41 firing profiles and Vengeance"
    );
    Ok(())
}

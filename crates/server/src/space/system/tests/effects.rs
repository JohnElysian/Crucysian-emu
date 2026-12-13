//! Modules that act on what is around a ship rather than on a target's values: cloaks,
//! smartbombs, bursts, warp disruption fields, scanners, tractor beams, salvagers.
use super::*;
use crate::dogma_service::activation::{ActivationPolicy, EffectProgram, Event};

const FIRST: u64 = 9001;
const SECOND: u64 = 9002;

/// A system without law, and two pilots on one grid far from its gate.
fn pair(apart: f64) -> (SystemTask, Arc<Recorder>, Arc<Jobs>) {
    let (mut task, sent, jobs) = system_with_jobs();
    Arc::get_mut(&mut task.statics).unwrap().rows.security = 0.0;
    fitted_pilot(&mut task, 200.0, 400.0, 0.0);
    let here = near_gate(&task, [40_000.0, 0.0, 0.0]);
    task.park.set_position(1001, here).unwrap();
    let there = [here[0] + apart, here[1], here[2]];
    pilot(&mut task, 1002, 2, there);
    task.tick();
    task.tick();
    sent.clear();
    (task, sent, jobs)
}
/// What a module runs: an effect with these events, untargeted or (`category` 2)
/// targeted.
fn program(effect: u32, category: i16, at_start: Vec<Event>, at_end: Vec<Event>) -> EffectProgram {
    let policy = ActivationPolicy { category, duration: Some(73), discharge: Some(6), ..ActivationPolicy::default() };
    EffectProgram { effect, name: b"effect".as_slice().into(), policy, modifiers: Arc::new([]), at_start, at_end }
}
fn fit(task: &mut SystemTask, module: u64, program: EffectProgram, range: f64, values: Vec<(u32, f64)>) {
    let seat = task.combat.seats.get_mut(&1001).unwrap();
    let mut profile = (*seat.profile).clone();
    let effect = profile.modules.get_mut(&module).unwrap().effect.as_mut().unwrap();
    (effect.effect, effect.name, effect.range, effect.values) = (program.effect, program.name.clone(), range, values);
    effect.capacitor_need = 0.0;
    if program.endless() { effect.duration_ms = 0.0; }
    effect.program = Some(Arc::new(program));
    seat.profile = Arc::new(profile);
}
fn start(task: &mut SystemTask, module: u64, target: Option<i64>) -> Result<(), ActivationRefusal> {
    let (reply, mut done) = oneshot::channel();
    task.handle(Command::Activate { ship_id: 1001, module, effect: b"effect".to_vec(), target, repeat: 1000, reply });
    done.try_recv().unwrap()
}
fn stop(task: &mut SystemTask, module: u64) {
    let (reply, mut done) = oneshot::channel();
    task.handle(Command::Deactivate { ship_id: 1001, module, effect: b"effect".to_vec(), reply });
    done.try_recv().unwrap().unwrap();
}
fn locked(task: &mut SystemTask, from: u64, to: i64) {
    let Ok(LockStart::Held { wait, mut done }) = lock(task, from, to) else { panic!("lock not held") };
    after(task, wait);
    assert!(done.try_recv().unwrap().is_ok());
}
fn cycle(task: &mut SystemTask) { after(task, Duration::from_millis(3_000)); }
fn warp(task: &mut SystemTask, ship: u64, to: Vector) -> Result<(), MoveRefusal> {
    let (reply, mut done) = oneshot::channel();
    task.handle(Command::Move { ship_id: ship, order: Order::WarpTo { to: Place::Spot(to), range: 0.0 }, reply });
    done.try_recv().unwrap()
}
fn shield(task: &SystemTask, ship: i64) -> f64 { task.combat.seats[&ship].shield(task.now) }

#[test]
fn a_cloaked_ship_is_gone_from_every_other_view_until_something_comes_close() {
    let (mut task, sent, _) = pair(10_000.0);
    fit(&mut task, FIRST, program(607, 1, vec![Event::Cloak], vec![]), 0.0, vec![]);
    let seat = task.combat.seats.get_mut(&1001).unwrap();
    Arc::make_mut(&mut seat.profile).modules.get_mut(&FIRST).unwrap().effect.as_mut().unwrap().targeting_delay_ms = 5_000.0;

    // Not while a target is locked, or another ship has locked this one.
    locked(&mut task, 1001, 1002);
    assert_eq!(start(&mut task, FIRST, None), Err(ActivationRefusal::Refused("CantCloakTargeting")));
    task.clear_locks(1001);
    locked(&mut task, 1002, 1001);
    assert_eq!(start(&mut task, FIRST, None), Err(ActivationRefusal::Refused("CantCloakTargeted")));
    task.clear_locks(1002);

    sent.clear();
    assert_eq!(start(&mut task, FIRST, None), Ok(()));
    assert!(names(&sent.take(1)).contains(&"CloakBall"));
    assert_eq!(sent.take(2), vec![("OnSpecialFX".to_string(), vec![1001])], "it is seen to fade");
    assert!(!task.sees(1002, 1001) && matches!(lock(&mut task, 1002, 1001), Err(TargetRefusal::CantValidate)));
    task.tick();
    assert_eq!(removed(&sent.take(2)), [1001]);
    task.handle(Command::Resync { character_id: 2 });
    let state = sent.take(2);
    assert!(state[0].0 == "SetState" && !state[0].1.contains(&1001));
    task.handle(Command::Resync { character_id: 1 });
    assert!(sent.take(1)[0].1.contains(&1001), "its own pilot still has it");

    // Little works behind a cloak.
    assert_eq!(activate(&mut task, 1001, SECOND, b"shieldBoosting", 0), Err(ActivationRefusal::Refused("DeniedActivateCloaked")));
    assert!(matches!(lock(&mut task, 1001, 1002), Err(TargetRefusal::Refused("CantTargetWhileCloaked"))));
    assert!(matches!(warp(&mut task, 1001, [1.0e11, 0.0, 0.0]), Err(MoveRefusal::Cloaked)));
    assert_eq!(task.jettison_site(1001), JettisonSite::Cloaked);

    // A third ship comes within two kilometres.
    let at = task.park.ball(1001).unwrap().position;
    pilot(&mut task, 1003, 3, [at[0] - 1_000.0, at[1], at[2]]);
    sent.clear();
    task.tick();
    assert!(!task.hidden(1001) && task.combat.seats[&1001].cycles.is_empty());
    let own = sent.take(1);
    assert!(names(&own).contains(&"UncloakBall") && !names(&own).contains(&"AddBalls"), "{own:?}");
    let seen = sent.take(2);
    assert!(seen.contains(&("AddBalls".to_string(), vec![1001])) && names(&seen).contains(&"OnSpecialFX"), "{seen:?}");
    assert!(matches!(lock(&mut task, 1001, 1002), Err(TargetRefusal::Refused("DeniedTargetAfterCloak"))));
    assert!(matches!(start(&mut task, FIRST, None), Err(ActivationRefusal::CloakProximity { .. })));
    after(&mut task, Duration::from_secs(5));
    locked(&mut task, 1001, 1002);
}

#[test]
fn a_cloaked_ship_that_leaves_is_seen_by_no_one_to_go() {
    let (mut task, sent, _) = pair(10_000.0);
    fit(&mut task, FIRST, program(607, 1, vec![Event::Cloak], vec![]), 0.0, vec![]);
    assert_eq!(start(&mut task, FIRST, None), Ok(()));
    task.tick();
    sent.clear();
    task.leave(1001, None);
    task.tick();
    assert!(sent.take(2).is_empty() && !task.hidden(1001));
    // The ship itself is welcome back, in sight.
    let at = near_gate(&task, [40_000.0, 0.0, 0.0]);
    pilot(&mut task, 1001, 1, at);
    assert_eq!(sent.take(2), vec![("AddBalls".to_string(), vec![1001])]);
}

#[test]
fn a_smartbomb_hits_every_ship_and_missile_in_its_range_but_not_by_a_station() {
    use crate::space::wire::MissileSlim;
    let (mut task, sent, _) = pair(3_000.0);
    let at = task.park.ball(1001).unwrap().position;
    pilot(&mut task, 1003, 3, [at[0], at[1] + 8_000.0, at[2]]);
    task.tick();
    let blast = vec![(114, 0.0), (116, 0.0), (117, 0.0), (118, 80.0)];
    fit(&mut task, FIRST, program(38, 1, vec![Event::Pulse], vec![]), 5_000.0, blast);
    // A missile with little left in it passes by.
    let ball = crucysian_domain::ids::next_transient_id().unwrap();
    task.park.add(Ball::rigid(ball, 10.0, [at[0], at[1] - 1_000.0, at[2]], 0)).unwrap();
    let numbers = crucysian_simulation::combat::MissileNumbers {
        explosion_radius: 1.0, explosion_velocity: 1.0, reduction_factor: 1.0, reduction_sensitivity: 1.0, target_signature_radius: 0.0, target_speed: 0.0,
    };
    task.missiles.insert(ball, missiles::Flight {
        slim: MissileSlim { item_id: ball as u64, type_id: 203, owner_id: 2, source_ship: 1002, source_module: 1 },
        character: Some(2), attacker: 1002, launched: task.park.tick(), flight_ms: 60_000.0, damage: [0.0; 4], explosion: numbers, hp: 70.0, landed: None,
    });
    sent.clear();
    let before = [shield(&task, 1002), shield(&task, 1003)];
    assert_eq!(start(&mut task, FIRST, None), Ok(()));
    assert!(shield(&task, 1002) < before[0] && shield(&task, 1003) == before[1]);
    assert!(task.missiles.is_empty());
    assert!(names(&sent.take(1)).contains(&"OnDamageMessage") && names(&sent.take(2)).contains(&"OnDamageMessage"));
    // Each cycle goes off again.
    let hurt = shield(&task, 1002);
    cycle(&mut task);
    assert!(shield(&task, 1002) < hurt + 1.0);
    stop(&mut task, FIRST);
    cycle(&mut task);

    let beside = near_gate(&task, BESIDE_GATE);
    task.park.set_position(1001, beside).unwrap();
    assert!(matches!(start(&mut task, FIRST, None), Err(ActivationRefusal::Interference { .. })));
}

#[test]
fn a_smartbomb_that_finds_a_cloaked_ship_shows_it_and_stops() {
    let (mut task, _, _) = pair(3_000.0);
    fit(&mut task, FIRST, program(38, 1, vec![Event::Pulse], vec![]), 5_000.0, vec![(114, 10.0), (116, 0.0), (117, 0.0), (118, 0.0)]);
    task.cloak(1002);
    assert!(task.hidden(1002));
    assert_eq!(start(&mut task, FIRST, None), Ok(()));
    assert!(!task.hidden(1002) && task.combat.seats[&1001].cycles.is_empty());
}

#[test]
fn an_ecm_burst_breaks_the_locks_around_it() {
    let (mut task, sent, _) = pair(3_000.0);
    locked(&mut task, 1002, 1001);
    let mut burst = program(53, 1, vec![Event::AreaJam], vec![]);
    (burst.policy.range_chance, burst.policy.electronic_chance) = (true, true);
    // As strong as the target's sensors: it always lands.
    let strength: Vec<_> = crate::space::combat::profile::ELECTRONIC_ATTRIBUTES.iter().map(|(attack, _)| (*attack, 1.0e6)).collect();
    fit(&mut task, FIRST, burst, 0.0, [strength, vec![(142, 5_000.0), (158, 1_000.0)]].concat());
    sent.clear();
    assert_eq!(start(&mut task, FIRST, None), Ok(()));
    assert!(task.combat.seats[&1002].locks.is_empty());
    assert!(names(&sent.take(2)).contains(&"OnTarget"));
}

#[test]
fn a_warp_disruption_field_holds_the_ships_in_it_and_stops_warps_at_its_edge() {
    let (mut task, _, _) = pair(5_000.0);
    fit(&mut task, FIRST, program(3380, 1, vec![Event::WarpField], vec![]), 0.0, vec![(103, 20_000.0)]);
    let home = task.park.ball(1002).unwrap().position;
    let away = [home[0], home[1] + 5.0e9, home[2]];
    // Aligning already, it is stopped; and it cannot begin.
    assert!(warp(&mut task, 1002, away).is_ok());
    assert_eq!(start(&mut task, FIRST, None), Ok(()));
    assert!(matches!(task.park.ball(1002).unwrap().mode, crucysian_simulation::destiny::Mode::Stop));
    assert!(matches!(warp(&mut task, 1002, away), Err(MoveRefusal::Disrupted { pilot: Some(1), .. })));
    assert!(matches!(warp(&mut task, 1001, away), Err(MoveRefusal::Disrupted { .. })), "its own ship too");
    // A ship warping in lands at its edge.
    task.park.set_position(1002, away).unwrap();
    let field = task.park.ball(1001).unwrap().position;
    assert!(warp(&mut task, 1002, field).is_ok());
    let crucysian_simulation::destiny::Mode::Warp { .. } = task.park.ball(1002).unwrap().mode else { panic!("it warps") };
    let landing = task.park.ball(1002).unwrap().goal;
    let distance = landing.iter().zip(field).map(|(a, b)| (a - b).powi(2)).sum::<f64>().sqrt();
    assert!((distance - 20_000.0).abs() < 1.0, "{distance}");
    stop(&mut task, FIRST);
    cycle(&mut task);
    assert!(task.fields.is_empty() && warp(&mut task, 1001, away).is_ok());
}

#[test]
fn long_warps_intersect_the_near_edge_even_off_centre() {
    let (mut task, _, _) = pair(5_000.0);
    let point = [6.45e12, 9.58e12, 1.35e12];
    task.park
        .set_position(1002, [3.91e11, 4.12e10, point[2]])
        .unwrap();
    task.fields.insert(1001, 20_000.0);
    for offset in [0.0, 12_000.0, 19_999.0, 20_000.0, 20_001.0] {
        let centre = [point[0], point[1], point[2] + offset];
        task.park.set_position(1001, centre).unwrap();
        let landing = task.warp_landing(1002, point, 0.0);
        if offset >= 20_000.0 {
            assert!(landing.is_none(), "tangent or clear at {offset}");
            continue;
        }
        let at = landing.unwrap();
        let distance = at
            .iter()
            .zip(centre)
            .map(|(a, b)| (a - b).powi(2))
            .sum::<f64>()
            .sqrt();
        assert!((distance - 20_000.0).abs() < 0.01, "{offset}: {distance}");
        assert!(at[0] < point[0] && at[1] < point[1]);
    }
}

#[test]
fn a_nosferatu_drains_only_the_fuller_capacitor() {
    let (mut task, _, _) = pair(3_000.0);
    fit(&mut task, FIRST, program(3250, 2, vec![Event::Leech { by: 90 }], vec![]), 20_000.0, vec![(90, 10.0)]);
    locked(&mut task, 1001, 1002);
    let level = |task: &SystemTask, ship: i64| task.combat.seats[&ship].capacitor(task.now);
    let (own, other) = (level(&task, 1001), level(&task, 1002));
    assert!(own < other);
    assert_eq!(start(&mut task, FIRST, Some(1002)), Ok(()));
    assert!((level(&task, 1001) - own - 10.0).abs() < 1.0e-6 && (other - level(&task, 1002) - 10.0).abs() < 1.0e-6);
    let now = task.now;
    let seat = task.combat.seats.get_mut(&1002).unwrap();
    seat.adjust(1002, crate::dogma_service::CHARGE_ATTRIBUTE, -1.0e6, now).unwrap();
    let before = level(&task, 1001);
    cycle(&mut task);
    assert!(level(&task, 1001) >= before && level(&task, 1001) < before + 9.0, "only its own recharge");
}

#[test]
fn scanners_tell_their_pilot_alone() {
    let (mut task, sent, _) = pair(3_000.0);
    locked(&mut task, 1001, 1002);
    for (scan, category, event) in [(Event::ScanShip, 2, "OnShipScanCompleted"), (Event::ScanRocks, 1, "OnSurveyScanComplete")] {
        fit(&mut task, FIRST, program(46, category, vec![], vec![scan]), 20_000.0, vec![(197, 20_000.0)]);
        sent.clear();
        assert_eq!(start(&mut task, FIRST, (category == 2).then_some(1002)), Ok(()));
        assert!(!names(&sent.take(1)).contains(&event));
        cycle(&mut task);
        assert!(names(&sent.take(1)).contains(&event) && !names(&sent.take(2)).contains(&event));
        task.stop_all_cycles(1001, true);
    }
}

#[test]
fn a_tractor_beam_brings_a_container_in_and_leaves_it_there() {
    let (mut task, sent, _) = pair(3_000.0);
    let here = task.park.ball(1001).unwrap().position;
    for (item, owner) in [(2001, 1), (2002, 11)] {
        let (ball, mut debris) = can(item, [here[0], here[1] + 10_000.0 + item as f64, here[2]]);
        let state = debris.container.as_mut().unwrap();
        (state.owner, state.corporation) = (owner, 0);
        task.insert_debris((ball, debris)).unwrap();
    }
    task.tick();
    fit(&mut task, FIRST, program(2255, 2, vec![Event::Tractor], vec![]), 20_000.0, vec![(1045, 500.0)]);
    fit(&mut task, SECOND, program(2255, 2, vec![Event::Tractor], vec![]), 20_000.0, vec![(1045, 500.0)]);
    for target in [1002, 2001, 2002] { locked(&mut task, 1001, target); }
    assert!(matches!(start(&mut task, FIRST, Some(1002)), Err(ActivationRefusal::CannotActivateOn { .. })));
    assert!(matches!(start(&mut task, FIRST, Some(2002)), Err(ActivationRefusal::CannotTow { key: "InvalidTargetCanOwner", .. })));
    sent.clear();
    assert_eq!(start(&mut task, FIRST, Some(2001)), Ok(()));
    let shown = sent.take(2);
    assert!(["SetBallFree", "SetMaxSpeed", "FollowBall"].iter().all(|call| names(&shown).contains(call)), "{shown:?}");
    assert!(matches!(start(&mut task, SECOND, Some(2001)), Err(ActivationRefusal::CannotTow { key: "InvalidTargetCanAlreadyTractored", .. })));
    let start_at = task.park.ball(2001).unwrap().position;
    for _ in 0..8 { task.park.evolve(); }
    let towed = task.park.ball(2001).unwrap().position;
    assert!(towed[1] < start_at[1] - 1_000.0, "{start_at:?} {towed:?}");
    stop(&mut task, FIRST);
    sent.clear();
    cycle(&mut task);
    assert!(names(&sent.take(2)).contains(&"SetBallRigid"));
    let left = task.park.ball(2001).unwrap().position;
    for _ in 0..3 { task.park.evolve(); }
    assert_eq!(task.park.ball(2001).unwrap().position, left);
}

#[test]
fn a_salvaged_wreck_goes_and_what_it_held_stays_in_a_container() {
    use crate::space::{loot::{Loot, Salvage}, loss::DebrisType};
    use crucysian_storage::{space_cargo::{ContainerKind, LootedWreck, SpaceContainer}, space_salvage::SalvageOutcome};
    let (mut task, sent, jobs) = pair(3_000.0);
    let mut catalog = NpcCatalog::default();
    catalog.jetcan = DebrisType { type_id: 23, radius: 14.0 };
    catalog.salvage.insert(26468, Salvage { difficulty: 30.0, loot: Loot::certain(25588, 2) });
    task.npc_catalog = Arc::new(catalog);
    let here = task.park.ball(1001).unwrap().position;
    let at = [here[0], here[1] + 3_000.0, here[2]];
    let (ball, mut wreck) = wreck(2001, at);
    let container = SpaceContainer {
        item_id: 2001, type_id: 26468, kind: ContainerKind::Wreck, owner: 1, owner_corporation: 0, launcher: Some(1),
        abandoned: false, emptied: false, created_sim: 0, expires_sim: i64::MAX,
    };
    (wreck.container, wreck.unopened) = (None, Some(Box::new(LootedWreck { container, position: at, loot: vec![(34, 5)] })));
    task.insert_debris((ball, wreck)).unwrap();
    task.tick();
    locked(&mut task, 1001, 2001);

    // Too hard for this salvager.
    fit(&mut task, FIRST, program(2757, 2, vec![], vec![Event::Salvage]), 6_000.0, vec![(902, -30.0)]);
    assert_eq!(start(&mut task, FIRST, Some(2001)), Ok(()));
    sent.clear();
    cycle(&mut task);
    assert_eq!(names(&sent.take(1)).iter().filter(|name| **name == "OnRemoteMessage").count(), 1);
    assert!(task.combat.seats[&1001].cycles.is_empty() && jobs.5.lock().unwrap().is_empty());

    fit(&mut task, FIRST, program(2757, 2, vec![], vec![Event::Salvage]), 6_000.0, vec![(902, 100.0)]);
    assert_eq!(start(&mut task, FIRST, Some(2001)), Ok(()));
    cycle(&mut task);
    assert!(task.combat.seats[&1001].cycles.is_empty(), "it stops by itself");
    let [job] = jobs.5.lock().unwrap().clone().try_into().unwrap();
    assert_eq!((job.request.materials.as_slice(), job.request.wreck), ([(25588, 2)].as_slice(), None));
    // A second salvager is too late.
    assert_eq!(start(&mut task, FIRST, Some(2001)), Ok(()));
    cycle(&mut task);
    assert_eq!(jobs.5.lock().unwrap().len(), 1);

    sent.clear();
    let outcome = SalvageOutcome::Salvaged { gained: Vec::new(), overloaded: false, can: None };
    task.handle(Command::Salvaged { job: Box::new(job), done: Some(Box::new(Salvaged { outcome, inventory: Vec::new(), can: None })) });
    let left = crucysian_domain::ids::ITEMS.start + 77;
    assert!(!task.debris.contains_key(&2001));
    let can = &task.debris[&left];
    assert_eq!(can.unopened.as_ref().unwrap().loot, [(34, 5)]);
    assert!(can.slim.wreck.is_none() && task.loot_right(1, 0, left as u64) && !task.loot_right(2, 0, left as u64));
    let seen = sent.take(2);
    assert!(removed(&seen) == [2001] && seen.contains(&("AddBalls".to_string(), vec![left])), "{seen:?}");
    assert!(task.salvaged.is_empty());
}

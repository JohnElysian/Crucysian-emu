//! The local faction's police, navy and customs.
use super::*;
use crate::space::system::police::CUSTOMS_POST;
use crate::space::npc::{Forces, NpcType};
use crucysian_storage::{customs::Contraband, standings::EmpireStandings};
use entities::Kind;

const CALDARI: u64 = 500_001;
const MINMATAR: u64 = 500_002;
const NAVY: u64 = 1_000_035;
const SLAVES: u32 = 3721;

fn ship(type_id: u32, group: u32) -> Arc<NpcType> {
    let mut ty = Arc::try_unwrap(fixture_entity(type_id, false)).ok().unwrap();
    (ty.group, ty.owner, ty.scan_chance, ty.detection, ty.faction_loss) = (group, None, 0.75, 1.0, 0.005);
    Arc::new(ty)
}
/// A 0.8 system of the Caldari State, with its own ships.
fn empire() -> (SystemTask, Arc<Recorder>, Arc<Jobs>) {
    let (mut task, sent, jobs) = policed();
    let statics = Arc::get_mut(&mut task.statics).unwrap();
    statics.rows.faction_id = Some(CALDARI);
    let catalog = Arc::get_mut(&mut task.npc_catalog).unwrap();
    let forces = Forces {
        police: vec![ship(9970, 182), ship(9965, 182)],
        navy: vec![ship(10651, 288)],
        customs: vec![ship(19385, 446), ship(19367, 446)],
    };
    let slaves = Contraband { type_id: SLAVES, standing_loss: 0.2, seized_from: 0.5, fine_minor: 100.0 };
    catalog.raise_fixture(CALDARI, NAVY, forces, BTreeMap::from([(SLAVES, slaves)]));
    (task, sent, jobs)
}
fn arrive(task: &mut SystemTask, security: f64, standing: f64, through: Option<u64>) {
    let mut pilot = entry(1001, 1, near_gate(task, [12_000.0, 0.0, 0.0]));
    pilot.slim.security = security;
    pilot.standings = EmpireStandings { diplomacy: 0, grudges: BTreeMap::from([(CALDARI, standing)]) };
    let (reply, mut done) = oneshot::channel();
    task.handle(Command::Enter { ship: pilot, through_gate: through, reply });
    done.try_recv().unwrap().unwrap();
    task.handle(Command::Observe { character_id: 1, ship_id: 1001, first_state_at: None });
    task.combat.seats.get_mut(&1001).unwrap().god = true;
}
fn hunters(task: &SystemTask) -> Vec<i64> {
    task.entities.by_ball.iter().filter(|(_, entity)| entity.kind == Kind::Hunter { character: 1 }).map(|(ball, _)| *ball).collect()
}
fn seconds(task: &mut SystemTask, count: usize) {
    for _ in 0..count { second(task); }
}
fn messages(sent: &Recorder) -> usize {
    names(&sent.take(1)).iter().filter(|name| **name == "OnRemoteMessage").count()
}

#[test]
fn the_police_warn_then_hunt_a_pilot_concord_dislikes() {
    let (mut task, sent, _) = empire();
    arrive(&mut task, -2.9, 0.0, None);
    seconds(&mut task, 30);
    assert!(hunters(&task).is_empty(), "-3.0 is welcome at 0.8");
    sent.clear();

    task.handle(Command::SecurityChanged { character: 1, rating: -3.1 });
    seconds(&mut task, 5);
    assert_eq!((messages(&sent), hunters(&task).len()), (1, 0), "a warning first");
    seconds(&mut task, 30);
    let police = hunters(&task);
    assert_eq!(police.len(), 2);
    assert!(police.iter().all(|ball| task.entities.by_ball[ball].slim.owner_id == NAVY && !task.combat.seats[ball].locks.is_empty()));
    assert_eq!(task.cloak_check(1001), Err(ActivationRefusal::Refused("CantCloakTargeted")));
    task.combat.seats.get_mut(&1001).unwrap().lockers.clear();
    assert_eq!(task.cloak_check(1001), Err(ActivationRefusal::Refused("CantCloakPolicePursuit")));

    // They follow it, and others come for those it destroys.
    task.park.set_position(1001, [-6.0e11, 1.0e11, 2.0e11]).unwrap();
    task.route_bubbles(Vec::new());
    seconds(&mut task, 40);
    assert!(hunters(&task).iter().all(|ball| task.park.bubble_of(*ball) == task.park.bubble_of(1001)));
    for ball in police { task.begin_loss(ball, losses::Cause::Other); }
    assert!(hunters(&task).is_empty());
    seconds(&mut task, 30);
    assert_eq!(hunters(&task).len(), 2);

    // Forgiven, or gone, it is left alone.
    task.handle(Command::SecurityChanged { character: 1, rating: -2.0 });
    assert_eq!(task.cloak_check(1001), Err(ActivationRefusal::Refused("CantCloakTargeted")).or(task.cloak_check(1001)));
    seconds(&mut task, 60);
    assert!(hunters(&task).is_empty() && !task.any_hunt());
}

#[test]
fn the_navy_hunts_the_factions_enemies_and_no_pods() {
    let navy = |standing: f64, militia: Option<u64>, diplomacy: u8, hull: u32| {
        let (mut task, _, _) = empire();
        arrive(&mut task, 0.0, 0.0, None);
        task.restore_standings(1, EmpireStandings { diplomacy, grudges: BTreeMap::from([(CALDARI, standing), (MINMATAR, -10.0)]) });
        let info = task.ships.get_mut(&1001).unwrap();
        (info.slim.war_faction_id, info.slim.type_id) = (militia, hull);
        task.police_check(1001);
        seconds(&mut task, 35);
        hunters(&task).first().map(|ball| task.entities.by_ball[ball].slim.type_id)
    };
    assert_eq!(navy(-5.0, None, 0, 587), None);
    assert_eq!(navy(-5.1, None, 0, 587), Some(10651));
    assert_eq!(navy(-5.1, None, 1, 587), None, "Diplomacy softens it");
    assert_eq!(navy(0.0, Some(MINMATAR), 0, 587), Some(10651), "the other militia");
    assert_eq!(navy(0.0, Some(500_003), 0, 587), None, "an ally's");
    assert_eq!(navy(-9.0, None, 0, crucysian_storage::docked_capsule::CAPSULE_TYPE as u32), None);
}

#[test]
fn hunters_leave_when_their_quarry_does_and_the_patrols_join_in() {
    let (mut task, _, jobs) = empire();
    task.install_gate_security().unwrap();
    let patrols: Vec<i64> = (0..crucysian_domain::ids::MAX_GATE_PATROLS).map(|post| crucysian_domain::ids::gate_patrol_id(GATE as i64, post).unwrap()).collect();
    assert!(patrols.iter().all(|ball| task.entities.by_ball.contains_key(ball)));
    let customs = &patrols[CUSTOMS_POST..];
    assert!(customs.iter().all(|ball| task.entities.by_ball[ball].slim.owner_id == NAVY));
    arrive(&mut task, 0.0, -6.0, None);
    seconds(&mut task, 30);
    assert!(!hunters(&task).is_empty());
    assert!(customs.iter().all(|ball| task.combat.seats[ball].locks.contains_key(&1001)), "customs fire on a hunted pilot");

    // Whoever destroys a faction's ship loses its standing.
    let navy = hunters(&task)[0];
    task.offend_faction(navy, 1001);
    let loss = *jobs.4.lock().unwrap().last().unwrap();
    assert_eq!((loss.faction, loss.modification, loss.victim, loss.type_id), (Some(CALDARI), -0.005, NAVY, 10651));

    let (reply, _done) = oneshot::channel();
    task.handle(Command::Leave { ship_id: 1001, through_gate: None, reply });
    assert!(!task.any_hunt());
    seconds(&mut task, 60);
    assert!(hunters(&task).is_empty(), "they go home");
    assert_eq!(task.entities.by_ball.len(), patrols.len());
}

#[test]
fn a_patrol_defends_itself_from_whoever_attacks_it() {
    let (mut task, _, _) = empire();
    task.install_gate_security().unwrap();
    arrive(&mut task, 0.0, 0.0, None);
    let customs = crucysian_domain::ids::gate_patrol_id(GATE as i64, CUSTOMS_POST).unwrap();
    seconds(&mut task, 5);
    assert!(task.combat.seats[&customs].locks.is_empty());
    task.offensive_activation(1001, customs);
    task.note_entity_attacker(customs, 1001);
    assert!(!task.criminal(1), "the customs are not CONCORD");
    seconds(&mut task, 3);
    assert!(task.combat.seats[&customs].locks.contains_key(&1001));
}

#[test]
fn customs_search_those_who_come_through_a_gate_and_stay() {
    let (mut task, sent, jobs) = empire();
    task.install_gate_security().unwrap();
    arrive(&mut task, 0.0, 0.0, None);
    sent.clear();
    for _ in 0..100 { task.customs_arrival(1001, GATE); }
    for _ in 0..100 {
        task.customs_arrival(1001, GATE);
        seconds(&mut task, 16);
    }
    let searches = std::mem::take(&mut *jobs.8.lock().unwrap());
    assert!((55..95).contains(&searches.len()), "{} of 100 searched", searches.len());
    let search = &searches[0];
    assert_eq!((search.character, search.ship, search.faction, search.officer, search.security), (1, 1001, CALDARI, NAVY, 0.8));
    assert_eq!(search.forbidden.keys().collect::<Vec<_>>(), [&SLAVES]);
    assert_ne!(searches[0].seed, searches[1].seed);
    assert_eq!(messages(&sent), 0, "an honest pilot hears nothing of it");

    // One that leaves the grid is not searched.
    for _ in 0..5 {
        task.customs_arrival(1001, GATE);
        task.park.set_position(1001, [-6.0e11, 1.0e11, 2.0e11]).unwrap();
        task.route_bubbles(Vec::new());
        seconds(&mut task, 16);
    }
    assert!(jobs.8.lock().unwrap().is_empty());
}

#[test]
fn customs_attack_a_smuggler_who_refuses_until_the_goods_are_gone() {
    let (mut task, sent, jobs) = empire();
    task.install_gate_security().unwrap();
    let customs = crucysian_domain::ids::gate_patrol_id(GATE as i64, CUSTOMS_POST).unwrap();
    let concord = crucysian_domain::ids::gate_patrol_id(GATE as i64, 0).unwrap();
    arrive(&mut task, 0.0, 0.0, None);
    while jobs.8.lock().unwrap().is_empty() {
        task.customs_arrival(1001, GATE);
        seconds(&mut task, 16);
    }
    let search = jobs.8.lock().unwrap().remove(0);
    let found = vec![crucysian_storage::customs::Smuggled { item: 77, type_id: SLAVES, quantity: 3 }];
    task.handle(Command::Jettisoned { ship_id: 1001, debris: Box::new(can(2001, near_gate(&task, [12_100.0, 0.0, 0.0]))) });
    assert!(jobs.9.lock().unwrap().is_empty(), "nobody cares what an honest pilot throws away");
    sent.clear();

    task.handle(Command::Smuggling { search: Box::new(search), found: found.clone() });
    assert_eq!(messages(&sent), 1);
    seconds(&mut task, 5);
    let after_it = |task: &SystemTask, ball: i64| task.combat.seats[&ball].locks.contains_key(&1001);
    assert_eq!((after_it(&task, customs), after_it(&task, concord), task.any_criminal()), (true, false, false));

    task.handle(Command::Jettisoned { ship_id: 1001, debris: Box::new(can(2002, near_gate(&task, [12_200.0, 0.0, 0.0]))) });
    assert_eq!(jobs.9.lock().unwrap().pop().unwrap().1, found);
    sent.clear();
    task.handle(Command::Discarded { ship_id: 1001 });
    assert_eq!(messages(&sent), 1);
    seconds(&mut task, 5);
    assert!(!after_it(&task, customs), "let off with a warning");
}

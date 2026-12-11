//! Overloading, what it does to a rack, and mending that.
use super::*;
use crate::space::combat::heat::{ModuleHeat, Overload, RackHeat};

const BOOSTER: u64 = 9001;
const BESIDE: u64 = 9002;
const REPAIRER: u64 = 9003;
const OVERLOAD: u32 = 3201;

/// A pilot whose medium rack heats at once and whose modules take damage every time.
fn pilot_with_heat(skill: u8) -> (SystemTask, Arc<Recorder>, Arc<Jobs>) {
    let (mut task, sent, jobs) = system_with_jobs();
    fitted_pilot(&mut task, 250.0, 100.0, 0.0);
    let seat = task.combat.seats.get_mut(&1001).unwrap();
    let mut profile = (*seat.profile).clone();
    profile.heat = crate::space::combat::heat::HeatProfile {
        generation: 1.0,
        racks: [RackHeat { capacity: 100.0, dissipation: 0.01, attenuation: 1.0, slots: 1.0 }; 3],
        thermodynamics: skill,
        repair_rate: 10.0,
        repair_cost: 0.5,
    };
    for module in profile.modules.values_mut() {
        let overload = Overload { effect: OVERLOAD, absorption: 1_000.0, damage: 15.0, thermodynamics: 1 };
        module.heat = ModuleHeat { hp: 40.0, damage: 0.0, overload: Some(overload) };
    }
    seat.profile = Arc::new(profile);
    jobs.0.lock().unwrap().clear();
    sent.clear();
    (task, sent, jobs)
}
fn heat(task: &mut SystemTask, module: u64, action: HeatAction) -> Result<Vec<u64>, ActivationRefusal> {
    let (reply, mut done) = oneshot::channel();
    task.handle(Command::Heat { ship_id: 1001, module, action, reply });
    done.try_recv().unwrap()
}
fn start(task: &mut SystemTask, module: u64) {
    activate(task, 1001, module, b"shieldBoosting", 1000).unwrap();
}
fn cycle(task: &mut SystemTask) { after(task, Duration::from_millis(3_000)); }
fn damage(task: &SystemTask, module: u64) -> f64 { task.combat.seats[&1001].slots[&module].damage }
fn overloaded(task: &SystemTask) -> Vec<u64> { task.combat.seats[&1001].heat.overloaded.iter().copied().collect() }

#[test]
fn an_idle_module_overloads_at_once_and_a_running_one_when_its_cycle_ends() {
    let (mut task, sent, jobs) = pilot_with_heat(1);
    assert_eq!(heat(&mut task, BOOSTER, HeatAction::Overload), Ok(vec![BOOSTER]));
    assert_eq!(overloaded(&task), [BOOSTER]);
    assert_eq!(names(&sent.take(1)), ["OnGodmaShipEffect"]);
    assert_eq!(jobs.0.lock().unwrap().pop().unwrap().active, [(BOOSTER, OVERLOAD)]);

    start(&mut task, BESIDE);
    assert_eq!(heat(&mut task, BESIDE, HeatAction::Overload), Ok(vec![BESIDE]));
    assert_eq!(overloaded(&task), [BOOSTER], "not before its cycle ends");
    heat(&mut task, BESIDE, HeatAction::CancelOverload).unwrap();
    cycle(&mut task);
    assert_eq!(overloaded(&task), [BOOSTER], "it was called off");
    heat(&mut task, BESIDE, HeatAction::Overload).unwrap();
    cycle(&mut task);
    assert_eq!(overloaded(&task), [BOOSTER, BESIDE]);

    // The whole rack, and only that rack.
    heat(&mut task, BOOSTER, HeatAction::StopOverloadRack).unwrap();
    assert_eq!(overloaded(&task), [BESIDE], "the running one has its cycle to finish");
    cycle(&mut task);
    assert!(overloaded(&task).is_empty());
    assert_eq!(heat(&mut task, BOOSTER, HeatAction::OverloadRack), Ok(vec![BOOSTER, BESIDE]));
    assert!(!overloaded(&task).contains(&REPAIRER));
}

#[test]
fn overloading_takes_the_skill_and_no_repair_under_way() {
    let (mut task, ..) = pilot_with_heat(0);
    assert_eq!(heat(&mut task, BOOSTER, HeatAction::Overload), Err(ActivationRefusal::Thermodynamics { level: 1 }));

    let (mut task, ..) = pilot_with_heat(1);
    let refused = |key| Err(ActivationRefusal::Module { key, module_type: 3841 });
    assert_eq!(heat(&mut task, BOOSTER, HeatAction::Repair { paste: 100 }), refused("RepairModuleNotDamaged"));
    for module in [BOOSTER, BESIDE] {
        task.combat.seats.get_mut(&1001).unwrap().slots.get_mut(&module).unwrap().damage = 20.0;
    }
    assert_eq!(heat(&mut task, BOOSTER, HeatAction::Repair { paste: 9 }), Err(ActivationRefusal::NoPaste { type_id: REPAIR_PASTE }));
    assert!(heat(&mut task, BOOSTER, HeatAction::Repair { paste: 10 }).is_ok());
    assert_eq!(heat(&mut task, BESIDE, HeatAction::Repair { paste: 19 }), Err(ActivationRefusal::NoPaste { type_id: REPAIR_PASTE }));
    assert_eq!(heat(&mut task, BESIDE, HeatAction::Overload), refused("CanNotOverloadModuleOnShipThatHasModuleRepair"));
    assert_eq!(activate(&mut task, 1001, BOOSTER, b"shieldBoosting", 0).unwrap_err(), refused("CanNotActivateModuleWhileBeingRepaired").unwrap_err());
}

#[test]
fn heat_damages_the_rack_until_a_module_burns_out() {
    let (mut task, sent, jobs) = pilot_with_heat(1);
    heat(&mut task, BOOSTER, HeatAction::Overload).unwrap();
    sent.clear();
    start(&mut task, BOOSTER);
    assert!(names(&sent.take(1)).contains(&"OnModuleAttributeChanges"), "the rack's gauge starts to rise");
    cycle(&mut task);
    assert_eq!([damage(&task, BOOSTER), damage(&task, BESIDE), damage(&task, REPAIRER)], [15.0, 15.0, 0.0]);
    let state = task.combat.seats[&1001].checkpoint(task.now);
    assert_eq!(state.modules.iter().map(|w| (w.module, w.damage)).collect::<Vec<_>>(), [(BOOSTER, 15.0), (BESIDE, 15.0)]);
    cycle(&mut task);
    cycle(&mut task);
    assert_eq!([damage(&task, BOOSTER), damage(&task, BESIDE)], [40.0, 40.0]);
    let seat = &task.combat.seats[&1001];
    assert!(seat.cycles.is_empty() && seat.heat.overloaded.is_empty());
    let gone: Vec<u64> = jobs.6.lock().unwrap().drain(..).map(|burnt| burnt.module).collect();
    assert_eq!(gone, [BOOSTER, BESIDE]);
    assert!(matches!(activate(&mut task, 1001, BOOSTER, b"shieldBoosting", 0), Err(ActivationRefusal::NotOnline { .. })));
    // Asked again for as long as it is still online.
    after(&mut task, Duration::from_secs(5));
    assert_eq!(jobs.6.lock().unwrap().len(), 2);
    for module in [BOOSTER, BESIDE] {
        let seat = task.combat.seats.get_mut(&1001).unwrap();
        Arc::make_mut(&mut seat.profile).modules.get_mut(&module).unwrap().online = false;
    }
    jobs.6.lock().unwrap().clear();
    after(&mut task, Duration::from_secs(10));
    assert!(jobs.6.lock().unwrap().is_empty());
    // And no paste mends it.
    let refused = ActivationRefusal::Module { key: "ModuleTooDamagedToRepairGoToStation", module_type: 3841 };
    assert_eq!(heat(&mut task, BOOSTER, HeatAction::Repair { paste: 100 }), Err(refused));
}

#[test]
fn a_rack_cools_once_nothing_in_it_runs_overloaded() {
    let (mut task, ..) = pilot_with_heat(1);
    let seat = task.combat.seats.get_mut(&1001).unwrap();
    for module in Arc::make_mut(&mut seat.profile).modules.values_mut() {
        module.heat.overload.as_mut().unwrap().absorption = 0.1;
        module.heat.hp = 1.0e9;
    }
    heat(&mut task, BOOSTER, HeatAction::Overload).unwrap();
    start(&mut task, BOOSTER);
    cycle(&mut task);
    let level = |task: &SystemTask| {
        let seat = &task.combat.seats[&1001];
        seat.heat.gauges[1].heat(task.now, &seat.profile.heat.racks[1], 1.0)
    };
    assert!((level(&task) - 100.0 * (1.0 - (-0.3_f64).exp())).abs() < 0.5, "{}", level(&task));
    task.handle(Command::Deactivate { ship_id: 1001, module: BOOSTER, effect: b"shieldBoosting".to_vec(), reply: oneshot::channel().0 });
    cycle(&mut task);
    let hottest = level(&task);
    after(&mut task, Duration::from_secs(100));
    assert!((level(&task) - hottest * (-1.0_f64).exp()).abs() < 0.5, "{hottest} {}", level(&task));
}

#[test]
fn a_repair_mends_what_its_time_allows_and_uses_paste_for_that() {
    let (mut task, sent, jobs) = pilot_with_heat(1);
    let hurt = |task: &mut SystemTask| task.combat.seats.get_mut(&1001).unwrap().slots.get_mut(&BOOSTER).unwrap().damage = 20.0;
    hurt(&mut task);
    // Two minutes' work: left alone, it ends by itself.
    heat(&mut task, BOOSTER, HeatAction::Repair { paste: 100 }).unwrap();
    after(&mut task, Duration::from_secs(120));
    let done = jobs.7.lock().unwrap().pop().unwrap();
    assert_eq!((done.module, done.damage, done.units, done.paste), (BOOSTER, 0.0, 10, REPAIR_PASTE));
    sent.clear();
    task.handle(Command::ModuleRepaired { ship_id: 1001, module: BOOSTER, damage: Some(done.damage) });
    task.tick();
    assert_eq!(damage(&task, BOOSTER), 0.0);
    assert!(names(&sent.take(1)).contains(&"OnModuleAttributeChanges"));

    // Stopped halfway, half is mended.
    hurt(&mut task);
    heat(&mut task, BOOSTER, HeatAction::Repair { paste: 100 }).unwrap();
    after(&mut task, Duration::from_secs(59));
    heat(&mut task, BOOSTER, HeatAction::StopRepair).unwrap();
    heat(&mut task, BOOSTER, HeatAction::StopRepair).unwrap();
    let done: Vec<_> = jobs.7.lock().unwrap().drain(..).map(|job| (job.damage.round(), job.units)).collect();
    assert_eq!(done, [(10.0, 5)], "once, whatever the client asks again");
    // Its paste had gone: nothing is mended.
    task.handle(Command::ModuleRepaired { ship_id: 1001, module: BOOSTER, damage: None });
    assert_eq!(damage(&task, BOOSTER), 20.0);
    assert!(activate(&mut task, 1001, BOOSTER, b"shieldBoosting", 0).is_ok());
}

#[test]
fn a_new_rate_of_fire_takes_effect_with_the_cycle_that_follows() {
    let (mut task, sent, jobs) = pilot_with_heat(1);
    start(&mut task, BOOSTER);
    heat(&mut task, BOOSTER, HeatAction::Overload).unwrap();
    cycle(&mut task);
    let asked = jobs.0.lock().unwrap().pop().unwrap();
    assert!(asked.active.contains(&(BOOSTER, OVERLOAD)));
    let mut profile = (*task.combat.seats[&1001].profile).clone();
    profile.active = asked.active;
    profile.modules.get_mut(&BOOSTER).unwrap().effect.as_mut().unwrap().duration_ms = 2_000.0;
    sent.clear();
    let update = ProfileUpdate { profile: Arc::new(profile), world: task_world(), changes: Vec::new() };
    task.handle(Command::ProfileUpdated { ship_id: 1001, version: asked.version, update });
    assert_eq!(task.combat.seats[&1001].cycles[&BOOSTER].duration, 20_000_000);
    assert!(names(&sent.take(1)).contains(&"OnGodmaShipEffect"));
    let before = task.combat.seats[&1001].cycles[&BOOSTER].started;
    after(&mut task, Duration::from_millis(2_000));
    assert_eq!(task.combat.seats[&1001].cycles[&BOOSTER].started.0 - before.0, 20_000_000);
}

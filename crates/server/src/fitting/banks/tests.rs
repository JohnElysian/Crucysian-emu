//! The grouping planner over synthetic fitted views of real types: 4 x Mega Pulse Laser I (462, group 53) in high slots 27-30 and 2 x Cruise
//! Missile Launcher I (13320, group 506) in 31-32 of an Apocalypse-sized rack, and
//! one Heavy Neutron Blaster I (3138, group 74) in 33.
use super::*;
use crucysian_protocol::{decode, encode_legacy};

const LASER: u32 = 462;
const CRUISE: u32 = 13320;
const BLASTER: u32 = 3138;
const MULTIFREQUENCY_L: u32 = 262;

fn module(id: u64, type_id: u32, group_id: u32, flag: u32) -> BankModule {
    BankModule { id, type_id, group_id, flag, online: true, damage: 0.0, loading: false, charge: None }
}
/// Lasers 1-4 (flags 27-30), launchers 5-6 (31-32), a blaster 7 (33).
fn fit() -> Vec<BankModule> {
    let mut modules: Vec<BankModule> = (1..=4).map(|n| module(n, LASER, 53, 26 + n as u32)).collect();
    modules.push(module(5, CRUISE, 506, 31));
    modules.push(module(6, CRUISE, 506, 32));
    modules.push(module(7, BLASTER, 74, 33));
    modules
}
fn banks(rows: &[(u64, u64)]) -> WeaponBanks {
    WeaponBanks::from_rows(rows)
}
fn plan(modules: &[BankModule], current: &[(u64, u64)], request: BankRequest) -> std::result::Result<BankPlan, BankRefusal> {
    plan_banks(modules, &banks(current), request)
}

#[test]
fn link_merge_and_peel_build_one_bank_of_one_type() {
    let fit = fit();
    let linked = plan(&fit, &[], BankRequest::Link { master: 1, module: 2 }).unwrap();
    assert_eq!(linked, BankPlan { after: banks(&[(2, 1)]), reply: BankReply::Info });
    // Through a slave the bank's master stays master (00612:567-569).
    let grown = plan(&fit, &[(2, 1)], BankRequest::Link { master: 2, module: 3 }).unwrap();
    assert_eq!(grown.after, banks(&[(2, 1), (3, 1)]));
    assert_eq!(plan(&fit, &[(2, 1)], BankRequest::Link { master: 1, module: 2 }), Err(BankRefusal::AlreadyBanked));
    // A merge takes the other bank whole; the same bank twice is refused.
    let merged = plan(&fit, &[(2, 1), (4, 3)], BankRequest::Merge { master: 1, other: 3 }).unwrap();
    assert_eq!(merged.after, banks(&[(2, 1), (3, 1), (4, 1)]));
    assert_eq!(plan(&fit, &[(2, 1)], BankRequest::Merge { master: 2, other: 1 }), Err(BankRefusal::AlreadyBanked));
    // A peel takes the other bank's highest-flag slave; that bank of two dissolves.
    let peeled = plan(&fit, &[(2, 1), (4, 3)], BankRequest::Peel { master: 1, other: 3 }).unwrap();
    assert_eq!(peeled.after, banks(&[(2, 1), (4, 1)]));
    let alone = plan(&fit, &[(2, 1)], BankRequest::Peel { master: 1, other: 4 }).unwrap();
    assert_eq!(alone.after, banks(&[(2, 1), (4, 1)]));
    // Never two types, nor a type outside `dgmGroupableGroupIDs`.
    assert_eq!(plan(&fit, &[], BankRequest::Link { master: 1, module: 5 }), Err(BankRefusal::Invalid));
    let mut repairers = fit.clone();
    repairers[0].group_id = 62;
    repairers[1].group_id = 62;
    assert_eq!(plan(&repairers, &[], BankRequest::Link { master: 1, module: 2 }), Err(BankRefusal::Invalid));
    // A module not fitted is a protocol refusal.
    assert_eq!(plan(&fit, &[], BankRequest::Link { master: 1, module: 99 }), Err(BankRefusal::Invalid));
}

#[test]
fn every_member_of_the_resulting_bank_passes_the_grouping_checks_in_order() {
    let refused = |change: &dyn Fn(&mut BankModule)| {
        let mut fit = fit();
        change(&mut fit[2]);
        plan(&fit, &[(2, 1)], BankRequest::Link { master: 1, module: 4 })
    };
    // Module 3 is already in the bank the link grows, so its state counts too.
    let in_bank = |change: &dyn Fn(&mut BankModule)| {
        let mut fit = fit();
        change(&mut fit[2]);
        plan(&fit, &[(2, 1), (3, 1)], BankRequest::Link { master: 1, module: 4 })
    };
    assert!(refused(&|m| m.online = false).is_ok(), "an outsider's state is not checked");
    assert_eq!(in_bank(&|m| m.online = false), Err(BankRefusal::NotOnline));
    assert_eq!(in_bank(&|m| m.damage = 1.5), Err(BankRefusal::Damaged));
    assert_eq!(in_bank(&|m| m.loading = true), Err(BankRefusal::Loading));
    assert_eq!(in_bank(&|m| m.charge = Some((MULTIFREQUENCY_L, 1))), Err(BankRefusal::ChargesDiffer));
    // Offline before damaged: the first rule that fails names the refusal.
    assert_eq!(
        in_bank(&|m| {
            m.online = false;
            m.damage = 1.0;
        }),
        Err(BankRefusal::NotOnline)
    );
    // Equal charges group (root Q1).
    let mut loaded = fit();
    for laser in &mut loaded[..4] {
        laser.charge = Some((MULTIFREQUENCY_L, 1));
    }
    assert!(plan(&loaded, &[(2, 1)], BankRequest::Link { master: 1, module: 3 }).is_ok());
}

#[test]
fn unlink_destroy_and_unlink_all_take_banks_apart() {
    let fit = fit();
    let first = plan(&fit, &[(2, 1), (3, 1)], BankRequest::Unlink { master: 1 }).unwrap();
    assert_eq!(first, BankPlan { after: banks(&[(2, 1)]), reply: BankReply::Slave(3) });
    let last = plan(&fit, &[(2, 1)], BankRequest::Unlink { master: 1 }).unwrap();
    assert_eq!(last, BankPlan { after: WeaponBanks::default(), reply: BankReply::Slave(2) });
    assert_eq!(plan(&fit, &[(2, 1)], BankRequest::Unlink { master: 2 }), Err(BankRefusal::Unsuccessful));
    let destroyed = plan(&fit, &[(2, 1), (6, 5)], BankRequest::Destroy { master: 2 }).unwrap();
    assert_eq!(destroyed, BankPlan { after: banks(&[(6, 5)]), reply: BankReply::Nothing });
    assert_eq!(plan(&fit, &[], BankRequest::Destroy { master: 1 }), Err(BankRefusal::Unsuccessful));
    let all = plan(&fit, &[(2, 1), (6, 5)], BankRequest::UnlinkAll).unwrap();
    assert_eq!(all, BankPlan { after: WeaponBanks::default(), reply: BankReply::Info });
    assert_eq!(plan(&fit, &[], BankRequest::UnlinkAll).unwrap().after, WeaponBanks::default());
    // Ungrouping waits for a charge being loaded.
    let mut loading = fit.clone();
    loading[1].loading = true;
    for request in [BankRequest::Unlink { master: 1 }, BankRequest::Destroy { master: 1 }, BankRequest::UnlinkAll] {
        assert_eq!(plan(&loading, &[(2, 1)], request), Err(BankRefusal::UngroupLoading));
    }
}

#[test]
fn link_all_makes_one_bank_per_type_and_keeps_the_largest_banks_master() {
    let fit = fit();
    // Lasers: the bank of 2 and 3 keeps its master 2; launchers: the lowest flag.
    // The lone blaster is never banked.
    let all = plan(&fit, &[(3, 2)], BankRequest::LinkAll).unwrap();
    assert_eq!(all.after, banks(&[(1, 2), (3, 2), (4, 2), (6, 5)]));
    assert_eq!(plan(&fit, &[], BankRequest::LinkAll).unwrap().after, banks(&[(2, 1), (3, 1), (4, 1), (6, 5)]));
    // Two banks of one type become one under the larger bank's master.
    let joined = plan(&fit, &[(2, 1), (4, 3)], BankRequest::LinkAll).unwrap();
    assert_eq!(joined.after, banks(&[(2, 1), (3, 1), (4, 1), (6, 5)]));
    // An offline unbanked module is left out; an offline banked one refuses.
    let mut offline = fit.clone();
    offline[3].online = false;
    assert_eq!(plan(&offline, &[], BankRequest::LinkAll).unwrap().after, banks(&[(2, 1), (3, 1), (6, 5)]));
    assert_eq!(plan(&offline, &[(4, 1)], BankRequest::LinkAll), Err(BankRefusal::NotOnline));
}

#[test]
fn the_rows_their_diff_and_the_banks_a_move_clears() {
    let before = banks(&[(2, 1), (3, 1), (6, 5)]);
    let after = banks(&[(2, 1), (4, 1)]);
    assert_eq!(before.rows(), vec![(2, 1), (3, 1), (6, 5)]);
    assert_eq!(before.diff(&after), (vec![(3, 1), (6, 5)], vec![(4, 1)]));
    assert_eq!(before.master_of(3), Some(1));
    assert_eq!(before.master_of(1), Some(1));
    assert_eq!(before.master_of(4), None);
    assert_eq!(cleared_by(&before, [3, 2, 6, 7]), vec![1, 5]);
    // A load names the master; the whole bank loads in flag order.
    let flags: BTreeMap<u64, u32> = fit().iter().map(|m| (m.id, m.flag)).collect();
    let groups = load_groups(&before, &[3, 7, 2], |id| flags.get(&id).copied()).unwrap();
    assert_eq!(groups, vec![vec![1, 2, 3], vec![7]]);
}

#[test]
fn refusals_carry_the_clients_keys_and_info_decodes_as_set_weapon_banks_reads_it() -> Result<()> {
    let named = |key: &'static str| -> Result<UserError> { Ok(UserError::new(UserErrorCode::Named(key), UserErrorArgs::None)?) };
    for (refusal, expected) in [
        (BankRefusal::NotOnline, "CantLinkModuleNotOnline"),
        (BankRefusal::Damaged, "CantLinkModuleDamaged"),
        (BankRefusal::Loading, "CantLinkModuleLoading"),
        (BankRefusal::ChargesDiffer, "CantLinkAmmoInWeapon"),
        (BankRefusal::AlreadyBanked, "ModuleAlreadyBanked"),
        (BankRefusal::Unsuccessful, "UnlinkingUnsuccessful"),
        (BankRefusal::UngroupLoading, "CantUngroupModuleLoading"),
    ] {
        assert_eq!(refusal.user_error()?, named(expected)?);
    }
    let spam = UserError::new(
        UserErrorCode::Named("LinkAllStopSpamming"),
        UserErrorArgs::Params(MessageParams::new(&[("remainingTime", P::float(1.5))])?),
    )?;
    assert_eq!(BankRefusal::StopSpamming { remaining_seconds: 1.5 }.user_error()?, spam);
    assert!(BankRefusal::Invalid.user_error().is_err());
    // {master: [slaves]} for each bank; {} without banks.
    let limits = Limits::default();
    let graph = decode(&encode_legacy(&info_graph(&banks(&[(2, 1), (3, 1), (6, 5)]), limits)?, limits)?, limits)?;
    let Value::Dict(entries) = &graph.nodes[graph.root] else { anyhow::bail!("info dict") };
    let read: Vec<(i64, Vec<i64>)> = entries
        .iter()
        .map(|(k, v)| {
            let Value::Int(master) = graph.nodes[*k] else { return (0, vec![]) };
            let Value::List(slaves) = &graph.nodes[*v] else { return (master, vec![]) };
            (master, slaves.iter().filter_map(|s| if let Value::Int(n) = graph.nodes[*s] { Some(n) } else { None }).collect())
        })
        .collect();
    assert_eq!(read, vec![(1, vec![2, 3]), (5, vec![6])]);
    let empty = decode(&encode_legacy(&info_graph(&WeaponBanks::default(), limits)?, limits)?, limits)?;
    assert!(matches!(&empty.nodes[empty.root], Value::Dict(entries) if entries.is_empty()));
    let destroyed = group_destroyed_event(42, 1, limits)?;
    assert_eq!(destroyed.name, "OnWeaponGroupDestroyed");
    Ok(())
}

#[test]
fn group_all_waits_two_seconds_per_ship() {
    let then = Instant::now();
    let later = |ms| then + Duration::from_millis(ms);
    assert_eq!(throttle_wait(None, 42, then), None);
    assert_eq!(throttle_wait(Some((42, then)), 42, later(500)), Some(Duration::from_millis(1500)));
    assert_eq!(throttle_wait(Some((42, then)), 42, later(2000)), None);
    // Another ship is not held back.
    assert_eq!(throttle_wait(Some((42, then)), 43, later(500)), None);
}

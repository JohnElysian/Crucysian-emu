use super::*;
use crate::{characters::tests::skill_manifest, item_moves::tests::Pilot};
use crucysian_domain::clock::FILETIME_SECOND;
use rusqlite::OpenFlags;

fn rules() -> Arc<SkillRules> {
    Arc::clone(skill_manifest().rules())
}
const NOW: u64 = 133_000_000_000_000_000;
fn owner(p: &Pilot) -> Actor {
    Actor {
        character: p.character,
        account: 1,
        revision: 1,
        now: NOW,
        sim: NOW as i64,
    }
}
fn fixture() -> Result<(Pilot, Arc<Catalog>, Install)> {
    fixture_at(6)
}
fn fixture_at(station_id: i64) -> Result<(Pilot, Arc<Catalog>, Install)> {
    let p = Pilot::at_station(station_id as u64)?;
    p.db.call(|db| {
        db.execute_batch(include_str!("schema.sql"))?;
        db.execute_batch(include_str!("schema.sql"))?;
        Ok(())
    })?;
    let print = p.grant(61, 1130, 1, false)?;
    p.grant(62, 34, 15, false)?;
    p.grant(63, 34, 19, false)?;
    p.grant(64, 35, 26, false)?;
    let station = Facility {
        station: station_id,
        ty: 15,
        system: 7,
        region: 9,
        owner: 1_000_035,
    };
    let line = station.lines().start;
    let recipe = Recipe {
        blueprint: 1130,
        product: 215,
        portion: 100,
        seconds: 300,
        waste: 10,
        station_allowed: true,
        materials: Counts::from([(34, 24), (35, 19)]),
        skills: Counts::from([(3300, 1)]),
        ..Default::default()
    };
    let mut c = Catalog {
        hourly_minor: 33300,
        ..Default::default()
    };
    c.facilities.insert(station_id, station);
    c.recipes.insert(1130, recipe);
    Ok((
        p,
        Arc::new(c),
        Install {
            station: station_id,
            line,
            blueprint: print as i64,
            runs: 1,
            latest_start: (NOW + 60 * FILETIME_SECOND) as i64,
        },
    ))
}
fn units(p: &Pilot, ty: i64) -> Result<i64> {
    p.db.read(|db| {
        Ok(db.query_row(
            "SELECT coalesce(sum(i.quantity),0) FROM items i JOIN item_metadata m
        ON m.item_id=i.id WHERE i.owner_id=?1 AND i.type_id=?2 AND i.location_id=6 AND m.flag_id=4",
            (p.character, ty),
            |r| r.get(0),
        )?)
    })
}

fn delivered_frigate() -> Result<(Pilot, u64)> {
    let (p, mut catalog, install) = fixture()?;
    p.db.call(|db| {
        db.execute(
            "INSERT INTO static_cache_600004 VALUES(583,25,18000.0,150.0)",
            [],
        )?;
        Ok(())
    })?;
    let recipe = Arc::get_mut(&mut catalog)
        .unwrap()
        .recipes
        .get_mut(&1130)
        .unwrap();
    recipe.product = 583;
    recipe.portion = 1;
    let actor = owner(&p);
    let q =
        p.db.manufacturing_quote(actor, install, &catalog, rules())?;
    let job =
        p.db.install_manufacturing(
            actor,
            install,
            q.cost_minor,
            catalog,
            rules(),
            |c| Ok(c.job),
        )?;
    let later = Actor {
        now: q.starts as u64 + q.seconds as u64 * FILETIME_SECOND,
        ..actor
    };
    let hull =
        p.db.complete_manufacturing(later, 6, job, false, |change| {
            let item = &change.moves.created[0];
            assert_eq!(
                (
                    item.item.type_id,
                    item.item.quantity,
                    item.encoded_singleton
                ),
                (583, 1, 0)
            );
            Ok(item.item.id)
        })?;
    Ok((p, hull))
}

#[test]
fn a_delivered_frigate_can_be_assembled_and_boarded_without_a_grant() -> Result<()> {
    use crate::{
        docked_ship_transitions::{
            BoardingCommit, BoardingPreview, BoardingPublication, DockedShipRequest,
        },
        dogma::{
            DogmaBoardingPlan,
            charges::{ChargeSpec, InitializeRookieCharges},
        },
        item_packaging::PackagingRequest,
    };
    struct Publication(bool);
    impl BoardingPublication for Publication {
        fn committed(&mut self) {
            self.0 = true;
        }
    }
    let (p, hull) = delivered_frigate()?;
    let at = NOW + 600 * FILETIME_SECOND;
    let sim = p.db.begin_simulation_clock(at as i64)?;
    // Exercise the same character details read as GetCharacterToSelect.
    let detail = |p: &Pilot| p.db.character_detail_snapshot(1, p.character, at, sim, rules());
    let evaluator: Arc<dyn crate::dogma::DogmaTransitionEvaluator> =
        Arc::new(crate::docked_ship_transitions::tests::Stable);
    p.db.register_dogma_transition_evaluator(&evaluator)?;
    let charge = ChargeSpec {
        charge_attribute: 18,
        capacity_attribute: 482,
        recharge_attribute: 55,
        capacity: 100.0,
        recharge_millis: 1000.0,
    };
    let profile = p.db.character_state_snapshot(1, p.character)?;
    p.db.initialize_rookie_charges(InitializeRookieCharges {
        account_id: 1,
        character_id: p.character,
        expected_context_revision: profile.context_revision,
        expected_data_revision: profile.data_revision,
        at_sim_time: sim,
        charges: vec![charge],
        passive_effects: vec![],
    })?;
    assert_eq!(detail(&p)?.profile.ship_item_id, p.ship);
    let assemble = PackagingRequest {
        account_id: 1,
        character_id: p.character,
        expected_context_revision: profile.context_revision,
        station_id: 6,
        now_filetime: at,
    };
    p.db.assemble_personal_ships(assemble, vec![hull], |_| Ok(()))?;
    let current = p.db.character_state_snapshot(1, p.character)?;
    let request = DockedShipRequest {
        account_id: 1,
        character_id: p.character,
        expected_context_revision: current.context_revision,
        expected_data_revision: current.data_revision,
        old_ship_id: p.ship,
        new_ship_id: hull,
        now_filetime: at,
        at_sim_time: sim,
    };
    let BoardingPreview::Ready {
        before,
        after,
        grant_nonce,
    } = p.db.preview_docked_ship(request, rules())?
    else {
        panic!("unexpected pending settlement")
    };
    assert!(grant_nonce.is_none());
    let plan = DogmaBoardingPlan {
        before_charges: vec![charge],
        before_passive_effects: vec![],
        parked_charges: vec![charge],
        embarked_charges: vec![ChargeSpec {
            capacity: 200.,
            ..charge
        }],
        embarked_passive_effects: vec![],
        offline_modules: vec![],
    };
    let result = p.db.commit_docked_ship(
        BoardingCommit {
            operation: [7; 16],
            request,
            before,
            after,
            grant_nonce,
            plan,
            requirements: vec![(3300, 1)],
        },
        |_, _, _, _| Ok(Publication(false)),
    )?;
    assert!(result.prepared.0);
    assert_eq!(
        (result.profile.ship_item_id, result.profile.ship_type_id),
        (hull, 583)
    );
    result.charges.require_matching_revision(&result.profile)?;
    drop(result.publication);
    p.db.flush()?;
    let p = p.restarted()?;
    p.db.register_dogma_transition_evaluator(&evaluator)?;
    assert_eq!(
        p.db.character_state_snapshot(1, p.character)?.ship_item_id,
        hull
    );
    let selected = detail(&p)?;
    assert_eq!(selected.profile.ship_item_id, hull);
    assert_eq!(selected.ship_custom_name, None);
    assert_eq!(p.row(p.ship)?, (6, 1, 4));
    // Recreate the old assembly gap. The ship is active and already
    // initialized. Losing that one row must not be hidden by a login fallback.
    p.db.call(move |db| {
        assert_eq!(
            db.execute("DELETE FROM item_custom_names WHERE item_id=?1", [hull])?,
            1
        );
        Ok(())
    })?;
    assert!(matches!(detail(&p), Err(Error::IncompleteCharacterProfile)));
    p.db.call(|db| {
        let tx = db.transaction()?;
        assert_eq!(recover_assembled_names(&tx)?, 1);
        tx.commit()?;
        Ok(())
    })?;
    let recovered = detail(&p)?;
    assert_eq!(recovered.profile.ship_item_id, hull);
    assert_eq!(recovered.profile.context_revision, selected.profile.context_revision);
    assert_eq!(recovered.ship_custom_name, None);
    Ok(())
}

#[test]
fn single_hull_assembly_and_upgrade_preserve_names_and_skip_unassembled_stock() -> Result<()> {
    let (p, hull) = delivered_frigate()?;
    // A purchase has a new stack ID and no manufacturing receipt.
    let other = p.grant(91, 583, 1, false)?;
    let stock = p.grant(92, 583, 1, false)?;
    p.db.call(move |db| {
        db.execute(
            "DELETE FROM item_custom_names WHERE item_id IN (?1,?2)",
            (other, stock),
        )?;
        db.execute(
            "INSERT INTO item_custom_names VALUES(?1,'North Star')",
            [hull],
        )?;
        Ok(())
    })?;
    let request = crate::item_packaging::PackagingRequest {
        account_id: 1,
        character_id: p.character,
        expected_context_revision: 1,
        station_id: 6,
        now_filetime: NOW + 600 * FILETIME_SECOND,
    };
    p.db.assemble_personal_ships(request, vec![other, hull], |_| Ok(()))?;
    p.db.call(move |db| {
        assert_eq!(
            db.execute(
                "DELETE FROM item_custom_names WHERE item_id=?1 AND custom_name IS NULL",
                [other]
            )?,
            1
        );
        {
            let tx = db.transaction()?;
            assert_eq!(recover_assembled_names(&tx)?, 1);
            // The name and upgrade marker must roll back together.
        }
        let tx = db.transaction()?;
        assert_eq!(recover_assembled_names(&tx)?, 1);
        assert_eq!(recover_assembled_names(&tx)?, 0);
        let name: String = tx.query_row(
            "SELECT custom_name FROM item_custom_names WHERE item_id=?1",
            [hull],
            |r| r.get(0),
        )?;
        assert_eq!(name, "North Star");
        let empty: Option<String> = tx.query_row(
            "SELECT custom_name FROM item_custom_names WHERE item_id=?1",
            [other],
            |r| r.get(0),
        )?;
        assert!(empty.is_none());
        assert_eq!(
            tx.query_row(
                "SELECT count(*) FROM item_custom_names WHERE item_id=?1",
                [stock],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        Ok(())
    })
}

#[test]
fn legacy_factory_recovery_is_atomic_and_skips_packaged_hulls() -> Result<()> {
    let (p, hull) = delivered_frigate()?;
    p.db.call(move |db| {
        {
            let tx = db.transaction()?;
            assert_eq!(recover_assembled_outputs(&tx)?, 0);
            // Roll back the upgrade receipt too.
        }
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE item_metadata SET encoded_singleton=1 WHERE item_id=?1",
            [hull],
        )?;
        assert_eq!(recover_assembled_outputs(&tx)?, 1);
        tx.execute(
            "UPDATE docked_ship_initializations SET armor_damage=5.0 WHERE ship_id=?1",
            [hull],
        )?;
        tx.commit()?;
        let tx = db.transaction()?;
        assert_eq!(recover_assembled_outputs(&tx)?, 0);
        let damage: f64 = tx.query_row(
            "SELECT armor_damage FROM docked_ship_initializations WHERE ship_id=?1",
            [hull],
            |row| row.get(0),
        )?;
        assert_eq!(damage, 5.0);
        Ok(())
    })
}

#[test]
fn real_station_inventory_hides_and_locks_installed_blueprints() -> Result<()> {
    const STATION: i64 = 60_003_760;
    let (p, catalog, req) = fixture_at(STATION)?;
    p.db.call(|db| {
        let tx = db.transaction()?;
        tx.execute_batch(
            "CREATE TABLE static_cache_1200001(blueprintTypeID INTEGER PRIMARY KEY);
             INSERT INTO static_cache_1200001 VALUES(1130);",
        )?;
        tx.commit()?;
        Ok(())
    })?;
    let actor = owner(&p);
    let list = || p.db.station_prints(actor, Some(STATION), &catalog);
    assert_eq!(list()?[0].item, req.blueprint);
    assert!(
        p.db.station_prints(actor, Some(STATION + 1), &catalog)?
            .is_empty()
    );
    let quote = p.db.manufacturing_quote(actor, req, &catalog, rules())?;
    let job = p.db.install_manufacturing(
        actor,
        req,
        quote.cost_minor,
        catalog.clone(),
        rules(),
        |v| Ok(v.job),
    )?;
    assert!(list()?.is_empty());
    p.db.call(move |db| {
        for sql in [
            "UPDATE items SET location_id=60000001 WHERE id=?1",
            "UPDATE items SET quantity=quantity+1 WHERE id=?1",
            "UPDATE item_metadata SET flag_id=4 WHERE item_id=?1",
            "DELETE FROM item_metadata WHERE item_id=?1",
        ] {
            let error = db.execute(sql, [req.blueprint]).unwrap_err();
            assert!(error.to_string().contains("blueprint in use"), "{error}");
        }
        Ok(())
    })?;
    p.db.complete_manufacturing(actor, STATION, job, true, |_| Ok(()))?;
    assert_eq!(list()?[0].item, req.blueprint);
    Ok(())
}

#[test]
fn quote_commit_retry_restart_and_delivery_conserve_real_assets() -> Result<()> {
    let (p, c, req) = fixture()?;
    let actor = owner(&p);
    let cash = p.db.wallet_balance(p.character)?;
    assert_eq!(p.db.industrial_print(actor, req.blueprint)?.ty, 1130);
    let quote = p.db.manufacturing_quote(actor, req, &c, rules())?;
    assert!(quote.missing.is_empty());
    assert_eq!(quote.cost_minor, 102775);
    assert_eq!(units(&p, 34)?, 34);
    assert_eq!(p.db.wallet_balance(p.character)?, cash);
    // Failure to reserve outbound notifications rolls the entire job back.
    assert!(
        p.db.install_manufacturing(actor, req, quote.cost_minor, c.clone(), rules(), |_| Err::<
            (),
            _,
        >(
            Error::PublicationBusy
        ))
        .is_err()
    );
    assert_eq!(
        (
            units(&p, 34)?,
            units(&p, 35)?,
            p.db.wallet_balance(p.character)?
        ),
        (34, 26, cash)
    );
    assert!(p.db.manufacturing_jobs(actor, false)?.is_empty());
    assert!(
        p.db.install_manufacturing(actor, req, 0, c.clone(), rules(), |_| Ok(()))
            .is_err()
    );
    let job =
        p.db.install_manufacturing(actor, req, quote.cost_minor, c.clone(), rules(), |change| {
            assert_eq!(change.moves.retired.len(), 2);
            assert_eq!(change.moves.resized.len(), 1);
            assert_eq!(change.moves.moved.len(), 1);
            Ok(change.job)
        })?;
    assert_eq!((units(&p, 34)?, units(&p, 35)?, units(&p, 215)?), (2, 0, 0));
    assert_eq!(p.row(req.blueprint as u64)?, (6, 1, 100));
    assert_eq!(p.db.wallet_balance(p.character)?, cash - quote.cost_minor);
    assert!(
        p.db.install_manufacturing(actor, req, quote.cost_minor, c, rules(), |_| Ok(()))
            .is_err()
    );
    assert!(
        p.db.complete_manufacturing(actor, 6, job, false, |_| Ok(()))
            .is_err()
    );
    let p = p.restarted()?;
    let later = Actor {
        now: NOW + 300 * FILETIME_SECOND,
        ..actor
    };
    let jobs = p.db.manufacturing_jobs(later, false)?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].ends, later.now as i64);
    let other = p.another("Other", 11)?;
    assert!(
        other
            .db
            .complete_manufacturing(
                Actor {
                    character: other.character,
                    ..later
                },
                6,
                job,
                false,
                |_| Ok(())
            )
            .is_err()
    );
    assert!(
        p.db.complete_manufacturing(later, 6, job, false, |_| Err::<(), _>(
            Error::PublicationBusy
        ))
        .is_err()
    );
    assert_eq!(units(&p, 215)?, 0);
    p.db.complete_manufacturing(later, 6, job, false, |change| {
        assert_eq!(change.moves.created[0].item.quantity, 100);
        Ok(())
    })?;
    assert_eq!(p.row(req.blueprint as u64)?, (6, 1, 4));
    assert!(
        p.db.complete_manufacturing(later, 6, job, false, |_| Ok(()))
            .is_err()
    );
    assert_eq!(units(&p, 215)?, 100);
    assert_eq!(p.db.manufacturing_jobs(later, true)?[0].status, DELIVERED);
    assert!(p.db.manufacturing_jobs(later, false)?.is_empty());
    Ok(())
}
#[test]
fn the_selected_line_is_rechecked_after_another_customer_accepts_first() -> Result<()> {
    let (p, c, req) = fixture()?;
    let other = p.another("Maker", 12)?;
    let bp = other.grant(71, 1130, 1, false)?;
    other.grant(72, 34, 32, false)?;
    other.grant(73, 35, 26, false)?;
    let a = owner(&p);
    let b = owner(&other);
    let later = Install {
        blueprint: bp as i64,
        ..req
    };
    let q = p.db.manufacturing_quote(a, req, &c, rules())?;
    let q2 = other.db.manufacturing_quote(b, later, &c, rules())?;
    assert_eq!(q.starts, q2.starts);
    let first =
        p.db.install_manufacturing(a, req, q.cost_minor, c.clone(), rules(), |v| Ok(v.job))?;
    let before = other.db.wallet_balance(other.character)?;
    assert!(matches!(
        other
            .db
            .install_manufacturing(b, later, q2.cost_minor, c.clone(), rules(), |_| Ok(())),
        Err(Error::Conflict(_))
    ));
    assert_eq!(
        (
            other.db.wallet_balance(other.character)?,
            units(&other, 34)?,
            units(&other, 35)?
        ),
        (before, 32, 26)
    );
    assert!(other.db.manufacturing_jobs(b, false)?.is_empty());
    let latest = (NOW + 300 * FILETIME_SECOND) as i64;
    let revised = Install {
        latest_start: latest,
        ..later
    };
    let price = other.db.manufacturing_quote(b, revised, &c, rules())?;
    assert_eq!(price.starts, latest);
    let second =
        other
            .db
            .install_manufacturing(b, revised, price.cost_minor, c.clone(), rules(), |v| {
                Ok(v.job)
            })?;
    assert_ne!(first, second);
    p.db.complete_manufacturing(a, 6, first, true, |_| Ok(()))?;
    assert_eq!(other.db.manufacturing_jobs(b, false)?[0].starts, latest);
    let too_early = Actor {
        now: NOW + 599 * FILETIME_SECOND,
        ..b
    };
    assert!(
        other
            .db
            .complete_manufacturing(too_early, 6, second, false, |_| Ok(()))
            .is_err()
    );
    let delivery = Actor {
        now: NOW + 600 * FILETIME_SECOND,
        ..b
    };
    other
        .db
        .complete_manufacturing(delivery, 6, second, false, |_| Ok(()))?;
    assert_eq!((units(&other, 215)?, units(&p, 215)?), (100, 0));
    Ok(())
}

#[test]
fn installing_a_stack_takes_just_one_original_and_preserves_the_rest() -> Result<()> {
    let (p, c, base) = fixture()?;
    let id = p.grant(75, 1130, 3, false)?;
    let req = Install {
        blueprint: id as i64,
        ..base
    };
    let a = owner(&p);
    let q = p.db.manufacturing_quote(a, req, &c, rules())?;
    let job =
        p.db.install_manufacturing(a, req, q.cost_minor, c.clone(), rules(), |v| Ok(v.job))?;
    let installed = p.db.manufacturing_jobs(a, false)?[0].blueprint;
    assert_ne!(installed, id as i64);
    assert_eq!(p.row(id)?, (6, 2, 4));
    assert_eq!(p.row(installed as u64)?, (6, 1, 100));
    assert_eq!(p.db.industrial_print(a, id as i64)?.quantity, 2);
    let p = p.restarted()?;
    p.db.complete_manufacturing(a, 6, job, true, |_| Ok(()))?;
    assert_eq!(p.row(installed as u64)?, (6, 1, 4));
    assert_eq!(units(&p, 1130)?, 4);
    assert_eq!(units(&p, 215)?, 0);
    Ok(())
}

#[test]
fn a_licensed_copy_spends_one_run_and_retires_only_after_its_last_job() -> Result<()> {
    let (p, c, req) = fixture()?;
    p.db.call(move |tx| {
        tx.execute(
            "UPDATE item_metadata SET encoded_singleton=2 WHERE item_id=?1",
            [req.blueprint],
        )?;
        tx.execute(
            "INSERT INTO manufacturing_blueprints(item_id,licensed_runs) VALUES(?1,2)",
            [req.blueprint],
        )?;
        Ok(())
    })?;
    let a = owner(&p);
    assert!(
        p.db.manufacturing_quote(a, Install { runs: 3, ..req }, &c, rules())
            .is_err()
    );
    let q = p.db.manufacturing_quote(a, req, &c, rules())?;
    let first =
        p.db.install_manufacturing(a, req, q.cost_minor, c.clone(), rules(), |v| Ok(v.job))?;
    p.db.complete_manufacturing(a, 6, first, true, |_| Ok(()))?;
    assert_eq!(p.db.industrial_print(a, req.blueprint)?.remaining, 1);
    let p = p.restarted()?;
    p.grant(81, 34, 32, false)?;
    p.grant(82, 35, 26, false)?;
    let later = Actor {
        now: NOW + 301 * FILETIME_SECOND,
        ..a
    };
    let second =
        p.db.install_manufacturing(later, req, q.cost_minor, c.clone(), rules(), |v| Ok(v.job))?;
    let done = Actor {
        now: NOW + 601 * FILETIME_SECOND,
        ..a
    };
    p.db.complete_manufacturing(done, 6, second, false, |v| {
        assert_eq!(v.moves.retired.len(), 1);
        Ok(())
    })?;
    assert_eq!((units(&p, 1130)?, units(&p, 215)?), (0, 100));
    assert!(p.db.industrial_print(done, req.blueprint).is_err());
    Ok(())
}

#[test]
fn cancellation_keeps_the_promised_slot_and_returns_only_the_print() -> Result<()> {
    let (p, c, req) = fixture()?;
    let actor = owner(&p);
    let approved =
        p.db.manufacturing_quote(actor, req, &c, rules())?
            .cost_minor;
    let id =
        p.db.install_manufacturing(actor, req, approved, c.clone(), rules(), |c| Ok(c.job))?;
    let cash = p.db.wallet_balance(p.character)?;
    assert_eq!(p.db.industrial_print(actor, req.blueprint)?.ty, 1130);
    p.db.complete_manufacturing(actor, 6, id, true, |_| Ok(()))?;
    assert_eq!(
        (
            units(&p, 1130)?,
            units(&p, 215)?,
            units(&p, 34)?,
            units(&p, 35)?
        ),
        (1, 0, 2, 0)
    );
    assert_eq!(p.db.wallet_balance(p.character)?, cash);
    assert_eq!(p.db.manufacturing_jobs(actor, true)?[0].status, CANCELLED);
    assert_eq!(
        p.db.manufacturing_lines(6, NOW as i64)?[&req.line],
        (NOW + 300 * FILETIME_SECOND) as i64
    );
    assert!(p.db.manufacturing_quote(actor, req, &c, rules()).is_err());
    let later = Install {
        latest_start: (NOW + 301 * FILETIME_SECOND) as i64,
        ..req
    };
    let q = p.db.manufacturing_quote(actor, later, &c, rules())?;
    assert_eq!(q.missing, Counts::from([(34, 30), (35, 26)]));
    assert!(
        p.db.install_manufacturing(actor, req, approved, c.clone(), rules(), |_| Ok(()))
            .is_err()
    );
    p.grant(65, 34, 30, false)?;
    p.grant(66, 35, 26, false)?;
    assert!(
        p.db.install_manufacturing(actor, req, approved, c.clone(), rules(), |_| Ok(()))
            .is_err()
    );
    let next = Install {
        latest_start: q.starts,
        ..req
    };
    p.db.install_manufacturing(actor, next, approved, c, rules(), |_| Ok(()))?;
    assert_eq!(p.db.manufacturing_jobs(actor, false)?[0].starts, q.starts);
    Ok(())
}
#[test]
fn reviewing_an_idle_line_for_over_a_minute_is_not_a_queue_delay() -> Result<()> {
    let (p, c, req) = fixture()?;
    let actor = owner(&p);
    let q = p.db.manufacturing_quote(actor, req, &c, rules())?;
    let after = Actor {
        now: NOW + 90 * FILETIME_SECOND,
        ..actor
    };
    p.db.install_manufacturing(after, req, q.cost_minor, c, rules(), |_| Ok(()))?;
    assert_eq!(
        p.db.manufacturing_jobs(after, false)?[0].starts,
        after.now as i64
    );
    Ok(())
}
#[test]
fn a_completed_job_returns_repairable_tools_only_once() -> Result<()> {
    use crate::{
        item_packaging::{PackagingRequest, RepackageItem},
        station_services::{RepairLine, StationServiceRequest},
    };
    let (p, mut c, req) = fixture()?;
    p.db.call(|db|{
        db.execute_batch("CREATE TABLE static_npcStations(stationID INTEGER,operationID INTEGER,ownerID INTEGER);
            CREATE TABLE static_cache_2209999(operationID INTEGER,serviceMask INTEGER);
            INSERT INTO static_npcStations VALUES(6,1,1000035);
            INSERT INTO static_cache_2209999 VALUES(1,4096);
            ALTER TABLE static_cache_600004 ADD COLUMN basePrice INTEGER;
            INSERT INTO static_cache_600002 VALUES(332,17);
            INSERT INTO static_cache_600004 VALUES(11482,332,4,0,3645600000);")?;
        Ok(())
    })?;
    Arc::get_mut(&mut c)
        .unwrap()
        .recipes
        .get_mut(&1130)
        .unwrap()
        .extras
        .push(Extra {
            ty: 11482,
            quantity: 2,
            damage: 0.2,
            recycle: false,
        });
    let a = owner(&p);
    let q = p.db.manufacturing_quote(a, req, &c, rules())?;
    assert_eq!(q.missing, Counts::from([(11482, 2)]));
    p.grant(67, 11482, 2, false)?;
    let job =
        p.db.install_manufacturing(a, req, q.cost_minor, c, rules(), |v| Ok(v.job))?;
    assert_eq!(units(&p, 11482)?, 0);
    let later = Actor {
        now: NOW + 300 * FILETIME_SECOND,
        ..a
    };
    let p = p.restarted()?;
    assert!(
        p.db.complete_manufacturing(later, 6, job, false, |_| Err::<(), _>(
            Error::PublicationBusy
        ))
        .is_err()
    );
    assert_eq!(units(&p, 11482)?, 0);
    let tools = p.db.complete_manufacturing(later, 6, job, false, |v| {
        assert_eq!(v.moves.created.len(), 3);
        assert_eq!(v.moves.created[0].item.type_id, 215);
        Ok(v.moves
            .created
            .iter()
            .skip(1)
            .map(|t| t.item.id)
            .collect::<Vec<_>>())
    })?;
    assert!(
        p.db.complete_manufacturing(later, 6, job, false, |_| Ok(()))
            .is_err()
    );
    assert_eq!(units(&p, 11482)?, 2);
    assert_ne!(tools[0], tools[1]);
    for &item in &tools {
        assert_eq!(p.row(item)?, (6, 1, 4));
        assert_eq!(p.db.module_damage(item)?, 20.);
    }
    let item_id = tools[0];
    let pack = PackagingRequest {
        account_id: 1,
        character_id: a.character,
        expected_context_revision: 1,
        station_id: 6,
        now_filetime: later.now,
    };
    let package = || {
        p.db.repackage_personal_items(
            pack,
            vec![RepackageItem {
                item_id,
                station_id: 6,
            }],
            |_| Ok(()),
        )
    };
    assert!(package().is_err());
    let repair = StationServiceRequest {
        account_id: 1,
        character_id: a.character,
        expected_context_revision: 1,
        station_id: 6,
        now_filetime: later.now,
    };
    let result = p.db.repair_ships(
        repair,
        vec![RepairLine {
            item_id,
            hull_damage: 20.,
            armor_damage: 0.,
            minor_per_unit: 10.,
        }],
        200,
        |_| Ok(()),
    )?;
    assert_eq!(result.charged_minor, 200);
    assert_eq!(p.db.module_damage(item_id)?, 0.);
    assert_eq!(p.db.module_damage(tools[1])?, 20.);
    assert_eq!(package()?.receipt.changed[0].encoded_singleton, 0);
    Ok(())
}
#[test]
fn cancellation_does_not_create_a_surviving_tool() -> Result<()> {
    let (p, mut c, req) = fixture()?;
    Arc::get_mut(&mut c)
        .unwrap()
        .recipes
        .get_mut(&1130)
        .unwrap()
        .extras
        .push(Extra {
            ty: 11482,
            quantity: 1,
            damage: 0.004,
            recycle: false,
        });
    p.grant(68, 11482, 1, false)?;
    let a = owner(&p);
    let q = p.db.manufacturing_quote(a, req, &c, rules())?;
    assert_eq!(q.returns[0].damage_tenths, 4);
    let job =
        p.db.install_manufacturing(a, req, q.cost_minor, c, rules(), |v| Ok(v.job))?;
    p.db.complete_manufacturing(a, 6, job, true, |v| {
        assert!(v.moves.created.is_empty());
        Ok(())
    })?;
    assert_eq!(units(&p, 11482)?, 0);
    assert_eq!(units(&p, 215)?, 0);
    Ok(())
}

#[test]
#[ignore = "requires an installed, read-only universe"]
fn current_station_recipes() -> Result<()> {
    let db = Connection::open_with_flags(
        std::env::var("CRUCYSIAN_CATALOG").unwrap(),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let c = Catalog::load(&db)?;
    let levels = Levels(Counts::from([(3380, 1)]));
    let q = c.plan(Blueprint::original(1130), 1, &levels, &Counts::new(), 1)?;
    assert_eq!(
        (q.units, q.seconds, q.consume),
        (100, 288, Counts::from([(34, 32), (35, 26)]))
    );
    for bp in [683, 689, 785, 1074, 1318] {
        assert!(
            c.plan(Blueprint::original(bp), 1, &levels, &Counts::new(), 1)?
                .missing
                .values()
                .all(|&v| v > 0)
        );
    }
    let supported = c
        .recipes
        .keys()
        .filter(|&&id| {
            c.plan(Blueprint::original(id), 1, &levels, &Counts::new(), 1)
                .is_ok()
        })
        .count();
    println!(
        "{} recipes, {supported} available on station lines, {} stations",
        c.recipes.len(),
        c.facilities.len()
    );
    assert_eq!(supported, 2291);
    let skilled = Levels(Counts::from([(3380, 5)]));
    for (runs, reserved, survivors) in [(1, 1, 1), (5, 1, 0), (6, 2, 1)] {
        let q = c.plan(Blueprint::original(784), runs, &skilled, &Counts::new(), 1)?;
        assert_eq!(q.seconds, 4800 * runs);
        assert_eq!(q.consume.get(&11482), Some(&reserved));
        assert_eq!(q.returns.len(), survivors);
        if survivors > 0 {
            assert_eq!(q.returns[0].damage_tenths, 200);
        }
    }
    let twin = c.plan(Blueprint::original(26889), 1, &levels, &Counts::new(), 1)?;
    assert_eq!(
        twin.returns
            .iter()
            .map(|t| (t.ty, t.quantity, t.damage_tenths))
            .collect::<Vec<_>>(),
        [(11482, 2, 550), (11483, 2, 750)]
    );
    let q = c.plan(Blueprint::original(11617), 1, &levels, &Counts::new(), 1)?;
    for (ty, units) in [(34, 4394), (35, 3644), (36, 4), (37, 2)] {
        assert_eq!(q.consume[&ty], units);
        assert_eq!(q.raw[&ty] + q.waste.get(&ty).copied().unwrap_or(0), units);
        assert!(!q.extras.iter().any(|e| e.ty == ty));
    }
    Ok(())
}

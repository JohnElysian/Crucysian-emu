//! One controlled irreversible-operation regression, not historical game data.
use super::*;
use crate::{
    characters::tests::{command, fixture},
    development_commands::{CommandKind, DevelopmentCommand, ItemGrant},
};
use crucysian_domain::{
    roles::development_game_master,
    skills::{SkillGrant, SkillRuleSpec, StarterSkillManifest, TrainingAttributes},
};

#[test]
fn source_portions_conserve_across_rollback_restart_and_bounded_credit_delivery()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let none = GeneralSkills {
        refining: 0,
        efficiency: 0,
        diplomacy: 0,
        connections: 0,
        criminal_connections: 0,
    };
    let context = ReprocessingContext::prepare(5000, 500, 200, 400, 500, none, 0.0, None)?;
    assert_eq!(context.info.combined_yield, 0.875);
    assert_eq!(
        context.with_specialization(0)?.material(12, 1)?,
        crucysian_domain::reprocessing::MaterialAmounts {
            base: 12,
            client: 10,
            station: 1,
            unrecoverable: 1
        }
    );
    let perfect = ReprocessingContext::prepare(10_000, 500, 200, 400, 500, none, 0.0, None)?;
    assert_eq!(perfect.with_specialization(0)?.material(10, 1)?.station, 1);
    // The exact binary-standing fallback must distinguish a real positive
    // subnormal from unknown/zero at a half-tax boundary.
    let tiny =
        ReprocessingContext::prepare(10_000, 500, 200, 400, 500, none, f64::from_bits(1), None)?;
    assert_eq!(tiny.with_specialization(0)?.material(10, 1)?.station, 0);
    assert!(
        perfect
            .with_specialization(0)?
            .material(i64::MAX as u64, 2)
            .is_err()
    );

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("reprocessing.sqlite");
    let db = fixture(&path)?;
    // Parent owns migration19 composition. Exercise the real migration directly
    // only in this synthetic fixture until that root hook lands.
    db.call(|conn|{let installed:bool=conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='reprocessing_operations')")?.query_row([],|r|r.get(0))?;
        if !installed {let tx=conn.transaction()?;persistence::migrate(&tx)?;tx.commit()?;}Ok(())})?;
    // Synthetic training definitions exist solely to exercise canonical
    // initialization/settlement, not to assert historical ranks/prerequisites.
    let rules = Arc::new(SkillRules::new(
        1,
        [0xab; 32],
        [3300, 3301, 3385, 3389, 3357, 3359, 3361, 12196]
            .into_iter()
            .map(|type_id| SkillRuleSpec {
                type_id,
                rank: 1.0,
                primary_attribute: 167,
                secondary_attribute: 168,
                prerequisites: vec![],
            })
            .collect(),
    )?);
    let mut creation = command(1, "Material Recovery", 67);
    creation.starter_skills = Arc::new(StarterSkillManifest::new(
        1,
        Arc::clone(&rules),
        vec![
            SkillGrant {
                type_id: 3300,
                level: 1,
            },
            SkillGrant {
                type_id: 3301,
                level: 1,
            },
        ],
        TrainingAttributes::new([20.0; 5])?,
    )?);
    let created = db.create_character_transaction(creation)?;
    let profile = db.character_state_snapshot(1, created.character_id)?;
    let issuance = db.execute_development_command(
        DevelopmentCommand {
            server_nonce: [91; 16],
            account_id: 1,
            character_id: created.character_id,
            expected_context_revision: profile.context_revision,
            actor_roles: development_game_master(),
            catalog_generation: 1,
            catalog_manifest_sha256: [0xab; 32],
            effective_filetime: 1,
            kind: CommandKind::GrantItems {
                items: (0..34)
                    .map(|i| ItemGrant {
                        type_id: 230,
                        quantity: if i == 33 { 50_000 } else { 50_050 },
                        assembled: false,
                    })
                    .collect(),
            },
        },
        |_| Ok(()),
    )?;
    let ids = issuance
        .receipt
        .new_items
        .iter()
        .map(|i| i.item.id)
        .collect::<Vec<_>>();
    let catalog = Arc::new(RuleCatalog::new(
        1,
        [0xab; 32],
        vec![Recipe {
            type_id: 230,
            portion_size: 100,
            processing_skill_type: 12196,
            materials: vec![
                MaterialRecipe {
                    type_id: 34,
                    quantity: 6_000_000,
                },
                MaterialRecipe {
                    type_id: 35,
                    quantity: 1,
                },
                MaterialRecipe {
                    type_id: 36,
                    quantity: 3,
                },
            ]
            .into_boxed_slice(),
        }],
        vec![StationTerms {
            station_id: 6,
            owner_id: 1_000_035,
            owner_faction: Some(500001),
            equipment_basis_points: 5000,
            take_basis_points: 500,
            hangar_flag: 4,
        }],
        [200, 400, 500],
    )?);
    let request = ReprocessingRequest {
        account_id: 1,
        character_id: created.character_id,
        context_revision: profile.context_revision,
        station_id: 6,
        active_ship_id: created.ship_item_id,
        effective_filetime: 1,
        at_sim_time: 1,
    };
    let page = db.snapshot_reprocessing_inputs(
        request,
        ids.clone(),
        Arc::clone(&catalog),
        Arc::clone(&rules),
        None,
    )?;
    let quotes = page
        .inputs
        .into_iter()
        .map(|i| page.actor.quote(i))
        .collect::<crate::Result<Vec<_>>>()?;
    let plan = Arc::new(PreparedReprocessing::new(&page.actor, quotes)?);
    db.begin_reprocessing(Arc::clone(&plan), Arc::clone(&catalog))?;
    // Two staging turns lock the complete >32-item selection before destruction.
    for _ in 0..2 {
        let execution =
            db.execute_reprocessing_turn(Arc::clone(&plan), Arc::clone(&catalog), |_| Ok(()))?;
        assert!(execution.receipt.changes.is_empty());
    }
    let rejected =
        db.execute_reprocessing_turn::<(), _>(Arc::clone(&plan), Arc::clone(&catalog), |_| {
            Err(ReprocessingError::PublicationFull)
        });
    assert!(matches!(rejected, Err(ReprocessingError::PublicationFull)));
    assert_eq!(
        db.reprocessing_progress(Arc::clone(&plan))?.consumed_inputs,
        0
    );
    // A live inventory reply blocks the first consumption turn. A rejected
    // turn must leave the same durable cursor and no mutation permit.
    let check_fence = |db: &Storage, plan: &Arc<PreparedReprocessing>, consumed: u32| {
        let (_, guard) = db.reserve_character_publication(1, created.character_id)?;
        let blocked =
            db.execute_reprocessing_turn::<(), _>(Arc::clone(plan), Arc::clone(&catalog), |_| {
                panic!("a fenced mutation cannot publish an inventory change")
            });
        assert!(matches!(
            blocked,
            Err(ReprocessingError::Storage(Error::PublicationBusy))
        ));
        drop(guard);
        let cursor = db.reprocessing_progress(Arc::clone(plan))?;
        assert_eq!(cursor.consumed_inputs, consumed);
        assert_eq!(cursor.delivered_stacks, 0);
        assert!(!cursor.complete);
        db.call(|conn| {
            assert!(
                !conn
                    .prepare_cached("SELECT 1 FROM reprocessing_write_permits")?
                    .exists([])?
            );
            Ok(())
        })
    };
    check_fence(&db, &plan, 0)?;
    // The final staging turn is state1 with zero consumption: abort must still
    // release every input lock, not strand the character before its first commit.
    let aborted = db.abort_unconsumed_reprocessing(Arc::clone(&plan))?;
    assert_eq!(aborted.consumed_inputs, 0);
    assert!(
        db.find_reprocessing(request, Some(ids.clone()), Arc::clone(&catalog))?
            .is_none()
    );
    // Re-presenting a retired fingerprint must never restart its work.
    db.begin_reprocessing(Arc::clone(&plan), Arc::clone(&catalog))?;
    assert!(matches!(
        db.execute_reprocessing_turn(Arc::clone(&plan), Arc::clone(&catalog), |_| Ok(())),
        Err(ReprocessingError::Storage(Error::Conflict(_)))
    ));
    let retired = plan.fingerprint;
    let unlocked = ids[0];
    db.call(move |conn| {
        assert_eq!(
            conn.prepare_cached("UPDATE items SET quantity=quantity WHERE id=?1")?.execute([id(unlocked)?]
            )?,
            1
        );
        assert_eq!(
            conn.prepare_cached("SELECT count(*) FROM reprocessing_materials")?.query_row([], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    })?;
    let page = db.snapshot_reprocessing_inputs(
        request,
        ids.clone(),
        Arc::clone(&catalog),
        Arc::clone(&rules),
        None,
    )?;
    let quotes = page
        .inputs
        .into_iter()
        .map(|i| page.actor.quote(i))
        .collect::<crate::Result<Vec<_>>>()?;
    let plan = Arc::new(PreparedReprocessing::new(&page.actor, quotes)?);
    assert_ne!(plan.fingerprint, retired);
    db.begin_reprocessing(Arc::clone(&plan), Arc::clone(&catalog))?;
    for _ in 0..2 {
        db.execute_reprocessing_turn(Arc::clone(&plan), Arc::clone(&catalog), |_| Ok(()))?;
    }
    let first =
        db.execute_reprocessing_turn(Arc::clone(&plan), Arc::clone(&catalog), |_| Ok(()))?;
    assert_eq!(first.receipt.consumed_inputs, 32);
    assert_eq!(first.receipt.changes.len(), 32);
    assert_eq!(first.receipt.delivered_stacks, 0);
    check_fence(&db, &plan, 32)?;
    // Once a consumption has committed, even an abort request must report
    // progress. The established restart test below resumes at the next input.
    let partial = db.abort_unconsumed_reprocessing(Arc::clone(&plan))?;
    assert_eq!(partial.consumed_inputs, 32);
    assert!(!partial.complete);
    let locked = ids[0];
    assert!(
        db.call(move |conn| {
            conn.prepare_cached("UPDATE items SET quantity=100 WHERE id=?1")?.execute([id(locked)?])?;
            Ok(())
        })
        .is_err()
    );
    db.shutdown()?;
    let db = Storage::open(&path, 4)?;
    let resumed = db
        .find_reprocessing(
            ReprocessingRequest {
                effective_filetime: 2,
                ..request
            },
            Some(ids.clone()),
            Arc::clone(&catalog),
        )?
        .expect("durable pending plan");
    let mut max_changed = 0;
    let mut delivered = 0;
    let mut turns = 0;
    loop {
        let execution =
            db.execute_reprocessing_turn(Arc::clone(&resumed), Arc::clone(&catalog), |_| Ok(()))?;
        max_changed = max_changed.max(execution.receipt.changes.len());
        delivered += execution
            .receipt
            .changes
            .iter()
            .filter(|c| c.previous_location == 0)
            .count();
        turns += 1;
        if execution.receipt.complete {
            break;
        }
        assert!(turns < 10, "bounded fixture must terminate");
    }
    assert_eq!(max_changed, 32);
    assert_eq!(delivered, 42);
    let replay = db
        .find_reprocessing(request, Some(ids.clone()), Arc::clone(&catalog))?
        .expect("completed request receipt");
    let receipt = db
        .execute_reprocessing_turn(replay, Arc::clone(&catalog), |_| Ok(()))?
        .receipt;
    assert!(receipt.complete && receipt.changes.is_empty());
    assert_eq!(receipt.delivered_stacks, 42);
    let terminal = ids[33];
    let character = created.character_id;
    db.call(move|conn|{
        let credits:(i64,i64,i64,i64)=conn.prepare_cached("SELECT sum(base),sum(client),sum(station),sum(waste) FROM reprocessing_materials")?.query_row([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
        assert_eq!(credits.0,credits.1+credits.2+credits.3);
        let delivered:i64=conn.prepare_cached("SELECT sum(quantity) FROM reprocessing_deliveries")?.query_row([],|r|r.get(0))?;assert_eq!(delivered,credits.1);
        assert_eq!(conn.prepare_cached("SELECT count(*) FROM development_item_grants")?.query_row([],|r|r.get::<_,i64>(0))?,34);
        assert_eq!(conn.prepare_cached("SELECT count(*) FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.owner_id=?1 AND i.type_id=230 AND i.location_id=6 AND m.flag_id=4 AND i.quantity=50")?.query_row([id(character)?],|r|r.get::<_,i64>(0))?,33);
        assert!(conn.prepare_cached("UPDATE items SET location_id=6 WHERE id=?1")?.execute([id(terminal)?]).is_err());
        assert!(conn.prepare_cached("INSERT INTO items VALUES(200000000,34,?1,?2,1)")?.execute(params![id(character)?,id(terminal)?]).is_err());
        assert!(conn.prepare_cached("UPDATE item_custom_names SET custom_name='changed' WHERE item_id=?1")?.execute([id(terminal)?]).is_err());
        assert_eq!(conn.prepare_cached("SELECT count(*) FROM reprocessing_write_permits")?.query_row([],|r|r.get::<_,i64>(0))?,0);
        assert_eq!(conn.prepare_cached("PRAGMA integrity_check")?.query_row([],|r|r.get::<_,String>(0))?,"ok");
        assert!(!conn.prepare_cached("PRAGMA foreign_key_check")?.exists([])?);Ok(())
    })?;
    db.shutdown()?;
    Ok(())
}

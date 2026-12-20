use super::*;
use crate::{
    agent_journal::AgentJournalContents,
    characters::tests::{command, fixture},
    space_events::SpaceEvent,
};

const L1: Agent = Agent {
    distribution: false,
    id: 3_000_001,
    corporation: 1_000_045,
    faction: Some(500_001),
    station: 6,
    system: 7,
    level: 1,
};
const QUOTE: Terms = Terms {
    delivery: None,
    mission: 1182,
    dungeon: 283,
    revision: 1,
    targets: 2,
    reward: 3_000_000,
    bonus: 1_500_000,
    points: 80,
    bonus_minutes: 40,
};

fn pilot() -> Result<(tempfile::TempDir, Storage, AgentJournalRequest, i64)> {
    let dir = tempfile::tempdir()?;
    let db = fixture(&dir.path().join("assignments.sqlite"))?;
    let mut create = command(1, "Mission Pilot", 1);
    create.corporation_id = u64::from(L1.corporation);
    let made = db.create_character_transaction(create)?;
    db.call(|c|{
        c.execute_batch("CREATE TABLE static_cache_800006(typeID INTEGER,attributeID INTEGER,value REAL);
            CREATE TABLE static_cache_2800006(corporationID INTEGER,factionID INTEGER,taxRate REAL,deleted INTEGER);
            INSERT INTO static_cache_2800006 VALUES(1000045,500001,0.11,0),(1000125,500006,0.11,0);
            CREATE TABLE static_cache_3200016(characterID INTEGER,agentType INTEGER,stationID INTEGER,deleted INTEGER);
            INSERT INTO static_cache_3200016 VALUES(3000001,2,6,0);")?;
        Ok(())
    })?;
    let req = AgentJournalRequest {
        account_id: 1,
        character_id: made.character_id,
        expected_context_revision: 1,
    };
    Ok((
        dir,
        db,
        req,
        crucysian_domain::clock::filetime_now().unwrap() as i64,
    ))
}

#[test]
fn accepted_ship_kills_and_reward_are_replay_safe_and_atomic() -> Result<()> {
    let (_dir, db, req, now) = pilot()?;
    let pilot = req.character_id;
    let act = |action| db.mission_action(req, L1, action, now);
    assert!(
        db.mission_action(
            AgentJournalRequest {
                account_id: 2,
                ..req
            },
            L1,
            Action::Request(QUOTE),
            now
        )
        .is_err()
    );
    let m = act(Action::Request(QUOTE))?.assignment.unwrap();
    assert_eq!(
        m,
        act(Action::Request(Terms {
            mission: 11,
            ..QUOTE
        }))?
        .assignment
        .unwrap()
    );
    assert_eq!(act(Action::Accept(m.id + 1))?.outcome, Outcome::Stale);
    let kill = |operation, target, system| {
        db.record_space_event(
            [operation; 16],
            SpaceEvent::MissionKill(Kill {
                assignment: m.id,
                pilot,
                target: KillTarget::Ship(target),
                system,
                now,
                bounty: Some(BountyKill {
                    character_id: pilot,
                    solar_system_id: system.into(),
                    type_id: 21981,
                    amount_minor: 520_000,
                    now_filetime: now,
                }),
            })
            .into(),
        )
    };
    kill(1, 0, 7)?;
    assert_eq!(act(Action::Accept(m.id))?.outcome, Outcome::Accepted);
    kill(2, 0, 8)?;
    kill(3, 2, 7)?;
    kill(4, 1, 7)?;
    kill(4, 1, 7)?;
    kill(5, 1, 7)?;
    assert_eq!(act(Action::Complete(m.id))?.outcome, Outcome::Outstanding);
    assert_eq!(db.mission_for_agent(req, L1.id, now)?.unwrap().cleared, 2);
    kill(6, 0, 7)?;
    let AgentJournalContents::Missions(entries) = db.agent_journal_snapshot(req)?.contents else {
        panic!("missing journal")
    };
    assert!(entries[0].complete());
    db.call(|c| {
        Ok(c.execute_batch(
            "CREATE TEMP TRIGGER reject_payment BEFORE INSERT ON character_loyalty_points
        BEGIN SELECT RAISE(ABORT,'abort between reward and standings'); END;",
        )?)
    })?;
    assert!(act(Action::Complete(m.id)).is_err());
    assert!(act(Action::Inspect)?.assignment.unwrap().complete());
    db.call(|c| Ok(c.execute_batch("DROP TRIGGER reject_payment")?))?;
    let paid = act(Action::Complete(m.id))?;
    assert_eq!(
        (
            paid.outcome,
            paid.loyalty,
            paid.earned,
            paid.bonus,
            paid.standings.len()
        ),
        (Outcome::Completed, 80, 3_000_000, 1_500_000, 2)
    );
    assert_eq!(act(Action::Complete(m.id))?.outcome, Outcome::Stale);
    assert_eq!(act(Action::Inspect)?.loyalty, 80);
    assert_eq!(
        db.agent_journal_snapshot(req)?.contents,
        AgentJournalContents::InitializedEmpty
    );
    db.call(move |c| {
        let value = |q: &str| c.query_row(q, [], |r| r.get::<_, i64>(0));
        assert_eq!(value("SELECT sum(kills) FROM npc_bounty_kills")?, 2);
        assert_eq!(
            value("SELECT count(*) FROM security_history WHERE event_type=73")?,
            2
        );
        assert_eq!(value("SELECT complete FROM standing_history_origins")?, 1);
        assert_eq!(
            value("SELECT count(*) FROM wallet_transfers WHERE source=100000007")?,
            2
        );
        assert_eq!(
            value("SELECT count(*) FROM wallet_transfers WHERE amount IN (330000,165000)")?,
            2
        );
        Ok(())
    })?;
    db.shutdown()?;
    Ok(())
}

#[test]
fn installations_are_optional_persist_across_restarts_and_pay_once() -> Result<()> {
    let (dir, db, req, now) = pilot()?;
    let ticket = db
        .mission_action(req, L1, Action::Request(QUOTE), now)?
        .assignment
        .unwrap()
        .id;
    db.mission_action(req, L1, Action::Accept(ticket), now)?;
    let record = |db: &Storage, operation, slots: &[u8], pay: bool| {
        let mut hits = Installations::default();
        for &slot in slots {
            hits.insert(slot);
        }
        db.record_space_event(
            [operation; 16],
            SpaceEvent::MissionKill(Kill {
                pilot: req.character_id,
                assignment: ticket,
                system: L1.system,
                target: KillTarget::Installations(hits),
                now,
                bounty: pay.then_some(BountyKill {
                    character_id: req.character_id,
                    solar_system_id: L1.system.into(),
                    type_id: 16746,
                    amount_minor: 7_000_000,
                    now_filetime: now,
                }),
            })
            .into(),
        )
    };
    record(&db, 1, &[0, 7, 8, 216, 255], false)?;
    record(&db, 1, &[0, 7, 8, 216, 255], false)?;
    record(&db, 2, &[7], true)?;
    record(&db, 3, &[17], true)?;
    record(&db, 4, &[17], true)?;
    assert!(record(&db, 5, &[12, 13], true).is_err());
    db.shutdown()?;
    drop(db);
    let db = Storage::open(&dir.path().join("assignments.sqlite"), 4)?;
    let m = db.mission_for_agent(req, L1.id, now)?.unwrap();
    for slot in 0..=255 {
        assert_eq!(
            m.destroyed.contains(slot),
            [0, 7, 8, 17, 216, 255].contains(&slot)
        );
    }
    assert_eq!(m.cleared, 0);
    assert_eq!(
        db.mission_action(req, L1, Action::Complete(ticket), now)?
            .outcome,
        Outcome::Outstanding
    );
    db.call(|c| {
        assert_eq!(
            c.query_row("SELECT sum(kills) FROM npc_bounty_kills", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        Ok(())
    })?;
    db.shutdown()?;
    Ok(())
}

#[test]
fn reconnect_and_failed_publication_cannot_restart_bonus_or_double_pay() -> Result<()> {
    let (dir, db, req, now) = pilot()?;
    let offered = db
        .mission_action(req, L1, Action::Request(QUOTE), now)?
        .assignment
        .unwrap();
    let accept = Action::Accept(offered.id);
    let failed = db.prepare_mission_action(req, L1, accept, now, |_| -> Result<()> {
        Err(Error::Conflict("no delivery capacity"))
    });
    assert!(failed.is_err());
    assert_eq!(db.mission_for_agent(req, L1.id, now)?, Some(offered));
    let accepted = db.mission_action(req, L1, accept, now)?.assignment.unwrap();
    let kill = |target| {
        SpaceEvent::MissionKill(Kill {
            assignment: offered.id,
            pilot: req.character_id,
            target: KillTarget::Ship(target),
            system: L1.system,
            now: now + 1,
            bounty: None,
        })
        .into()
    };
    db.record_space_event([77; 16], kill(0))?;
    db.shutdown()?;
    drop(db);
    let db = Storage::open(&dir.path().join("assignments.sqlite"), 4)?;
    let late = accepted.bonus_until + 1;
    let after = db.mission_for_agent(req, L1.id, late)?.unwrap();
    assert_eq!(
        after,
        Mission {
            cleared: 1,
            ..accepted
        }
    );
    db.record_space_event([77; 16], kill(0))?;
    assert_eq!(
        db.mission_action(req, L1, Action::Complete(after.id), late)?
            .outcome,
        Outcome::Outstanding
    );
    db.record_space_event([78; 16], kill(1))?;
    let complete = Action::Complete(after.id);
    let failed = db.prepare_mission_action(req, L1, complete, late, |out| -> Result<()> {
        assert_eq!(out.outcome, Outcome::Completed);
        Err(Error::Conflict("failed to reserve notification"))
    });
    assert!(failed.is_err());
    let earned = db.mission_action(req, L1, complete, late)?;
    assert_eq!(
        (earned.earned, earned.bonus, earned.loyalty),
        (QUOTE.reward, 0, QUOTE.points)
    );
    assert_eq!(
        db.mission_action(req, L1, complete, late)?.outcome,
        Outcome::Stale
    );
    db.call(|c| {
        let total = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0));
        assert_eq!(
            total("SELECT SUM(amount) FROM wallet_transfers WHERE source=100000007")?,
            QUOTE.reward
        );
        assert_eq!(
            total("SELECT count(*) FROM wallet_transfers WHERE amount=330000")?,
            1
        );
        assert_eq!(
            total("SELECT SUM(amount) FROM character_loyalty_points")?,
            QUOTE.points
        );
        Ok(())
    })?;
    db.shutdown()?;
    Ok(())
}

#[test]
fn expiry_decline_standings_and_relocation_are_authoritative() -> Result<()> {
    let (_dir, db, req, now) = pilot()?;
    let l4 = Agent {
        id: L1.id + 1,
        level: 4,
        ..L1
    };
    let ask = Action::Request(QUOTE);
    assert_eq!(
        db.mission_action(req, l4, ask, now)?.outcome,
        Outcome::Standing
    );
    assert_eq!(
        db.mission_action(req, Agent { station: 88, ..L1 }, ask, now)?
            .outcome,
        Outcome::DockFirst
    );
    for i in 0..2 {
        let m = db
            .mission_action(req, L1, ask, now + i)?
            .assignment
            .unwrap();
        let out = db.mission_action(req, L1, Action::Decline(m.id), now + i)?;
        assert_eq!(out.standings.len(), 2 * i as usize)
    }
    let changes = db.max_agent_standings(req, now + 3)?;
    assert!(
        changes
            .iter()
            .any(|s| s.from_id == L1.corporation && s.standing == 10.)
    );
    assert!(!changes.iter().any(|s| s.from_id == 1_000_125));
    assert!(db.max_agent_standings(req, now + 4)?.is_empty());
    let m = db
        .mission_action(req, l4, ask, now + 5)?
        .assignment
        .unwrap();
    let a = db
        .mission_action(req, l4, Action::Accept(m.id), now + 7)?
        .assignment
        .unwrap();
    assert!(db.expire_assignments(a.expires - 1)?.is_empty());
    assert_eq!(db.expire_assignments(a.expires)?.len(), 1);
    assert!(db.expire_assignments(a.expires)?.is_empty());
    assert_eq!(
        db.mission_action(req, l4, Action::Complete(m.id), a.expires + 1)?
            .outcome,
        Outcome::Stale
    );
    assert!(
        db.mission_action(
            AgentJournalRequest {
                expected_context_revision: 2,
                ..req
            },
            l4,
            ask,
            now
        )
        .is_err()
    );
    db.shutdown()?;
    Ok(())
}

// Exercise the same docked item movement, transition receipts and journal
// query the game client uses. No simulated changes to location or quantity.
#[test]
fn courier_split_jump_dock_and_handoff_are_transactional() -> Result<()> {
    use crate::{
        item_moves::{MoveTarget, tests::Pilot},
        space::{
            SpaceMove,
            tests::{commit, static_map, undock},
        },
    };
    for singleton in [false, true] {
        let p = Pilot::new()?;
        static_map(&p.db)?;
        p.db.call(|conn|{
            conn.execute_batch("INSERT INTO static_npcStations VALUES(9,11,0);
                ALTER TABLE static_cache_600004 ADD COLUMN marketGroupID INTEGER;
                INSERT INTO static_cache_600004 VALUES(66,170,1,0,NULL);
                INSERT INTO static_cache_600002 VALUES(170,17);
                CREATE TABLE static_cache_2800006(corporationID INTEGER,factionID INTEGER,taxRate REAL,deleted INTEGER);
                INSERT INTO static_cache_2800006 VALUES(1000045,500001,0.11,0);")?;
            Ok(())
        })?;
        let agent = Agent {
            distribution: true,
            ..L1
        };
        let req = AgentJournalRequest {
            account_id: 1,
            character_id: p.character,
            expected_context_revision: 1,
        };
        let now = crucysian_domain::clock::filetime_now().unwrap() as i64;
        let d = Delivery {
            station: 9,
            system: 11,
            type_id: 66,
            quantity: if singleton { 1 } else { 12 },
            singleton,
        };
        let terms = Terms {
            delivery: Some(d),
            targets: 0,
            dungeon: 0,
            ..QUOTE
        };
        let act = |action| p.db.mission_action(req, agent, action, now);
        assert!(act(Action::Request(QUOTE)).is_err());
        assert!(
            act(Action::Request(Terms {
                delivery: Some(Delivery { station: 8, ..d }),
                ..terms
            }))
            .is_err()
        );
        let m = act(Action::Request(terms))?.assignment.unwrap();
        let rollback = p.db.prepare_mission_action(
            req,
            agent,
            Action::Accept(m.id),
            now,
            |out| -> Result<()> {
                assert_eq!(out.freight.len(), 1);
                Err(Error::PublicationBusy)
            },
        );
        assert!(rollback.is_err());
        assert!(!act(Action::Inspect)?.assignment.unwrap().accepted);
        let out = act(Action::Accept(m.id))?;
        assert_eq!(out.outcome, Outcome::Accepted);
        assert_eq!(out.freight.len(), 1);
        let id = out.freight[0].item.item.id;
        assert_eq!(p.row(id)?, (6, d.quantity.into(), 4));
        assert!(act(Action::Accept(m.id))?.freight.is_empty());
        let hold = MoveTarget::Item {
            item_id: p.ship,
            flag: None,
            capacity: None,
        };
        let extra = p.grant(8, 66, 3, false)?;
        assert!(
            p.db.stack_all_plan(p.request, MoveTarget::Hangar)?
                .1
                .is_empty()
        );
        p.move_to(hold, extra, None)?;
        assert_eq!(act(Action::Inspect)?.assignment.unwrap().cargo.aboard, 0);
        if !singleton {
            p.move_to(hold, id, Some(5))?;
            let mid = act(Action::Inspect)?.assignment.unwrap();
            assert_eq!(mid.cargo.aboard, 5);
            assert!(!mid.complete());
        }
        p.move_to(hold, id, None)?;
        let loaded = act(Action::Complete(m.id))?;
        assert_eq!(loaded.outcome, Outcome::Outstanding);
        assert_eq!(loaded.assignment.unwrap().cargo.aboard, d.quantity);
        let mut p = p.restarted()?;
        let before = p.db.character_state_snapshot(1, p.character)?;
        let space = commit(&p.db, &before, undock(6), 21)?;
        let arrived = commit(
            &p.db,
            &space,
            SpaceMove::Jump {
                from_gate: 50000001,
                to_gate: 50000002,
                system: 11,
                position: [5., 6., 7.],
            },
            22,
        )?;
        let here = commit(&p.db, &arrived, SpaceMove::Dock { station: 9 }, 23)?;
        p.request.station_id = Some(9);
        p.request.expected_context_revision = here.context_revision;
        assert!(
            p.db.mission_action(req, agent, Action::Complete(m.id), now)
                .is_err()
        );
        let req = AgentJournalRequest {
            expected_context_revision: here.context_revision,
            ..req
        };
        let status = p.db.mission_for_agent(req, agent.id, now)?.unwrap();
        assert!(status.complete());
        assert_eq!(status.cargo.aboard, d.quantity);
        if !singleton {
            p.move_to(MoveTarget::Hangar, id, None)?;
            let status = p.db.mission_for_agent(req, agent.id, now)?.unwrap();
            assert_eq!((status.cargo.aboard, status.cargo.unloaded), (5, 7));
        }
        let action = Action::Complete(m.id);
        let failed =
            p.db.prepare_mission_action(req, agent, action, now, move |out| -> Result<()> {
                assert_eq!(out.outcome, Outcome::Completed);
                assert_eq!(out.freight.len(), if singleton { 1 } else { 2 });
                Err(Error::PublicationBusy)
            });
        assert!(failed.is_err());
        assert!(
            p.db.mission_for_agent(req, agent.id, now)?
                .unwrap()
                .complete()
        );
        let paid = p.db.mission_action(req, agent, action, now)?;
        assert_eq!(paid.outcome, Outcome::Completed);
        assert_eq!(
            (paid.earned, paid.bonus, paid.loyalty),
            (terms.reward, terms.bonus, terms.points)
        );
        assert_eq!(paid.freight.len(), if singleton { 1 } else { 2 });
        assert_eq!(p.row(extra)?, (p.ship as i64, 3, 5));
        assert!(
            p.db.mission_action(req, agent, action, now)?
                .balance
                .is_none()
        );
        assert!(p.db.mission_for_agent(req, agent.id, now)?.is_none());
        p.db.shutdown()?;
    }
    Ok(())
}

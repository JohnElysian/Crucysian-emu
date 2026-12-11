use super::*;
use crate::{
    Error, Storage,
    characters::tests::{command, fixture, skill_manifest},
};
use crucysian_domain::skills::SkillRules;
use rusqlite::Connection;
use std::{path::Path, sync::Arc};

fn initialized(path: &Path) -> Result<Storage> {
    let db = fixture(path)?;
    db.call(|conn| {
        let tx = conn.transaction()?;
        crate::account_profile::initialize_new(&tx, 1)?;
        crate::account_profile::initialize_new(&tx, 2)?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(db)
}
fn create(db: &Storage, name: &str) -> Result<u64> {
    let mut input = command(1, name, 7);
    input.appearance_v1 = b"CCA1owned".to_vec();
    input.portrait_v1 = b"CCP1owned".to_vec();
    input.created_filetime = 100;
    Ok(db.create_character_transaction(input)?.character_id)
}
fn rules() -> Arc<SkillRules> {
    Arc::clone(skill_manifest().rules())
}
fn change(
    db: &Storage,
    character: u64,
    at: u64,
    change: CharacterServiceChange,
) -> Result<ServiceMutationResult> {
    let current = db.character_state_snapshot(1, character)?;
    db.apply_character_service_change(ServiceMutation {
        account_id: 1,
        character_id: character,
        expected_data_revision: current.data_revision,
        effective_filetime: at,
        change,
    })
}

#[test]
fn new_domains_are_durable_and_pending_deletion_is_readable_without_playable_control() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("details.sqlite");
    let db = initialized(&path)?;
    let character = create(&db, "Owned Detail")?;
    let initial = db.character_detail_snapshot(1, character, 100, 100, rules())?;
    assert_eq!(
        (
            initial.unread_mail_count,
            initial.upcoming_event_count,
            initial.unprocessed_notifications
        ),
        (1, 0, 0)
    );
    assert_eq!(
        (
            initial.security_rating,
            initial.bounty_minor_units,
            initial.aur_minor_units
        ),
        (0.0, 0, 0)
    );
    assert_eq!(initial.skills.total_skill_points(), 500.0);
    assert_eq!(initial.skills.queue_end_filetime, None);
    assert_eq!(initial.days_left(), None);
    assert_eq!(initial.ship_custom_name, None);
    assert_eq!(initial.world_space_id, None);
    assert_eq!(initial.membership.start_filetime, 100);
    assert_eq!(initial.membership.affiliation.alliance_id, None);
    assert_eq!(initial.membership.affiliation.war_faction_id, None);
    assert_eq!(
        db.character_tutorial_state(1, character)?.events[0].event_type_id,
        158
    );
    assert_eq!(
        db.tutorial_catalog_state()?,
        TutorialCatalogState::DisabledNoTutorialsOffered { policy_version: 1 }
    );
    assert!(matches!(
        db.character_detail_snapshot(2, character, 100, 100, rules()),
        Err(Error::NotFound)
    ));
    db.set_character_delete_prepare_time(1, character, Some(200))?;
    assert!(matches!(
        db.character_state_snapshot(1, character),
        Err(Error::IncompleteCharacterProfile)
    ));
    let pending = db.character_detail_snapshot(1, character, 110, 110, rules())?;
    assert_eq!(pending.profile.delete_prepare_time, Some(200));
    db.shutdown()?;
    let db = Storage::open(&path, 4)?;
    assert_eq!(
        db.character_detail_snapshot(1, character, 120, 120, rules())?
            .profile
            .delete_prepare_time,
        Some(200)
    );
    db.set_character_delete_prepare_time(1, character, None)?;
    assert!(matches!(
        db.character_detail_snapshot(1, character, 130, 130, rules()),
        Err(Error::IncompleteCharacterProfile)
    ));
    db.shutdown()
}

#[test]
fn canonical_rows_drive_counts_names_money_roles_and_membership_after_restart() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("services.sqlite");
    let db = initialized(&path)?;
    let character = create(&db, "Service Rows")?;
    let mail = change(
        &db,
        character,
        110,
        CharacterServiceChange::DeliverMail {
            sender_id: 5,
            subject: "Hello".into(),
            body: "Delivered".into(),
        },
    )?
    .record_id
    .unwrap();
    change(
        &db,
        character,
        300,
        CharacterServiceChange::DeliverMail {
            sender_id: 5,
            subject: "Future".into(),
            body: "Pending effective delivery".into(),
        },
    )?;
    let event = change(
        &db,
        character,
        110,
        CharacterServiceChange::AddCalendarEvent {
            starts_filetime: 200,
            ends_filetime: 250,
            visible: true,
        },
    )?
    .record_id
    .unwrap();
    change(
        &db,
        character,
        110,
        CharacterServiceChange::AddCalendarEvent {
            starts_filetime: 220,
            ends_filetime: 260,
            visible: false,
        },
    )?;
    let notice = change(
        &db,
        character,
        110,
        CharacterServiceChange::AddNotification {
            event_type_id: 9,
            body: "Notification".into(),
        },
    )?
    .record_id
    .unwrap();
    let petition = change(
        &db,
        character,
        110,
        CharacterServiceChange::AddPetitionMessage {
            body: "GM reply".into(),
        },
    )?
    .record_id
    .unwrap();
    change(
        &db,
        character,
        110,
        CharacterServiceChange::SetShipCustomName {
            name: Some("Owned ship".into()),
        },
    )?;
    change(
        &db,
        character,
        110,
        CharacterServiceChange::SetSecurity { rating: -0.25 },
    )?;
    change(
        &db,
        character,
        110,
        CharacterServiceChange::SetBounty {
            minor_units: 12_345,
        },
    )?;
    let roles = CorporationRoles {
        roles: u64::MAX,
        roles_at_hq: 1 << 63,
        ..Default::default()
    };
    let before = db.character_state_snapshot(1, character)?;
    let changed = change(
        &db,
        character,
        110,
        CharacterServiceChange::SetTitleAndRoles {
            title: "Director".into(),
            roles,
        },
    )?;
    assert!(changed.context_revision > before.context_revision);
    assert_eq!(db.adjust_account_aur(1, character, "aur-credit".into(), 250, 110)?, 250);
    assert_eq!(db.adjust_account_aur(1, character, "aur-credit".into(), 250, 110)?, 250);
    assert!(matches!(
        db.adjust_account_aur(1, character, "aur-credit".into(), 251, 110),
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        db.adjust_account_aur(1, character, "aur-overdraw".into(), -251, 110),
        Err(Error::Conflict(_))
    ));
    let current = db.character_detail_snapshot(1, character, 120, 120, rules())?;
    assert_eq!(
        (
            current.unread_mail_count,
            current.upcoming_event_count,
            current.unprocessed_notifications
        ),
        (2, 1, 1)
    );
    assert_eq!(current.petition_message, "GM reply");
    assert_eq!(current.membership.roles, roles);
    assert_eq!(current.ship_custom_name.as_deref(), Some("Owned ship"));
    assert_eq!(
        (
            current.security_rating,
            current.bounty_minor_units,
            current.aur_minor_units
        ),
        (-0.25, 12_345, 250)
    );
    change(
        &db,
        character,
        130,
        CharacterServiceChange::MarkMailRead { message_id: mail },
    )?;
    change(
        &db,
        character,
        130,
        CharacterServiceChange::CancelCalendarEvent { event_id: event },
    )?;
    change(
        &db,
        character,
        130,
        CharacterServiceChange::ProcessNotification {
            notification_id: notice,
        },
    )?;
    change(
        &db,
        character,
        130,
        CharacterServiceChange::AcknowledgePetition {
            message_id: petition,
        },
    )?;
    db.call(move|conn| {
        let tx=conn.transaction()?;
        tx.prepare_cached("INSERT INTO alliance_profiles VALUES(77,'REAL')")?.execute([])?;
        tx.prepare_cached("INSERT INTO corporation_affiliations VALUES(55,77,140,88,1)")?.execute([])?;
        tx.prepare_cached("UPDATE current_corporation_memberships SET corporation_id=55,start_filetime=140 WHERE character_id=?1")?.execute([character as i64])?;
        let origin:i64=tx.prepare_cached("SELECT corporation_id FROM character_profiles WHERE character_id=?1")?.query_row([character as i64],|r|r.get(0))?;
        assert_eq!(origin,5);
        tx.commit()?;
        Ok(())
    })?;
    db.shutdown()?;
    let db = Storage::open(&path, 4)?;
    let final_view = db.character_detail_snapshot(1, character, 150, 150, rules())?;
    assert_eq!(
        (
            final_view.unread_mail_count,
            final_view.upcoming_event_count,
            final_view.unprocessed_notifications
        ),
        (1, 0, 0)
    );
    assert_eq!(final_view.petition_message, "");
    assert_eq!(
        (
            final_view.profile.corporation_id,
            final_view.membership.start_filetime
        ),
        (55, 140)
    );
    assert_eq!(final_view.membership.roles, roles);
    assert_eq!(final_view.membership.affiliation.alliance_id, Some(77));
    assert_eq!(
        final_view
            .membership
            .affiliation
            .alliance_short_name
            .as_deref(),
        Some("REAL")
    );
    assert_eq!(final_view.membership.affiliation.war_faction_id, Some(88));
    assert_eq!(final_view.aur_minor_units, 250);
    db.shutdown()
}

#[test]
fn every_detail_domain_obeys_publication_fence_and_replacement_guards() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("fences.sqlite");
    let db = initialized(&path)?;
    let character = create(&db, "Fence Services")?;
    db.call(move|conn| {
        let tx=conn.transaction()?;
        tx.prepare_cached("INSERT INTO alliance_profiles VALUES(77,'REAL')")?.execute([])?;
        tx.prepare_cached("UPDATE corporation_affiliations SET alliance_id=77,alliance_member_start_filetime=100 WHERE corporation_id=(SELECT corporation_id FROM current_corporation_memberships WHERE character_id=?1)")?.execute([character as i64])?;
        tx.commit()?;
        Ok(())
    })?;
    let (initial, guard) = db.reserve_character_publication(1, character)?;
    let conn = Connection::open(&path)?;
    crate::character_publication::register_unfenced(&conn)?;
    conn.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA recursive_triggers=OFF;")?;
    let character = character as i64;
    for sql in [
        "UPDATE character_security SET rating=1 WHERE character_id=?1",
        "UPDATE character_bounties SET minor_units=1 WHERE character_id=?1",
        "UPDATE item_custom_names SET custom_name='changed' WHERE item_id=(SELECT active_ship_id FROM character_runtime WHERE character_id=?1)",
        "UPDATE current_corporation_memberships SET title='changed' WHERE character_id=?1",
        "UPDATE corporation_affiliations SET war_faction_id=9 WHERE corporation_id=(SELECT corporation_id FROM current_corporation_memberships WHERE character_id=?1)",
        "UPDATE alliance_profiles SET short_name='changed' WHERE alliance_id=(SELECT a.alliance_id FROM corporation_affiliations a JOIN current_corporation_memberships m ON m.corporation_id=a.corporation_id WHERE m.character_id=?1)",
        "UPDATE character_interior_placements SET world_space_id=9 WHERE character_id=?1",
        "INSERT INTO mail_deliveries VALUES(999999,?1,0,1,0)",
        "INSERT INTO calendar_events(character_id,starts_filetime,ends_filetime,visible,cancelled) VALUES(?1,200,250,1,0)",
        "INSERT INTO notification_records(character_id,event_type_id,body,created_filetime) VALUES(?1,9,'b',110)",
        "INSERT INTO petition_messages(character_id,body,created_filetime) VALUES(?1,'b',110)",
        "UPDATE character_tutorial_policy SET configured_filetime=110 WHERE character_id=?1",
        "INSERT INTO character_tutorial_events(character_id,event_type_id,occurred_filetime,policy_version) VALUES(?1,158,110,1)",
        "UPDATE account_aur_balances SET minor_units=1 WHERE account_id=(SELECT account_id FROM characters WHERE id=?1)",
        "INSERT INTO account_aur_entries VALUES('fenced', (SELECT account_id FROM characters WHERE id=?1),1,1)",
    ] {
        // Fences live in the writer, so the attempt runs there, with the same
        // relaxed pragmas the raw connection used, restored afterwards.
        let blocked = db.call(move |conn| {
            conn.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA recursive_triggers=OFF;")?;
            let blocked = conn.execute(sql, [character]).is_err();
            conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA recursive_triggers=OFF;")?;
            Ok(blocked)
        })?;
        assert!(blocked, "fence did not block {sql}");
    }
    assert!(matches!(
        db.call(move |conn| {
            conn.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([character],
            )?;
            Ok(())
        }),
        Err(Error::PublicationBusy)
    ));
    assert_eq!(db.character_state_snapshot(1, character as u64)?, initial);
    drop(guard);
    db.flush()?;
    assert!(conn.prepare_cached("INSERT OR REPLACE INTO current_corporation_memberships SELECT character_id,corporation_id,start_filetime,'replace',role_masks FROM current_corporation_memberships WHERE character_id=?1")?.execute([character]).is_err());
    assert!(
        conn.prepare_cached("UPDATE current_corporation_memberships SET rowid=99 WHERE character_id=?1")?.execute([character]
        )
        .is_err()
    );
    assert!(
        conn.prepare_cached("INSERT OR REPLACE INTO account_aur_balances VALUES(1,100,1)")?.execute([]
        )
        .is_err()
    );
    assert!(
        conn.prepare_cached("DELETE FROM character_service_initializations WHERE character_id=?1")?.execute([character]
        )
        .is_err()
    );
    conn.prepare_cached("DELETE FROM character_security WHERE character_id=?1")?.execute([character],
    )?;
    assert!(matches!(
        db.character_detail_snapshot(1, character as u64, 120, 120, rules()),
        Err(Error::IncompleteCharacterProfile)
    ));
    db.shutdown()
}

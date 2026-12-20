//! Receipt-backed docked location change. This is not an undock or jump.
use super::{Error, Result, Storage, characters, id, skills};
use crucysian_domain::skills::SkillRules;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::{collections::HashMap, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DockedDestination {
    pub station_id: u64,
    pub system_id: u64,
    pub constellation_id: u64,
    pub region_id: u64,
}
/// Where `/dsolar` can dock, held in memory (see `Storage::docked_destinations`).
pub struct DockedDestinations {
    /// Client name key to its systems.
    names: HashMap<String, Vec<u64>>,
    /// System to its docked destination, if it has an eligible NPC station.
    systems: HashMap<u64, Option<DockedDestination>>,
}
impl DockedDestinations {
    /// An exact system name in any letter case, or a system ID. Ambiguous names
    /// and systems without a nonconquerable NPC station are not found.
    pub fn resolve(&self, target: &str) -> Result<DockedDestination> {
        let system = self.resolve_system(target)?;
        self.systems.get(&system).copied().flatten().ok_or(Error::NotFound)
    }

    /// The same system lookup, including systems without NPC stations.
    pub fn resolve_system(&self, target: &str) -> Result<u64> {
        if target.trim() != target
            || target.is_empty()
            || target.len() > 128
            || target.contains('\0')
        {
            return Err(Error::Invalid("invalid system name"));
        }
        let system = match target.parse::<u64>() {
            Ok(system) => system,
            Err(_) => match self.names.get(&crucysian_domain::text::name_key(target)).map(Vec::as_slice) {
                Some([system]) => *system,
                _ => return Err(Error::NotFound),
            },
        };
        self.systems.contains_key(&system).then_some(system).ok_or(Error::NotFound)
    }
}
#[derive(Clone, Copy)]
pub struct RelocationRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub expected_data_revision: u64,
    pub destination: DockedDestination,
    pub now_filetime: u64,
    pub at_sim_time: i64,
}
pub enum RelocationPreview {
    SettlementPending {
        snapshot: skills::SkillSnapshot,
        data_revision: u64,
    },
    Ready {
        profile: super::CharacterStateSnapshot,
        /// The settled skills, when settlement had anything to look at (a skill
        /// in training or a delivered frontier). A move requiring only a
        /// deadline can also return None when nothing needs settlement.
        skills: Option<skills::SkillSnapshot>,
    },
}
pub struct RelocationExecution<P> {
    pub profile: super::CharacterStateSnapshot,
    pub publication: super::character_publication::CharacterPublicationGuard,
    pub prepared: P,
    /// The moved pilot's dogma inputs, read in the move's own transaction.
    pub dogma_input: Option<super::dogma::DogmaInputRevision>,
}

/// One shared settlement boundary for docked relocation and ship boarding.
/// An existing frontier must be delivered before a new settlement is admitted.
/// The same preview where `on` allows: on a reader, `None` when settlement has work
/// only the writer may do.
pub(super) fn preview_skill_settlement_on(
    tx: &Transaction<'_>,
    request: skills::SkillRequest,
    rules: &SkillRules,
    evaluator: Option<Arc<dyn super::dogma::DogmaTransitionEvaluator>>,
    on: skills::Settlement,
) -> Result<Option<(skills::SkillSnapshot, bool)>> {
    let character = id(request.character_id)?;
    let last: i64 = tx.prepare_cached("SELECT last_settled FROM character_skill_state WHERE character_id=?1")?.query_row([character],
        |row| row.get(0),
    )?;
    if last > id(request.now_filetime)? {
        return Err(Error::Conflict("skill settlement advanced"));
    }
    let pending = || -> Result<bool> {
        Ok(tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0)")?.query_row([character],
            |row| row.get(0),
        )?)
    };
    if pending()? {
        return Ok(Some((
            skills::current_snapshot_in_transaction(tx, request, rules, evaluator.as_ref())?,
            true,
        )));
    }
    let Some(settled) = skills::settled_snapshot_on(tx, request, rules, evaluator, on)? else {
        return Ok(None);
    };
    Ok(Some((settled, pending()?)))
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE docked_relocation_receipts(operation TEXT PRIMARY KEY,character_id INTEGER NOT NULL REFERENCES characters(id),ship_id INTEGER NOT NULL REFERENCES items(id),old_station INTEGER NOT NULL,new_station INTEGER NOT NULL,new_system INTEGER NOT NULL,new_constellation INTEGER NOT NULL,new_region INTEGER NOT NULL,old_context INTEGER NOT NULL,new_context INTEGER NOT NULL,old_data INTEGER NOT NULL,new_data INTEGER NOT NULL,at_filetime INTEGER NOT NULL,at_sim_time INTEGER NOT NULL,UNIQUE(character_id,new_context));
      CREATE TABLE docked_relocation_permits(character_id INTEGER PRIMARY KEY REFERENCES characters(id),ship_id INTEGER NOT NULL REFERENCES items(id),old_station INTEGER NOT NULL,new_station INTEGER NOT NULL CHECK(old_station<>new_station));
      CREATE TRIGGER docked_relocation_no_update BEFORE UPDATE ON docked_relocation_receipts BEGIN SELECT RAISE(ABORT,'relocation receipt immutable'); END;
      CREATE TRIGGER docked_relocation_no_delete BEFORE DELETE ON docked_relocation_receipts BEGIN SELECT RAISE(ABORT,'relocation receipt immutable'); END;
      CREATE TRIGGER docked_relocation_no_replace BEFORE INSERT ON docked_relocation_receipts WHEN EXISTS(SELECT 1 FROM docked_relocation_receipts WHERE operation=NEW.operation OR (character_id=NEW.character_id AND new_context=NEW.new_context)) BEGIN SELECT RAISE(ABORT,'relocation receipt already exists'); END;
      CREATE TRIGGER docked_relocation_permit_valid BEFORE INSERT ON docked_relocation_permits WHEN NOT EXISTS(SELECT 1 FROM character_runtime r JOIN items i ON i.id=r.active_ship_id JOIN item_metadata m ON m.item_id=i.id WHERE r.character_id=NEW.character_id AND r.context_valid=1 AND r.station_id=NEW.old_station AND r.active_ship_id=NEW.ship_id AND i.owner_id=r.character_id AND i.location_id=r.station_id AND i.quantity=1 AND (m.flag_id=4 OR (m.flag_id=0 AND i.type_id=670)) AND m.encoded_singleton=1) BEGIN SELECT RAISE(ABORT,'relocation requires owned active ship'); END;
      CREATE TRIGGER invalidate_item_metadata AFTER UPDATE OF type_id,owner_id,location_id,quantity ON items WHEN (NEW.type_id<>OLD.type_id OR NEW.owner_id<>OLD.owner_id OR NEW.location_id<>OLD.location_id OR NEW.quantity<>OLD.quantity) AND NOT EXISTS(SELECT 1 FROM docked_relocation_permits p WHERE p.ship_id=OLD.id AND p.character_id=OLD.owner_id AND p.old_station=OLD.location_id AND p.new_station=NEW.location_id AND NEW.type_id=OLD.type_id AND NEW.owner_id=OLD.owner_id AND NEW.quantity=OLD.quantity) AND NOT EXISTS(SELECT 1 FROM space_transition_permits s WHERE s.ship_id=OLD.id AND s.character_id=OLD.owner_id AND s.old_location=OLD.location_id AND s.new_location=NEW.location_id AND NEW.type_id=OLD.type_id AND NEW.owner_id=OLD.owner_id AND NEW.quantity=OLD.quantity) BEGIN DELETE FROM item_metadata WHERE item_id=NEW.id; END;
      CREATE TRIGGER runtime_item_update AFTER UPDATE OF type_id,owner_id,location_id,quantity ON items WHEN NEW.type_id<>OLD.type_id OR NEW.owner_id<>OLD.owner_id OR NEW.location_id<>OLD.location_id OR NEW.quantity<>OLD.quantity BEGIN
        UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id IN(OLD.owner_id,NEW.owner_id,OLD.location_id,NEW.location_id) OR active_ship_id IN(OLD.id,OLD.location_id,NEW.location_id);
        UPDATE character_runtime SET context_valid=0,context_revision=context_revision+1,data_revision=data_revision+1 WHERE active_ship_id=OLD.id AND NOT EXISTS(SELECT 1 FROM docked_relocation_permits p WHERE p.ship_id=OLD.id AND p.character_id=OLD.owner_id AND p.old_station=OLD.location_id AND p.new_station=NEW.location_id AND NEW.type_id=OLD.type_id AND NEW.owner_id=OLD.owner_id AND NEW.quantity=OLD.quantity) AND NOT EXISTS(SELECT 1 FROM space_transition_permits s WHERE s.ship_id=OLD.id AND s.character_id=OLD.owner_id AND s.old_location=OLD.location_id AND s.new_location=NEW.location_id AND NEW.type_id=OLD.type_id AND NEW.owner_id=OLD.owner_id AND NEW.quantity=OLD.quantity);
      END;
    "#)?;
    Ok(())
}

pub(super) fn migrate_runtime_guard(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(RUNTIME_GUARD_SCHEMA)?;
    Ok(())
}

/// Built after every receipt table it names, `space_tr_receipts` last.
const RUNTIME_GUARD_SCHEMA: &str = r#"
      CREATE TRIGGER runtime_monotonic BEFORE UPDATE ON character_runtime WHEN NEW.character_id<>OLD.character_id OR NEW.context_revision<OLD.context_revision OR NEW.data_revision<OLD.data_revision OR typeof(NEW.context_revision)<>'integer' OR typeof(NEW.data_revision)<>'integer'
       OR (NEW.context_valid>OLD.context_valid AND NOT EXISTS(
            SELECT 1 FROM character_termination_contexts t
            JOIN characters c ON c.id=t.character_id AND c.account_id=t.account_id
            JOIN items i ON i.id=OLD.active_ship_id JOIN item_metadata m ON m.item_id=i.id
            WHERE t.character_id=OLD.character_id AND t.context_revision=OLD.context_revision
              AND c.delete_prepare_time IS NULL AND NEW.context_revision=OLD.context_revision+1
              AND NOT EXISTS(SELECT 1 FROM character_terminations WHERE character_id=c.id)
              AND i.owner_id=c.id AND i.location_id=coalesce(OLD.station_id,OLD.solar_system_id)
              AND i.quantity=1 AND m.encoded_singleton=1
              AND (m.flag_id=CASE WHEN OLD.station_id IS NULL THEN 0 ELSE 4 END OR (m.flag_id=0 AND i.type_id=670))))
       OR (NEW.context_valid<>OLD.context_valid AND (NEW.context_revision<=OLD.context_revision OR NEW.data_revision<=OLD.data_revision))
       OR ((NEW.station_id IS NOT OLD.station_id OR NEW.solar_system_id<>OLD.solar_system_id OR NEW.constellation_id<>OLD.constellation_id OR NEW.region_id<>OLD.region_id) AND NOT EXISTS(SELECT 1 FROM pod_loss_receipts x JOIN items i ON i.id=x.new_ship_id JOIN item_metadata m ON m.item_id=i.id WHERE x.character_id=OLD.character_id AND x.old_ship_id=OLD.active_ship_id AND x.new_ship_id=NEW.active_ship_id AND OLD.station_id IS NULL AND x.old_system=OLD.solar_system_id AND x.new_station=NEW.station_id AND x.new_system=NEW.solar_system_id AND x.new_constellation=NEW.constellation_id AND x.new_region=NEW.region_id AND OLD.context_valid=1 AND NEW.context_valid=1 AND x.old_context=OLD.context_revision AND x.new_context=NEW.context_revision AND NEW.context_revision=OLD.context_revision+1 AND x.new_data=NEW.data_revision AND NEW.data_revision>OLD.data_revision AND i.owner_id=OLD.character_id AND i.location_id=NEW.station_id AND i.type_id=670 AND i.quantity=1 AND m.flag_id=4 AND m.encoded_singleton=1) AND (NEW.active_ship_id<>OLD.active_ship_id OR OLD.context_valid<>1 OR NEW.context_valid<>1 OR NEW.context_revision<>OLD.context_revision+1 OR NEW.data_revision<=OLD.data_revision OR NOT EXISTS(SELECT 1 FROM docked_relocation_receipts x JOIN items i ON i.id=x.ship_id JOIN item_metadata m ON m.item_id=i.id WHERE x.character_id=OLD.character_id AND x.ship_id=OLD.active_ship_id AND x.old_station=OLD.station_id AND x.new_station=NEW.station_id AND x.new_system=NEW.solar_system_id AND x.new_constellation=NEW.constellation_id AND x.new_region=NEW.region_id AND x.old_context=OLD.context_revision AND x.new_context=NEW.context_revision AND x.new_data=NEW.data_revision AND i.owner_id=OLD.character_id AND i.location_id=NEW.station_id AND i.quantity=1 AND (m.flag_id=4 OR (m.flag_id=0 AND i.type_id=670)) AND m.encoded_singleton=1) AND NOT EXISTS(SELECT 1 FROM space_transition_receipts x JOIN items i ON i.id=x.ship_id JOIN item_metadata m ON m.item_id=i.id WHERE x.character_id=OLD.character_id AND x.ship_id=OLD.active_ship_id AND x.old_station IS OLD.station_id AND x.new_station IS NEW.station_id AND (x.old_station IS NULL)<>(x.new_station IS NULL) AND x.solar_system_id=OLD.solar_system_id AND NEW.solar_system_id=OLD.solar_system_id AND NEW.constellation_id=OLD.constellation_id AND NEW.region_id=OLD.region_id AND x.old_context=OLD.context_revision AND x.new_context=NEW.context_revision AND x.new_data=NEW.data_revision AND i.owner_id=OLD.character_id AND i.location_id=coalesce(NEW.station_id,NEW.solar_system_id) AND i.quantity=1 AND m.flag_id=(CASE WHEN NEW.station_id IS NULL THEN 0 ELSE 4 END) AND m.encoded_singleton=1) AND NOT EXISTS(
            SELECT 1 FROM space_tr_receipts x JOIN items i ON i.id=x.ship_id
                JOIN item_metadata m ON m.item_id=i.id
            WHERE x.character_id=OLD.character_id AND x.ship_id=OLD.active_ship_id
                AND x.old_station IS OLD.station_id AND x.new_station IS NEW.station_id
                AND x.old_system=OLD.solar_system_id AND x.new_system=NEW.solar_system_id
                AND x.new_constellation=NEW.constellation_id AND x.new_region=NEW.region_id
                AND x.old_context=OLD.context_revision AND x.new_context=NEW.context_revision
                AND x.new_data=NEW.data_revision AND i.owner_id=OLD.character_id
                AND i.location_id=coalesce(NEW.station_id,NEW.solar_system_id) AND i.quantity=1
                AND m.flag_id=(CASE WHEN NEW.station_id IS NULL THEN 0 ELSE 4 END)
                AND m.encoded_singleton=1) AND NOT EXISTS(SELECT 1 FROM space_jump_receipts x JOIN items i ON i.id=x.ship_id JOIN item_metadata m ON m.item_id=i.id WHERE x.character_id=OLD.character_id AND x.ship_id=OLD.active_ship_id AND OLD.station_id IS NULL AND NEW.station_id IS NULL AND x.old_system=OLD.solar_system_id AND x.new_system=NEW.solar_system_id AND x.new_constellation=NEW.constellation_id AND x.new_region=NEW.region_id AND x.old_context=OLD.context_revision AND x.new_context=NEW.context_revision AND x.new_data=NEW.data_revision AND i.owner_id=OLD.character_id AND i.location_id=NEW.solar_system_id AND i.quantity=1 AND m.flag_id=0 AND m.encoded_singleton=1)))
       OR (NEW.active_ship_id<>OLD.active_ship_id AND NOT EXISTS(SELECT 1 FROM pod_loss_receipts x JOIN items i ON i.id=x.new_ship_id JOIN item_metadata m ON m.item_id=i.id WHERE x.character_id=OLD.character_id AND x.old_ship_id=OLD.active_ship_id AND x.new_ship_id=NEW.active_ship_id AND OLD.station_id IS NULL AND x.old_system=OLD.solar_system_id AND x.new_station=NEW.station_id AND x.new_system=NEW.solar_system_id AND x.new_constellation=NEW.constellation_id AND x.new_region=NEW.region_id AND OLD.context_valid=1 AND NEW.context_valid=1 AND x.old_context=OLD.context_revision AND x.new_context=NEW.context_revision AND NEW.context_revision=OLD.context_revision+1 AND x.new_data=NEW.data_revision AND NEW.data_revision>OLD.data_revision AND i.owner_id=OLD.character_id AND i.location_id=NEW.station_id AND i.type_id=670 AND i.quantity=1 AND m.flag_id=4 AND m.encoded_singleton=1) AND NOT EXISTS(SELECT 1 FROM ship_loss_receipts x JOIN items i ON i.id=x.new_ship_id JOIN item_metadata m ON m.item_id=i.id WHERE x.character_id=OLD.character_id AND x.old_ship_id=OLD.active_ship_id AND x.new_ship_id=NEW.active_ship_id AND OLD.station_id IS NULL AND NEW.station_id IS NULL AND x.solar_system_id=OLD.solar_system_id AND OLD.context_valid=1 AND NEW.context_valid=1 AND x.old_context=OLD.context_revision AND x.new_context=NEW.context_revision AND NEW.context_revision=OLD.context_revision+1 AND x.new_data=NEW.data_revision AND NEW.data_revision>OLD.data_revision AND i.owner_id=OLD.character_id AND i.location_id=OLD.solar_system_id AND i.type_id=670 AND i.quantity=1 AND m.flag_id=0 AND m.encoded_singleton=1) AND (OLD.context_valid<>1 OR NEW.context_valid<>1 OR NEW.context_revision<>OLD.context_revision+1 OR NEW.data_revision<=OLD.data_revision OR NOT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id JOIN docked_ship_initializations s ON s.ship_id=i.id AND s.character_id=OLD.character_id WHERE i.id=NEW.active_ship_id AND i.owner_id=OLD.character_id AND i.location_id=OLD.station_id AND i.quantity=1 AND (m.flag_id=4 OR (m.flag_id=0 AND i.type_id=670)) AND m.encoded_singleton=1) OR NOT EXISTS(SELECT 1 FROM docked_ship_switch_receipts r WHERE r.character_id=OLD.character_id AND r.old_ship_id=OLD.active_ship_id AND r.new_ship_id=NEW.active_ship_id AND r.old_context_revision=OLD.context_revision AND r.new_context_revision=NEW.context_revision AND r.new_data_revision=NEW.data_revision)))
       BEGIN SELECT RAISE(ABORT,'invalid runtime revision'); END;
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        characters::tests::{command, fixture, skill_manifest},
        development_commands::{CommandKind, DevelopmentCommand, ItemGrant},
        docked_ship_transitions::BoardingPublication,
        dogma::{
            DockedDogmaSnapshot, DogmaAttributeDelta, DogmaTransitionEvaluator,
            DogmaTransitionPlan,
            charges::{ChargeSpec, InitializeRookieCharges, PassiveEffectKey},
        },
    };
    struct Publication(bool);
    impl BoardingPublication for Publication {
        fn committed(&mut self) {
            self.0 = true;
        }
    }
    struct Evaluator;
    impl DogmaTransitionEvaluator for Evaluator {
        fn evaluate(
            &self,
            before: &DockedDogmaSnapshot,
            after: &DockedDogmaSnapshot,
        ) -> Result<DogmaTransitionPlan> {
            Ok(DogmaTransitionPlan {
                charges: vec![ChargeSpec {
                    charge_attribute: 18,
                    capacity_attribute: 482,
                    recharge_attribute: 55,
                    capacity: 100.0,
                    recharge_millis: 1000.0,
                }],
                passive_effects: vec![PassiveEffectKey {
                    item_id: after.profile.character_id,
                    effect_id: 7,
                }],
                attribute_deltas: before
                    .skills
                    .skills
                    .iter()
                    .filter_map(|old| {
                        let new = after
                            .skills
                            .skills
                            .iter()
                            .find(|item| item.item_id == old.item_id)?;
                        (old.skill_points != new.skill_points).then_some(DogmaAttributeDelta {
                            item_id: old.item_id,
                            attribute_id: 276,
                            old_value: old.skill_points,
                            new_value: new.skill_points,
                        })
                    })
                    .collect(),
                item_changes: vec![],
                offline_modules: vec![],
            })
        }
    }
    #[test]
    fn relocation_preserves_hull_cargo_training_and_rolls_back_on_failed_publication() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("relocation.sqlite"))?;
        let made = db.create_character_transaction(command(1, "Relocation Pilot", 1))?;
        let character = made.character_id;
        let rules = Arc::clone(skill_manifest().rules());
        let first = db.character_state_snapshot(1, character)?;
        let skill_request = skills::SkillRequest {
            account_id: 1,
            character_id: character,
            now_filetime: 1,
            at_sim_time: 100,
            expected_context_revision: Some(first.context_revision),
        };
        let initial = db.current_skills_snapshot(skill_request, Arc::clone(&rules))?;
        // Three queued levels: each level's end gives settlement real work, a completion.
        let queued = db.replace_skill_queue(
            skills::QueueUpdate {
                request: skill_request,
                expected_revision: initial.revision,
                queue: (2..=4)
                    .map(|target_level| skills::QueueEntry {
                        type_id: 3300,
                        target_level,
                    })
                    .collect(),
            },
            Arc::clone(&rules),
        )?;
        let level_two_ends = queued.training.as_ref().map(|t| t.ends).unwrap();
        let events = db.pending_skill_events(1, character, 16)?;
        db.ack_skill_events(1, character, events.last().unwrap().id)?;
        let first = db.character_state_snapshot(1, character)?;
        db.begin_simulation_clock(100)?;
        db.initialize_rookie_charges(InitializeRookieCharges {
            account_id: 1,
            character_id: character,
            expected_context_revision: first.context_revision,
            expected_data_revision: first.data_revision,
            at_sim_time: 100,
            charges: vec![ChargeSpec {
                charge_attribute: 18,
                capacity_attribute: 482,
                recharge_attribute: 55,
                capacity: 100.0,
                recharge_millis: 1000.0,
            }],
            passive_effects: vec![PassiveEffectKey {
                item_id: character,
                effect_id: 7,
            }],
        })?;
        let evaluator: Arc<dyn DogmaTransitionEvaluator> = Arc::new(Evaluator);
        db.register_dogma_transition_evaluator(&evaluator)?;
        let ship = made.ship_item_id;
        let (hangar,cargo)=db.call(move|conn|{let tx=conn.transaction()?;
            tx.execute_batch("CREATE TABLE static_cache_1400011(solarSystemID INTEGER,solarSystemName TEXT,constellationID INTEGER); CREATE TABLE static_cache_1400010(constellationID INTEGER,regionID INTEGER); CREATE TABLE static_npcStations(stationID INTEGER,solarSystemID INTEGER,isConquerable INTEGER); INSERT INTO static_cache_1400011 VALUES(701,'Target System',801); INSERT INTO static_cache_1400010 VALUES(801,901); INSERT INTO static_npcStations VALUES(603,701,0),(602,701,0); INSERT INTO static_table_registry VALUES('cache_1400011','static_cache_1400011',1),('cache_1400010','static_cache_1400010',1),('npcStations','static_npcStations',2);")?;
            let ids=characters::StaticIdCheck::load(&tx)?;let hangar=characters::allocate_skill_item(&tx,&ids)?;let cargo=characters::allocate_skill_item(&tx,&ids)?;
            tx.prepare_cached("INSERT INTO items VALUES(?1,99,?2,6,2),(?3,99,?2,?4,3)")?.execute(params![hangar,id(character)?,cargo,id(ship)?])?;
            tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,4,0),(?2,5,0)")?.execute(params![hangar,cargo])?;tx.commit()?;Ok((hangar as u64,cargo as u64))})?;
        let destinations = db.docked_destinations()?;
        let destination = destinations.resolve("target system")?;
        assert_eq!(destination.station_id, 602);
        assert_eq!(destinations.resolve("701")?, destination);
        assert!(matches!(destinations.resolve("no such system"), Err(Error::NotFound)));
        let grant_profile = db.character_state_snapshot(1, character)?;
        let target = db
            .execute_development_command(
                DevelopmentCommand {
                    server_nonce: [9; 16],
                    account_id: 1,
                    character_id: character,
                    expected_context_revision: grant_profile.context_revision,
                    actor_roles: crucysian_domain::roles::ROLE_ADMIN,
                    catalog_generation: grant_profile.catalog_generation,
                    catalog_manifest_sha256: grant_profile.catalog_manifest_sha256,
                    effective_filetime: 1,
                    kind: CommandKind::GrantItems {
                        items: vec![ItemGrant {
                            type_id: 9858,
                            quantity: 1,
                            assembled: true,
                        }],
                    },
                },
                |_| Ok(()),
            )
            .map_err(|_| Error::Invalid("fixture issuance failed"))?
            .receipt
            .new_items[0]
            .item
            .id;
        let before = db.character_state_snapshot(1, character)?;
        let mut request = RelocationRequest {
            account_id: 1,
            character_id: character,
            expected_context_revision: before.context_revision,
            expected_data_revision: before.data_revision,
            destination,
            now_filetime: level_two_ends + 1,
            at_sim_time: 10_000_100,
        };
        let settlement_revision = match db.preview_docked_relocation(request, Arc::clone(&rules))? {
            RelocationPreview::SettlementPending { data_revision, .. } => data_revision,
            _ => panic!("expected settlement frontier"),
        };
        let pending = db
            .pending_dogma_transition(1, character, before.context_revision)?
            .expect("a completed level requires publication");
        assert!(
            pending
                .deltas
                .iter()
                .any(|delta| delta.attribute_id == 276 && delta.new_value > delta.old_value)
        );
        let after_settlement = db.character_state_snapshot(1, character)?;
        assert_eq!(settlement_revision, after_settlement.data_revision);
        request.expected_data_revision = settlement_revision;
        let mut ship_request = super::super::docked_ship_transitions::DockedShipRequest {
            account_id: 1,
            character_id: character,
            expected_context_revision: before.context_revision,
            expected_data_revision: after_settlement.data_revision,
            old_ship_id: ship,
            new_ship_id: target,
            now_filetime: request.now_filetime,
            at_sim_time: request.at_sim_time,
        };
        match db.preview_docked_ship(ship_request, Arc::clone(&rules))? {
            super::super::docked_ship_transitions::BoardingPreview::SettlementPending {
                data_revision,
                ..
            } => assert_eq!(data_revision, settlement_revision),
            _ => panic!("expected existing frontier"),
        }
        // The completion's skill events are delivered ahead of its dogma transition.
        let completed = db.pending_skill_events(1, character, 16)?;
        db.ack_skill_events(1, character, completed.last().unwrap().id)?;
        db.acknowledge_dogma_transition(
            1,
            character,
            before.context_revision,
            pending.event_id,
            pending.data_revision,
        )?;
        assert!(!db.docked_dogma_pending(1, character, before.context_revision)?);
        let after_ack = db.character_state_snapshot(1, character)?;
        assert_eq!(after_ack.data_revision, settlement_revision);
        assert!(matches!(
            db.preview_docked_ship(ship_request, Arc::clone(&rules))?,
            super::super::docked_ship_transitions::BoardingPreview::Ready { .. }
        ));
        let skills = match db.preview_docked_relocation(request, Arc::clone(&rules))? {
            RelocationPreview::Ready {
                skills: Some(skills),
                ..
            } => skills,
            _ => panic!("expected a settled training pilot"),
        };
        assert!(skills.training.is_some());
        // A later authority change must not be adopted by a request carrying
        // the earlier fixed simulation time, even after its frontier drains.
        db.call(move |conn| {
            conn.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([id(character)?],
            )?;
            Ok(())
        })?;
        assert!(matches!(
            db.preview_docked_relocation(request, Arc::clone(&rules)),
            Err(Error::Conflict(_))
        ));
        assert!(matches!(
            db.preview_docked_ship(ship_request, Arc::clone(&rules)),
            Err(Error::Conflict(_))
        ));
        let current = db.character_state_snapshot(1, character)?;
        request.expected_data_revision = current.data_revision;
        let ready = match db.preview_docked_relocation(request, Arc::clone(&rules))? {
            RelocationPreview::Ready { profile, .. } => profile,
            _ => panic!("unexpected pending settlement"),
        };
        let settled_points = skills.total_skill_points();
        let result = db.commit_docked_relocation(
            request,
            ready.clone(),
            [1; 16],
            |_, _| -> Result<Publication> { Err(Error::Conflict("publication unavailable")) },
        );
        assert!(result.is_err());
        assert_eq!(db.character_state_snapshot(1, character)?, ready);
        let execution = db.commit_docked_relocation(
            request,
            ready.clone(),
            [2; 16],
            |_, _| Ok(Publication(false)),
        )?;
        assert!(execution.prepared.0);
        assert_eq!(execution.profile.station_id, Some(602));
        assert_eq!(execution.profile.ship_item_id, ship);
        assert_eq!(
            execution.profile.context_revision,
            ready.context_revision + 1
        );
        drop(execution.publication);
        let (h, c, s): (i64, i64, i64) = db.call(move |conn| {
            Ok((
                conn.prepare_cached("SELECT location_id FROM items WHERE id=?1")?.query_row([id(hangar)?],
                    |r| r.get(0),
                )?,
                conn.prepare_cached("SELECT location_id FROM items WHERE id=?1")?.query_row([id(cargo)?],
                    |r| r.get(0),
                )?,
                conn.prepare_cached("SELECT location_id FROM items WHERE id=?1")?.query_row([id(ship)?],
                    |r| r.get(0),
                )?,
            ))
        })?;
        assert_eq!((h, c, s), (6, ship as i64, 602));
        let after_request = skills::SkillRequest {
            expected_context_revision: Some(ready.context_revision + 1),
            now_filetime: skills.training.as_ref().map(|t| t.ends).unwrap() + 1,
            at_sim_time: 20_000_100,
            ..skill_request
        };
        let advanced = db.skills_snapshot(after_request, rules)?;
        assert!(advanced.training.is_some());
        assert!(advanced.total_skill_points() > settled_points);
        let advanced_profile = db.character_state_snapshot(1, character)?;
        ship_request.expected_context_revision = advanced_profile.context_revision;
        ship_request.expected_data_revision = advanced_profile.data_revision;
        assert!(matches!(
            db.preview_docked_ship(ship_request, Arc::clone(skill_manifest().rules())),
            Err(Error::Conflict("skill settlement advanced"))
        ));
        let charge = db.dogma_charge_snapshot(1, character, ready.context_revision + 1)?;
        assert_eq!(charge.samples[0].spec.capacity, 100.0);
        db.shutdown()?;
        Ok(())
    }
}

fn destination(tx: &Transaction<'_>, system: u64) -> Result<DockedDestination> {
    let row:Option<(i64,i64,i64,i64)>=tx.prepare_cached("SELECT n.stationID,s.solarSystemID,s.constellationID,c.regionID FROM static_cache_1400011 s JOIN static_cache_1400010 c ON c.constellationID=s.constellationID JOIN static_npcStations n ON n.solarSystemID=s.solarSystemID WHERE s.solarSystemID=?1 AND n.isConquerable=0 ORDER BY n.stationID LIMIT 1")?.query_row([id(system)?],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    let (station, system, constellation, region) = row.ok_or(Error::NotFound)?;
    if [station, system, constellation, region]
        .iter()
        .any(|v| *v <= 0)
    {
        return Err(Error::Integrity("invalid target map hierarchy".into()));
    }
    Ok(DockedDestination {
        station_id: station as u64,
        system_id: system as u64,
        constellation_id: constellation as u64,
        region_id: region as u64,
    })
}

impl Storage {
    /// Bounded readiness check; event payloads remain owned by the pump.
    pub fn docked_dogma_pending(
        &self,
        account_id: u64,
        character_id: u64,
        context_revision: u64,
    ) -> Result<bool> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let character = id(character_id)?;
            let profile = characters::snapshot_in_transaction(&tx, id(account_id)?, character)?;
            if profile.context_revision != context_revision {
                return Err(Error::Conflict("selected dogma context changed"));
            }
            let pending = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0)")?.query_row([character],
                |row| row.get(0),
            )?;
            tx.commit()?;
            Ok(pending)
        })
    }
    /// Every system's docked destination, read once from the verified static
    /// publication (a running server never replaces it): the system and its
    /// lowest-ID nonconquerable NPC station, the same rows `destination` reads.
    pub fn docked_destinations(&self) -> Result<DockedDestinations> {
        self.read(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let complete:i64=tx.prepare_cached("SELECT count(*) FROM static_table_registry WHERE row_count>0 AND ((source_name='npcStations' AND table_name='static_npcStations') OR (source_name='cache_1400010' AND table_name='static_cache_1400010') OR (source_name='cache_1400011' AND table_name='static_cache_1400011'))")?.query_row([],|r|r.get(0))?;
            if complete != 3 {
                return Err(Error::IncompleteCharacterProfile);
            }
            let mut names = HashMap::<String, Vec<u64>>::new();
            {
                let mut q = tx.prepare("SELECT solarSystemID,solarSystemName FROM static_cache_1400011")?;
                let mut rows = q.query([])?;
                while let Some(row) = rows.next()? {
                    let (system, name): (i64, Option<String>) = (row.get(0)?, row.get(1)?);
                    if let (Ok(system), Some(name)) = (u64::try_from(system), name) {
                        names.entry(crucysian_domain::text::name_key(&name)).or_default().push(system);
                    }
                }
            }
            let mut systems = HashMap::new();
            {
                let mut q = tx.prepare("SELECT s.solarSystemID,(SELECT n.stationID FROM static_npcStations n WHERE n.solarSystemID=s.solarSystemID AND n.isConquerable=0 ORDER BY n.stationID LIMIT 1),s.constellationID,c.regionID FROM static_cache_1400011 s JOIN static_cache_1400010 c ON c.constellationID=s.constellationID")?;
                let mut rows = q.query([])?;
                while let Some(row) = rows.next()? {
                    let (system, station, constellation, region): (i64, Option<i64>, i64, i64) =
                        (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
                    if [system, constellation, region].iter().any(|&v| v <= 0) {
                        continue;
                    }
                    let value = station.filter(|&station| station > 0)
                        .map(|station| DockedDestination {
                            station_id: station as u64,
                            system_id: system as u64,
                            constellation_id: constellation as u64,
                            region_id: region as u64,
                        });
                    systems.insert(system as u64, value);
                }
            }
            tx.commit()?;
            Ok(DockedDestinations { names, systems })
        })
    }
    pub fn preview_docked_relocation(
        &self,
        request: RelocationRequest,
        rules: Arc<SkillRules>,
    ) -> Result<RelocationPreview> {
        let evaluator = self.dogma_transition_evaluator()?;
        let skill_request=skills::SkillRequest{account_id:request.account_id,character_id:request.character_id,now_filetime:request.now_filetime,at_sim_time:request.at_sim_time,expected_context_revision:Some(request.expected_context_revision)};
        self.read_settled_skills(skill_request,Arc::clone(&rules),move|tx,on| {
            let character=id(request.character_id)?;
            let before=characters::snapshot_in_transaction(tx,id(request.account_id)?,character)?;
            if before.context_revision!=request.expected_context_revision||before.data_revision!=request.expected_data_revision||before.station_id==Some(request.destination.station_id)||request.at_sim_time<=0{return Err(Error::Conflict("relocation context changed or destination unchanged"));}
            if destination(tx,request.destination.system_id)?!=request.destination {return Err(Error::Conflict("relocation map changed"));}
            context_change_preview(tx,skill_request,&rules,evaluator.clone(),before,on,SkillView::Snapshot)
        })
    }
}

pub(super) enum SkillView {
    Snapshot,
    Deadline,
}

/// The checks and skill settlement every context change (a docked relocation, an
/// undock or a dock) shares before its commit: no reprocessing or bulk inventory
/// work may be open, and training is settled up to the change.
pub(super) fn context_change_preview(
    tx: &Transaction<'_>,
    skill_request: skills::SkillRequest,
    rules: &SkillRules,
    evaluator: Option<Arc<dyn super::dogma::DogmaTransitionEvaluator>>,
    before: super::CharacterStateSnapshot,
    on: skills::Settlement,
    view: SkillView,
) -> Result<Option<RelocationPreview>> {
    let request = skill_request;
    let character = id(request.character_id)?;
            super::reprocessing::require_no_incomplete_reprocessing(tx,character)?;
            let busy:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM development_bulk_operations p WHERE p.character_id=?1 AND (SELECT count(*) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce)<p.chunk_count) OR EXISTS(SELECT 1 FROM inventory_trash_pending WHERE character_id=?1)")?.query_row([character],|r|r.get(0))?;
            if busy{return Err(Error::Conflict("pending inventory transition"));}
            // Settlement acts only on training, and only after any pending frontier is
            // delivered: with neither, reading every skill would settle and report nothing.
            let (training,pending):(bool,bool)=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM active_skill_training WHERE character_id=?1),EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0)")?.query_row([character],|r|Ok((r.get(0)?,r.get(1)?)))?;
            if !training&&!pending&&!skills::booster_due(tx,character,request.now_filetime)? {
                let last:i64=tx.prepare_cached("SELECT last_settled FROM character_skill_state WHERE character_id=?1")?.query_row([character],|r|r.get(0))?;
                if last>id(request.now_filetime)?{return Err(Error::Conflict("skill settlement advanced"));}
                return Ok(Some(RelocationPreview::Ready{profile:before,skills:None}));
            }
            // A normal flight change exposes no fractional SP. Rehearse
            // only what could change a level before allowing the move.
            // A due completion/booster still goes through the writer and
            // the existing ordered notification barrier.
            if !pending && on == skills::Settlement::Read && matches!(view, SkillView::Deadline) {
                let last: i64 = tx.prepare_cached("SELECT last_settled FROM character_skill_state WHERE character_id=?1")?
                    .query_row([character], |r| r.get(0))?;
                if last > id(request.now_filetime)? {
                    return Err(Error::Conflict("skill settlement advanced"));
                }
                return Ok(match skills::training_wake(tx, request, rules, evaluator.as_ref())? {
                    skills::TrainingWake::Idle(_) => Some(RelocationPreview::Ready { profile: before, skills: None }),
                    skills::TrainingWake::Settle => None,
                });
            }
            let Some((settled,pending))=preview_skill_settlement_on(tx,skill_request,rules,evaluator,on)? else {return Ok(None)};
            if pending {let data_revision=characters::snapshot_in_transaction(tx,id(request.account_id)?,character)?.data_revision;return Ok(Some(RelocationPreview::SettlementPending{snapshot:settled,data_revision}));}
            let profile=characters::snapshot_in_transaction(tx,id(request.account_id)?,character)?;Ok(Some(RelocationPreview::Ready{profile,skills:Some(settled)}))
}

impl Storage {
    /// The callback prepares the ordered selected-session handoff before the
    /// same writer commits. An armed failed publication must close its stream.
    pub fn commit_docked_relocation<P, F>(
        &self,
        request: RelocationRequest,
        expected: super::CharacterStateSnapshot,
        operation: [u8; 16],
        prepare: F,
    ) -> Result<RelocationExecution<P>>
    where
        P: super::docked_ship_transitions::BoardingPublication,
        F: FnOnce(&super::CharacterStateSnapshot, Option<u64>) -> Result<P>
            + Send
            + 'static,
    {
        if operation == [0; 16] {
            return Err(Error::Invalid("invalid relocation operation"));
        }
        let resources = self.publication_resources()?;
        let (profile,token,prepared,dogma_input)=self.call(move|conn|{let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let account=id(request.account_id)?;let character=id(request.character_id)?;
            let before=characters::snapshot_in_transaction(&tx,account,character)?;
            if before!=expected||before.context_revision!=request.expected_context_revision||before.station_id==Some(request.destination.station_id)||destination(&tx,request.destination.system_id)?!=request.destination{return Err(Error::Conflict("relocation snapshot changed"));}
            super::reprocessing::require_no_incomplete_reprocessing(&tx,character)?;
            let blocked:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0) OR EXISTS(SELECT 1 FROM development_bulk_operations p WHERE p.character_id=?1 AND (SELECT count(*) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce)<p.chunk_count) OR EXISTS(SELECT 1 FROM inventory_trash_pending WHERE character_id=?1)")?.query_row([character],|r|r.get(0))?;
            if blocked{return Err(Error::PendingDogmaTransition);}
            // The move leaves every skill as it is; the publication needs only when
            // settlement next has work (a training end or booster expiry), and
            // `before == expected` already proved the context and data the preview settled.
            let wake=skills::next_wake(&tx,character)?;
            let ship=id(before.ship_item_id)?;let old=id(before.docked_station()?)?;let new=id(request.destination.station_id)?;
            tx.prepare_cached("INSERT INTO docked_relocation_permits VALUES(?1,?2,?3,?4)")?.execute(params![character,ship,old,new])?;
            if tx.prepare_cached("UPDATE items SET location_id=?2 WHERE id=?1 AND owner_id=?3 AND location_id=?4 AND quantity=1")?.execute(params![ship,new,character,old])?!=1{return Err(Error::Conflict("active ship moved"));}
            let op=format!("relocate_{}",operation.iter().map(|b|format!("{b:02x}")).collect::<String>());
            tx.prepare_cached("INSERT INTO item_moves VALUES(?1,?2,?3,?4,?3,?5)")?.execute(params![op,ship,character,old,new])?;
            tx.prepare_cached("INSERT INTO item_move_metadata VALUES(?1,?2,1,1,4,4)")?.execute(params![op,id(before.ship_type_id)?])?;
            let current_data:i64=tx.prepare_cached("SELECT data_revision FROM character_runtime WHERE character_id=?1")?.query_row([character],|r|r.get(0))?;
            let next_data=current_data.checked_add(1).ok_or(Error::Invalid("relocation data revision overflow"))?;
            let next_context=id(before.context_revision.checked_add(1).ok_or(Error::Invalid("relocation context overflow"))?)?;
            tx.prepare_cached("INSERT INTO docked_relocation_receipts VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)")?.execute(params![op,character,ship,old,new,id(request.destination.system_id)?,id(request.destination.constellation_id)?,id(request.destination.region_id)?,id(before.context_revision)?,next_context,id(before.data_revision)?,next_data,id(request.now_filetime)?,request.at_sim_time])?;
            if tx.prepare_cached("UPDATE character_runtime SET station_id=?2,solar_system_id=?3,constellation_id=?4,region_id=?5,context_revision=?6,data_revision=?7 WHERE character_id=?1 AND station_id=?8 AND context_revision=?9 AND data_revision=?10")?.execute(params![character,new,id(request.destination.system_id)?,id(request.destination.constellation_id)?,id(request.destination.region_id)?,next_context,next_data,old,id(before.context_revision)?,current_data])?!=1{return Err(Error::Conflict("relocation revision changed"));}
            tx.prepare_cached("DELETE FROM docked_relocation_permits WHERE character_id=?1")?.execute([character])?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            let dogma_input=super::dogma::dogma_input_revision_in(&tx,account,character)?;
            let mut prepared=prepare(&profile,wake)?;
            let fence=super::character_publication::fence_in_transaction(&tx,character,resources)?;
            tx.commit()?;prepared.committed();Ok((profile,fence.committed(),prepared,dogma_input))
        })?;
        Ok(RelocationExecution {
            profile,
            publication: self.publication_guard(token),
            prepared,
            dogma_input,
        })
    }
}

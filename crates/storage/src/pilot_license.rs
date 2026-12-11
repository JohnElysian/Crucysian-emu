//! Atomic redemption of an actual owned Crucible pilot-license item.
use super::{Error, Result, Storage, account_profile, characters, id, inventory, skills};
use crucysian_domain::skills::SkillRules;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::sync::Arc;

const LICENSE_TYPE: u32 = 29668;
const DAYS: u64 = 30;

fn checked_item(
    tx: &Transaction<'_>,
    request: skills::SkillRequest,
    item: u64,
) -> Result<(
    super::CharacterStateSnapshot,
    inventory::InventoryItem,
    account_profile::AccountProfile,
    u64,
)> {
    let character = id(request.character_id)?;
    let profile = characters::snapshot_in_transaction(tx, id(request.account_id)?, character)?;
    if request.expected_context_revision != Some(profile.context_revision)
        || profile.delete_prepare_time.is_some_and(|v| v > 0)
    {
        return Err(Error::Conflict("license selected context changed"));
    }
    let item = {
        let mut q=tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton FROM items i JOIN item_metadata m ON m.item_id=i.id JOIN world_ids w ON w.id=i.id AND w.kind='item' WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3 AND i.type_id=29668 AND m.flag_id=4 AND m.encoded_singleton=0 AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones t WHERE t.item_id=i.id) AND NOT EXISTS(SELECT 1 FROM items child WHERE child.location_id=i.id)")?;
        let mut rows = q.query(params![id(item)?, character, id(profile.docked_station()?)?])?;
        inventory::decode_item(
            rows.next()?.ok_or(Error::NotFound)?,
            request.character_id,
            profile.docked_station()?,
        )?
    };
    let account = account_profile::read(tx, id(request.account_id)?)?;
    if !matches!(
        account.user_type,
        account_profile::USER_TYPE_PAID | account_profile::USER_TYPE_TRIAL
    ) {
        return Err(Error::Invalid("unsupported license entitlement"));
    }
    let prior = account
        .expires_filetime
        .ok_or(Error::Conflict("nonexpiring account cannot redeem license"))?;
    let expires = prior
        .max(request.now_filetime)
        .checked_add(DAYS * account_profile::FILETIME_DAY)
        .filter(|v| *v <= i64::MAX as u64)
        .ok_or(Error::Invalid("license expiration overflow"))?;
    Ok((profile, item, account, expires))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture, skill_manifest};
    use crate::dogma::{
        DockedDogmaSnapshot, DogmaAttributeDelta, DogmaTransitionEvaluator, DogmaTransitionPlan,
        charges::{ChargeSpec, InitializeRookieCharges, PassiveEffectKey},
    };
    struct Evaluator;
    impl DogmaTransitionEvaluator for Evaluator {
        fn evaluate(
            &self,
            b: &DockedDogmaSnapshot,
            a: &DockedDogmaSnapshot,
        ) -> Result<DogmaTransitionPlan> {
            let old = b.skills.skills[0].skill_points;
            let new = a.skills.skills[0].skill_points;
            Ok(DogmaTransitionPlan {
                charges: vec![ChargeSpec {
                    charge_attribute: 18,
                    capacity_attribute: 482,
                    recharge_attribute: 55,
                    capacity: 100.0,
                    recharge_millis: 1000.0,
                }],
                passive_effects: vec![PassiveEffectKey {
                    item_id: a.profile.character_id,
                    effect_id: 7,
                }],
                attribute_deltas: if old != new {
                    vec![DogmaAttributeDelta {
                        item_id: a.skills.skills[0].item_id,
                        attribute_id: 276,
                        old_value: old,
                        new_value: new,
                    }]
                } else {
                    vec![]
                },
                item_changes: vec![],
                offline_modules: vec![],
            })
        }
    }
    #[test]
    fn redemption_extends_existing_entitlement_and_recovers_inventory_delivery() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("license.sqlite"))?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            account_profile::initialize_new_with_policy(
                &tx,
                1,
                account_profile::NewAccountPolicy::PaidDays(2),
            )?;
            tx.commit()?;
            Ok(())
        })?;
        let made = db.create_character_transaction(command(1, "License Pilot", 1))?;
        let character = made.character_id;
        let profile = db.character_state_snapshot(1, character)?;
        let context = profile.context_revision;
        let now = crucysian_domain::clock::filetime_now().unwrap();
        let rules = Arc::clone(skill_manifest().rules());
        let request = skills::SkillRequest {
            account_id: 1,
            character_id: character,
            now_filetime: now,
            at_sim_time: 100,
            expected_context_revision: Some(context),
        };
        let before = db.current_skills_snapshot(request, Arc::clone(&rules))?;
        db.start_skill_training(request, before.revision, 3300, Arc::clone(&rules))?;
        let events = db.pending_skill_events(1, character, 16)?;
        db.ack_skill_events(1, character, events.last().unwrap().id)?;
        let profile = db.character_state_snapshot(1, character)?;
        db.begin_simulation_clock(100)?;
        db.initialize_rookie_charges(InitializeRookieCharges {
            account_id: 1,
            character_id: character,
            expected_context_revision: context,
            expected_data_revision: profile.data_revision,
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
        let station = profile.docked_station()?;
        let item = db.call(move |conn| {
            let tx = conn.transaction()?;
            let ids = characters::StaticIdCheck::load(&tx)?;
            let item = characters::allocate_skill_item(&tx, &ids)?;
            tx.prepare_cached("INSERT INTO items VALUES(?1,29668,?2,?3,3)")?.execute(params![item, id(character)?, id(station)?],
            )?;
            tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,4,0)")?.execute([item])?;
            tx.commit()?;
            Ok(item as u64)
        })?;
        let request = skills::SkillRequest {
            now_filetime: now + crucysian_domain::skills::FILETIME_MINUTE,
            at_sim_time: 101,
            ..request
        };
        let old = db.account_profile(1)?.expires_filetime.unwrap();
        assert_eq!(
            db.preview_pilot_license(request, item)?,
            old + 30 * account_profile::FILETIME_DAY
        );
        let snapshot = db.redeem_pilot_license(request, item, Arc::clone(&rules))?;
        assert!(snapshot.training.is_some());
        assert_eq!(
            db.account_profile(1)?.expires_filetime,
            Some(old + 30 * account_profile::FILETIME_DAY)
        );
        let pending = db.pending_dogma_transition(1, character, context)?.unwrap();
        let change = &pending.inventory_changes[0];
        assert_eq!(
            (
                change.item_id,
                change.previous_location,
                change.previous_flag,
                change.previous_quantity
            ),
            (item, station, 4, 3)
        );
        assert_eq!(change.current.item.location_id, 10);
        assert_eq!(change.remainder.as_ref().unwrap().item.quantity, 2);
        let remainder = change.remainder.as_ref().unwrap().item.id;
        assert!(
            db.redeem_pilot_license(request, item, Arc::clone(&rules))
                .is_err()
        );
        let recovered = db.pending_dogma_transition(1, character, context)?.unwrap();
        assert_eq!(recovered.event_id, pending.event_id);
        let events = db.pending_skill_events(1, character, 16)?;
        if let Some(last) = events.last() {
            db.ack_skill_events(1, character, last.id)?;
        }
        db.acknowledge_dogma_transition(
            1,
            character,
            context,
            pending.event_id,
            pending.data_revision,
        )?;
        let count:i64=db.call(move|conn|Ok(conn.prepare_cached("SELECT COUNT(*) FROM account_subscription_events WHERE account_id=1 AND operation=?1")?.query_row([format!("plex_{item}")],|r|r.get(0))?))?;
        assert_eq!(count, 1);
        db.pause_skill_training(request, snapshot.revision, Arc::clone(&rules))?;
        let paused = db.pending_skill_events(1, character, 16)?;
        if let Some(last) = paused.last() {
            db.ack_skill_events(1, character, last.id)?;
        }
        if let Some(pending) = db.pending_dogma_transition(1, character, context)? {
            db.acknowledge_dogma_transition(
                1,
                character,
                context,
                pending.event_id,
                pending.data_revision,
            )?;
        }
        db.redeem_pilot_license(request, remainder, rules)?;
        let standalone = db
            .pending_dogma_transition(1, character, context)?
            .expect("inventory requires durable delivery even without attribute changes");
        assert!(standalone.deltas.is_empty());
        assert_eq!(standalone.inventory_changes[0].item_id, remainder);
        assert_eq!(
            db.account_profile(1)?.expires_filetime,
            Some(old + 60 * account_profile::FILETIME_DAY)
        );
        db.shutdown()?;
        Ok(())
    }
}

impl Storage {
    /// Verify custody and compute the exact resulting expiry without mutation.
    pub fn preview_pilot_license(&self, request: skills::SkillRequest, item: u64) -> Result<u64> {
        self.call(move |conn| {
            let tx = conn.transaction()?;
            let (_, _, _, expires) = checked_item(&tx, request, item)?;
            tx.commit()?;
            Ok(expires)
        })
    }
    /// Settle against the old account before atomically consuming one item and
    /// appending the existing subscription audit. Delivery uses the existing
    /// selected Dogma frontier, even when there are no Dogma attribute deltas.
    pub fn redeem_pilot_license(
        &self,
        request: skills::SkillRequest,
        item: u64,
        rules: Arc<SkillRules>,
    ) -> Result<skills::SkillSnapshot> {
        if request.at_sim_time <= 0 {
            return Err(Error::Invalid("license simulation time"));
        }
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move|conn| {let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (profile,license,account,expires)=checked_item(&tx,request,item)?;
            let character=id(request.character_id)?;
            let initialized:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_charge_initialization WHERE character_id=?1)")?.query_row([character],|r|r.get(0))?;
            if !initialized || evaluator.is_none() {return Err(Error::Conflict("license delivery requires initialized dogma"));}
            let pending:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0)")?.query_row([character],|r|r.get(0))?;
            if pending {return Err(crucysian_domain::skills::SkillRejection::EventBackpressure.into());}
            let trainer:Option<i64>=tx.prepare_cached("SELECT character_id FROM active_skill_training WHERE account_id=?1")?.query_row([id(request.account_id)?],|r|r.get(0)).optional()?;
            let training=trainer.map(|v|skills::prepare_entitlement_extension(&tx,request.account_id,v as u64,request.now_filetime,request.at_sim_time,&rules,evaluator.clone())).transpose()?;
            let quantity=id(license.item.quantity)?;
            let static_ids=characters::StaticIdCheck::load(&tx)?;
            let remainder=if quantity>1 {
                let remainder=characters::allocate_skill_item(&tx,&static_ids)?;
                tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?.execute(params![remainder,LICENSE_TYPE,character,id(profile.docked_station()?)?,quantity-1])?;
                tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,4,0)")?.execute([remainder])?;
                if let Some(name)=tx.prepare_cached("SELECT custom_name FROM item_custom_names WHERE item_id=?1")?.query_row([id(item)?],|r|r.get::<_,Option<String>>(0)).optional()? {tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,?2)")?.execute(params![remainder,name])?;}
                tx.prepare_cached("UPDATE items SET quantity=1 WHERE id=?1 AND owner_id=?2 AND location_id=?3 AND quantity=?4")?.execute(params![id(item)?,character,id(profile.docked_station()?)?,quantity])?;
                tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,4,0)")?.execute([id(item)?])?;
                Some(remainder)
            } else {None};
            super::inventory_trash::destroy_redeemed_license(&tx,&profile,item,request.now_filetime)?;
            let operation=format!("plex_{item}");
            tx.prepare_cached("UPDATE account_profiles SET user_type=?2,expires_filetime=?3 WHERE account_id=?1")?.execute(params![id(request.account_id)?,account_profile::USER_TYPE_PAID,id(expires)?])?;
            tx.prepare_cached("INSERT INTO account_subscription_events VALUES(?1,?2,?1,1,30,?3,?4,?5,?6,?7)")?.execute(params![id(request.account_id)?,operation,account.user_type,account.expires_filetime.map(id).transpose()?,account_profile::USER_TYPE_PAID,id(expires)?,id(request.now_filetime)?])?;
            let snapshot=skills::current_snapshot_in_transaction(&tx,request,&rules,evaluator.as_ref())?;
            if let Some(training)=training {skills::finish_subscription_transition(&tx,training)?;}
            let event:Option<i64>=tx.prepare_cached("SELECT event_id FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0")?.query_row([character],|r|r.get(0)).optional()?;
            let event=if let Some(event)=event {event} else {
                let revision:i64=tx.prepare_cached("SELECT data_revision FROM character_runtime WHERE character_id=?1")?.query_row([character],|r|r.get(0))?;
                let through:i64=tx.prepare_cached("SELECT COALESCE(MAX(event_id),0) FROM skill_events WHERE character_id=?1")?.query_row([character],|r|r.get(0))?;
                tx.prepare_cached("INSERT INTO dogma_transition_outbox(character_id,sim_time,data_revision,through_skill_event_id,delivered) VALUES(?1,?2,?3,?4,0)")?.execute(params![character,request.at_sim_time,revision,through])?;tx.last_insert_rowid()
            };
            tx.prepare_cached("INSERT INTO dogma_inventory_transfers VALUES(?1,?2,4,?3,4,?4,?5)")?.execute(params![event,id(item)?,id(profile.docked_station()?)?,quantity,remainder])?;
            tx.commit()?;Ok(snapshot)
        })
    }
}

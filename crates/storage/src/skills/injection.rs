//! Atomic consumption of actual owned skill books into the character brain.
use super::*;
use crate::inventory::decode_item;

pub const MAX_INJECTED_BOOKS: usize = 16;
impl Storage {
    pub fn inject_skill_books(
        &self,
        request: SkillRequest,
        expected_revision: u64,
        location: u64,
        items: Vec<u64>,
        rules: Arc<SkillRules>,
    ) -> Result<SkillSnapshot> {
        if items.is_empty()
            || items.len() > MAX_INJECTED_BOOKS
            || items.iter().copied().collect::<BTreeSet<_>>().len() != items.len()
        {
            return Err(Error::Invalid("invalid skill book selection"));
        }
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move|conn| {let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let now=owned(&tx,request,&rules)?;mutable(&tx,request,&rules)?;let character=id(request.character_id)?;
            revision(&tx,character,expected_revision)?;
            let profile=characters::snapshot_in_transaction(&tx,id(request.account_id)?,character)?;
            let expected_flag=if profile.station_id==Some(location) {4} else if location==profile.ship_item_id {5} else {return Err(Error::Invalid("skill books must be in personal hangar or active ship cargo"));};
            let ready:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_charge_initialization WHERE character_id=?1)")?.query_row([character],|r|r.get(0))?;
            if !ready || evaluator.is_none(){return Err(Error::Conflict("skill injection requires initialized dogma"));}
            let seed=start_transition(&tx,request,&rules,evaluator.clone())?;
            let at=settle(&tx,id(request.account_id)?,character,&rules,now,evaluator.as_ref(),request.at_sim_time)?;
            let existing=progress(&tx,character,&rules)?;
            if existing.len()+items.len()>MAX_CHARACTER_SKILLS {return Err(Error::Conflict("too many injected skills"));}
            let mut facts=Vec::with_capacity(items.len());let mut types=BTreeSet::new();
            for item in items {
                let current={let mut query=tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id JOIN world_ids w ON w.id=i.id AND w.kind='item' WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3")?;
                    let mut rows=query.query(params![id(item)?,character,id(location)?])?;decode_item(rows.next()?.ok_or(Error::NotFound)?,request.character_id,location)?};
                if current.flag_id!=expected_flag || current.encoded_singleton!=0 {return Err(Error::Invalid("skill book is not a packaged personal item"));}
                let kind=u32::try_from(current.item.type_id).map_err(|_|Error::Invalid("skill book type"))?;
                rules.get(kind).map_err(invalid)?;
                if !types.insert(kind)||existing.iter().any(|s|s.type_id==kind){return Err(Error::Conflict("skill already injected or duplicated"));}
                prerequisites(&rules,kind,&existing)?;
                let has_children:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE location_id=?1)")?.query_row([id(item)?],|r|r.get(0))?;
                if has_children {return Err(Error::Invalid("skill book contains items"));}
                let name:Option<Option<String>>=tx.prepare_cached("SELECT custom_name FROM item_custom_names WHERE item_id=?1")?.query_row([id(item)?],|r|r.get(0)).optional()?;
                facts.push((current,kind,name));
            }
            let static_ids=characters::StaticIdCheck::load(&tx)?;let mut receipts=Vec::with_capacity(facts.len());
            for (book,kind,name) in facts {
                let item=id(book.item.id)?;let old_quantity=id(book.item.quantity)?;
                let remainder=if old_quantity>1 {
                    let remainder=characters::allocate_skill_item(&tx,&static_ids)?;
                    tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?.execute(params![remainder,kind,character,id(location)?,old_quantity-1])?;
                    tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,0)")?.execute(params![remainder,expected_flag])?;
                    if let Some(name)=name {tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,?2)")?.execute(params![remainder,name])?;}
                    Some(remainder)
                } else {None};
                let changed=tx.prepare_cached("UPDATE items SET location_id=?2,quantity=1 WHERE id=?1 AND owner_id=?2 AND location_id=?3 AND quantity=?4")?.execute(params![item,character,id(location)?,old_quantity])?;
                if changed!=1 {return Err(Error::Conflict("skill book changed"));}
                tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,7,1)")?.execute([item])?;
                tx.prepare_cached("INSERT INTO skill_progress(item_id,character_id,type_id,sp,granted_level) VALUES(?1,?2,?3,0.0,NULL)")?.execute(params![item,character,kind])?;
                record(&tx,character,EventRecord{item:book.item.id,type_id:kind,level:0,at,kind:SkillEventKind::Granted,history_code:56,delivered:false,silent:false})?;
                receipts.push((item,old_quantity,remainder));
            }
            touch(&tx,character,at)?;let snapshot=snapshot(&tx,character,&rules,at,evaluator.as_ref())?;
            complete_transition(&tx,request,seed,snapshot.clone())?;
            let event:i64=tx.prepare_cached("SELECT event_id FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0")?.query_row([character],|r|r.get(0)).optional()?.ok_or(Error::Integrity("skill injection did not produce a dogma transition".into()))?;
            for (item,old_quantity,remainder) in receipts {tx.prepare_cached("INSERT INTO dogma_inventory_transfers VALUES(?1,?2,1,?3,?4,?5,?6)")?.execute(params![event,item,id(location)?,expected_flag,old_quantity,remainder])?;}
            tx.commit()?;Ok(snapshot)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    use crate::dogma::{
        DogmaItemChange, DogmaTransitionEvaluator, DogmaTransitionPlan,
        charges::{ChargeSpec, InitializeRookieCharges, PassiveEffectKey},
    };
    use crucysian_domain::skills::{
        SkillGrant, SkillRuleSpec, SkillRules, StarterSkillManifest, TrainingAttributes,
    };

    struct Evaluator;
    impl DogmaTransitionEvaluator for Evaluator {
        fn evaluate(
            &self,
            before: &crate::dogma::DockedDogmaSnapshot,
            after: &crate::dogma::DockedDogmaSnapshot,
        ) -> Result<DogmaTransitionPlan> {
            let previous: BTreeSet<_> = before.character_items.iter().map(|v| v.item.id).collect();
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
                attribute_deltas: vec![],
                item_changes: after
                    .character_items
                    .iter()
                    .filter(|v| !previous.contains(&v.item.id))
                    .map(|v| DogmaItemChange {
                        item_id: v.item.id,
                        previous_flag: None,
                    })
                    .collect(),
                offline_modules: vec![],
            })
        }
    }
    #[test]
    fn injection_consumes_stack_and_recovers_committed_outbox() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("injection.sqlite"))?;
        let rules = Arc::new(
            SkillRules::new(
                1,
                [0xab; 32],
                [3300, 3301, 3302]
                    .into_iter()
                    .map(|type_id| SkillRuleSpec {
                        type_id,
                        rank: 1.0,
                        primary_attribute: 167,
                        secondary_attribute: 168,
                        prerequisites: vec![],
                    })
                    .collect(),
            )
            .unwrap(),
        );
        let mut creation = command(1, "Injection Pilot", 1);
        creation.starter_skills = Arc::new(
            StarterSkillManifest::new(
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
                TrainingAttributes::new([20.0; 5]).unwrap(),
            )
            .unwrap(),
        );
        let created = db.create_character_transaction(creation)?;
        let character = created.character_id;
        let profile = db.character_state_snapshot(1, character)?;
        db.begin_simulation_clock(100)?;
        db.initialize_rookie_charges(InitializeRookieCharges {
            account_id: 1,
            character_id: character,
            expected_context_revision: profile.context_revision,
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
            tx.prepare_cached("INSERT INTO items VALUES(?1,3302,?2,?3,3)")?.execute(params![item, id(character)?, id(station)?],
            )?;
            tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,4,0)")?.execute([item])?;
            tx.commit()?;
            Ok(item as u64)
        })?;
        let request = SkillRequest {
            account_id: 1,
            character_id: character,
            now_filetime: 1,
            at_sim_time: 100,
            expected_context_revision: Some(profile.context_revision),
        };
        let before = db.current_skills_snapshot(request, Arc::clone(&rules))?;
        let after = db.inject_skill_books(
            request,
            before.revision,
            station,
            vec![item],
            Arc::clone(&rules),
        )?;
        assert!(
            after
                .skills
                .iter()
                .any(|s| s.item_id == item && s.skill_points == 0.0)
        );
        let pending = db
            .pending_dogma_transition(1, character, profile.context_revision)?
            .expect("durable transition");
        assert_eq!(pending.inventory_changes.len(), 1);
        let book = &pending.inventory_changes[0];
        assert_eq!(
            (
                book.item_id,
                book.previous_location,
                book.previous_flag,
                book.previous_quantity
            ),
            (item, station, 4, 3)
        );
        assert_eq!(book.remainder.as_ref().unwrap().item.quantity, 2);
        assert!(
            db.inject_skill_books(
                request,
                after.revision,
                station,
                vec![item],
                Arc::clone(&rules)
            )
            .is_err()
        );
        let recovered = db
            .pending_dogma_transition(1, character, profile.context_revision)?
            .unwrap();
        assert_eq!(recovered.event_id, pending.event_id);
        assert_eq!(
            recovered.inventory_changes[0]
                .remainder
                .as_ref()
                .unwrap()
                .item
                .id,
            book.remainder.as_ref().unwrap().item.id
        );
        let events = db.pending_skill_events(1, character, 16)?;
        db.ack_skill_events(1, character, events.last().unwrap().id)?;
        db.acknowledge_dogma_transition(
            1,
            character,
            profile.context_revision,
            pending.event_id,
            pending.data_revision,
        )?;
        assert!(
            db.pending_dogma_transition(1, character, profile.context_revision)?
                .is_none()
        );
        assert!(
            db.skill_history(request, rules)?
                .iter()
                .any(|event| event.event_type_id == 56 && event.skill_type_id == 3302)
        );
        db.shutdown()?;
        Ok(())
    }
}

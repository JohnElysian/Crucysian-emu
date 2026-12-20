//! Canonical per-hull docked condition and charge state for ship boarding.
//! Migration preserves the original rookie receipts as historical provenance.
use super::{Error, Result, Storage, characters, id, inventory, skills};
use crucysian_domain::skills::SkillRules;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub struct DockedShipRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub expected_data_revision: u64,
    pub old_ship_id: u64,
    pub new_ship_id: u64,
    pub now_filetime: u64,
    pub at_sim_time: i64,
}
pub struct BoardingCommit {
    pub operation: [u8; 16],
    pub request: DockedShipRequest,
    pub before: Box<super::dogma::DockedDogmaSnapshot>,
    pub after: Box<super::dogma::DockedDogmaSnapshot>,
    pub grant_nonce: Option<[u8; 16]>,
    pub plan: super::dogma::DogmaBoardingPlan,
    /// Extracted from the same verified static publication; checked against
    /// actual persisted skill levels inside the writer transaction.
    pub requirements: Vec<(u32, u8)>,
}
pub struct BoardingExecution<P> {
    pub profile: super::CharacterStateSnapshot,
    pub charges: super::dogma::charges::ChargeSnapshot,
    pub publication: super::character_publication::CharacterPublicationGuard,
    pub prepared: P,
    /// The capsule the pilot left, put away (no flag) in this same commit: the
    /// client's hangar must stop listing it. Its previous flag was the hangar's.
    pub stowed_capsule: Option<inventory::InventoryItem>,
}
/// Armed only after SQL commit; dropping an armed response revokes its stream.
pub use super::character_publication::TransitionPublication as BoardingPublication;
pub enum BoardingPreview {
    /// Settlement created a real pending transition; its selected stream must
    /// publish/acknowledge that frontier before retrying with its own revision.
    SettlementPending {
        snapshot: skills::SkillSnapshot,
        data_revision: u64,
    },
    Ready {
        before: Box<super::dogma::DockedDogmaSnapshot>,
        after: Box<super::dogma::DockedDogmaSnapshot>,
        grant_nonce: Option<[u8; 16]>,
    },
}

/// Check the verified hull prerequisites against the settled skill snapshot.
/// Planning can refuse early, and commit repeats the check on the fenced input.
pub fn require_ship_skills(snapshot: &skills::SkillSnapshot, requirements: &[(u32, u8)]) -> Result<()> {
    for &(type_id, level) in requirements {
        if level > 5 || !snapshot.skills.iter().any(|skill| skill.type_id == type_id && skill.level >= level) {
            return Err(Error::Invalid("ship skill requirements not met"));
        }
    }
    Ok(())
}

impl Storage {
    /// A reader previews the switch whenever skill settlement would only report what
    /// it finds (no training completed or stopped, no booster expired): the preview
    /// writes nothing then, and the commit checks every revision it read. Otherwise
    /// the writer previews, settling first, as before.
    pub fn preview_docked_ship(
        &self,
        request: DockedShipRequest,
        rules: Arc<SkillRules>,
    ) -> Result<BoardingPreview> {
        let evaluator = self.dogma_transition_evaluator()?;
        let (reader_rules, reader_evaluator) = (Arc::clone(&rules), evaluator.clone());
        let read = self.read(move |conn| {
            let tx = conn.transaction()?;
            let preview = preview_boarding(&tx, request, &reader_rules, reader_evaluator, skills::Settlement::Read)?;
            tx.commit()?;
            Ok(preview)
        })?;
        if let Some(preview) = read {
            return Ok(preview);
        }
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let preview=preview_boarding(&tx,request,&rules,evaluator,skills::Settlement::Write)?.ok_or(Error::Integrity("writer boarding preview unavailable".into()))?;
            tx.commit()?;
            Ok(preview)
        })
    }


    /// Consume a source-evaluated, revision-bound plan in one writer turn.
    /// The caller's bounded output reservation is prepared before SQL commit.
    pub fn commit_docked_ship<P, F>(
        &self,
        command: BoardingCommit,
        prepare: F,
    ) -> Result<BoardingExecution<P>>
    where
        P: BoardingPublication,
        F: FnOnce(
                &super::CharacterStateSnapshot,
                &super::dogma::charges::ChargeSnapshot,
                &super::dogma::RookieShipCondition,
                &[super::fitting::ModuleState],
            ) -> Result<P>
            + Send
            + 'static,
    {
        use super::dogma::charges::{self, ChargeSnapshot};
        if command.operation == [0; 16] || command.requirements.len() > 64 {
            return Err(Error::Invalid("invalid ship boarding operation"));
        }
        let resources = self.publication_resources()?;
        let (profile,charges,token,prepared,stowed_capsule)=self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let request=&command.request;let account=id(request.account_id)?;let character=id(request.character_id)?;let new_ship=id(request.new_ship_id)?;
            let before=characters::snapshot_in_transaction(&tx,account,character)?;
            if before!=command.before.profile || before.context_revision!=request.expected_context_revision || before.ship_item_id!=request.old_ship_id || command.after.profile.ship_item_id!=request.new_ship_id {return Err(Error::Conflict("boarding plan revision changed"));}
            super::reprocessing::require_no_incomplete_reprocessing(&tx,character)?;
            let blocked:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0) OR EXISTS(SELECT 1 FROM development_bulk_operations p WHERE p.character_id=?1 AND (SELECT count(*) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce)<p.chunk_count)")?.query_row([character],|r|r.get(0))?;
            if blocked {return Err(Error::PendingDogmaTransition);}
            let item={let mut q=tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3")?;let mut rows=q.query(params![new_ship,character,id(before.docked_station()?)?])?;inventory::decode_item(rows.next()?.ok_or(Error::NotFound)?,request.character_id,before.docked_station()?)?};
            if item!=command.after.ship || !super::docked_capsule::boardable_place(item.item.type_id,item.flag_id) || item.encoded_singleton!=1 || item.item.quantity!=1 || tx.prepare_cached(&crate::fitting::render_flags("SELECT EXISTS(SELECT 1 FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.location_id=?1 AND (m.item_id IS NULL OR NOT ({hold(m.flag_id)} OR {fitting(m.flag_id)})))"))?.query_row([new_ship],|r|r.get::<_,bool>(0))? {return Err(Error::Conflict("target ship changed"));}
            let skill_request=skills::SkillRequest {account_id:request.account_id,character_id:request.character_id,now_filetime:request.now_filetime,at_sim_time:request.at_sim_time,expected_context_revision:Some(request.expected_context_revision)};
            // The preview's actual skills are revision-fenced by character_runtime;
            // check direct prerequisites again against those exact owned levels.
            require_ship_skills(&command.before.skills, &command.requirements)?;
            if let Some(nonce)=command.grant_nonce {
                let verified:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM development_item_grants g JOIN development_command_receipts r ON r.server_nonce=g.server_nonce WHERE g.item_id=?1 AND g.server_nonce=?2 AND r.character_id=?3 AND r.account_id=?4 AND r.location_id=?5 AND NOT EXISTS(SELECT 1 FROM item_moves WHERE item_id=?1) AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones WHERE item_id=?1))")?.query_row(params![new_ship,nonce.as_slice(),character,account,id(before.docked_station()?)?],|r|r.get(0))?;
                if !verified {return Err(Error::Conflict("ship issuance provenance changed"));}
                tx.prepare_cached("INSERT INTO docked_ship_initializations VALUES(?1,?2,2,?3,1,1,1,0.0,0.0,0,0)")?.execute(params![new_ship,character,nonce.as_slice()])?;
            }
            let target_condition=super::dogma::ship_condition_in_transaction(&tx,character,new_ship)?.ok_or(Error::IncompleteCharacterProfile)?;
            if target_condition != command.after.ship_condition {return Err(Error::Conflict("target ship condition changed"));}
            let old_ship=id(before.ship_item_id)?;
            apply_boarding_plan(&tx,&command.plan,&command.before,&command.after,request.at_sim_time,true)?;
            let data_before_switch:i64=tx.prepare_cached("SELECT data_revision FROM character_runtime WHERE character_id=?1")?.query_row([character],|r|r.get(0))?;
            let new_data=data_before_switch.checked_add(1).ok_or(Error::Invalid("ship data revision overflow"))?;
            let new_context=id(before.context_revision.checked_add(1).ok_or(Error::Invalid("ship context revision overflow"))?)?;
            tx.prepare_cached("INSERT INTO docked_ship_switch_receipts VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)")?.execute(params![command.operation.as_slice(),character,old_ship,new_ship,id(before.context_revision)?,new_context,id(before.data_revision)?,new_data,request.at_sim_time])?;
            let changed=tx.prepare_cached("UPDATE character_runtime SET active_ship_id=?2,context_revision=?3,data_revision=?4 WHERE character_id=?1 AND active_ship_id=?5 AND context_revision=?6 AND data_revision=?7")?.execute(params![character,new_ship,new_context,new_data,old_ship,id(before.context_revision)?,data_before_switch])?;
            if changed!=1 {return Err(Error::Conflict("ship transition lost revision race"));}
            // A capsule the pilot leaves for another ship is put away (see docked_capsule).
            let stowed_capsule=if before.ship_type_id==super::docked_capsule::CAPSULE_TYPE && tx.prepare_cached("UPDATE item_metadata SET flag_id=?2 WHERE item_id=?1 AND flag_id=?3")?.execute(params![old_ship,super::docked_capsule::NO_FLAG,super::docked_capsule::HANGAR_FLAG])?==1 {
                Some(super::docked_capsule::capsule_row(&tx,character,old_ship,id(before.docked_station()?)?)?)
            } else {None};
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            let samples=charges::read_samples(&tx,character,new_ship,command.plan.embarked_charges.len())?;
            let passives=charges::read_passives(&tx,character,command.plan.embarked_passive_effects.len())?;
            let charges=ChargeSnapshot {profile:profile.clone(),samples,passive_effects:passives};
            // The boarded hull's module states as committed: a stored-online module
            // that no longer fits came aboard offline (`plan.offline_modules`).
            let module_states=super::fitting::module_states(&tx,new_ship,character)?;
            let mut prepared=prepare(&profile,&charges,&target_condition,&module_states)?;
            let fence=super::character_publication::fence_in_transaction(&tx,character,resources)?;
            tx.commit()?;
            prepared.committed();
            let token=fence.committed();
            let _=skill_request;
            Ok((profile,charges,token,prepared,stowed_capsule))
        })?;
        Ok(BoardingExecution {
            profile,
            charges,
            publication: self.publication_guard(token),
            prepared,
            stowed_capsule,
        })
    }
}
/// Carry the pilot's dogma state from the hull it leaves to the hull it boards, as
/// a plan evaluated off the writer says: the left hull's charges are parked at
/// `at_sim_time`, the boarded hull's charges are rebased (or created on its first
/// boarding), the started passive effects change to the boarded world's, and the
/// boarded hull's modules that no longer fit go offline. Every stored fact the plan
/// was evaluated from is checked first. Shared by boarding a docked ship and by a
/// ship loss in space (the capsule).
pub(crate) fn apply_boarding_plan(
    tx: &Transaction<'_>,
    plan: &super::dogma::DogmaBoardingPlan,
    before: &super::dogma::DockedDogmaSnapshot,
    after: &super::dogma::DockedDogmaSnapshot,
    at_sim_time: i64,
    park_old_hull: bool,
) -> Result<()> {
    use super::dogma::charges::{self, PassiveEffectKey};
    let character=id(before.profile.character_id)?;let old_ship=id(before.profile.ship_item_id)?;let new_ship=id(after.profile.ship_item_id)?;
    let (count,passive_count):(i64,i64)=tx.prepare_cached("SELECT i.charge_count,s.active_count FROM docked_ship_charge_initializations i JOIN dogma_passive_state s ON s.character_id=i.character_id WHERE i.ship_id=?1 AND i.character_id=?2")?.query_row(params![old_ship,character],|r|Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or(Error::IncompleteCharacterProfile)?;
    let old_samples=charges::read_samples(tx,character,old_ship,usize::try_from(count).map_err(|_|Error::IncompleteCharacterProfile)?)?;
    let old_passives=charges::read_passives(tx,character,usize::try_from(passive_count).map_err(|_|Error::IncompleteCharacterProfile)?)?;
    charges::digest(&plan.before_charges,&plan.before_passive_effects)?;
    let target_digest=charges::digest(&plan.embarked_charges,&plan.embarked_passive_effects)?;
    if old_samples.len()!=plan.before_charges.len() || old_passives.iter().map(|p|p.key).ne(plan.before_passive_effects.iter().copied()) || old_samples.iter().zip(&plan.before_charges).any(|(a,b)|!same_charge(a.spec,*b)) {return Err(Error::Conflict("current ship dogma state changed"));}
    if park_old_hull {
        charges::digest(&plan.parked_charges,&[])?;
        if old_samples.len()!=plan.parked_charges.len() {return Err(Error::Conflict("parked ship dogma state changed"));}
        for (sample,spec) in old_samples.iter().zip(&plan.parked_charges) {
            if sample.spec.charge_attribute!=spec.charge_attribute || sample.spec.capacity_attribute!=spec.capacity_attribute || sample.spec.recharge_attribute!=spec.recharge_attribute {return Err(Error::Integrity("parked charge identities changed".into()));}
            charges::rebase_charge_in_transaction(tx,before.profile.character_id,before.profile.ship_item_id,spec.charge_attribute,sample.revision,at_sim_time,spec.capacity,spec.recharge_millis)?;
        }
    }
    let prior_count:Option<i64>=tx.prepare_cached("SELECT charge_count FROM docked_ship_charge_initializations WHERE ship_id=?1 AND character_id=?2")?.query_row(params![new_ship,character],|r|r.get(0)).optional()?;
    if let Some(count)=prior_count {
        let samples=charges::read_samples(tx,character,new_ship,usize::try_from(count).map_err(|_|Error::IncompleteCharacterProfile)?)?;
        if samples.len()!=plan.embarked_charges.len() {return Err(Error::Integrity("target charge count changed".into()));}
        for (sample,spec) in samples.iter().zip(&plan.embarked_charges) {
            if sample.spec.charge_attribute!=spec.charge_attribute || sample.spec.capacity_attribute!=spec.capacity_attribute || sample.spec.recharge_attribute!=spec.recharge_attribute {return Err(Error::Integrity("target charge identities changed".into()));}
            charges::rebase_charge_in_transaction(tx,before.profile.character_id,after.profile.ship_item_id,spec.charge_attribute,sample.revision,at_sim_time,spec.capacity,spec.recharge_millis)?;
        }
    } else {
        charges::advance_clock(tx,at_sim_time)?;
        tx.prepare_cached("INSERT INTO docked_ship_charge_initializations VALUES(?1,?2,1,?3,?4,?5,?6,?7,?8)")?.execute(params![new_ship,character,id(before.profile.catalog_generation)?,before.profile.catalog_manifest_sha256.as_slice(),target_digest.as_slice(),plan.embarked_charges.len() as i64,plan.embarked_passive_effects.len() as i64,at_sim_time])?;
        for spec in &plan.embarked_charges {tx.prepare_cached("INSERT INTO docked_ship_charges VALUES(?1,?2,?3,?4,?5,?6,?6,?7,?8,1)")?.execute(params![new_ship,character,spec.charge_attribute,spec.capacity_attribute,spec.recharge_attribute,spec.capacity,spec.recharge_millis,at_sim_time])?;}
    }
    let old_keys=old_passives.iter().map(|p|p.key).collect::<std::collections::BTreeSet<PassiveEffectKey>>();
    let new_keys=plan.embarked_passive_effects.iter().copied().collect::<std::collections::BTreeSet<PassiveEffectKey>>();
    // The pilot's own items carry passive effects too: skills, and the implants
    // and boosters they wear (a worn booster made every ship switch fail here).
    if new_keys.iter().any(|key|key.item_id!=before.profile.character_id && key.item_id!=after.profile.ship_item_id && !before.character_items.iter().any(|item|item.item.id==key.item_id) && !after.ship_items.iter().any(|item|item.item.id==key.item_id)) {return Err(Error::Invalid("foreign target passive effect"));}
    for key in old_keys.difference(&new_keys) {tx.prepare_cached("DELETE FROM dogma_passive_effects WHERE character_id=?1 AND item_id=?2 AND effect_id=?3")?.execute(params![character,id(key.item_id)?,key.effect_id])?;}
    for key in new_keys.difference(&old_keys) {tx.prepare_cached("INSERT INTO dogma_passive_effects VALUES(?1,?2,?3,?4)")?.execute(params![character,id(key.item_id)?,key.effect_id,at_sim_time])?;}
    if old_keys!=new_keys {tx.prepare_cached("UPDATE dogma_passive_state SET active_count=?2,revision=revision+1 WHERE character_id=?1")?.execute(params![character,new_keys.len() as i64])?;}
    super::fitting::take_offline(tx,new_ship,&plan.offline_modules)?;
    Ok(())
}
/// The switch preview inside one transaction: `None` when settlement on a reader
/// has work only the writer may do.
fn preview_boarding(
    tx: &Transaction<'_>,
    request: DockedShipRequest,
    rules: &SkillRules,
    evaluator: Option<Arc<dyn super::dogma::DogmaTransitionEvaluator>>,
    on: skills::Settlement,
) -> Result<Option<BoardingPreview>> {
    let account=id(request.account_id)?;let character=id(request.character_id)?;let target=id(request.new_ship_id)?;
    if request.old_ship_id==request.new_ship_id || request.at_sim_time<=0 {return Err(Error::Invalid("invalid ship activation"));}
    let profile=characters::snapshot_in_transaction(tx,account,character)?;
    if profile.context_revision!=request.expected_context_revision || profile.data_revision!=request.expected_data_revision || profile.ship_item_id!=request.old_ship_id {return Err(Error::Conflict("ship activation context changed"));}
    super::reprocessing::require_no_incomplete_reprocessing(tx,character)?;
    let unfinished:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM development_bulk_operations p WHERE p.character_id=?1 AND (SELECT count(*) FROM development_bulk_chunks c WHERE c.parent_nonce=p.parent_nonce)<p.chunk_count)")?.query_row([character],|r|r.get(0))?;
    if unfinished {return Err(Error::Conflict("bulk inventory operation incomplete"));}
    let skill_request=skills::SkillRequest {account_id:request.account_id,character_id:request.character_id,now_filetime:request.now_filetime,at_sim_time:request.at_sim_time,expected_context_revision:Some(request.expected_context_revision)};
    let Some((settled,pending_after))=super::docked_relocation::preview_skill_settlement_on(tx,skill_request,rules,evaluator,on)? else {return Ok(None);};
    if pending_after {let data_revision=characters::snapshot_in_transaction(tx,account,character)?.data_revision;return Ok(Some(BoardingPreview::SettlementPending{snapshot:settled,data_revision}));}
    let before=super::dogma::snapshot_with_skills_in_transaction(tx,skill_request,request.expected_context_revision,10_000,settled)?;
    // Even a non-Dogma skill settlement may have changed a data revision.
    // Bind the final transaction to this actual snapshot, never the caller's stale revision.
    let item={let mut query=tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=?3")?;let mut rows=query.query(params![target,character,id(profile.docked_station()?)?])?;let row=rows.next()?.ok_or(Error::NotFound)?;inventory::decode_item(row,request.character_id,profile.docked_station()?)?};
    if item.item.quantity!=1 || item.encoded_singleton!=1 || !super::docked_capsule::boardable_place(item.item.type_id,item.flag_id) {return Err(Error::Invalid("boarding requires an assembled personal-hangar ship"));}
    // Cargo stays with the hull and is not part of its fitted Dogma world.
    let fitted:bool=tx.prepare_cached(&crate::fitting::render_flags("SELECT EXISTS(SELECT 1 FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.location_id=?1 AND (m.item_id IS NULL OR NOT ({hold(m.flag_id)} OR {fitting(m.flag_id)})))"))?.query_row([target],|r|r.get(0))?;
    if fitted {return Err(Error::Invalid("unsupported items in the target ship"));}
    let existing=super::dogma::ship_condition_in_transaction(tx,character,target)?;
    let grant_nonce=if existing.is_some() {None} else {
        let nonce:Option<Vec<u8>>=tx.prepare_cached("SELECT g.server_nonce FROM development_item_grants g JOIN development_command_receipts r ON r.server_nonce=g.server_nonce WHERE g.item_id=?1 AND r.character_id=?2 AND r.account_id=?3 AND r.location_id=?4 AND NOT EXISTS(SELECT 1 FROM item_moves WHERE item_id=?1) AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones WHERE item_id=?1)")?.query_row(params![target,character,account,id(profile.docked_station()?)?],|r|r.get(0)).optional()?;
        let bytes=nonce.ok_or(Error::IncompleteCharacterProfile)?;
        Some(bytes.try_into().map_err(|_|Error::Integrity("invalid ship issuance receipt".into()))?)
    };
    let mut after=before.clone();after.profile.ship_item_id=request.new_ship_id;after.profile.ship_type_id=item.item.type_id;after.profile.ship_owner_id=request.character_id;after.profile.ship_location_id=profile.docked_station()?;after.profile.ship_quantity=1;after.profile.context_revision=after.profile.context_revision.checked_add(1).ok_or(Error::Invalid("ship context revision overflow"))?;after.ship=item;
    after.ship_condition=existing.unwrap_or_else(super::dogma::RookieShipCondition::pristine);
    (after.ship_items,after.module_states,after.banks)=super::dogma::fitted_items(tx,target,character,request.new_ship_id,10_000)?;
    after.crystal_damage = super::combat::fitted_crystal_damage(tx, target)?;
    Ok(Some(BoardingPreview::Ready {before:Box::new(before),after:Box::new(after),grant_nonce}))
}
fn same_charge(a: super::dogma::charges::ChargeSpec, b: super::dogma::charges::ChargeSpec) -> bool {
    a.charge_attribute == b.charge_attribute
        && a.capacity_attribute == b.capacity_attribute
        && a.recharge_attribute == b.recharge_attribute
        && a.capacity.to_bits() == b.capacity.to_bits()
        && a.recharge_millis.to_bits() == b.recharge_millis.to_bits()
}

/// Migrate exact existing samples, without sampling or refilling them. The old
/// character-keyed samples become immutable migration evidence; all live reads
/// and updates must use `docked_ship_charges` after this schema is installed.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(r#"
      CREATE TABLE docked_ship_initializations(
        ship_id INTEGER PRIMARY KEY REFERENCES items(id),
        character_id INTEGER NOT NULL REFERENCES characters(id),
        source_kind INTEGER NOT NULL CHECK(source_kind IN(1,2)),
        source_nonce BLOB,
        policy_version INTEGER NOT NULL CHECK(policy_version=1),
        manual_effects_initialized INTEGER NOT NULL CHECK(manual_effects_initialized=1),
        weapon_banks_initialized INTEGER NOT NULL CHECK(weapon_banks_initialized=1),
        hull_damage REAL NOT NULL CHECK(hull_damage>=0),
        armor_damage REAL NOT NULL CHECK(armor_damage>=0),
        online INTEGER NOT NULL CHECK(online IN(0,1)),
        incapacitated INTEGER NOT NULL CHECK(incapacitated IN(0,1)),
        CHECK((source_kind=1 AND source_nonce IS NULL) OR (source_kind=2 AND typeof(source_nonce)='blob' AND length(source_nonce)=16)),
        UNIQUE(ship_id,character_id));
      INSERT INTO docked_ship_initializations SELECT ship_id,character_id,1,NULL,policy_version,manual_effects_initialized,weapon_banks_initialized,hull_damage,armor_damage,online,incapacitated FROM dogma_rookie_state;
      CREATE TABLE docked_ship_charge_initializations(
        ship_id INTEGER PRIMARY KEY REFERENCES docked_ship_initializations(ship_id),
        character_id INTEGER NOT NULL REFERENCES characters(id),
        policy_version INTEGER NOT NULL CHECK(policy_version=1),
        catalog_generation INTEGER NOT NULL CHECK(catalog_generation>0),
        catalog_sha256 BLOB NOT NULL CHECK(length(catalog_sha256)=32),
        initial_digest BLOB NOT NULL CHECK(length(initial_digest)=32),
        charge_count INTEGER NOT NULL CHECK(charge_count BETWEEN 1 AND 64),
        passive_count INTEGER NOT NULL CHECK(passive_count BETWEEN 0 AND 65536),
        initialized_at INTEGER NOT NULL CHECK(initialized_at>0),
        FOREIGN KEY(ship_id,character_id) REFERENCES docked_ship_initializations(ship_id,character_id));
      INSERT INTO docked_ship_charge_initializations SELECT ship_id,character_id,policy_version,catalog_generation,catalog_sha256,initial_digest,charge_count,passive_count,initialized_at FROM dogma_charge_initialization;
      CREATE TABLE docked_ship_charges(
        ship_id INTEGER NOT NULL REFERENCES docked_ship_charge_initializations(ship_id),
        character_id INTEGER NOT NULL REFERENCES characters(id),
        charge_attribute INTEGER NOT NULL CHECK(charge_attribute>0),
        capacity_attribute INTEGER NOT NULL CHECK(capacity_attribute>0),
        recharge_attribute INTEGER NOT NULL CHECK(recharge_attribute>0),
        value REAL NOT NULL CHECK(value>=0),capacity REAL NOT NULL CHECK(capacity>=0),
        recharge_millis REAL NOT NULL CHECK(recharge_millis>0),sampled_at INTEGER NOT NULL CHECK(sampled_at>0),
        revision INTEGER NOT NULL CHECK(revision>0),PRIMARY KEY(ship_id,charge_attribute));
      INSERT INTO docked_ship_charges SELECT ship_id,character_id,charge_attribute,capacity_attribute,recharge_attribute,value,capacity,recharge_millis,sampled_at,revision FROM dogma_charges;
      CREATE TRIGGER docked_ship_initialization_no_replace BEFORE INSERT ON docked_ship_initializations WHEN EXISTS(SELECT 1 FROM docked_ship_initializations WHERE ship_id=NEW.ship_id) BEGIN SELECT RAISE(ABORT,'ship initialization already exists'); END;
      CREATE TRIGGER docked_ship_initialization_no_update BEFORE UPDATE ON docked_ship_initializations WHEN NEW.ship_id<>OLD.ship_id OR NEW.character_id<>OLD.character_id OR NEW.source_kind<>OLD.source_kind OR NEW.source_nonce IS NOT OLD.source_nonce OR NEW.policy_version<>OLD.policy_version OR NEW.manual_effects_initialized<>OLD.manual_effects_initialized OR NEW.weapon_banks_initialized<>OLD.weapon_banks_initialized OR NEW.online<>OLD.online OR NEW.incapacitated<>OLD.incapacitated BEGIN SELECT RAISE(ABORT,'ship initialization is immutable'); END;
      CREATE TRIGGER docked_ship_condition_revision AFTER UPDATE OF hull_damage,armor_damage ON docked_ship_initializations BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER docked_ship_initialization_no_delete BEFORE DELETE ON docked_ship_initializations BEGIN SELECT RAISE(ABORT,'ship initialization is immutable'); END;
      CREATE TRIGGER docked_charge_receipt_no_replace BEFORE INSERT ON docked_ship_charge_initializations WHEN EXISTS(SELECT 1 FROM docked_ship_charge_initializations WHERE ship_id=NEW.ship_id) BEGIN SELECT RAISE(ABORT,'ship charge initialization already exists'); END;
      CREATE TRIGGER docked_charge_receipt_no_update BEFORE UPDATE ON docked_ship_charge_initializations BEGIN SELECT RAISE(ABORT,'ship charge initialization is immutable'); END;
      CREATE TRIGGER docked_charge_receipt_no_delete BEFORE DELETE ON docked_ship_charge_initializations BEGIN SELECT RAISE(ABORT,'ship charge initialization is immutable'); END;
      CREATE TRIGGER docked_charge_no_replace BEFORE INSERT ON docked_ship_charges WHEN EXISTS(SELECT 1 FROM docked_ship_charges WHERE ship_id=NEW.ship_id AND charge_attribute=NEW.charge_attribute) BEGIN SELECT RAISE(ABORT,'ship charge already exists'); END;
      CREATE TRIGGER docked_charge_identity BEFORE UPDATE ON docked_ship_charges WHEN NEW.character_id<>OLD.character_id OR NEW.ship_id<>OLD.ship_id OR NEW.charge_attribute<>OLD.charge_attribute OR NEW.capacity_attribute<>OLD.capacity_attribute OR NEW.recharge_attribute<>OLD.recharge_attribute OR NEW.revision<>OLD.revision+1 OR NEW.sampled_at<OLD.sampled_at BEGIN SELECT RAISE(ABORT,'invalid ship charge transition'); END;
      CREATE TRIGGER docked_charge_no_delete BEFORE DELETE ON docked_ship_charges BEGIN SELECT RAISE(ABORT,'ship charge cannot be deleted'); END;
      CREATE TRIGGER docked_charge_insert_revision AFTER INSERT ON docked_ship_charges BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER docked_charge_update_revision AFTER UPDATE ON docked_ship_charges BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER archived_rookie_charge_no_insert BEFORE INSERT ON dogma_charges BEGIN SELECT RAISE(ABORT,'rookie charge samples are archived'); END;
      CREATE TRIGGER archived_rookie_charge_no_update BEFORE UPDATE ON dogma_charges BEGIN SELECT RAISE(ABORT,'rookie charge samples are archived'); END;
      CREATE TABLE docked_ship_switch_receipts(
        operation BLOB PRIMARY KEY CHECK(typeof(operation)='blob' AND length(operation)=16),
        character_id INTEGER NOT NULL REFERENCES characters(id),old_ship_id INTEGER NOT NULL REFERENCES items(id),new_ship_id INTEGER NOT NULL REFERENCES items(id),
        old_context_revision INTEGER NOT NULL CHECK(old_context_revision>0),new_context_revision INTEGER NOT NULL CHECK(new_context_revision=old_context_revision+1),
        old_data_revision INTEGER NOT NULL CHECK(old_data_revision>0),new_data_revision INTEGER NOT NULL CHECK(new_data_revision>old_data_revision),
        sim_time INTEGER NOT NULL CHECK(sim_time>0),UNIQUE(character_id,new_context_revision));
      CREATE TRIGGER docked_ship_switch_no_replace BEFORE INSERT ON docked_ship_switch_receipts WHEN EXISTS(SELECT 1 FROM docked_ship_switch_receipts WHERE operation=NEW.operation OR (character_id=NEW.character_id AND new_context_revision=NEW.new_context_revision)) BEGIN SELECT RAISE(ABORT,'ship switch receipt already exists'); END;
      CREATE TRIGGER docked_ship_switch_no_update BEFORE UPDATE ON docked_ship_switch_receipts BEGIN SELECT RAISE(ABORT,'ship switch receipt is immutable'); END;
      CREATE TRIGGER docked_ship_switch_no_delete BEFORE DELETE ON docked_ship_switch_receipts BEGIN SELECT RAISE(ABORT,'ship switch receipt is immutable'); END;
    "#)?;
    let mismatch:bool=tx.prepare_cached("SELECT (SELECT count(*) FROM docked_ship_initializations)<>(SELECT count(*) FROM dogma_rookie_state) OR (SELECT count(*) FROM docked_ship_charge_initializations)<>(SELECT count(*) FROM dogma_charge_initialization) OR (SELECT count(*) FROM docked_ship_charges)<>(SELECT count(*) FROM dogma_charges)")?.query_row([],|r|r.get(0))?;
    if mismatch {
        return Err(Error::Integrity(
            "ship state migration count mismatch".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        characters::tests::{command, fixture, skill_manifest},
        development_commands::{CommandKind, DevelopmentCommand, ItemGrant},
        dogma::{
            DogmaTransitionEvaluator, DogmaTransitionPlan,
            charges::{ChargeSpec, InitializeRookieCharges},
        },
    };
    use crucysian_domain::roles::ROLE_ADMIN;

    pub(crate) struct Stable;
    impl DogmaTransitionEvaluator for Stable {
        fn evaluate(
            &self,
            _before: &super::super::dogma::DockedDogmaSnapshot,
            after: &super::super::dogma::DockedDogmaSnapshot,
        ) -> Result<DogmaTransitionPlan> {
            Ok(DogmaTransitionPlan {
                charges: vec![spec(if after.profile.ship_type_id == 9858 {
                    200.0
                } else {
                    100.0
                })],
                passive_effects: vec![],
                attribute_deltas: vec![],
                item_changes: vec![],
                offline_modules: vec![],
            })
        }
    }
    struct Publication(bool);
    impl BoardingPublication for Publication {
        fn committed(&mut self) {
            self.0 = true;
        }
    }
    fn spec(capacity: f64) -> ChargeSpec {
        ChargeSpec {
            charge_attribute: 18,
            capacity_attribute: 482,
            recharge_attribute: 55,
            capacity,
            recharge_millis: 1000.0,
        }
    }

    #[test]
    fn capsule_returns_issue_one_fitted_boardable_rookie_ship_only_where_needed() -> Result<()> {
        use crate::docked_capsule::CAPSULE_TYPE;
        use crate::docked_inventory::DockedContainer;
        use crate::space::{SpaceMove, tests::{commit, request, static_map, undock}};

        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("return.sqlite"))?;
        static_map(&db)?;
        db.call(|conn| {
            conn.execute_batch(
                "INSERT INTO static_npcStations VALUES(60,7,0),(61,7,0),(62,7,1),(63,7,0);
                 CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER);
                 CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER);
                 INSERT INTO static_cache_600004 VALUES(3300,3),(3301,3),(670,29),(588,237),
                     (587,25),(3636,53),(3651,54),(34,18);
                 INSERT INTO static_cache_600002 VALUES(3,16),(29,6),(237,6),(25,6),
                     (53,7),(54,7),(18,4);
                 ALTER TABLE static_cache_600004 ADD COLUMN volume REAL DEFAULT 1.0;
                 ALTER TABLE static_cache_600004 ADD COLUMN capacity REAL DEFAULT 100.0;",
            )?;
            Ok(())
        })?;
        let mut start = command(1, "Coming Home", 1);
        start.ship_type_id = 588;
        let character = db.create_character_transaction(start)?.character_id;
        let profile = db.character_state_snapshot(1, character)?;
        db.begin_simulation_clock(100)?;
        db.initialize_rookie_charges(InitializeRookieCharges {
            account_id: 1,
            character_id: character,
            expected_context_revision: profile.context_revision,
            expected_data_revision: profile.data_revision,
            at_sim_time: 100,
            charges: vec![spec(100.0)],
            passive_effects: vec![],
        })?;
        let evaluator: Arc<dyn DogmaTransitionEvaluator> = Arc::new(Stable);
        db.register_dogma_transition_evaluator(&evaluator)?;
        let rules = Arc::clone(skill_manifest().rules());
        let capsule = db.docked_capsule(1, character, 1, 6)?.item.item.id;
        let board = |target, op, old_capacity, new_capacity| -> Result<crate::CharacterStateSnapshot> {
            let before = db.character_state_snapshot(1, character)?;
            let request = DockedShipRequest {
                account_id: 1, character_id: character,
                expected_context_revision: before.context_revision,
                expected_data_revision: before.data_revision,
                old_ship_id: before.ship_item_id, new_ship_id: target,
                now_filetime: 10, at_sim_time: 100,
            };
            let BoardingPreview::Ready { before, after, grant_nonce } =
                db.preview_docked_ship(request, Arc::clone(&rules))?
            else { panic!("unexpected pending settlement") };
            let plan = crate::dogma::DogmaBoardingPlan {
                before_charges: vec![spec(old_capacity)], before_passive_effects: vec![],
                parked_charges: vec![spec(old_capacity)], embarked_charges: vec![spec(new_capacity)],
                embarked_passive_effects: vec![], offline_modules: vec![],
            };
            let result = db.commit_docked_ship(
                BoardingCommit { operation: [op; 16], request, before, after, grant_nonce, plan, requirements: vec![] },
                |_, _, _, _| Ok(Publication(false)),
            )?;
            drop(result.publication);
            db.flush()?;
            Ok(result.profile)
        };
        let pod = board(capsule, 1, 100.0, 50.0)?;
        assert_eq!(pod.ship_type_id, CAPSULE_TYPE);
        db.call(move |conn| {
            // A packaged frigate, another owner's ship and the pilot's loose minerals.
            conn.execute_batch(&format!(
                "INSERT INTO items VALUES
                    (1000000200000,587,{character},61,2),
                    (1000000200001,587,90000012,60,1),
                    (1000000200002,34,{character},60,40),
                    (1000000200003,34,{character},{capsule},1);
                 INSERT INTO item_metadata VALUES
                    (1000000200000,4,0),(1000000200001,4,1),
                    (1000000200002,4,0),(1000000200003,5,0);"
            ))?;
            Ok(())
        })?;
        let my_starters = || -> Result<Vec<i64>> {
            db.read(move |conn| {
                let mut stmt = conn.prepare("SELECT id FROM items WHERE owner_id=?1 AND type_id=588 ORDER BY id")?;
                let rows = stmt.query_map([character], |r| r.get(0))?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            })
        };
        let first = my_starters()?;
        assert_eq!(first.len(), 1);
        let mut docked = db.character_state_snapshot(1, character)?;
        // A non-empty capsule cannot collect a hull. Then test each disqualifier alone.
        for (op, destination) in [(2, 63), (4, 6), (6, 61), (8, 62)] {
            let space = commit(&db, &docked, undock(docked.docked_station()?), op)?;
            docked = commit(&db, &space, SpaceMove::Dock { station: destination }, op + 1)?;
            assert_eq!(my_starters()?, first);
            if destination == 63 {
                db.call(|c| Ok(c.execute("UPDATE items SET location_id=63 WHERE id=1000000200003", [])?))?;
                docked = db.character_state_snapshot(1, character)?;
            }
        }
        let space = commit(&db, &docked, undock(62), 10)?;
        let home = SpaceMove::Dock { station: 60 };
        let rejected = db.commit_space_transition(
            request(&space, home), space.clone(), [11; 16], None,
            |_, _| Err::<Publication, _>(Error::Conflict("cannot publish dock")),
        );
        assert!(matches!(rejected, Err(Error::Conflict("cannot publish dock"))));
        assert_eq!(my_starters()?, first);
        assert_eq!(db.character_state_snapshot(1, character)?, space);
        let arrived = commit(&db, &space, home, 11)?;
        assert!(matches!(commit(&db, &space, home, 11), Err(Error::Conflict(_))));
        assert_eq!(arrived.ship_item_id, capsule);
        let hangar = db.selected_inventory_snapshot(1, character, arrived.context_revision, DockedContainer::Hangar, 20)?;
        let fresh = hangar.items.iter().find(|row| row.item.type_id == 588).unwrap();
        assert_eq!((fresh.flag_id, fresh.encoded_singleton, fresh.item.quantity), (4, 1, 1));
        let replacement = fresh.item.id;
        let collect_fit = || -> Result<Vec<(u64, u64, u32)>> {
            let profile = db.character_state_snapshot(1, character)?;
            let inventory = db.selected_inventory_snapshot(1, character, profile.context_revision, DockedContainer::Item(replacement), 20)?;
            let mut fit: Vec<_> = inventory.items.iter().map(|i| (i.item.id, i.item.type_id, i.flag_id)).collect();
            fit.sort_unstable_by_key(|entry| entry.2);
            Ok(fit)
        };
        let fit = collect_fit()?;
        assert_eq!(fit.iter().map(|r| (r.1, r.2)).collect::<Vec<_>>(), [(3636, 27), (3651, 28)]);
        let space = commit(&db, &arrived, undock(60), 12)?;
        commit(&db, &space, home, 13)?;
        assert_eq!(my_starters()?, [first[0], replacement as i64]);
        assert_eq!(collect_fit()?, fit);
        let ready = board(replacement, 14, 50.0, 100.0)?;
        assert_eq!((ready.ship_item_id, ready.ship_type_id, ready.wallet_balance), (replacement, 588, 500_000));
        db.shutdown()
    }

    #[test]
    fn owned_ship_switch_rolls_back_then_reboards_preserved_charge() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("boarding.sqlite"))?;
        let created = db.create_character_transaction(command(1, "Boarding Pilot", 1))?;
        let character = created.character_id;
        let profile = db.character_state_snapshot(1, character)?;
        db.begin_simulation_clock(100)?;
        db.initialize_rookie_charges(InitializeRookieCharges {
            account_id: 1,
            character_id: character,
            expected_context_revision: 1,
            expected_data_revision: profile.data_revision,
            at_sim_time: 100,
            charges: vec![spec(100.0)],
            passive_effects: vec![],
        })?;
        let old_ship = created.ship_item_id;
        db.call(move |conn| {
            // A previously established, differently damaged hull: only its damage
            // changes after initialization (space combat persists it).
            conn.prepare_cached("UPDATE docked_ship_initializations SET hull_damage=12.0,armor_damage=7.0 WHERE ship_id=?1")?.execute([id(old_ship)?])?;
            conn.prepare_cached("UPDATE docked_ship_charges SET value=40.0,revision=revision+1 WHERE ship_id=?1")?.execute([id(old_ship)?],
            )?;
            Ok(())
        })?;
        let evaluator: Arc<dyn DogmaTransitionEvaluator> = Arc::new(Stable);
        db.register_dogma_transition_evaluator(&evaluator)?;
        let profile = db.character_state_snapshot(1, character)?;
        let grant = DevelopmentCommand {
            server_nonce: [7; 16],
            account_id: 1,
            character_id: character,
            expected_context_revision: 1,
            actor_roles: ROLE_ADMIN,
            catalog_generation: profile.catalog_generation,
            catalog_manifest_sha256: profile.catalog_manifest_sha256,
            effective_filetime: 1,
            kind: CommandKind::GrantItems {
                items: vec![ItemGrant {
                    type_id: 9858,
                    quantity: 1,
                    assembled: true,
                }],
            },
        };
        let target = db
            .execute_development_command(grant, |_| Ok(()))
            .map_err(|_| Error::Invalid("fixture issuance failed"))?
            .receipt
            .new_items[0]
            .item
            .id;
        // A module stored online aboard the target (as a GM's fitted hull is) that the
        // boarding plan finds no longer fits: it comes aboard offline, and the commit
        // hands the publication the committed state. Storage checks no category
        // here; the fixture's one type stands in for the module.
        let module = db
            .execute_development_command(
                DevelopmentCommand {
                    server_nonce: [8; 16],
                    account_id: 1,
                    character_id: character,
                    expected_context_revision: 1,
                    actor_roles: ROLE_ADMIN,
                    catalog_generation: profile.catalog_generation,
                    catalog_manifest_sha256: profile.catalog_manifest_sha256,
                    effective_filetime: 1,
                    kind: CommandKind::GrantItems { items: vec![ItemGrant { type_id: 9858, quantity: 1, assembled: true }] },
                },
                |_| Ok(()),
            )
            .map_err(|_| Error::Invalid("fixture issuance failed"))?
            .receipt
            .new_items[0]
            .item
            .id;
        db.call(move |conn| {
            conn.execute("UPDATE items SET location_id=?2 WHERE id=?1", [id(module)?, id(target)?])?;
            conn.execute("INSERT INTO item_metadata VALUES(?1,27,1)", [id(module)?])?;
            conn.execute("INSERT INTO fitted_module_states VALUES(?1,?2,?3,1,50,0.0,NULL,1)", [id(module)?, id(target)?, id(character)?])?;
            Ok(())
        })?;
        let rules = Arc::clone(skill_manifest().rules());
        let make_request = |profile: &crate::CharacterStateSnapshot, target| DockedShipRequest {
            account_id: 1,
            character_id: character,
            expected_context_revision: profile.context_revision,
            expected_data_revision: profile.data_revision,
            old_ship_id: profile.ship_item_id,
            new_ship_id: target,
            now_filetime: 1,
            at_sim_time: 100,
        };
        let profile = db.character_state_snapshot(1, character)?;
        let request = make_request(&profile, target);
        let BoardingPreview::Ready {
            before,
            after,
            grant_nonce,
        } = db.preview_docked_ship(request, Arc::clone(&rules))?
        else {
            panic!("unexpected pending settlement")
        };
        assert_eq!(before.ship_condition.hull_damage, 12.0);
        assert_eq!(before.ship_condition.armor_damage, 7.0);
        assert_eq!(
            after.ship_condition,
            super::super::dogma::RookieShipCondition::pristine()
        );
        let plan = super::super::dogma::DogmaBoardingPlan {
            before_charges: vec![spec(100.0)],
            before_passive_effects: vec![],
            parked_charges: vec![spec(50.0)],
            embarked_charges: vec![spec(200.0)],
            embarked_passive_effects: vec![],
            offline_modules: vec![module],
        };
        assert!(after.module_states.iter().any(|state| state.module_id == module && state.online));
        let failed = BoardingCommit {
            operation: [1; 16],
            request,
            before: before.clone(),
            after: after.clone(),
            grant_nonce,
            plan: plan.clone(),
            requirements: vec![],
        };
        assert!(
            db.commit_docked_ship::<Publication, _>(failed, |_, _, _, _| Err(Error::Invalid(
                "reject publication"
            )))
            .is_err()
        );
        assert_eq!(db.character_state_snapshot(1, character)?, profile);
        let mut stale_after = after.clone();
        stale_after.ship_condition.hull_damage = 99.0;
        let stale = BoardingCommit {
            operation: [4; 16],
            request,
            before: before.clone(),
            after: stale_after,
            grant_nonce,
            plan: plan.clone(),
            requirements: vec![],
        };
        assert!(matches!(
            db.commit_docked_ship(stale, |_, _, _, _| Ok(Publication(false))),
            Err(Error::Conflict("target ship condition changed"))
        ));
        assert_eq!(db.character_state_snapshot(1, character)?, profile);
        let committed = db.commit_docked_ship(
            BoardingCommit {
                operation: [2; 16],
                request,
                before,
                after,
                grant_nonce,
                plan,
                requirements: vec![],
            },
            move |_, _, condition, states| {
                assert_eq!(
                    *condition,
                    super::super::dogma::RookieShipCondition::pristine()
                );
                assert!(matches!(states, [state] if state.module_id == module && !state.online && state.online_since.is_none()));
                Ok(Publication(false))
            },
        )?;
        assert!(committed.prepared.0);
        assert_eq!(committed.profile.ship_item_id, target);
        assert_eq!(committed.charges.samples[0].value, 200.0);
        drop(committed.publication);
        db.flush()?;
        let profile = db.character_state_snapshot(1, character)?;
        let request = make_request(&profile, created.ship_item_id);
        let BoardingPreview::Ready {
            before,
            after,
            grant_nonce,
        } = db.preview_docked_ship(request, Arc::clone(&rules))?
        else {
            panic!("unexpected pending settlement")
        };
        assert_eq!(
            before.ship_condition,
            super::super::dogma::RookieShipCondition::pristine()
        );
        assert_eq!(after.ship_condition.hull_damage, 12.0);
        assert_eq!(after.ship_condition.armor_damage, 7.0);
        let reverse = super::super::dogma::DogmaBoardingPlan {
            before_charges: vec![spec(200.0)],
            before_passive_effects: vec![],
            parked_charges: vec![spec(150.0)],
            embarked_charges: vec![spec(100.0)],
            embarked_passive_effects: vec![],
            offline_modules: vec![],
        };
        let committed = db.commit_docked_ship(
            BoardingCommit {
                operation: [3; 16],
                request,
                before,
                after,
                grant_nonce,
                plan: reverse,
                requirements: vec![],
            },
            |_, _, condition, _| {
                assert_eq!(condition.hull_damage, 12.0);
                assert_eq!(condition.armor_damage, 7.0);
                Ok(Publication(false))
            },
        )?;
        assert_eq!(committed.profile.ship_item_id, created.ship_item_id);
        assert_eq!(committed.charges.samples[0].value, 40.0);
        assert!(committed.stowed_capsule.is_none());
        drop(committed.publication);
        db.flush()?;

        // Leave Ship: the capsule comes out into the hangar (where the client's
        // station view finds its active ship), and boarding the hull it left puts
        // the capsule away again.
        use super::super::docked_capsule::{CapsulePlacement, HANGAR_FLAG, NO_FLAG};
        let profile = db.character_state_snapshot(1, character)?;
        let capsule = db.docked_capsule(1, character, profile.context_revision, profile.docked_station()?)?;
        assert!(matches!(capsule.placement, CapsulePlacement::Created));
        assert_eq!(capsule.item.flag_id, HANGAR_FLAG);
        let capsule_id = capsule.item.item.id;
        let board = |target: u64, plan: super::super::dogma::DogmaBoardingPlan, operation: u8| -> Result<BoardingExecution<Publication>> {
            let profile = db.character_state_snapshot(1, character)?;
            let request = make_request(&profile, target);
            let BoardingPreview::Ready { before, after, grant_nonce } =
                db.preview_docked_ship(request, Arc::clone(&rules))?
            else {
                panic!("unexpected pending settlement")
            };
            db.commit_docked_ship(
                BoardingCommit { operation: [operation; 16], request, before, after, grant_nonce, plan, requirements: vec![] },
                |_, _, _, _| Ok(Publication(false)),
            )
        };
        let into_capsule = board(capsule_id, super::super::dogma::DogmaBoardingPlan {
            before_charges: vec![spec(100.0)],
            before_passive_effects: vec![],
            parked_charges: vec![spec(100.0)],
            embarked_charges: vec![spec(50.0)],
            embarked_passive_effects: vec![],
            offline_modules: vec![],
        }, 5)?;
        assert_eq!(into_capsule.profile.ship_item_id, capsule_id);
        assert!(into_capsule.stowed_capsule.is_none());
        drop(into_capsule.publication);
        db.flush()?;
        let back = board(created.ship_item_id, super::super::dogma::DogmaBoardingPlan {
            before_charges: vec![spec(50.0)],
            before_passive_effects: vec![],
            parked_charges: vec![spec(50.0)],
            embarked_charges: vec![spec(100.0)],
            embarked_passive_effects: vec![],
            offline_modules: vec![],
        }, 6)?;
        assert_eq!(back.profile.ship_item_id, created.ship_item_id);
        let stowed = back.stowed_capsule.as_ref().expect("capsule put away");
        assert_eq!((stowed.item.id, stowed.flag_id), (capsule_id, NO_FLAG));
        drop(back.publication);
        db.flush()?;
        // Leaving the hull again brings the same capsule back out.
        let profile = db.character_state_snapshot(1, character)?;
        let again = db.docked_capsule(1, character, profile.context_revision, profile.docked_station()?)?;
        assert_eq!(again.item.item.id, capsule_id);
        assert!(matches!(again.placement, CapsulePlacement::Shown { flag: NO_FLAG }));
        assert_eq!(again.item.flag_id, HANGAR_FLAG);
        db.shutdown()
    }
}

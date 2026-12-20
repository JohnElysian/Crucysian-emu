//! Atomic, bounded reconciliation of skill changes with initialized dogma state.
use super::{
    charges::{self, ChargeSpec, PassiveEffectKey},
    *,
};
use std::{collections::BTreeSet, sync::Weak};

#[derive(Debug, Clone, Copy)]
pub struct DogmaAttributeDelta {
    pub item_id: u64,
    pub attribute_id: u32,
    pub old_value: f64,
    pub new_value: f64,
}
#[derive(Debug, Clone, Copy)]
pub struct DogmaItemChange {
    pub item_id: u64,
    pub previous_flag: Option<u32>,
}
#[derive(Debug, Clone)]
pub struct DogmaInventoryChange {
    pub item_id: u64,
    pub previous_location: u64,
    pub previous_flag: u32,
    pub previous_quantity: u64,
    pub current: crate::inventory::InventoryItem,
    pub remainder: Option<crate::inventory::InventoryItem>,
}
/// Schema 21 widens the existing prime receipt to represent an explicitly
/// removed implant; existing pending events retain their original values.
pub struct DogmaTransitionPlan {
    pub charges: Vec<ChargeSpec>,
    pub passive_effects: Vec<PassiveEffectKey>,
    pub attribute_deltas: Vec<DogmaAttributeDelta>,
    pub item_changes: Vec<DogmaItemChange>,
    /// Online modules the change leaves over the hull's CPU or power, taken
    /// offline in the same commit (`CheckShipOnlineModules`, 00260:823-895).
    pub offline_modules: Vec<u64>,
}
#[derive(Clone)]
pub struct DogmaBoardingPlan {
    pub before_charges: Vec<ChargeSpec>,
    pub before_passive_effects: Vec<PassiveEffectKey>,
    pub parked_charges: Vec<ChargeSpec>,
    pub embarked_charges: Vec<ChargeSpec>,
    pub embarked_passive_effects: Vec<PassiveEffectKey>,
    /// Stored-online modules of the boarded hull that no longer fit it, left
    /// offline (00260:205-237, 1340-1341).
    pub offline_modules: Vec<u64>,
}
/// Implementations are bounded pure computations over snapshots and immutable catalogues.
pub trait DogmaTransitionEvaluator: Send + Sync {
    /// Validate the item and its direct skill requirements against the
    /// transaction's existing character snapshot before moving inventory.
    fn validate_implant_install(
        &self,
        _snapshot: &DockedDogmaSnapshot,
        _type_id: u32,
    ) -> Result<()> {
        Err(Error::Conflict(
            "implant installation evaluator unavailable",
        ))
    }
    /// Effective skill-training attributes from the same validated Dogma world.
    /// An evaluator without implant support must never silently use base values.
    fn effective_training_attributes(
        &self,
        snapshot: &DockedDogmaSnapshot,
    ) -> Result<crucysian_domain::skills::TrainingAttributes> {
        if snapshot.character_items.len() != snapshot.skills.skills.len() {
            return Err(Error::Conflict(
                "effective implant training rate unavailable",
            ));
        }
        Ok(snapshot.skills.attributes)
    }
    /// What consuming this booster would fix (slot, skill-modified duration and side
    /// effect chances, age limit, requirements), from the pilot's current world.
    fn prepare_booster(
        &self,
        _snapshot: &DockedDogmaSnapshot,
        _item_id: u64,
        _type_id: u32,
    ) -> Result<crate::skills::BoosterPlan> {
        Err(Error::Conflict("booster evaluator unavailable"))
    }
    fn evaluate(
        &self,
        before: &DockedDogmaSnapshot,
        after: &DockedDogmaSnapshot,
    ) -> Result<DogmaTransitionPlan>;
    fn evaluate_boarding(
        &self,
        _before: &DockedDogmaSnapshot,
        _after: &DockedDogmaSnapshot,
    ) -> Result<DogmaBoardingPlan> {
        Err(Error::Invalid("ship boarding evaluator unavailable"))
    }
    fn evaluate_ship_loss(&self, before: &DockedDogmaSnapshot, after: &DockedDogmaSnapshot) -> Result<DogmaBoardingPlan> {
        self.evaluate_boarding(before, after)
    }
}
pub struct SkillTransitionSeed {
    before: DockedDogmaSnapshot,
    evaluator: Arc<dyn DogmaTransitionEvaluator>,
}
impl SkillTransitionSeed {
    /// The pilot's dogma snapshot when the transition began.
    pub(crate) fn before(&self) -> &DockedDogmaSnapshot {
        &self.before
    }
}
impl Storage {
    /// The host retains the strong evaluator; a weak reference avoids an authority/catalogue cycle.
    pub fn register_dogma_transition_evaluator(
        &self,
        evaluator: &Arc<dyn DogmaTransitionEvaluator>,
    ) -> Result<()> {
        let mut slot = self
            .shared
            .dogma_evaluator
            .lock()
            .map_err(|_| Error::Conflict("dogma evaluator lock poisoned"))?;
        if slot.as_ref().and_then(Weak::upgrade).is_some() {
            return Err(Error::Conflict("dogma evaluator already registered"));
        }
        *slot = Some(Arc::downgrade(evaluator));
        Ok(())
    }
    pub fn dogma_transition_evaluator(&self) -> Result<Option<Arc<dyn DogmaTransitionEvaluator>>> {
        Ok(self
            .shared
            .dogma_evaluator
            .lock()
            .map_err(|_| Error::Conflict("dogma evaluator lock poisoned"))?
            .as_ref()
            .and_then(Weak::upgrade))
    }
}
const EVALUATOR_UNAVAILABLE: &str = "initialized dogma evaluator unavailable";
/// Whether this character's dogma is initialized. Refuses while an earlier transition is
/// still undelivered (no skill change, or settled read, may overtake it) and, failing
/// closed, when initialized dogma has no evaluator registered.
pub fn skill_dogma_ready(
    tx: &Transaction<'_>,
    character: i64,
    evaluator: Option<&Arc<dyn DogmaTransitionEvaluator>>,
) -> Result<bool> {
    let initialized: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_charge_initialization WHERE character_id=?1)")?
        .query_row([character], |r| r.get(0))?;
    if !initialized {
        return Ok(false);
    }
    let pending: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0)")?
        .query_row([character], |r| r.get(0))?;
    if pending {
        return Err(Error::PendingDogmaTransition);
    }
    if evaluator.is_none() {
        return Err(Error::Conflict(EVALUATOR_UNAVAILABLE));
    }
    Ok(true)
}
/// Called on the SQLite writer before any skill changes, including lazy settlement.
pub fn begin_skill_transition(
    tx: &Transaction<'_>,
    request: SkillRequest,
    before: SkillSnapshot,
    evaluator: Option<Arc<dyn DogmaTransitionEvaluator>>,
) -> Result<Option<SkillTransitionSeed>> {
    let character = id(request.character_id)?;
    if !skill_dogma_ready(tx, character, evaluator.as_ref())? {
        return Ok(None);
    }
    let evaluator = evaluator.ok_or(Error::Conflict(EVALUATOR_UNAVAILABLE))?;
    let before = training_snapshot(tx, request, before)?;
    Ok(Some(SkillTransitionSeed { before, evaluator }))
}
/// Applies the evaluated transition before the same skill transaction commits.
pub fn finish_skill_transition(
    tx: &Transaction<'_>,
    request: SkillRequest,
    seed: Option<SkillTransitionSeed>,
    after: SkillSnapshot,
    at_sim_time: i64,
) -> Result<()> {
    let Some(seed) = seed else {
        return Ok(());
    };
    let after = training_snapshot(tx, request, after)?;
    if after.profile.context_revision != seed.before.profile.context_revision {
        return Err(Error::Conflict("skill transition context changed"));
    }
    crate::mark("after snapshot");
    let mut plan = seed.evaluator.evaluate(&seed.before, &after)?;
    crate::mark("evaluate worlds");
    plan.charges.sort_by_key(|v| v.charge_attribute);
    plan.passive_effects.sort();
    charges::digest(&plan.charges, &plan.passive_effects)?;
    plan.attribute_deltas
        .sort_by_key(|d| (d.item_id, d.attribute_id));
    plan.item_changes.sort_by_key(|v| v.item_id);
    if plan.attribute_deltas.len() > 1_000_000
        || plan.item_changes.len() > MAX_ITEMS
        || plan
            .attribute_deltas
            .windows(2)
            .any(|w| (w[0].item_id, w[0].attribute_id) == (w[1].item_id, w[1].attribute_id))
        || plan
            .item_changes
            .windows(2)
            .any(|w| w[0].item_id == w[1].item_id)
        || plan.attribute_deltas.iter().any(|d| {
            d.item_id == 0
                || d.attribute_id == 0
                || !d.old_value.is_finite()
                || !d.new_value.is_finite()
        })
    {
        return Err(Error::Invalid("invalid dogma transition plan"));
    }
    let valid_items: BTreeSet<u64> = std::iter::once(after.profile.character_id)
        .chain(std::iter::once(after.profile.ship_item_id))
        .chain(after.character_items.iter().map(|i| i.item.id))
        .chain(after.ship_items.iter().map(|i| i.item.id))
        .collect();
    let removed: Vec<_> = seed
        .before
        .character_items
        .iter()
        .filter(|item| !valid_items.contains(&item.item.id))
        .collect();
    for item in &removed {
        let terminal: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id JOIN inventory_item_tombstones t ON t.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2 AND i.location_id=10 AND i.quantity=1 AND m.flag_id=147 AND m.encoded_singleton=1)")?.query_row(params![id(item.item.id)?,id(request.character_id)?], |r| r.get(0))?;
        if !matches!(item.flag_id, 88 | 89)
            || !terminal
            || !plan.item_changes.iter().any(|change| {
                change.item_id == item.item.id && change.previous_flag == Some(item.flag_id)
            })
        {
            return Err(Error::Invalid("removed dogma item lacks worn-item tombstone"));
        }
    }
    if plan
        .attribute_deltas
        .iter()
        .any(|d| !valid_items.contains(&d.item_id))
        || plan.item_changes.iter().any(|i| {
            if matches!(i.previous_flag, Some(88 | 89)) {
                !removed.iter().any(|removed| removed.item.id == i.item_id)
            } else {
                !valid_items.contains(&i.item_id)
                    || i.previous_flag.is_some_and(|v| v != 7 && v != 61)
            }
        })
        || plan
            .passive_effects
            .iter()
            .any(|e| !valid_items.contains(&e.item_id))
    {
        return Err(Error::Invalid("foreign item in dogma transition"));
    }
    let character = id(request.character_id)?;
    let ship = id(after.profile.ship_item_id)?;
    let (ship_id,charge_count,passive_count):(i64,i64,i64)=tx.prepare_cached("SELECT i.ship_id,i.charge_count,s.active_count FROM docked_ship_charge_initializations i JOIN dogma_passive_state s ON s.character_id=i.character_id WHERE i.character_id=?1 AND i.ship_id=?2")?.query_row(params![character,id(after.profile.ship_item_id)?],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?.ok_or(Error::IncompleteCharacterProfile)?;
    if ship_id != ship || charge_count < 0 || passive_count < 0 {
        return Err(Error::IncompleteCharacterProfile);
    }
    let old = charges::read_samples(tx, character, ship, charge_count as usize)?;
    let passives = charges::read_passives(tx, character, passive_count as usize)?;
    if old.len() != plan.charges.len()
        || old.iter().zip(&plan.charges).any(|(a, b)| {
            a.spec.charge_attribute != b.charge_attribute
                || a.spec.capacity_attribute != b.capacity_attribute
                || a.spec.recharge_attribute != b.recharge_attribute
        })
    {
        return Err(Error::Conflict("dogma charge identity changed"));
    }
    let old_effects: BTreeSet<_> = passives.iter().map(|p| p.key).collect();
    let new_effects: BTreeSet<_> = plan.passive_effects.iter().copied().collect();
    let changed = old.iter().zip(&plan.charges).any(|(a, b)| a.spec != *b)
        || old_effects != new_effects
        || !plan.attribute_deltas.is_empty()
        || !plan.item_changes.is_empty()
        || !plan.offline_modules.is_empty();
    if !changed {
        return Ok(());
    }
    let pending:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0)")?.query_row([character],|r|r.get(0))?;
    if pending {
        return Err(Error::PendingDogmaTransition);
    }
    charges::advance_clock(tx, at_sim_time)?;
    for (sample, spec) in old.iter().zip(&plan.charges) {
        if sample.spec != *spec {
            charges::rebase_charge_in_transaction(
                tx,
                request.character_id,
                after.profile.ship_item_id,
                spec.charge_attribute,
                sample.revision,
                at_sim_time,
                spec.capacity,
                spec.recharge_millis,
            )?;
        }
    }
    for effect in old_effects.difference(&new_effects) {
        tx.prepare_cached("DELETE FROM dogma_passive_effects WHERE character_id=?1 AND item_id=?2 AND effect_id=?3")?.execute(params![character,id(effect.item_id)?,effect.effect_id])?;
    }
    for effect in new_effects.difference(&old_effects) {
        tx.prepare_cached("INSERT INTO dogma_passive_effects VALUES(?1,?2,?3,?4)")?.execute(params![
                character,
                id(effect.item_id)?,
                effect.effect_id,
                at_sim_time
            ],
        )?;
    }
    if old_effects != new_effects {
        tx.prepare_cached("UPDATE dogma_passive_state SET active_count=?2,revision=revision+1 WHERE character_id=?1")?.execute(params![character,new_effects.len() as i64])?;
    }
    crate::fitting::take_offline(tx, ship, &plan.offline_modules)?;
    // A suspended pilot has no selected stream to receive incremental Dogma
    // frames. The effects above and all skill facts are durable. Cancellation
    // attaches a new context with a full prime. A selected-only outbox row
    // here would fence the cancellation itself until an impossible receipt.
    if after.profile.delete_prepare_time.is_some_and(|time| time > 0) {
        return Ok(());
    }
    let revision: i64 = tx.prepare_cached("SELECT data_revision FROM character_runtime WHERE character_id=?1")?.query_row([character],
        |r| r.get(0),
    )?;
    let through: i64 = tx.prepare_cached("SELECT COALESCE(MAX(event_id),0) FROM skill_events WHERE character_id=?1")?.query_row([character],
        |r| r.get(0),
    )?;
    tx.prepare_cached("INSERT INTO dogma_transition_outbox(character_id,sim_time,data_revision,through_skill_event_id,delivered) VALUES(?1,?2,?3,?4,0)")?.execute(params![character,at_sim_time,revision,through])?;
    let event = tx.last_insert_rowid();
    for d in plan.attribute_deltas {
        tx.prepare_cached("INSERT INTO dogma_transition_delta VALUES(?1,?2,?3,?4,?5)")?.execute(params![
                event,
                id(d.item_id)?,
                d.attribute_id,
                d.old_value,
                d.new_value
            ],
        )?;
    }
    for item in plan.item_changes {
        tx.prepare_cached("INSERT INTO dogma_transition_prime VALUES(?1,?2,?3)")?.execute(params![event, id(item.item_id)?, item.previous_flag],
        )?;
    }
    // A booster retired by settlement leaves with this event (kind 6); an implant's
    // removal records its own receipt (kind 3) after the transition.
    for item in removed.iter().filter(|item| item.flag_id == crate::skills::FLAG_BOOSTER) {
        tx.prepare_cached("INSERT INTO dogma_inventory_transfers VALUES(?1,?2,6,?3,88,1,NULL)")?.execute(params![event, id(item.item.id)?, character])?;
    }
    Ok(())
}
#[derive(Debug, Clone)]
pub struct PendingDogmaTransition {
    pub event_id: u64,
    pub character_id: u64,
    pub sim_time: i64,
    pub data_revision: u64,
    pub through_skill_event_id: u64,
    pub deltas: Vec<DogmaAttributeDelta>,
    pub item_changes: Vec<DogmaItemChange>,
    pub inventory_changes: Vec<DogmaInventoryChange>,
}
impl Storage {
    pub fn pending_dogma_transition(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
    ) -> Result<Option<PendingDogmaTransition>> {
        self.read(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let profile=characters::snapshot_in_transaction(&tx,id(account_id)?,id(character_id)?)?;
            if profile.context_revision!=expected_context_revision {return Err(Error::Conflict("selected dogma context changed"));}
            let row:Option<(i64,i64,i64,i64)>=tx.prepare_cached("SELECT event_id,sim_time,data_revision,through_skill_event_id FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0")?.query_row([id(character_id)?],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
            let Some((event,sim_time,revision,through))=row else {tx.commit()?;return Ok(None);};
            if event<=0||sim_time<=0||revision<=0||through<0||profile.data_revision!=revision as u64 {return Err(Error::Conflict("pending dogma transition revision changed"));}
            let deltas={let mut q=tx.prepare_cached("SELECT item_id,attribute_id,old_value,new_value FROM dogma_transition_delta WHERE event_id=?1 ORDER BY item_id,attribute_id LIMIT 1000001")?; let mut rows=q.query([event])?;let mut out=Vec::new();while let Some(r)=rows.next()? {let (item,attr,old,new):(i64,i64,f64,f64)=(r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?);if item<=0||attr<=0||!old.is_finite()||!new.is_finite()||out.len()>=1_000_000{return Err(Error::Integrity("invalid pending dogma delta".into()));}out.push(DogmaAttributeDelta{item_id:item as u64,attribute_id:u32::try_from(attr).map_err(|_|Error::Invalid("invalid dogma attribute"))?,old_value:old,new_value:new});}out};
            let item_changes={let mut q=tx.prepare_cached("SELECT item_id,previous_flag FROM dogma_transition_prime WHERE event_id=?1 ORDER BY item_id LIMIT 10001")?;let mut rows=q.query([event])?;let mut out=Vec::new();while let Some(r)=rows.next()? {let item:i64=r.get(0)?;let previous_flag:Option<u32>=r.get(1)?;if item<=0||out.len()>=MAX_ITEMS||previous_flag.is_some_and(|v|v!=7 && v!=61 && v!=88 && v!=89){return Err(Error::Integrity("invalid pending dogma item change".into()));}out.push(DogmaItemChange{item_id:item as u64,previous_flag});}out};
            let inventory_changes={let mut q=tx.prepare_cached("SELECT b.item_id,b.old_location,b.old_flag,b.old_quantity,b.remainder_id,i.type_id,b.kind,i.location_id,m.flag_id,i.quantity,m.encoded_singleton FROM dogma_inventory_transfers b JOIN items i ON i.id=b.item_id JOIN item_metadata m ON m.item_id=i.id WHERE b.event_id=?1 AND i.owner_id=?2 AND i.quantity=1 AND ((b.kind=1 AND m.encoded_singleton=1 AND i.location_id=?2 AND m.flag_id=7 AND EXISTS(SELECT 1 FROM skill_progress p WHERE p.item_id=i.id AND p.character_id=?2)) OR (b.kind=2 AND m.encoded_singleton=1 AND i.location_id=?2 AND m.flag_id=89 AND NOT EXISTS(SELECT 1 FROM skill_progress p WHERE p.item_id=i.id)) OR (b.kind=3 AND m.encoded_singleton=1 AND i.location_id=10 AND m.flag_id=147 AND EXISTS(SELECT 1 FROM inventory_item_tombstones t WHERE t.item_id=i.id)) OR (b.kind=4 AND m.encoded_singleton=0 AND i.type_id=29668 AND i.location_id=10 AND m.flag_id=147 AND EXISTS(SELECT 1 FROM inventory_item_tombstones t WHERE t.item_id=i.id)) OR (b.kind=5 AND m.encoded_singleton=1 AND i.location_id=?2 AND m.flag_id=88 AND EXISTS(SELECT 1 FROM character_boosters x WHERE x.item_id=i.id AND x.character_id=?2)) OR (b.kind=6 AND m.encoded_singleton=1 AND i.location_id=10 AND m.flag_id=147 AND EXISTS(SELECT 1 FROM inventory_item_tombstones t WHERE t.item_id=i.id))) ORDER BY b.item_id LIMIT 17")?;
                let rows=q.query_map(params![event,id(character_id)?],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,u32>(2)?,r.get::<_,i64>(3)?,r.get::<_,Option<i64>>(4)?,r.get::<_,i64>(5)?,r.get::<_,u8>(6)?,r.get::<_,i64>(7)?,r.get::<_,u32>(8)?,r.get::<_,i64>(9)?,r.get::<_,i64>(10)?)))?.collect::<std::result::Result<Vec<_>,_>>()?;
                let total:i64=tx.prepare_cached("SELECT count(*) FROM dogma_inventory_transfers WHERE event_id=?1")?.query_row([event],|r|r.get(0))?;
                if rows.len()>16 || rows.len()!=total as usize {return Err(Error::Integrity("invalid inventory transfer transition".into()));}
                let mut result=Vec::new();for (item,location,flag,quantity,remainder,type_id,kind,current_location,current_flag,current_quantity,singleton) in rows {
                    let valid_origin=match kind {1|2|5=>[4,5].contains(&flag)&&item_changes.iter().any(|p|p.item_id==item as u64&&p.previous_flag.is_none()),3=>location==id(character_id)?&&flag==89&&quantity==1&&item_changes.iter().any(|p|p.item_id==item as u64&&p.previous_flag==Some(89)),4=>profile.is_docked_hangar(location)&&flag==4&&type_id==29668,6=>location==id(character_id)?&&flag==88&&quantity==1&&item_changes.iter().any(|p|p.item_id==item as u64&&p.previous_flag==Some(88)),_=>false};
                    if item<=0||location<=0||quantity<=0||type_id<=0||current_location<=0||current_quantity!=1||singleton!=if kind==4 {0} else {1}||!valid_origin {return Err(Error::Integrity("invalid inventory transfer facts".into()));}
                    let remainder=if let Some(remainder)=remainder {let valid:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.type_id=?2 AND i.owner_id=?3 AND i.location_id=?4 AND i.quantity=?5 AND m.flag_id=?6 AND m.encoded_singleton=0)")?.query_row(params![remainder,type_id,id(character_id)?,location,quantity-1,flag],|r|r.get(0))?;if !valid||quantity<=1||kind==3||kind==6{return Err(Error::Integrity("invalid remaining inventory stack".into()));}Some(crate::inventory::InventoryItem{item:crate::Item{id:remainder as u64,type_id:type_id as u64,owner_id:character_id,location_id:location as u64,quantity:(quantity-1) as u64},flag_id:flag,encoded_singleton:0})}else{if quantity!=1{return Err(Error::Integrity("inventory remainder missing".into()));}None};
                    let current=crate::inventory::InventoryItem{item:crate::Item{id:item as u64,type_id:type_id as u64,owner_id:character_id,location_id:current_location as u64,quantity:1},flag_id:current_flag,encoded_singleton:singleton as u64};
                    result.push(DogmaInventoryChange{item_id:item as u64,previous_location:location as u64,previous_flag:flag,previous_quantity:quantity as u64,current,remainder});}
                result};
            if item_changes.iter().filter(|change| matches!(change.previous_flag, Some(88 | 89))).any(|change| !inventory_changes.iter().any(|transfer| transfer.item_id == change.item_id && Some(transfer.previous_flag) == change.previous_flag && transfer.current.flag_id == 147)) {
                return Err(Error::Integrity("removed worn item transfer receipt missing".into()));
            }
            tx.commit()?;Ok(Some(PendingDogmaTransition{event_id:event as u64,character_id,sim_time,data_revision:revision as u64,through_skill_event_id:through as u64,deltas,item_changes,inventory_changes}))
        })
    }
    /// Called only after the ordered notification batch has been published.
    pub fn acknowledge_dogma_transition(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
        event_id: u64,
        expected_data_revision: u64,
    ) -> Result<()> {
        self.call(move |conn| {let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;let profile=characters::snapshot_in_transaction(&tx,id(account_id)?,id(character_id)?)?;if profile.context_revision!=expected_context_revision||profile.data_revision!=expected_data_revision{return Err(Error::Conflict("dogma transition acknowledgement context changed"));}let changed=tx.prepare_cached("UPDATE dogma_transition_outbox SET delivered=1 WHERE event_id=?1 AND character_id=?2 AND data_revision=?3 AND delivered=0 AND NOT EXISTS(SELECT 1 FROM skill_events s WHERE s.character_id=dogma_transition_outbox.character_id AND s.event_id<=dogma_transition_outbox.through_skill_event_id AND s.delivered=0)")?.execute(params![id(event_id)?,id(character_id)?,id(expected_data_revision)?])?;if changed!=1{return Err(Error::Conflict("dogma transition acknowledgement changed"));}tx.commit()?;Ok(())})
    }
    pub fn dogma_initialized(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
    ) -> Result<bool> {
        self.read(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let p = characters::snapshot_in_transaction(&tx, id(account_id)?, id(character_id)?)?;
            if p.context_revision != expected_context_revision {
                return Err(Error::Conflict("selected dogma context changed"));
            }
            let exists = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_charge_initialization WHERE character_id=?1)")?.query_row([id(character_id)?],
                |r| r.get(0),
            )?;
            tx.commit()?;
            Ok(exists)
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture, skill_manifest};
    use charges::{ChargeSpec, InitializeRookieCharges, PassiveEffectKey};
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
                    capacity: 200.0,
                    recharge_millis: 2000.0,
                }],
                passive_effects: vec![PassiveEffectKey {
                    item_id: a.profile.character_id,
                    effect_id: 8,
                }],
                attribute_deltas: vec![DogmaAttributeDelta {
                    item_id: a.skills.skills[0].item_id,
                    attribute_id: 276,
                    old_value: old,
                    new_value: new,
                }],
                item_changes: vec![],
                offline_modules: vec![],
            })
        }
    }
    struct StableEvaluator;
    impl DogmaTransitionEvaluator for StableEvaluator {
        fn evaluate(
            &self,
            before: &DockedDogmaSnapshot,
            after: &DockedDogmaSnapshot,
        ) -> Result<DogmaTransitionPlan> {
            let old = before.skills.skills[0].skill_points;
            let new = after.skills.skills[0].skill_points;
            let attribute_deltas = if old == new {
                vec![]
            } else {
                vec![DogmaAttributeDelta {
                    item_id: after.skills.skills[0].item_id,
                    attribute_id: 276,
                    old_value: old,
                    new_value: new,
                }]
            };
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
                attribute_deltas,
                item_changes: vec![],
                offline_modules: vec![],
            })
        }
    }
    #[test]
    fn reentry_settlement_pending_recovery_and_revision_fence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("reentry.sqlite"))?;
        let created = db.create_character_transaction(command(1, "Reentry Pilot", 1))?;
        let character = created.character_id;
        let profile = db.character_state_snapshot(1, character)?;
        let context = profile.context_revision;
        let rules = Arc::clone(skill_manifest().rules());
        let start = SkillRequest {
            account_id: 1,
            character_id: character,
            now_filetime: 1,
            at_sim_time: 1,
            expected_context_revision: Some(context),
        };
        let before = db.current_skills_snapshot(start, Arc::clone(&rules))?;
        // Two queued levels: each level's end gives settlement real work, a completion.
        let active = db.replace_skill_queue(
            crate::skills::QueueUpdate {
                request: start,
                expected_revision: before.revision,
                queue: (2..=3)
                    .map(|target_level| crate::skills::QueueEntry {
                        type_id: 3300,
                        target_level,
                    })
                    .collect(),
            },
            Arc::clone(&rules),
        )?;
        let level_two_ends = active.training.as_ref().map(|t| t.ends).unwrap();
        let started = db.pending_skill_events(1, character, 16)?;
        db.ack_skill_events(1, character, started.last().unwrap().id)?;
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
        let evaluator: Arc<dyn DogmaTransitionEvaluator> = Arc::new(StableEvaluator);
        db.register_dogma_transition_evaluator(&evaluator)?;
        let later = SkillRequest {
            now_filetime: level_two_ends + crucysian_domain::skills::FILETIME_MINUTE,
            at_sim_time: 200,
            ..start
        };
        assert!(
            db.pending_dogma_transition(1, character, context)?
                .is_none()
        );
        let selected = db.selection_dogma_snapshot(later, Arc::clone(&rules), 64)?;
        selected.charges.as_ref().expect("initialized charges")
            .require_matching_revision(&selected.snapshot.profile)?;
        let first = selected.snapshot;
        let pending = db
            .pending_dogma_transition(1, character, context)?
            .expect("first settlement creates pending transition");
        assert!(first.skills.skills[0].skill_points > active.skills[0].skill_points);
        let charges = db.dogma_charge_snapshot(1, character, context)?;
        charges.require_matching_revision(&first.profile)?;
        let (current, stored) = db.current_dogma_with_charges(later, Arc::clone(&rules), 64)?;
        stored.require_matching_revision(&first.profile)?;
        assert_eq!(current.skills.revision, first.skills.revision);
        let stale = SkillRequest { expected_context_revision: Some(context + 1), ..later };
        assert!(db.current_dogma_with_charges(stale, Arc::clone(&rules), 64).is_err());
        let reconnected = db.selection_dogma_snapshot(
            SkillRequest {
                now_filetime: later.now_filetime + 100,
                ..later
            },
            Arc::clone(&rules),
            64,
        )?.snapshot;
        assert_eq!(
            reconnected.skills.skills[0].skill_points,
            first.skills.skills[0].skill_points
        );
        assert_eq!(
            db.pending_dogma_transition(1, character, context)?
                .unwrap()
                .event_id,
            pending.event_id
        );
        // A queue read racing initial Dogma settlement must wait for the same
        // durable event, rather than settling again or consuming its timestamp.
        let before_retry = db.current_skills_snapshot(later, Arc::clone(&rules))?;
        assert!(matches!(
            db.skills_snapshot(later, Arc::clone(&rules)),
            Err(Error::PendingDogmaTransition)
        ));
        use crate::development_commands::{
            CommandError, CommandKind, DevelopmentCommand, ItemGrant,
        };
        let issue = DevelopmentCommand {
            server_nonce: [19; 16],
            account_id: 1,
            character_id: character,
            expected_context_revision: context,
            actor_roles: crucysian_domain::roles::development_game_master(),
            catalog_generation: profile.catalog_generation,
            catalog_manifest_sha256: profile.catalog_manifest_sha256,
            effective_filetime: later.now_filetime,
            kind: CommandKind::GrantItems {
                items: vec![ItemGrant {
                    type_id: 601,
                    quantity: 1,
                    assembled: true,
                }],
            },
        };
        assert!(matches!(
            db.execute_development_command(issue.clone(), |_| Ok(())),
            Err(CommandError::Storage(Error::PendingDogmaTransition))
        ));
        assert!(matches!(db.call(move |conn|{conn.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([id(character)?])?;Ok(())}),Err(Error::PendingDogmaTransition)));
        // The completion's skill events are delivered ahead of its dogma transition.
        let completed = db.pending_skill_events(1, character, 16)?;
        db.ack_skill_events(1, character, completed.last().unwrap().id)?;
        db.acknowledge_dogma_transition(
            1,
            character,
            context,
            pending.event_id,
            pending.data_revision,
        )?;
        let after_retry = db.skills_snapshot(later, Arc::clone(&rules))?;
        assert_eq!(after_retry.revision, before_retry.revision);
        assert_eq!(
            after_retry.skills[0].skill_points,
            before_retry.skills[0].skill_points
        );
        let issued = db
            .execute_development_command(issue, |_| Ok(()))
            .expect("ship issuance succeeds after the actual acknowledgement");
        assert_eq!(issued.receipt.new_items.len(), 1);
        // Commit on the writer between the ship read and charge projection.
        // The active reader must still see the original revision, while the
        // next independent read must reject that revision as stale.
        let prior = db.read_current_dogma(later, Arc::clone(&rules), 64, |tx, snapshot| {
            db.call(move |conn| {
                conn.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?
                    .execute([id(character)?])?;
                Ok(())
            })?;
            let profile = crate::characters::snapshot_in_transaction(tx, 1, id(character)?)?;
            let charges = charges::snapshot_with_profile(tx, profile)?;
            charges.require_matching_revision(&snapshot.profile)?;
            Ok(snapshot.profile)
        })?;
        let (current, stored) = db.current_dogma_with_charges(later, Arc::clone(&rules), 64)?;
        stored.require_matching_revision(&current.profile)?;
        assert_eq!(current.profile.data_revision, prior.data_revision + 1);
        assert!(stored.require_matching_revision(&prior).is_err());
        assert!(
            db.dogma_charge_snapshot(1, character, context)?
                .require_matching_revision(&first.profile)
                .is_err()
        );
        let refreshed = db.selection_dogma_snapshot(later, Arc::clone(&rules), 64)?.snapshot;
        db.dogma_charge_snapshot(1, character, context)?
            .require_matching_revision(&refreshed.profile)?;
        assert!(
            db.pending_dogma_transition(1, character, context)?
                .is_none()
        );
        let again = SkillRequest {
            now_filetime: after_retry.training.as_ref().map(|t| t.ends).unwrap()
                + crucysian_domain::skills::FILETIME_MINUTE,
            at_sim_time: 201,
            ..later
        };
        let recovered = db.selection_dogma_snapshot(again, rules, 64)?.snapshot;
        assert!(recovered.skills.skills[0].skill_points > refreshed.skills.skills[0].skill_points);
        assert!(
            db.pending_dogma_transition(1, character, context)?
                .is_some()
        );
        db.shutdown()?;
        Ok(())
    }
    #[test]
    fn transition_is_atomic_rebases_and_preserves_delivery_facts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("transition.sqlite"))?;
        let c = db.create_character_transaction(command(1, "Dogma Atomic", 1))?;
        let p = db.character_state_snapshot(1, c.character_id)?;
        db.begin_simulation_clock(100)?;
        db.initialize_rookie_charges(InitializeRookieCharges {
            account_id: 1,
            character_id: c.character_id,
            expected_context_revision: p.context_revision,
            expected_data_revision: p.data_revision,
            at_sim_time: 100,
            charges: vec![ChargeSpec {
                charge_attribute: 18,
                capacity_attribute: 482,
                recharge_attribute: 55,
                capacity: 100.0,
                recharge_millis: 1000.0,
            }],
            passive_effects: vec![PassiveEffectKey {
                item_id: c.character_id,
                effect_id: 7,
            }],
        })?;
        let evaluator: Arc<dyn DogmaTransitionEvaluator> = Arc::new(Evaluator);
        db.register_dogma_transition_evaluator(&evaluator)?;
        let rules = Arc::clone(skill_manifest().rules());
        let character = c.character_id;
        let context = p.context_revision;
        let run = |commit: bool| {
            let rules = Arc::clone(&rules);
            let evaluator = Arc::clone(&evaluator);
            db.call(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let request = SkillRequest {
                    account_id: 1,
                    character_id: character,
                    now_filetime: 1,
                    at_sim_time: 100,
                    expected_context_revision: Some(context),
                };
                let before = skills::snapshot(&tx, id(character)?, &rules, 1, None)?;
                let item = before.skills[0].item_id;
                let seed = begin_skill_transition(&tx, request, before, Some(evaluator))?;
                tx.prepare_cached("UPDATE skill_progress SET sp=sp+1 WHERE item_id=?1")?.execute([id(item)?],
                )?;
                let after = skills::snapshot(&tx, id(character)?, &rules, 1, None)?;
                finish_skill_transition(&tx, request, seed, after, 4_000_100)?;
                if commit {
                    tx.commit()?;
                }
                Ok(())
            })
        };
        run(false)?;
        assert!(
            db.pending_dogma_transition(1, character, context)?
                .is_none()
        );
        assert_eq!(
            db.dogma_charge_snapshot(1, character, context)?.samples[0]
                .spec
                .capacity,
            100.0
        );
        run(true)?;
        let snapshot = db.dogma_charge_snapshot(1, character, context)?;
        assert_eq!(snapshot.samples[0].spec.capacity, 200.0);
        assert_eq!(snapshot.samples[0].sampled_at, 4_000_100);
        assert_eq!(snapshot.passive_effects[0].key.effect_id, 8);
        assert_eq!(snapshot.passive_effects[0].started_at, 4_000_100);
        let pending = db.pending_dogma_transition(1, character, context)?.unwrap();
        assert_eq!(pending.deltas.len(), 1);
        assert_eq!(
            pending.deltas[0].new_value,
            pending.deltas[0].old_value + 1.0
        );
        assert!(run(true).is_err());
        db.acknowledge_dogma_transition(
            1,
            character,
            context,
            pending.event_id,
            pending.data_revision,
        )?;
        assert!(
            db.pending_dogma_transition(1, character, context)?
                .is_none()
        );
        db.shutdown()?;
        Ok(())
    }
    #[test]
    fn real_skill_queue_commits_reconciled_state_and_event_time() -> Result<()> {
        use crate::skills::{QueueEntry, QueueUpdate};
        let dir = tempfile::tempdir()?;
        let db = fixture(&dir.path().join("queue-dogma.sqlite"))?;
        db.call(|conn| {
            let tx = conn.transaction()?;
            crate::account_profile::initialize_new(&tx, 1)?;
            tx.commit()?;
            Ok(())
        })?;
        let mut input = command(1, "Dogma Training", 1);
        input.appearance_v1 = b"CCA1owned".to_vec();
        input.portrait_v1 = b"CCP1owned".to_vec();
        let c = db.create_character_transaction(input)?;
        let p = db.character_state_snapshot(1, c.character_id)?;
        db.begin_simulation_clock(100)?;
        db.initialize_rookie_charges(InitializeRookieCharges {
            account_id: 1,
            character_id: c.character_id,
            expected_context_revision: p.context_revision,
            expected_data_revision: p.data_revision,
            at_sim_time: 100,
            charges: vec![ChargeSpec {
                charge_attribute: 18,
                capacity_attribute: 482,
                recharge_attribute: 55,
                capacity: 100.0,
                recharge_millis: 1000.0,
            }],
            passive_effects: vec![PassiveEffectKey {
                item_id: c.character_id,
                effect_id: 7,
            }],
        })?;
        let rules = Arc::clone(skill_manifest().rules());
        let request = SkillRequest {
            account_id: 1,
            character_id: c.character_id,
            now_filetime: 1,
            at_sim_time: 200,
            expected_context_revision: Some(p.context_revision),
        };
        assert!(db.skills_snapshot(request, Arc::clone(&rules)).is_err());
        let evaluator: Arc<dyn DogmaTransitionEvaluator> = Arc::new(Evaluator);
        db.register_dogma_transition_evaluator(&evaluator)?;
        let before = db.current_skills_snapshot(request, Arc::clone(&rules))?;
        let after = db.replace_skill_queue(
            QueueUpdate {
                request,
                expected_revision: before.revision,
                queue: vec![QueueEntry {
                    type_id: 3300,
                    target_level: 2,
                }],
            },
            Arc::clone(&rules),
        )?;
        assert!(after.training.is_some());
        let pending = db
            .pending_dogma_transition(1, c.character_id, p.context_revision)?
            .unwrap();
        let events = db.pending_skill_events(1, c.character_id, 8)?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].simulation_time, Some(200));
        assert_eq!(pending.sim_time, 200);
        let fenced_character = c.character_id;
        assert!(matches!(db.call(move |conn| {conn.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([id(fenced_character)?])?;Ok(())}),Err(Error::PendingDogmaTransition)));
        let view =
            db.character_detail_snapshot(1, c.character_id, 600_000_001, 201, Arc::clone(&rules))?;
        assert_eq!(view.as_of_filetime, 600_000_001);
        assert_eq!(
            view.skills.skills[0].skill_points,
            after.skills[0].skill_points
        );
        assert!(
            db.pending_dogma_transition(1, c.character_id, p.context_revision)?
                .is_some()
        );
        let later = SkillRequest {
            now_filetime: 2,
            at_sim_time: 201,
            ..request
        };
        assert!(
            db.pause_skill_training(later, after.revision, Arc::clone(&rules))
                .is_err()
        );
        assert!(
            db.current_skills_snapshot(request, Arc::clone(&rules))?
                .training
                .is_some()
        );
        assert_eq!(pending.through_skill_event_id, events[0].id);
        assert!(
            db.acknowledge_dogma_transition(
                1,
                c.character_id,
                p.context_revision,
                pending.event_id,
                pending.data_revision
            )
            .is_err()
        );
        db.ack_skill_events(1, c.character_id, pending.through_skill_event_id)?;
        db.acknowledge_dogma_transition(
            1,
            c.character_id,
            p.context_revision,
            pending.event_id,
            pending.data_revision,
        )?;
        let recovered_character = c.character_id;
        db.call(move |conn| {
            conn.prepare_cached("UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=?1")?.execute([id(recovered_character)?],
            )?;
            Ok(())
        })?;
        db.shutdown()?;
        Ok(())
    }
}

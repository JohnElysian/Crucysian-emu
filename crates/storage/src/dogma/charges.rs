//! Durable clock high-water and rookie-ship recharge samples.
use super::*;
use crucysian_domain::simulation_clock::boot_anchor;
use crucysian_simulation::recharge::{ChargedSample, RechargeParameters, SimTime100ns};
use sha2::{Digest, Sha256};

const MAX_CHARGES: usize = 64;
const MAX_PASSIVES: usize = 65_536;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE TABLE simulation_clock_state(singleton INTEGER PRIMARY KEY CHECK(singleton=1), policy_version INTEGER NOT NULL CHECK(policy_version=1), high_water INTEGER NOT NULL CHECK(high_water>=0));
      INSERT INTO simulation_clock_state VALUES(1,1,0);
      CREATE TABLE dogma_charge_initialization(character_id INTEGER PRIMARY KEY REFERENCES characters(id), ship_id INTEGER NOT NULL REFERENCES items(id), policy_version INTEGER NOT NULL CHECK(policy_version=1), catalog_generation INTEGER NOT NULL CHECK(catalog_generation>0), catalog_sha256 BLOB NOT NULL CHECK(length(catalog_sha256)=32), initial_digest BLOB NOT NULL CHECK(length(initial_digest)=32), charge_count INTEGER NOT NULL CHECK(charge_count BETWEEN 1 AND 64), passive_count INTEGER NOT NULL CHECK(passive_count BETWEEN 0 AND 65536), initialized_at INTEGER NOT NULL CHECK(initialized_at>0));
      CREATE TABLE dogma_charges(character_id INTEGER NOT NULL REFERENCES dogma_charge_initialization(character_id), ship_id INTEGER NOT NULL REFERENCES items(id), charge_attribute INTEGER NOT NULL CHECK(charge_attribute>0), capacity_attribute INTEGER NOT NULL CHECK(capacity_attribute>0), recharge_attribute INTEGER NOT NULL CHECK(recharge_attribute>0), value REAL NOT NULL CHECK(value>=0), capacity REAL NOT NULL CHECK(capacity>=0), recharge_millis REAL NOT NULL CHECK(recharge_millis>0), sampled_at INTEGER NOT NULL CHECK(sampled_at>0), revision INTEGER NOT NULL CHECK(revision>0), PRIMARY KEY(character_id,charge_attribute));
      CREATE TABLE dogma_passive_effects(character_id INTEGER NOT NULL REFERENCES dogma_charge_initialization(character_id), item_id INTEGER NOT NULL REFERENCES world_ids(id), effect_id INTEGER NOT NULL CHECK(effect_id>0), started_at INTEGER NOT NULL CHECK(started_at>0), PRIMARY KEY(character_id,item_id,effect_id));
      CREATE TRIGGER dogma_passive_no_update BEFORE UPDATE ON dogma_passive_effects BEGIN SELECT RAISE(ABORT,'passive startup effect immutable'); END;
      CREATE TRIGGER dogma_passive_no_replace BEFORE INSERT ON dogma_passive_effects WHEN EXISTS(SELECT 1 FROM dogma_passive_effects WHERE character_id=NEW.character_id AND item_id=NEW.item_id AND effect_id=NEW.effect_id) BEGIN SELECT RAISE(ABORT,'passive startup effect already exists'); END;
      CREATE TRIGGER dogma_passive_insert_revision AFTER INSERT ON dogma_passive_effects BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER dogma_passive_delete_revision AFTER DELETE ON dogma_passive_effects BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=OLD.character_id; END;
      CREATE TABLE dogma_passive_state(character_id INTEGER PRIMARY KEY REFERENCES dogma_charge_initialization(character_id), active_count INTEGER NOT NULL CHECK(active_count BETWEEN 0 AND 65536), revision INTEGER NOT NULL CHECK(revision>0));
      CREATE TABLE dogma_transition_outbox(event_id INTEGER PRIMARY KEY AUTOINCREMENT, character_id INTEGER NOT NULL REFERENCES characters(id), sim_time INTEGER NOT NULL CHECK(sim_time>0), data_revision INTEGER NOT NULL CHECK(data_revision>0), through_skill_event_id INTEGER NOT NULL CHECK(through_skill_event_id>=0), delivered INTEGER NOT NULL CHECK(delivered IN (0,1)));
      CREATE UNIQUE INDEX dogma_single_pending_transition ON dogma_transition_outbox(character_id) WHERE delivered=0;
      CREATE TRIGGER dogma_pending_revision_fence BEFORE UPDATE OF data_revision ON character_runtime
      WHEN NEW.data_revision<>OLD.data_revision AND EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=OLD.character_id AND delivered=0)
      BEGIN SELECT RAISE(ABORT,'dogma transition pending'); END;
      CREATE TABLE dogma_transition_delta(event_id INTEGER NOT NULL REFERENCES dogma_transition_outbox(event_id) ON DELETE CASCADE, item_id INTEGER NOT NULL CHECK(item_id>0), attribute_id INTEGER NOT NULL CHECK(attribute_id>0), old_value REAL NOT NULL, new_value REAL NOT NULL, PRIMARY KEY(event_id,item_id,attribute_id));
      CREATE TABLE dogma_transition_prime(event_id INTEGER NOT NULL REFERENCES dogma_transition_outbox(event_id) ON DELETE CASCADE, item_id INTEGER NOT NULL CHECK(item_id>0), previous_flag INTEGER CHECK(previous_flag IS NULL OR previous_flag IN(7,61,88,89)), PRIMARY KEY(event_id,item_id));
      CREATE TRIGGER dogma_charge_receipt_no_update BEFORE UPDATE ON dogma_charge_initialization BEGIN SELECT RAISE(ABORT,'charge initialization is immutable'); END;
      CREATE TRIGGER dogma_charge_receipt_no_delete BEFORE DELETE ON dogma_charge_initialization BEGIN SELECT RAISE(ABORT,'charge initialization is immutable'); END;
      CREATE TRIGGER dogma_charge_receipt_no_replace BEFORE INSERT ON dogma_charge_initialization WHEN EXISTS(SELECT 1 FROM dogma_charge_initialization WHERE character_id=NEW.character_id) BEGIN SELECT RAISE(ABORT,'charge initialization already exists'); END;
      CREATE TRIGGER dogma_charge_identity BEFORE UPDATE ON dogma_charges WHEN NEW.character_id<>OLD.character_id OR NEW.ship_id<>OLD.ship_id OR NEW.charge_attribute<>OLD.charge_attribute OR NEW.capacity_attribute<>OLD.capacity_attribute OR NEW.recharge_attribute<>OLD.recharge_attribute OR NEW.revision<>OLD.revision+1 OR NEW.sampled_at<OLD.sampled_at BEGIN SELECT RAISE(ABORT,'invalid charge state transition'); END;
      CREATE TRIGGER dogma_charge_no_delete BEFORE DELETE ON dogma_charges BEGIN SELECT RAISE(ABORT,'charge sample cannot be removed'); END;
      CREATE TRIGGER dogma_charge_no_replace BEFORE INSERT ON dogma_charges WHEN EXISTS(SELECT 1 FROM dogma_charges WHERE character_id=NEW.character_id AND charge_attribute=NEW.charge_attribute) BEGIN SELECT RAISE(ABORT,'charge sample already exists'); END;
      CREATE TRIGGER dogma_charge_insert_revision AFTER INSERT ON dogma_charges BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;
      CREATE TRIGGER dogma_charge_update_revision AFTER UPDATE ON dogma_charges BEGIN UPDATE character_runtime SET data_revision=data_revision+1 WHERE character_id=NEW.character_id; END;")?;
    Ok(())
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChargeSpec {
    pub charge_attribute: u32,
    pub capacity_attribute: u32,
    pub recharge_attribute: u32,
    pub capacity: f64,
    pub recharge_millis: f64,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StoredCharge {
    pub spec: ChargeSpec,
    pub value: f64,
    pub sampled_at: i64,
    pub revision: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PassiveEffectKey {
    pub item_id: u64,
    pub effect_id: u32,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredPassiveEffect {
    pub key: PassiveEffectKey,
    pub started_at: i64,
}
impl StoredCharge {
    /// Evaluate in the same simulation-time domain without mutating the sample.
    pub fn value_at(&self, at_sim_time: i64) -> Result<f64> {
        if at_sim_time <= 0 {
            return Err(Error::Invalid("invalid simulation time"));
        }
        let parameters = RechargeParameters::new(self.spec.capacity, self.spec.recharge_millis)
            .map_err(policy_error)?;
        ChargedSample::new(self.value, SimTime100ns(self.sampled_at), parameters)
            .and_then(|sample| sample.value_at(SimTime100ns(at_sim_time)))
            .map_err(policy_error)
    }
}
#[derive(Clone)]
pub struct InitializeRookieCharges {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_context_revision: u64,
    pub expected_data_revision: u64,
    pub at_sim_time: i64,
    /// Must be evaluated from the exact snapshot and verified publication.
    pub charges: Vec<ChargeSpec>,
    pub passive_effects: Vec<PassiveEffectKey>,
}
#[derive(Clone)]
pub struct ChargeSnapshot {
    pub profile: CharacterStateSnapshot,
    pub samples: Vec<StoredCharge>,
    pub passive_effects: Vec<StoredPassiveEffect>,
}
impl ChargeSnapshot {
    /// Reject independently read projections if any selected identity or data revision changed.
    pub fn require_matching_revision(&self, expected: &CharacterStateSnapshot) -> Result<()> {
        if expected.account_id != self.profile.account_id
            || expected.character_id != self.profile.character_id
            || expected.ship_item_id != self.profile.ship_item_id
            || expected.context_revision != self.profile.context_revision
            || expected.data_revision != self.profile.data_revision
        {
            return Err(Error::Conflict(
                "charge and dogma snapshot revisions differ",
            ));
        }
        Ok(())
    }
}

/// The caller read this profile in the same SQLite transaction. Reuse that
/// authoritative identity while retaining every charge/publication check.
pub(crate) fn snapshot_with_profile(
    tx: &Transaction<'_>, profile: CharacterStateSnapshot,
) -> Result<ChargeSnapshot> {
    let character = id(profile.character_id)?;
    if profile.delete_prepare_time.is_some_and(|v| v > 0) {
        return Err(Error::Conflict("selected charge context changed"));
    }
    let receipt: Option<(i64, i64, Vec<u8>, i64, i64)> = tx.prepare_cached(
        "SELECT i.ship_id,i.catalog_generation,i.catalog_sha256,i.charge_count,s.active_count FROM docked_ship_charge_initializations i JOIN dogma_passive_state s ON s.character_id=i.character_id WHERE i.character_id=?1 AND i.ship_id=?2"
    )?.query_row(params![character, id(profile.ship_item_id)?], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).optional()?;
    let (ship, generation, hash, count, passive_count) = receipt.ok_or(Error::IncompleteCharacterProfile)?;
    if ship != id(profile.ship_item_id)? || generation != id(profile.catalog_generation)?
        || hash != profile.catalog_manifest_sha256 || count <= 0 || count > MAX_CHARGES as i64
        || !(0..=MAX_PASSIVES as i64).contains(&passive_count) {
        return Err(Error::Integrity("charge receipt mismatch".into()));
    }
    let current: Option<(i64, String)> = tx.prepare_cached(
        "SELECT generation,manifest_sha256 FROM static_publication WHERE singleton=1"
    )?.query_row([], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let expected = profile.catalog_manifest_sha256.iter().map(|b| format!("{b:02x}")).collect::<String>();
    if current != Some((generation, expected)) { return Err(Error::Conflict("charge publication changed")); }
    let samples = read_samples(tx, character, ship, count as usize)?;
    let passive_effects = read_passives(tx, character, passive_count as usize)?;
    Ok(ChargeSnapshot { profile, samples, passive_effects })
}
fn policy_error(_: impl std::fmt::Display) -> Error {
    Error::Invalid("invalid rechargeable dogma values")
}
pub(crate) fn digest(specs: &[ChargeSpec], passives: &[PassiveEffectKey]) -> Result<[u8; 32]> {
    if specs.is_empty() || specs.len() > MAX_CHARGES {
        return Err(Error::Invalid("invalid charge count"));
    }
    let mut h = Sha256::new();
    h.update(b"crucysian-rookie-charge-policy-v1\0");
    let mut last = 0;
    for spec in specs {
        if spec.charge_attribute <= last
            || spec.capacity_attribute == 0
            || spec.recharge_attribute == 0
        {
            return Err(Error::Invalid("invalid or duplicate charge identity"));
        }
        RechargeParameters::new(spec.capacity, spec.recharge_millis).map_err(policy_error)?;
        h.update(spec.charge_attribute.to_le_bytes());
        h.update(spec.capacity_attribute.to_le_bytes());
        h.update(spec.recharge_attribute.to_le_bytes());
        h.update(spec.capacity.to_bits().to_le_bytes());
        h.update(spec.recharge_millis.to_bits().to_le_bytes());
        last = spec.charge_attribute;
    }
    if passives.len() > MAX_PASSIVES
        || passives.windows(2).any(|w| w[0] >= w[1])
        || passives.iter().any(|p| p.item_id == 0 || p.effect_id == 0)
    {
        return Err(Error::Invalid("invalid passive effect set"));
    }
    for passive in passives {
        h.update(passive.item_id.to_le_bytes());
        h.update(passive.effect_id.to_le_bytes());
    }
    Ok(h.finalize().into())
}
/// Keep the high water at the latest simulation time any commit used, so the next
/// boot's clock starts after all of it. Pilots' jobs reach the writer in any order:
/// one sampled a moment before another may commit after it, so this only ever
/// raises the mark. Each pilot's own transitions stay in order (one at a time).
pub(crate) fn advance_clock(tx: &Transaction<'_>, at: i64) -> Result<()> {
    if at <= 0 {
        return Err(Error::Invalid("invalid simulation time"));
    }
    let updated=tx.prepare_cached("UPDATE simulation_clock_state SET high_water=max(high_water,?1) WHERE singleton=1 AND policy_version=1")?.execute([at])?;
    if updated != 1 {
        return Err(Error::Conflict("simulation clock unavailable"));
    }
    Ok(())
}
pub(crate) fn read_samples(
    tx: &Transaction<'_>,
    character: i64,
    ship: i64,
    expected_count: usize,
) -> Result<Vec<StoredCharge>> {
    let mut q=tx.prepare_cached("SELECT charge_attribute,capacity_attribute,recharge_attribute,value,capacity,recharge_millis,sampled_at,revision,ship_id FROM docked_ship_charges WHERE character_id=?1 AND ship_id=?2 ORDER BY charge_attribute LIMIT 65")?;
    let mut rows = q.query(params![character, ship])?;
    let mut samples = Vec::new();
    while let Some(r) = rows.next()? {
        if samples.len() == MAX_CHARGES {
            return Err(Error::Integrity("too many stored charges".into()));
        }
        let attribute: i64 = r.get(0)?;
        let cap: i64 = r.get(1)?;
        let recharge: i64 = r.get(2)?;
        let value: f64 = r.get(3)?;
        let capacity: f64 = r.get(4)?;
        let millis: f64 = r.get(5)?;
        let at: i64 = r.get(6)?;
        let revision: i64 = r.get(7)?;
        let stored_ship: i64 = r.get(8)?;
        if attribute <= 0
            || cap <= 0
            || recharge <= 0
            || stored_ship != ship
            || at <= 0
            || revision <= 0
        {
            return Err(Error::Integrity("invalid stored charge identity".into()));
        }
        let params = RechargeParameters::new(capacity, millis).map_err(policy_error)?;
        ChargedSample::new(value, SimTime100ns(at), params).map_err(policy_error)?;
        samples.push(StoredCharge {
            spec: ChargeSpec {
                charge_attribute: u32::try_from(attribute).map_err(policy_error)?,
                capacity_attribute: u32::try_from(cap).map_err(policy_error)?,
                recharge_attribute: u32::try_from(recharge).map_err(policy_error)?,
                capacity,
                recharge_millis: millis,
            },
            value,
            sampled_at: at,
            revision: revision as u64,
        });
    }
    if samples.len() != expected_count {
        return Err(Error::IncompleteCharacterProfile);
    }
    Ok(samples)
}
pub(crate) fn read_passives(
    tx: &Transaction<'_>,
    character: i64,
    expected_count: usize,
) -> Result<Vec<StoredPassiveEffect>> {
    let mut q=tx.prepare_cached("SELECT item_id,effect_id,started_at FROM dogma_passive_effects WHERE character_id=?1 ORDER BY item_id,effect_id LIMIT 65537")?;
    let mut rows = q.query([character])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        if out.len() == MAX_PASSIVES {
            return Err(Error::Integrity("too many passive effects".into()));
        }
        let item: i64 = row.get(0)?;
        let effect: i64 = row.get(1)?;
        let started_at: i64 = row.get(2)?;
        if item <= 0 || effect <= 0 || started_at <= 0 {
            return Err(Error::Integrity("invalid passive effect".into()));
        }
        out.push(StoredPassiveEffect {
            key: PassiveEffectKey {
                item_id: item as u64,
                effect_id: u32::try_from(effect).map_err(policy_error)?,
            },
            started_at,
        });
    }
    if out.len() != expected_count {
        return Err(Error::IncompleteCharacterProfile);
    }
    Ok(out)
}
impl Storage {
    /// Atomically persists a policy-v1 process boot anchor. Use one live clock
    /// per storage authority; callers sample wall time before this worker call.
    pub fn begin_simulation_clock(&self, wall_filetime: i64) -> Result<i64> {
        self.call(move |conn| {let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let previous:i64=tx.prepare_cached("SELECT high_water FROM simulation_clock_state WHERE singleton=1 AND policy_version=1")?.query_row([],|r|r.get(0))?;
            let anchor=boot_anchor(wall_filetime,previous).map_err(policy_error)?;advance_clock(&tx,anchor)?;tx.commit()?;Ok(anchor)})
    }
    /// Read the current selected-owned charge samples in one transaction.
    /// Callers must compare each stored parameter with their freshly evaluated
    /// dogma snapshot before publishing or applying gameplay transitions.
    pub fn dogma_charge_snapshot(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
    ) -> Result<ChargeSnapshot> {
        let (account, character, context) = (
            id(account_id)?,
            id(character_id)?,
            id(expected_context_revision)?,
        );
        self.read(move |conn| {
            let tx=conn.transaction()?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            if profile.context_revision!=context as u64||profile.delete_prepare_time.is_some_and(|v|v>0){return Err(Error::Conflict("selected charge context changed"));}
            let snapshot = snapshot_with_profile(&tx, profile)?;
            tx.commit()?;
            Ok(snapshot)
        })
    }
    /// Initialize a new unfitted ship at its actual evaluated full capacities.
    /// The complete spec list is derived on a bounded worker from the same
    /// verified publication and exact data revision. A replay must match it.
    pub fn initialize_rookie_charges(
        &self,
        mut command: InitializeRookieCharges,
    ) -> Result<ChargeSnapshot> {
        command.charges.sort_unstable_by_key(|s| s.charge_attribute);
        command.passive_effects.sort_unstable();
        let initial_digest = digest(&command.charges, &command.passive_effects)?;
        let (account, character, context, revision) = (
            id(command.account_id)?,
            id(command.character_id)?,
            id(command.expected_context_revision)?,
            id(command.expected_data_revision)?,
        );
        self.call(move |conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let before=characters::snapshot_in_transaction(&tx,account,character)?;
            if before.context_revision!=context as u64||before.delete_prepare_time.is_some_and(|v|v>0){return Err(Error::Conflict("selected charge context changed"));}
            let publication:Option<(i64,String)>=tx.prepare_cached("SELECT generation,manifest_sha256 FROM static_publication WHERE singleton=1")?.query_row([],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            let expected_hash=before.catalog_manifest_sha256.iter().map(|b|format!("{b:02x}")).collect::<String>();
            if publication!=Some((id(before.catalog_generation)?,expected_hash)){return Err(Error::Conflict("charge publication changed"));}
            let ship=id(before.ship_item_id)?;
            let marker:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM docked_ship_initializations WHERE character_id=?1 AND ship_id=?2 AND policy_version=1)")?.query_row(params![character,ship],|r|r.get(0))?;
            if !marker{return Err(Error::IncompleteCharacterProfile)}
            type ExistingReceipt=(i64,i64,Vec<u8>,Vec<u8>,i64,i64);
            let existing:Option<ExistingReceipt>=tx.prepare_cached("SELECT ship_id,catalog_generation,catalog_sha256,initial_digest,charge_count,passive_count FROM docked_ship_charge_initializations WHERE character_id=?1 AND ship_id=?2")?.query_row(params![character,ship],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).optional()?;
            if let Some((old_ship,generation,hash,dig,count,passive_count))=existing {
                if old_ship!=ship||generation!=id(before.catalog_generation)?||hash!=before.catalog_manifest_sha256||dig!=initial_digest||usize::try_from(count).ok()!=Some(command.charges.len())||usize::try_from(passive_count).ok()!=Some(command.passive_effects.len()){return Err(Error::Conflict("rookie charge replay differs"));}
                let samples=read_samples(&tx,character,ship,command.charges.len())?;let passive_effects=read_passives(&tx,character,command.passive_effects.len())?;tx.commit()?;return Ok(ChargeSnapshot{profile:before,samples,passive_effects});
            }
            if before.data_revision!=revision as u64{return Err(Error::Conflict("dogma input revision changed"));}
            let unsupported:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items i WHERE i.location_id=?2
                AND (i.owner_id<>?1 OR NOT EXISTS(SELECT 1 FROM fitted_module_states s WHERE
                s.module_id=i.id AND s.ship_id=?2 AND s.character_id=?1 AND s.revision=1)))
              OR EXISTS(SELECT 1 FROM items i WHERE i.location_id=?1 AND (i.owner_id<>?1 OR NOT EXISTS(SELECT 1 FROM skill_progress p WHERE p.character_id=?1 AND p.item_id=i.id)))")?.query_row(params![character,ship],|r|r.get(0))?;
            if unsupported{return Err(Error::Conflict("rookie dogma inventory changed"));}
            advance_clock(&tx,command.at_sim_time)?;
            tx.prepare_cached("INSERT INTO dogma_charge_initialization VALUES(?1,?2,1,?3,?4,?5,?6,?7,?8)")?.execute(params![character,ship,id(before.catalog_generation)?,before.catalog_manifest_sha256.as_slice(),initial_digest.as_slice(),command.charges.len() as i64,command.passive_effects.len() as i64,command.at_sim_time])?;
            tx.prepare_cached("INSERT INTO docked_ship_charge_initializations VALUES(?1,?2,1,?3,?4,?5,?6,?7,?8)")?.execute(params![ship,character,id(before.catalog_generation)?,before.catalog_manifest_sha256.as_slice(),initial_digest.as_slice(),command.charges.len() as i64,command.passive_effects.len() as i64,command.at_sim_time])?;
            for spec in &command.charges {tx.prepare_cached("INSERT INTO docked_ship_charges VALUES(?2,?1,?3,?4,?5,?6,?6,?7,?8,1)")?.execute(params![character,ship,spec.charge_attribute,spec.capacity_attribute,spec.recharge_attribute,spec.capacity,spec.recharge_millis,command.at_sim_time])?;}
            for effect in &command.passive_effects {
                let item=id(effect.item_id)?;
                let valid=item==character||item==ship||tx.prepare_cached("SELECT EXISTS(
                    SELECT 1 FROM skill_progress p JOIN items i ON i.id=p.item_id
                     WHERE p.character_id=?1 AND p.item_id=?2 AND i.owner_id=?1 AND i.location_id=?1
                    UNION ALL
                    SELECT 1 FROM fitted_module_states s WHERE s.character_id=?1 AND s.module_id=?2 AND s.ship_id=?3 AND s.revision=1
                )")?.query_row(params![character,item,ship],|r|r.get::<_,bool>(0))?;
                if !valid{return Err(Error::Conflict("passive effect owner changed"));}
                tx.prepare_cached("INSERT INTO dogma_passive_effects VALUES(?1,?2,?3,?4)")?.execute(params![character,item,effect.effect_id,command.at_sim_time])?;
            }
            tx.prepare_cached("INSERT INTO dogma_passive_state VALUES(?1,?2,1)")?.execute(params![character,command.passive_effects.len() as i64])?;
            let profile=characters::snapshot_in_transaction(&tx,account,character)?;
            let samples=read_samples(&tx,character,ship,command.charges.len())?;let passive_effects=read_passives(&tx,character,command.passive_effects.len())?;tx.commit()?;Ok(ChargeSnapshot{profile,samples,passive_effects})
        })
    }
}

/// Called only inside the same authority transaction that changes the source
/// effect/attribute state. Settles under old parameters before installing new
/// ones. The caller must verify ownership, selection, version and source change.
#[allow(clippy::too_many_arguments)]
pub fn rebase_charge_in_transaction(
    tx: &Transaction<'_>,
    character_id: u64,
    ship_id: u64,
    charge_attribute: u32,
    expected_revision: u64,
    at_sim_time: i64,
    new_capacity: f64,
    new_recharge_millis: f64,
) -> Result<()> {
    let (character, ship, revision) = (id(character_id)?, id(ship_id)?, id(expected_revision)?);
    let (value,capacity,millis,old_at,actual_revision):(f64,f64,f64,i64,i64)=tx.prepare_cached("SELECT value,capacity,recharge_millis,sampled_at,revision FROM docked_ship_charges WHERE character_id=?1 AND ship_id=?2 AND charge_attribute=?3")?.query_row(params![character,ship,charge_attribute],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?.ok_or(Error::NotFound)?;
    if revision != actual_revision {
        return Err(Error::Conflict("charge revision changed"));
    }
    let old = RechargeParameters::new(capacity, millis).map_err(policy_error)?;
    let new = RechargeParameters::new(new_capacity, new_recharge_millis).map_err(policy_error)?;
    let mut sample = ChargedSample::new(value, SimTime100ns(old_at), old).map_err(policy_error)?;
    sample
        .replace_parameters(SimTime100ns(at_sim_time), new)
        .map_err(policy_error)?;
    advance_clock(tx, at_sim_time)?;
    let updated=tx.prepare_cached("UPDATE docked_ship_charges SET value=?4,capacity=?5,recharge_millis=?6,sampled_at=?7,revision=revision+1 WHERE character_id=?1 AND ship_id=?2 AND charge_attribute=?3 AND revision=?8")?.execute(params![character,ship,charge_attribute,sample.sample_value(),new_capacity,new_recharge_millis,at_sim_time,revision])?;
    if updated != 1 {
        return Err(Error::Conflict("charge revision changed"));
    }
    Ok(())
}

/// Set one rechargeable value at `at_sim_time`, keeping its parameters: onlining
/// a module in space leaves the capacitor at `onlineCapacitorRemainderRatio` of its
/// capacity (01750:2934). Called inside the transaction that changes the state.
pub(crate) fn set_charge_value_in_transaction(
    tx: &Transaction<'_>,
    character: i64,
    ship: i64,
    charge_attribute: u32,
    at_sim_time: i64,
    value: f64,
) -> Result<()> {
    let (capacity, millis): (f64, f64) = tx.prepare_cached("SELECT capacity,recharge_millis FROM docked_ship_charges WHERE character_id=?1 AND ship_id=?2 AND charge_attribute=?3")?
        .query_row(params![character, ship, charge_attribute], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .ok_or(Error::NotFound)?;
    if !value.is_finite() || value < 0.0 || value > capacity {
        return Err(Error::Invalid("invalid rechargeable value"));
    }
    RechargeParameters::new(capacity, millis).map_err(policy_error)?;
    advance_clock(tx, at_sim_time)?;
    let updated = tx.prepare_cached("UPDATE docked_ship_charges SET value=?4,sampled_at=?5,revision=revision+1 WHERE character_id=?1 AND ship_id=?2 AND charge_attribute=?3 AND sampled_at<=?5")?
        .execute(params![character, ship, charge_attribute, value, at_sim_time])?;
    if updated != 1 {
        return Err(Error::Conflict("charge sample changed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::characters::tests::{command, fixture};
    #[test]
    fn full_charge_initialization_replay_and_atomic_parameter_settlement() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = fixture(&temp.path().join("charge.sqlite"))?;
        let created = db.create_character_transaction(command(1, "Charge Pilot", 9))?;
        let profile = db.character_state_snapshot(1, created.character_id)?;
        assert_eq!(db.begin_simulation_clock(100)?, 100);
        let command = InitializeRookieCharges {
            account_id: 1,
            character_id: created.character_id,
            expected_context_revision: profile.context_revision,
            expected_data_revision: profile.data_revision,
            at_sim_time: 100,
            charges: vec![
                ChargeSpec {
                    charge_attribute: 18,
                    capacity_attribute: 482,
                    recharge_attribute: 55,
                    capacity: 100.0,
                    recharge_millis: 1000.0,
                },
                ChargeSpec {
                    charge_attribute: 264,
                    capacity_attribute: 263,
                    recharge_attribute: 479,
                    capacity: 50.0,
                    recharge_millis: 2000.0,
                },
            ],
            passive_effects: vec![PassiveEffectKey {
                item_id: created.character_id,
                effect_id: 7,
            }],
        };
        let initialized = db.initialize_rookie_charges(command.clone())?;
        assert_eq!(initialized.samples.len(), 2);
        assert_eq!(initialized.samples[0].value, 100.0);
        assert_eq!(initialized.samples[1].value, 50.0);
        assert_eq!(initialized.profile.data_revision, profile.data_revision + 3);
        assert_eq!(initialized.passive_effects[0].started_at, 100);
        let replay = db.initialize_rookie_charges(command.clone())?;
        assert_eq!(replay.samples, initialized.samples);
        let mut changed = command.clone();
        changed.charges[0].capacity = 101.0;
        assert!(db.initialize_rookie_charges(changed).is_err());
        let character = created.character_id;
        let ship = created.ship_item_id;
        db.call(move|conn| {conn.prepare_cached("UPDATE docked_ship_charges SET value=25,revision=revision+1 WHERE character_id=?1 AND charge_attribute=18")?.execute([character as i64])?;Ok(())})?;
        let at = 4_000_100;
        let expected = ChargedSample::new(
            25.0,
            SimTime100ns(100),
            RechargeParameters::new(100.0, 1000.0).unwrap(),
        )
        .unwrap()
        .value_at(SimTime100ns(at))
        .unwrap();
        let actual = db.call(move |conn| {
            let tx = conn.transaction()?;
            rebase_charge_in_transaction(&tx, character, ship, 18, 2, at, 200.0, 2000.0)?;
            let samples = read_samples(&tx, character as i64, ship as i64, 2)?;
            tx.commit()?;
            Ok(samples[0])
        })?;
        assert!((actual.value - expected).abs() < 1e-10);
        assert_eq!(actual.spec.capacity, 200.0);
        assert_eq!(actual.sampled_at, at);
        assert_eq!(actual.revision, 3);
        assert_eq!(db.begin_simulation_clock(10)?, at);
        db.shutdown()?;
        Ok(())
    }
}

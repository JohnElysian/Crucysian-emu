//! Source-bound personal station reprocessing. Preparing and draining each turn
//! is bounded; no transaction, item lease or writer callback crosses a socket wait.
mod persistence;
#[cfg(test)]
mod tests;
use crate::{
    CharacterStateSnapshot, Error, Storage, characters, id,
    inventory::InventoryItem,
    skills::{self, SkillRequest, SkillSnapshot},
};
use crucysian_domain::{
    reprocessing::{GeneralSkills, PreparedMaterialRate, ReprocessingContext, ReprocessingInfo},
    skills::SkillRules,
};
pub(crate) use persistence::migrate;
pub(super) use persistence::require_no_incomplete_reprocessing;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};

pub const POLICY_VERSION: u32 = 1;
pub const MAX_INPUTS: usize = 65_536;
pub const SNAPSHOT_PAGE: usize = 256;
pub const TURN_ITEMS: usize = 32;
pub const MAX_PLAN_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_MATERIAL_ROWS: usize = 131_072;
pub const REPROCESSED_FLAG: u32 = 146;
pub const JUNKYARD: u64 = 10;

#[derive(Debug, thiserror::Error)]
pub enum ReprocessingError {
    #[error(transparent)]
    Storage(#[from] Error),
    #[error("reprocessing publication unavailable")]
    PublicationUnavailable,
    #[error("reprocessing notification queue is full")]
    PublicationFull,
}
impl From<rusqlite::Error> for ReprocessingError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(Error::Sql(error))
    }
}
pub type Result<T> = std::result::Result<T, ReprocessingError>;

#[derive(Clone, Debug)]
pub struct MaterialRecipe {
    pub type_id: u32,
    pub quantity: u64,
}
#[derive(Clone, Debug)]
pub struct Recipe {
    pub type_id: u32,
    pub portion_size: u32,
    pub processing_skill_type: u32,
    pub materials: Box<[MaterialRecipe]>,
}
#[derive(Clone, Copy, Debug)]
pub struct StationTerms {
    pub station_id: u64,
    pub owner_id: u32,
    /// None is a verified absent faction, not missing lookup context.
    pub owner_faction: Option<u32>,
    pub equipment_basis_points: u32,
    pub take_basis_points: u32,
    pub hangar_flag: u32,
}
pub struct RuleCatalog {
    pub generation: u64,
    pub manifest: [u8; 32],
    recipes: BTreeMap<u32, Recipe>,
    stations: BTreeMap<u64, StationTerms>,
    refining_bonus: u32,
    efficiency_bonus: u32,
    specialization_bonus: u32,
}
impl RuleCatalog {
    pub fn new(
        generation: u64,
        manifest: [u8; 32],
        recipes: Vec<Recipe>,
        stations: Vec<StationTerms>,
        bonuses: [u32; 3],
    ) -> crate::Result<Self> {
        id(generation)?;
        if manifest == [0; 32]
            || recipes.is_empty()
            || recipes.len() > 250_000
            || stations.is_empty()
            || stations.len() > 100_000
            || bonuses.iter().any(|v| *v == 0 || *v > 10_000)
        {
            return Err(Error::Invalid("invalid reprocessing catalog"));
        }
        let mut by_type = BTreeMap::new();
        for mut recipe in recipes {
            if recipe.type_id == 0
                || recipe.portion_size == 0
                || recipe.processing_skill_type == 0
                || recipe.materials.is_empty()
                || recipe.materials.len() > 24
            {
                return Err(Error::Invalid("invalid reprocessing recipe"));
            }
            recipe.materials.sort_unstable_by_key(|m| m.type_id);
            if recipe
                .materials
                .iter()
                .any(|m| m.type_id == 0 || m.quantity > i64::MAX as u64)
                || recipe
                    .materials
                    .windows(2)
                    .any(|p| p[0].type_id == p[1].type_id)
                || by_type.insert(recipe.type_id, recipe).is_some()
            {
                return Err(Error::Invalid("ambiguous reprocessing recipe"));
            }
        }
        let mut by_station = BTreeMap::new();
        for station in stations {
            id(station.station_id)?;
            if station.owner_id == 0
                || station.equipment_basis_points > 10_000
                || station.take_basis_points > 10_000
                || station.hangar_flag != 4
                || by_station.insert(station.station_id, station).is_some()
            {
                return Err(Error::Invalid("invalid reprocessing station terms"));
            }
        }
        Ok(Self {
            generation,
            manifest,
            recipes: by_type,
            stations: by_station,
            refining_bonus: bonuses[0],
            efficiency_bonus: bonuses[1],
            specialization_bonus: bonuses[2],
        })
    }
    pub fn recipe(&self, id: u32) -> Option<&Recipe> {
        self.recipes.get(&id)
    }
    pub fn station(&self, id: u64) -> Option<StationTerms> {
        self.stations.get(&id).copied()
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReprocessingRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub context_revision: u64,
    pub station_id: u64,
    pub active_ship_id: u64,
    pub effective_filetime: u64,
    pub at_sim_time: i64,
}
impl ReprocessingRequest {
    fn validate(self) -> crate::Result<()> {
        for value in [
            self.account_id,
            self.character_id,
            self.context_revision,
            self.station_id,
            self.active_ship_id,
            self.effective_filetime,
        ] {
            id(value)?;
        }
        if self.at_sim_time <= 0 {
            return Err(Error::Invalid("invalid reprocessing simulation time"));
        }
        Ok(())
    }
}
pub struct ActorSnapshot {
    pub profile: CharacterStateSnapshot,
    pub skills: SkillSnapshot,
    pub info: ReprocessingInfo,
    request: ReprocessingRequest,
    catalog: Arc<RuleCatalog>,
    rates: Box<[PreparedMaterialRate]>,
    levels: BTreeMap<u32, u8>,
}
pub struct SnapshotPage {
    pub actor: Arc<ActorSnapshot>,
    pub inputs: Vec<InputFacts>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputFacts {
    pub item_id: u64,
    pub type_id: u32,
    pub quantity: u64,
    pub singleton: u64,
}
impl InputFacts {
    fn inventory(&self, owner: u64, location: u64, flag: u32, quantity: u64) -> InventoryItem {
        InventoryItem {
            item: crate::Item {
                id: self.item_id,
                type_id: u64::from(self.type_id),
                owner_id: owner,
                location_id: location,
                quantity,
            },
            flag_id: flag,
            encoded_singleton: self.singleton,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recoverable {
    pub type_id: u32,
    pub base: u64,
    pub client: u64,
    pub station: u64,
    pub unrecoverable: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputQuote {
    pub input: InputFacts,
    pub portion_size: u32,
    pub consumed_quantity: u64,
    pub remainder: u64,
    pub recoverables: Vec<Recoverable>,
}
impl ActorSnapshot {
    pub fn quote(&self, input: InputFacts) -> crate::Result<InputQuote> {
        let recipe = self
            .catalog
            .recipe(input.type_id)
            .ok_or(Error::Invalid("reprocessing recipe unavailable"))?;
        let portions = input.quantity / u64::from(recipe.portion_size);
        if portions == 0 {
            return Err(Error::Invalid("reprocessing stack below one portion"));
        }
        let level = *self.levels.get(&recipe.processing_skill_type).unwrap_or(&0);
        let rate = self
            .rates
            .get(usize::from(level))
            .ok_or(Error::Integrity("invalid processing skill level".into()))?;
        let recoverables = recipe
            .materials
            .iter()
            .map(|material| {
                let amounts = rate
                    .material(material.quantity, portions)
                    .map_err(|_| Error::Invalid("reprocessing material quantity overflow"))?;
                Ok(Recoverable {
                    type_id: material.type_id,
                    base: amounts.base,
                    client: amounts.client,
                    station: amounts.station,
                    unrecoverable: amounts.unrecoverable,
                })
            })
            .collect::<crate::Result<Vec<_>>>()?;
        let consumed_quantity = portions
            .checked_mul(u64::from(recipe.portion_size))
            .ok_or(Error::Invalid("reprocessing quantity overflow"))?;
        Ok(InputQuote {
            remainder: input.quantity - consumed_quantity,
            input,
            portion_size: recipe.portion_size,
            consumed_quantity,
            recoverables,
        })
    }
}

impl Storage {
    /// Pages carry one actor/data revision. Each turn is at most256 input reads;
    /// a stale later page cannot be mixed into a valid prepared operation.
    pub fn snapshot_reprocessing_inputs(
        &self,
        request: ReprocessingRequest,
        item_ids: Vec<u64>,
        catalog: Arc<RuleCatalog>,
        rules: Arc<SkillRules>,
        actor: Option<Arc<ActorSnapshot>>,
    ) -> crate::Result<SnapshotPage> {
        request.validate()?;
        if rules.generation() != catalog.generation || rules.manifest_sha256() != &catalog.manifest
        {
            return Err(Error::Conflict(
                "reprocessing skill source differs from recipes",
            ));
        }
        for kind in [3385, 3389, 3357, 3359, 3361] {
            rules
                .get(kind)
                .map_err(|_| Error::Invalid("required refining/social skill definition missing"))?;
        }
        if item_ids.len() > SNAPSHOT_PAGE {
            return Err(Error::Invalid("reprocessing snapshot page too large"));
        }
        let evaluator = self.dogma_transition_evaluator()?;
        self.call(move|conn|{
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let actor=match actor {
                Some(actor)=>{let profile=context(&tx,request,&catalog)?;if actor.request!=request || !Arc::ptr_eq(&actor.catalog,&catalog) || profile.data_revision!=actor.profile.data_revision {return Err(Error::Conflict("reprocessing snapshot changed between pages"));} actor},
                None=>{
                    context(&tx,request,&catalog)?;
                    let pending:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM dogma_transition_outbox WHERE character_id=?1 AND delivered=0)")?.query_row([id(request.character_id)?],|r|r.get(0))?;
                    if pending {return Err(Error::PendingDogmaTransition);}
                    let skills=skills::settled_snapshot(&tx,SkillRequest{account_id:request.account_id,character_id:request.character_id,now_filetime:request.effective_filetime,at_sim_time:request.at_sim_time,expected_context_revision:Some(request.context_revision)},&rules,evaluator)?;
                    let profile=context(&tx,request,&catalog)?;
                    // Equipped non-skill character inventory (including implants)
                    // has no supported activation authority yet. Never ignore it.
                    let unsupported:bool=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.owner_id=?1 AND i.location_id=?1 AND (m.item_id IS NULL OR m.flag_id NOT IN(7,61)))")?.query_row([id(request.character_id)?],|r|r.get(0))?;
                    if unsupported {return Err(Error::Invalid("equipped refining modifiers are unsupported"));}
                    let terms=catalog.station(profile.docked_station()?).ok_or(Error::Invalid("reprocessing facility unavailable"))?;
                    let standing=personal_standing(&tx,&profile,terms.owner_id)?;
                    let levels=skills.skills.iter().map(|s|(s.type_id,s.level)).collect::<BTreeMap<_,_>>();
                    let level=|id|levels.get(&id).copied().unwrap_or(0);
                    let rates=ReprocessingContext::prepare(terms.equipment_basis_points,terms.take_basis_points,catalog.refining_bonus,catalog.efficiency_bonus,catalog.specialization_bonus,
                        GeneralSkills{refining:level(3385),efficiency:level(3389),diplomacy:level(3357),connections:level(3359),criminal_connections:level(3361)},standing,terms.owner_faction)
                        .map_err(|_|Error::Invalid("invalid refining rates"))?;
                    let info=rates.info;
                    let rates=(0..=5).map(|level|rates.with_specialization(level).map_err(|_|Error::Invalid("invalid refining specialization"))).collect::<crate::Result<Vec<_>>>()?.into_boxed_slice();
                    Arc::new(ActorSnapshot{profile,skills,info,request,catalog:Arc::clone(&catalog),rates,levels})
                }
            };
            let mut inputs=Vec::with_capacity(item_ids.len());
            for item_id in item_ids {let item=read_input(&tx,request,item_id)?; if catalog.recipe(item.type_id).is_none(){return Err(Error::Invalid("reprocessing recipe unavailable"));} inputs.push(item);}
            tx.commit()?;Ok(SnapshotPage{actor,inputs})
        })
    }
}
fn context(
    tx: &Transaction<'_>,
    request: ReprocessingRequest,
    catalog: &RuleCatalog,
) -> crate::Result<CharacterStateSnapshot> {
    let profile = characters::snapshot_in_transaction(
        tx,
        id(request.account_id)?,
        id(request.character_id)?,
    )?;
    if profile.context_revision != request.context_revision
        || profile.station_id != Some(request.station_id)
        || profile.ship_item_id != request.active_ship_id
        || profile.catalog_generation != catalog.generation
        || profile.catalog_manifest_sha256 != catalog.manifest
        || profile.delete_prepare_time.is_some_and(|t| t > 0)
    {
        return Err(Error::Conflict("reprocessing selected authority changed"));
    }
    let actual: Option<(i64, String)> = tx
        .prepare_cached("SELECT generation,manifest_sha256 FROM static_publication WHERE singleton=1")?.query_row([],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let manifest = catalog
        .manifest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if actual != Some((id(catalog.generation)?, manifest)) {
        return Err(Error::Conflict("reprocessing publication changed"));
    }
    if profile.station_id.and_then(|station| catalog.station(station)).is_none() {
        return Err(Error::Invalid(
            "station has no supported reprocessing facility",
        ));
    }
    Ok(profile)
}
fn personal_standing(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    owner: u32,
) -> crate::Result<f64> {
    let origin:Option<(i64,i64,i64,f64)>=tx.prepare_cached("SELECT p.policy_version,p.initial_neutral,p.initialized_filetime,s.rating FROM character_standings_initializations p JOIN character_security s ON s.character_id=p.character_id WHERE p.character_id=?1")?.query_row([id(profile.character_id)?],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    let (policy, neutral, initialized, security) =
        origin.ok_or(Error::IncompleteCharacterProfile)?;
    if policy != 1
        || neutral != 1
        || initialized != id(profile.created_filetime)?
        || !security.is_finite()
    {
        return Err(Error::Integrity(
            "invalid initialized NPC standing authority".into(),
        ));
    }
    let standing = if owner == 1_000_125 {
        security
    } else {
        tx.prepare_cached("SELECT standing FROM character_npc_standings WHERE character_id=?1 AND from_id=?2")?.query_row(params![id(profile.character_id)?, owner],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0.0)
    };
    if !standing.is_finite() || !(-10.0..=10.0).contains(&standing) {
        return Err(Error::Integrity("invalid NPC corporation standing".into()));
    }
    Ok(standing)
}
fn read_input(
    tx: &Transaction<'_>,
    request: ReprocessingRequest,
    item_id: u64,
) -> crate::Result<InputFacts> {
    if item_id == request.active_ship_id || item_id == request.character_id {
        return Err(Error::Invalid("cannot reprocess active actor or ship"));
    }
    let row:Option<(i64,i64,i64,Option<i64>,Option<i64>)>=tx.prepare_cached("SELECT i.type_id,i.quantity,i.location_id,m.flag_id,m.encoded_singleton FROM items i LEFT JOIN item_metadata m ON m.item_id=i.id WHERE i.id=?1 AND i.owner_id=?2")?.query_row(params![id(item_id)?,id(request.character_id)?],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
    let (type_id, quantity, location, flag, singleton) = row.ok_or(Error::NotFound)?;
    let singleton = singleton.ok_or(Error::IncompleteCharacterProfile)?;
    if location != id(request.station_id)?
        || flag != Some(4)
        || quantity <= 0
        || quantity > i64::from(i32::MAX)
        || singleton < 0
        || singleton > i64::from(i32::MAX)
        || (singleton != 0 && quantity != 1)
    {
        return Err(Error::Invalid(
            "reprocessing requires canonical personal hangar items",
        ));
    }
    // Damaged/assembled-item warning semantics are not recovered. Packaged
    // stacks have no equipped instance state; do not silently ignore unknown HP.
    if singleton != 0 {
        return Err(Error::Invalid(
            "assembled item reprocessing state is unsupported",
        ));
    }
    let children: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE location_id=?1)")?.query_row([id(item_id)?],
        |r| r.get(0),
    )?;
    if children {
        return Err(Error::Invalid(
            "reprocessing nonempty or fitted container is unsupported",
        ));
    }
    Ok(InputFacts {
        item_id,
        type_id: u32::try_from(type_id)
            .map_err(|_| Error::Integrity("invalid input type".into()))?,
        quantity: quantity as u64,
        singleton: singleton as u64,
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanBody {
    policy: u32,
    request: ReprocessingRequest,
    generation: u64,
    manifest: [u8; 32],
    initial_revision: u64,
    skill_revision: u64,
    owner_id: u32,
    inputs: Vec<InputQuote>,
}
pub struct PreparedReprocessing {
    body: PlanBody,
    bytes: Vec<u8>,
    fingerprint: [u8; 32],
    request_key: [u8; 32],
}
impl PreparedReprocessing {
    pub fn new(actor: &ActorSnapshot, mut inputs: Vec<InputQuote>) -> crate::Result<Self> {
        inputs.sort_unstable_by_key(|q| q.input.item_id);
        let body = PlanBody {
            policy: POLICY_VERSION,
            request: actor.request,
            generation: actor.catalog.generation,
            manifest: actor.catalog.manifest,
            initial_revision: actor.profile.data_revision,
            skill_revision: actor.skills.revision,
            owner_id: actor
                .catalog
                .station(actor.request.station_id)
                .ok_or(Error::Invalid("missing processing station"))?
                .owner_id,
            inputs,
        };
        Self::from_body(body)
    }
    fn from_body(body: PlanBody) -> crate::Result<Self> {
        body.request.validate()?;
        if body.policy != POLICY_VERSION
            || body.inputs.is_empty()
            || body.inputs.len() > MAX_INPUTS
            || body.owner_id == 0
            || body
                .inputs
                .windows(2)
                .any(|p| p[0].input.item_id >= p[1].input.item_id)
            || body
                .inputs
                .iter()
                .map(|q| q.recoverables.len())
                .sum::<usize>()
                > MAX_MATERIAL_ROWS
        {
            return Err(Error::Invalid("invalid reprocessing plan bounds"));
        }
        let mut totals: BTreeMap<u32, [u64; 4]> = BTreeMap::new();
        for q in &body.inputs {
            id(q.input.item_id)?;
            if q.portion_size == 0
                || q.input.type_id == 0
                || q.input.quantity == 0
                || q.input.quantity > i32::MAX as u64
                || q.input.singleton != 0
                || q.consumed_quantity == 0
                || q.consumed_quantity.checked_add(q.remainder) != Some(q.input.quantity)
                || q.consumed_quantity % u64::from(q.portion_size) != 0
                || q.remainder >= u64::from(q.portion_size)
                || q.recoverables.is_empty()
                || q.recoverables.len() > 24
            {
                return Err(Error::Invalid("invalid planned reprocessing input"));
            }
            for m in &q.recoverables {
                if m.type_id == 0
                    || m.base > i64::MAX as u64
                    || m.client
                        .checked_add(m.station)
                        .and_then(|v| v.checked_add(m.unrecoverable))
                        != Some(m.base)
                {
                    return Err(Error::Invalid("reprocessing material conservation failed"));
                }
                let total = totals.entry(m.type_id).or_default();
                for (total, value) in
                    total
                        .iter_mut()
                        .zip([m.base, m.client, m.station, m.unrecoverable])
                {
                    *total = total
                        .checked_add(value)
                        .filter(|v| *v <= i64::MAX as u64)
                        .ok_or(Error::Invalid("reprocessing aggregate material overflow"))?;
                }
            }
        }
        // The operation is finite even for hostile selections of huge stacks.
        let output_stacks = totals
            .values()
            .try_fold(0_u64, |sum, m| {
                sum.checked_add(m[1].div_ceil(i32::MAX as u64))
            })
            .ok_or(Error::Invalid("reprocessing output count overflow"))?;
        if output_stacks > MAX_INPUTS as u64 {
            return Err(Error::Invalid(
                "reprocessing physical output budget exceeded",
            ));
        }
        let bytes = serde_json::to_vec(&body)
            .map_err(|_| Error::Invalid("cannot encode reprocessing plan"))?;
        if bytes.len() > MAX_PLAN_BYTES {
            return Err(Error::Invalid("reprocessing plan byte budget exceeded"));
        }
        let mut hash = Sha256::new();
        hash.update(b"crucysian-reviewed-reprocessing-v1\0");
        hash.update(&bytes);
        let fingerprint = hash.finalize().into();
        let request_key = request_key(body.request, body.inputs.iter().map(|q| q.input.item_id));
        Ok(Self {
            body,
            bytes,
            fingerprint,
            request_key,
        })
    }
    fn decode(bytes: Vec<u8>, expected: &[u8]) -> crate::Result<Self> {
        if bytes.len() > MAX_PLAN_BYTES {
            return Err(Error::Integrity(
                "stored reprocessing plan exceeds budget".into(),
            ));
        }
        let body = serde_json::from_slice(&bytes)
            .map_err(|_| Error::Integrity("invalid stored reprocessing plan".into()))?;
        let plan = Self::from_body(body)?;
        if expected != plan.fingerprint || plan.bytes != bytes {
            return Err(Error::Integrity(
                "stored reprocessing fingerprint mismatch".into(),
            ));
        }
        Ok(plan)
    }
    pub fn total_inputs(&self) -> u32 {
        self.body.inputs.len() as u32
    }
    pub fn quotes(&self) -> &[InputQuote] {
        &self.body.inputs
    }
    pub fn matches_selection(&self, ids: &[u64]) -> bool {
        self.body
            .inputs
            .iter()
            .map(|q| q.input.item_id)
            .eq(ids.iter().copied())
    }
}
fn request_key(request: ReprocessingRequest, ids: impl IntoIterator<Item = u64>) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"crucysian-reprocessing-request-v1\0");
    for value in [
        request.account_id,
        request.character_id,
        request.context_revision,
        request.station_id,
        request.active_ship_id,
    ] {
        hash.update(value.to_le_bytes());
    }
    for value in ids {
        hash.update(value.to_le_bytes());
    }
    hash.finalize().into()
}
pub struct ItemChange {
    pub current: InventoryItem,
    pub previous_location: u64,
    pub previous_flag: u32,
    pub previous_quantity: i64,
}
pub struct ReprocessingReceipt {
    pub consumed_inputs: u32,
    pub total_inputs: u32,
    pub delivered_stacks: u32,
    pub complete: bool,
    pub changes: Vec<ItemChange>,
}
pub struct ReprocessingExecution<P> {
    pub receipt: ReprocessingReceipt,
    pub publication: Option<P>,
}

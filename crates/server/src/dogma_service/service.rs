//! Bounded preparation for a prospective selected docked character.
//! No wire service is registered until charge time and activation are proven.
use super::{
    DogmaAttributeMetadata, DogmaCatalogs, DogmaEffectPolicyCatalog, DogmaExpressions, DogmaWorld,
    DogmaWorldCache, prepare_rookie_charge_specs,
    verify_charge_snapshot,
};
use crate::{
    bindings::{BoundService, DogmaBinding, SessionBinding},
    blocking_work::BlockingWork,
    bound_objects::PendingBoundBatch,
    bulk_service::BulkBaseline,
    character_type_catalog::CharacterTypeCatalog,
    dogma_static::DogmaStaticCatalog,
    inventory_descriptor::InventoryDescriptorService,
    inventory_service::same_inventory_context,
    login::LoginSession,
    outbound::SelectedEvent,
    phase_timer::PhaseTimer,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    clock::filetime_now, simulation_clock::SimulationClock, skills::SkillRules,
};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{
    CharacterStateSnapshot, Storage,
    dogma::{
        DockedDogmaSnapshot,
        charges::{ChargeSnapshot, InitializeRookieCharges},
    },
    skills::SkillRequest,
};
use crate::space::combat::{
    HullProfile, ProfileUpdate, SeatEntry,
    activation::{ActivationRefusal, Slot},
    errors::{activation_refusal, target_refusal},
    profile::pilot_profile,
    targeting::{LockStart, TargetRefusal},
};
use std::sync::Arc;

/// What a pilot's ship brings into space (`DogmaService::space_ship_facts`).
pub(crate) struct SpaceShipFacts {
    pub motion: super::ShipMotion,
    pub modules: Vec<(u64, u32)>,
    pub seat: SeatEntry,
}

/// The static catalogs dogma worlds, the fitting rules and their planners read:
/// prepared once at start-up and shared by every pilot. The one bundle both the
/// server and the opt-in real-catalog tests hold (nothing else names them apart).
pub struct CatalogBundle {
    pub types: Arc<InventoryTypeCatalog>,
    pub dogma: Arc<DogmaStaticCatalog>,
    pub metadata: Arc<DogmaAttributeMetadata>,
    pub effects: Arc<DogmaEffectPolicyCatalog>,
    pub expressions: Arc<DogmaExpressions>,
}
impl CatalogBundle {
    /// The bundle of a verified baseline, with the type and dogma catalogs other
    /// services share.
    pub fn prepare(
        baseline: &Arc<BulkBaseline>,
        types: Arc<InventoryTypeCatalog>,
        dogma: Arc<DogmaStaticCatalog>,
    ) -> Result<Self> {
        Ok(Self {
            types,
            dogma,
            metadata: Arc::new(DogmaAttributeMetadata::prepare(Arc::clone(baseline))?),
            effects: Arc::new(DogmaEffectPolicyCatalog::prepare(Arc::clone(baseline))?),
            expressions: Arc::new(DogmaExpressions::prepare(Arc::clone(baseline))?),
        })
    }
    /// A type's compiled effects (a fit refuses a type that cannot compile, R17).
    pub(crate) fn compile_type(&self, type_id: u32) -> Result<Arc<[super::CompiledEffect]>> {
        self.effects.compile_type(&self.types, &self.dogma, &self.expressions, type_id)
    }
}
pub struct DogmaDependencies {
    pub baseline: Arc<BulkBaseline>,
    pub catalogs: CatalogBundle,
    pub character_types: Arc<CharacterTypeCatalog>,
    pub skill_rules: Arc<SkillRules>,
    pub clock: Arc<SimulationClock>,
    pub descriptor: Arc<InventoryDescriptorService>,
    pub strings: Arc<[Vec<u8>]>,
    pub wire_limits: Limits,
    pub worlds: DogmaWorldCache,
    pub kept: KeptDogma,
}
pub struct DogmaService {
    storage: Storage,
    work: BlockingWork,
    deps: Arc<DogmaDependencies>,
    max_items: usize,
    evaluator: Arc<super::transition::CatalogEvaluator>,
    /// Each type's direct skill requirements, shared with the evaluator.
    requirements: Arc<crate::type_requirements::TypeRequirements>,
    /// Online, offline and charge changes go through fitting (it holds this
    /// service, so the link back is weak).
    fitting: std::sync::OnceLock<std::sync::Weak<crate::fitting::FittingService>>,
    /// Space, for the targeting calls (installed once space exists).
    space: std::sync::OnceLock<std::sync::Weak<crate::space::SpaceService>>,
}
pub struct PreparedDockedDogma {
    pub snapshot: DockedDogmaSnapshot,
    pub charges: ChargeSnapshot,
    /// Shared with the pilot's world cache; never changed after it is built.
    pub world: Arc<DogmaWorld>,
}
impl DogmaService {
    /// Keep the exact world that supplies the boarding plan and warm the ship
    /// prime from it while still off the writer.
    pub(crate) fn boarding_plan(&self,before:&DockedDogmaSnapshot,after:&DockedDogmaSnapshot)->Result<(crucysian_storage::dogma::DogmaBoardingPlan,Arc<DogmaWorld>)> {
        let (plan, world) = self.evaluator.evaluate_boarding_checked(before, after, true)
            .map_err(|error| crucysian_storage::Error::Integrity(format!("dogma boarding evaluation failed: {error:#}")))?;
        super::wire::warm_ship_prime(&world, &self.deps, after)?;
        Ok((plan,world))
    }
    pub(crate) fn boarding_dependencies(&self)->Arc<DogmaDependencies> {Arc::clone(&self.deps)}
    pub(crate) fn combat_loss_planner(&self) -> Arc<crucysian_storage::combat::LossPlanner> {
        let evaluator = Arc::clone(&self.evaluator);
        Arc::new(move |before, after| crucysian_storage::dogma::DogmaTransitionEvaluator::evaluate_ship_loss(&*evaluator, before, after))
    }
    /// After a committed docked relocation from `before` to `after`.
    pub(crate) fn relocated(&self, before: &CharacterStateSnapshot, after: &CharacterStateSnapshot) {
        self.deps.kept.relocated(before, after);
    }
    /// After a committed weapon-bank change made from `prepared`: the same state with
    /// the committed profile and these banks (`(slave, master)` rows), kept with no
    /// storage read and no dogma work (banks change no attribute).
    pub(crate) fn adopt_banks(
        &self,
        prepared: &PreparedDockedDogma,
        profile: &CharacterStateSnapshot,
        banks: Vec<(u64, u64)>,
    ) -> Result<()> {
        let before = &prepared.snapshot.profile;
        ensure!(
            profile.character_id == before.character_id
                && profile.account_id == before.account_id
                && profile.ship_item_id == before.ship_item_id
                && profile.context_revision == before.context_revision
                && profile.data_revision > before.data_revision,
            "weapon bank commit does not follow its prepared state"
        );
        let mut snapshot = prepared.snapshot.clone();
        snapshot.profile = profile.clone();
        snapshot.banks = banks;
        let mut charges = prepared.charges.clone();
        charges.profile = profile.clone();
        self.deps.kept.keep(&Arc::new(PreparedDockedDogma { snapshot, charges, world: Arc::clone(&prepared.world) }));
        Ok(())
    }
    /// Compiles every skill type's passive effects and the attribute table
    /// before any login, so no pilot's first world build pays for them. A
    /// type that cannot compile is left out here and fails where it is used.
    pub fn warm_skill_effects(&self, skill_type_ids: &[u32]) -> Result<()> {
        let d = &self.deps;
        d.catalogs.metadata.world_table(&d.catalogs.dogma)?;
        for type_id in skill_type_ids {
            // The same immutable facts are shared by every pilot's world.
            // As with effect compilation, invalid/unavailable types still fail
            // at actual use and are never stored as successful facts.
            let _ = d.catalogs.metadata.world_type(&d.catalogs.types, &d.catalogs.dogma, *type_id);
            let _ = d
                .catalogs.effects
                .compile_type(&d.catalogs.types, &d.catalogs.dogma, &d.catalogs.expressions, *type_id);
        }
        Ok(())
    }
    /// Build the pilot's dogma world in the background while character selection is
    /// shown, so selecting the pilot finds it in the shared cache. Best effort: a
    /// busy pool or any error just leaves the build to selection itself.
    pub fn prefetch_world(&self, account_id: u64, character_id: u64, context_revision: u64) {
        let (db, deps, max) = (self.storage.clone(), Arc::clone(&self.deps), self.max_items);
        let _ = self.work.submit(move || -> Result<()> {
            let request = SkillRequest {
                account_id,
                character_id,
                now_filetime: filetime_now()?,
                at_sim_time: deps.clock.now()?,
                expected_context_revision: Some(context_revision),
            };
            let snapshot =
                db.current_docked_dogma_snapshot(request, Arc::clone(&deps.skill_rules), max)?;
            let catalogs = DogmaCatalogs {
                baseline: &deps.baseline,
                types: &deps.catalogs.types,
                character_types: &deps.character_types,
                dogma: &deps.catalogs.dogma,
                metadata: &deps.catalogs.metadata,
                effects: &deps.catalogs.effects,
                expressions: &deps.catalogs.expressions,
            };
            deps.worlds.training(&snapshot, catalogs)?;
            Ok(())
        });
    }
    /// Compiles every booster type's effects, side effects included, before any
    /// pilot consumes one. Returns how many compiled and each failure with its cause.
    pub fn warm_booster_effects(&self) -> (usize, Vec<(u32, String)>) {
        let d = &self.deps;
        let mut compiled = 0;
        let mut failed = Vec::new();
        for facts in d.catalogs.types.facts() {
            if facts.category_id != super::IMPLANT_CATEGORY || facts.group_id != super::BOOSTER_GROUP {
                continue;
            }
            match d.catalogs.effects.chance_effects(&d.catalogs.types, &d.catalogs.dogma, &d.catalogs.expressions, facts.type_id) {
                Ok(_) => compiled += 1,
                Err(error) => failed.push((facts.type_id, format!("{error:#}"))),
            }
        }
        (compiled, failed)
    }
    /// Compiles every module, charge and subsystem type's effects (categories 7, 8
    /// and 32) before any pilot fits one, and checks the Python-effect table against
    /// the attribute catalog. Returns how many compiled and each failure with its
    /// cause; a type that fails is refused at fit (`ModuleFitFailed`), never fitted
    /// without its effects.
    pub fn warm_fitting_effects(&self) -> Result<(usize, Vec<(u32, String)>)> {
        let d = &self.deps;
        super::python_effects::check_names(|id| {
            Ok(d.catalogs.dogma.attribute_name(id)?.map(str::to_owned))
        })?;
        let mut compiled = 0;
        let mut failed = Vec::new();
        for facts in d.catalogs.types.facts() {
            if !super::FITTING_CATEGORIES.contains(&facts.category_id) {
                continue;
            }
            let warmed = d
                .catalogs.metadata
                .world_type(&d.catalogs.types, &d.catalogs.dogma, facts.type_id)
                .and_then(|_| d.catalogs.effects.compile_type(&d.catalogs.types, &d.catalogs.dogma, &d.catalogs.expressions, facts.type_id));
            match warmed {
                Ok(_) => compiled += 1,
                Err(error) => failed.push((facts.type_id, format!("{error:#}"))),
            }
        }
        Ok((compiled, failed))
    }
    /// The passed clock must be the single process clock created from the
    /// durable boot anchor of this same storage authority.
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        deps: DogmaDependencies,
        max_items: usize,
    ) -> Result<Self> {
        ensure!(max_items > 0, "invalid dogma item budget");
        ensure!(
            crucysian_domain::compatibility::matches_target_marshal_table(&deps.strings),
            "dogma marshal table mismatch"
        );
        ensure!(
            deps.catalogs.types.matches_baseline(&deps.baseline)
                && deps.character_types.matches_baseline(&deps.baseline)
                && deps.catalogs.dogma.matches_catalogs(&deps.baseline, &deps.catalogs.types)
                && deps.catalogs.metadata.matches_baseline(&deps.baseline)
                && deps.catalogs.effects.matches_baseline(&deps.baseline)
                && deps.catalogs.expressions.matches_baseline(&deps.baseline),
            "dogma catalog identity mismatch"
        );
        ensure!(
            deps.character_types.matches_storage(&storage)?
                && deps.catalogs.dogma.matches_storage(&storage)?,
            "dogma storage authority mismatch"
        );
        ensure!(
            deps.skill_rules.generation() == deps.baseline.generation()
                && deps
                    .skill_rules
                    .manifest_sha256()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
                    == deps.baseline.manifest_sha256(),
            "dogma skill rules publication mismatch"
        );
        let deps = Arc::new(deps);
        let requirements = Arc::new(crate::type_requirements::TypeRequirements::prepare(
            &deps.baseline, Arc::clone(&deps.catalogs.dogma), Arc::clone(&deps.catalogs.types),
        )?);
        let evaluator = Arc::new(super::transition::CatalogEvaluator(Arc::clone(&deps), Arc::clone(&requirements)));
        let shared_evaluator: Arc<dyn crucysian_storage::dogma::DogmaTransitionEvaluator> = evaluator.clone();
        storage.register_dogma_transition_evaluator(&shared_evaluator)?;
        Ok(Self {
            storage,
            work,
            deps,
            max_items,
            evaluator,
            requirements,
            fitting: std::sync::OnceLock::new(),
            space: std::sync::OnceLock::new(),
        })
    }
    /// Called before selection publication; returns a coherent current revision
    /// to be fenced by the root session coordinator before any socket output.
    /// This does not prove client time or finish Godma activation.
    pub async fn prepare_unselected(
        &self,
        session: &LoginSession,
        prospective: Arc<CharacterStateSnapshot>,
    ) -> Result<Arc<PreparedDockedDogma>> {
        ensure!(
            session.uses_storage(&self.storage) && session.account().id == prospective.account_id,
            "dogma prospective authority mismatch"
        );
        let expected = Arc::clone(&prospective);
        let db = self.storage.clone();
        let deps = Arc::clone(&self.deps);
        let max = self.max_items;
        let prepared = self
            .work
            .submit(move || -> Result<_> {
                let now = filetime_now()?;
                let request = SkillRequest {
                    account_id: expected.account_id,
                    character_id: expected.character_id,
                    now_filetime: now,
                    at_sim_time: deps.clock.now()?,
                    expected_context_revision: Some(expected.context_revision),
                };
                let mut timer = PhaseTimer::start(format!(
                    "dogma selection prepare for {}",
                    expected.character_id
                ));
                let selection = db.selection_dogma_snapshot(request, Arc::clone(&deps.skill_rules), max)?;
                let first = selection.snapshot;
                ensure!(
                    same_inventory_context(&expected, &first.profile),
                    "prospective dogma context changed"
                );
                let catalogs = || DogmaCatalogs {
                    baseline: &deps.baseline,
                    types: &deps.catalogs.types,
                    character_types: &deps.character_types,
                    dogma: &deps.catalogs.dogma,
                    metadata: &deps.catalogs.metadata,
                    effects: &deps.catalogs.effects,
                    expressions: &deps.catalogs.expressions,
                };
                timer.mark("snapshot and charges");
                let world = deps.worlds.embarked(&first, catalogs())?;
                timer.mark("world");
                let specs =
                    prepare_rookie_charge_specs(&first, &deps.catalogs.dogma, &deps.catalogs.metadata, &world)?;
                timer.mark("charge specs");
                if let Some(charges) = selection.charges {
                    verify_charge_snapshot(&first, &charges, &specs, &world.passive_effects())?;
                    timer.mark("verify");
                    timer.finish();
                    return Ok(PreparedDockedDogma {
                        snapshot: first,
                        charges,
                        world,
                    });
                }
                let sim_time = deps.clock.now()?;
                db.initialize_rookie_charges(InitializeRookieCharges {
                    account_id: expected.account_id,
                    character_id: expected.character_id,
                    expected_context_revision: expected.context_revision,
                    expected_data_revision: first.profile.data_revision,
                    at_sim_time: sim_time,
                    charges: specs,
                    passive_effects: world.passive_effects(),
                })?;
                let initialized =
                    db.selection_dogma_snapshot(request, Arc::clone(&deps.skill_rules), max)?;
                let snapshot = initialized.snapshot;
                let charges = initialized.charges.context("missing initialized ship charges")?;
                ensure!(
                    same_inventory_context(&expected, &snapshot.profile),
                    "prospective dogma context changed"
                );
                let world = deps.worlds.embarked(&snapshot, catalogs())?;
                let specs =
                    prepare_rookie_charge_specs(&snapshot, &deps.catalogs.dogma, &deps.catalogs.metadata, &world)?;
                verify_charge_snapshot(&snapshot, &charges, &specs, &world.passive_effects())?;
                Ok(PreparedDockedDogma {
                    snapshot,
                    charges,
                    world,
                })
            })?
            .await??;
        ensure!(
            session.uses_storage(&self.storage) && session.account().id == prospective.account_id,
            "dogma prospective session ended"
        );
        ensure!(
            same_inventory_context(&prospective, &prepared.snapshot.profile),
            "dogma prospective context changed"
        );
        let prepared = Arc::new(prepared);
        self.deps.kept.keep(&prepared);
        Ok(prepared)
    }
}

/// Each online pilot's latest prepared dogma state (snapshot, charges, world),
/// kept while nothing it was built from has changed, so a call checks a few
/// revisions instead of re-reading every skill and item. Never kept while a
/// skill trains: its points change with time. Every publication still checks
/// the data revision itself, so a kept state can never be sent stale.
#[derive(Default)]
pub struct KeptDogma {
    pilots: super::pilot_cache::PilotCache<Arc<PreparedDockedDogma>>,
}
impl KeptDogma {
    /// The kept state, if storage's revision now (read here, or read by the
    /// caller in its own commit) shows nothing it was built from has changed.
    fn current(
        &self,
        storage: &Storage,
        request: &SkillRequest,
        expected_context: u64,
        known: Option<&crucysian_storage::dogma::DogmaInputRevision>,
    ) -> Result<Option<Arc<PreparedDockedDogma>>> {
        let Some(kept) = self.pilots.get(request.character_id) else {
            return Ok(None);
        };
        let profile = &kept.snapshot.profile;
        if profile.account_id != request.account_id || profile.context_revision != expected_context
        {
            return Ok(None);
        }
        let read;
        let now = match known {
            Some(now) => now,
            None => match storage.dogma_input_revision(request.account_id, request.character_id)? {
                Some(now) => {
                    read = now;
                    &read
                }
                None => return Ok(None),
            },
        };
        let unchanged = now.context_valid
            && now.context_revision == profile.context_revision
            && now.data_revision == profile.data_revision
            && now.attributes == kept.snapshot.skills.attributes.values().map(f64::to_bits);
        Ok(unchanged.then_some(kept))
    }
    /// A docked relocation changes exactly the selected context and the hull's
    /// station (storage `commit_docked_relocation`), so the state kept for the
    /// exact profile it moved from is the same state at the new station.
    fn relocated(&self, before: &CharacterStateSnapshot, after: &CharacterStateSnapshot) {
        self.pilots.update(before.character_id, |kept| {
            if kept.snapshot.profile != *before
                || kept.charges.profile != *before
                || after.character_id != before.character_id
                || after.account_id != before.account_id
                || after.ship_item_id != before.ship_item_id
            {
                return None;
            }
            let mut snapshot = kept.snapshot.clone();
            snapshot.profile = after.clone();
            snapshot.ship.item.location_id = after.ship_location_id;
            let mut charges = kept.charges.clone();
            charges.profile = after.clone();
            Some(Arc::new(PreparedDockedDogma {
                snapshot,
                charges,
                world: Arc::clone(&kept.world),
            }))
        });
    }
    fn keep(&self, prepared: &Arc<PreparedDockedDogma>) {
        let (snapshot, charges) = (&prepared.snapshot.profile, &prepared.charges.profile);
        if prepared.snapshot.skills.training.is_some()
            || charges.data_revision != snapshot.data_revision
            || charges.context_revision != snapshot.context_revision
        {
            return;
        }
        self.pilots.insert(snapshot.character_id, Arc::clone(prepared));
    }
}

/// Project the committed selected world without advancing training.
fn prepare_current(
    storage: &Storage,
    d: &DogmaDependencies,
    max_items: usize,
    request: SkillRequest,
    known: Option<&crucysian_storage::dogma::DogmaInputRevision>,
) -> Result<Arc<PreparedDockedDogma>> {
    let expected = request
        .expected_context_revision
        .context("selected dogma context required")?;
    let mut timer = PhaseTimer::start(format!("dogma prepare for {}", request.character_id));
    if let Some(kept) = d.kept.current(storage, &request, expected, known)? {
        timer.mark("kept");
        timer.finish();
        return Ok(kept);
    }
    let (snapshot, charges) =
        storage.current_dogma_with_charges(request, Arc::clone(&d.skill_rules), max_items)?;
    timer.mark("snapshot and charges");
    let prepared = prepared_from(d, snapshot, charges)?;
    timer.finish();
    Ok(prepared)
}
/// The prepared state of a snapshot just read: its world (cached when its inputs
/// match), its charges, checked against each other, and kept.
fn prepared_from(
    d: &DogmaDependencies,
    snapshot: DockedDogmaSnapshot,
    charges: ChargeSnapshot,
) -> Result<Arc<PreparedDockedDogma>> {
    let catalogs = DogmaCatalogs {
        baseline: &d.baseline,
        types: &d.catalogs.types,
        character_types: &d.character_types,
        dogma: &d.catalogs.dogma,
        metadata: &d.catalogs.metadata,
        effects: &d.catalogs.effects,
        expressions: &d.catalogs.expressions,
    };
    let world = d.worlds.embarked(&snapshot, catalogs)?;
    let specs = prepare_rookie_charge_specs(&snapshot, &d.catalogs.dogma, &d.catalogs.metadata, &world)?;
    verify_charge_snapshot(&snapshot, &charges, &specs, &world.passive_effects())?;
    let prepared = Arc::new(PreparedDockedDogma {
        snapshot,
        charges,
        world,
    });
    d.kept.keep(&prepared);
    Ok(prepared)
}

/// Only GetAllInfo and ItemGetInfo may ask dispatch to repeat this read.
/// Neither has settled training, published a binding or committed a change.
fn reserve_projected_read(
    storage: &Storage,
    selected: &CharacterStateSnapshot,
    projected: &CharacterStateSnapshot,
) -> Result<crucysian_storage::CharacterPublicationGuard> {
    let (current, guard) =
        storage.reserve_character_publication(selected.account_id, selected.character_id)?;
    ensure!(
        same_inventory_context(selected, projected) && same_inventory_context(selected, &current),
        "selected dogma context changed before publication"
    );
    if current.data_revision > projected.data_revision {
        return Err(crucysian_storage::Error::PublicationBusy.into());
    }
    ensure!(
        current.data_revision == projected.data_revision,
        "dogma data revision regressed before publication"
    );
    Ok(guard)
}

fn tuple(g: &Graph, node: NodeId) -> Result<&[NodeId]> {
    match g.nodes.get(node) {
        Some(Value::Tuple(v)) => Ok(v),
        _ => bail!("dogma arguments must be a tuple"),
    }
}
fn integer(g: &Graph, node: NodeId) -> Result<i64> {
    crate::bulk_service::integer(g.nodes.get(node).context("dogma argument missing")?)
}
fn empty_keywords(g: &Graph, kwargs: Option<NodeId>) -> Result<()> {
    if let Some(id) = kwargs {
        ensure!(
            matches!(g.nodes.get(id),Some(Value::Dict(v)) if v.is_empty()),
            "dogma keyword arguments unsupported"
        );
    }
    Ok(())
}
/// The one keyword `name` a call may carry, or None; any other keyword is refused.
fn keyword(g: &Graph, kwargs: Option<NodeId>, name: &[u8], strings: &[Vec<u8>]) -> Result<Option<NodeId>> {
    let Some(id) = kwargs else { return Ok(None) };
    let Some(Value::Dict(entries)) = g.nodes.get(id) else { bail!("dogma keywords must be a dictionary") };
    let mut found = None;
    for (key, value) in entries {
        ensure!(crate::bulk_service::ascii(g, *key, strings)? == name, "dogma keyword argument unsupported");
        found = Some(*value);
    }
    Ok(found)
}
fn truth(g: &Graph, node: NodeId) -> Result<bool> {
    match g.nodes.get(node) {
        Some(Value::Bool(v)) => Ok(*v),
        Some(Value::Int(0)) => Ok(false),
        Some(Value::Int(1)) => Ok(true),
        _ => bail!("invalid dogma boolean"),
    }
}
/// `Prime` asks for character facts, ship facts or both (00109:2253-2273).
fn all_info_arguments(g: &Graph, node: NodeId) -> Result<(bool, bool)> {
    let a = tuple(g, node)?;
    ensure!(a.len() == 2, "invalid GetAllInfo arguments");
    let flags = (truth(g, a[0])?, truth(g, a[1])?);
    ensure!(flags.0 || flags.1, "GetAllInfo must request something");
    Ok(flags)
}
impl DogmaService {
    /// The notification that tells godma which hull the pilot now sits in. Runs
    /// on a bounded worker, after the context change has committed.
    /// `known` is the pilot's dogma revision read in the commit that produced
    /// `profile` (a context change), so the kept state is checked without another
    /// storage round trip.
    pub(crate) fn ship_prime_event(
        &self,
        profile: &CharacterStateSnapshot,
        known: Option<&crucysian_storage::dogma::DogmaInputRevision>,
    ) -> Result<Arc<SelectedEvent>> {
        let request = SkillRequest {
            account_id: profile.account_id,
            character_id: profile.character_id,
            now_filetime: filetime_now()?,
            at_sim_time: self.deps.clock.now()?,
            expected_context_revision: Some(profile.context_revision),
        };
        let prepared = prepare_current(&self.storage, &self.deps, self.max_items, request, known)?;
        Ok(Arc::new(SelectedEvent {
            name: "ProcessGodmaPrimeLocation",
            arguments: Arc::new(super::wire::project_ship_prime(
                &prepared,
                &self.deps,
                request.at_sim_time,
                self.deps.wire_limits,
            )?),
        }))
    }
    /// An evaluated attribute of the hull the pilot sits in, including skills (its
    /// cargo or drone bay capacity for a move).
    pub(crate) fn effective_ship_attribute(&self, profile: &CharacterStateSnapshot, attribute: u32) -> Result<f64> {
        let request = SkillRequest {
            account_id: profile.account_id,
            character_id: profile.character_id,
            now_filetime: filetime_now()?,
            at_sim_time: self.deps.clock.now()?,
            expected_context_revision: Some(profile.context_revision),
        };
        self.prepare_current(request)?
            .world
            .attribute(profile.ship_item_id, attribute)
    }
    /// Evaluated attributes of the pilot's own items (the active hull, the pilot),
    /// from one read of the cached world, in the order asked.
    pub(crate) fn effective_attributes(&self, profile: &CharacterStateSnapshot, wanted: &[(u64, u32)]) -> Result<Vec<f64>> {
        let request = SkillRequest {
            account_id: profile.account_id,
            character_id: profile.character_id,
            now_filetime: filetime_now()?,
            at_sim_time: self.deps.clock.now()?,
            expected_context_revision: Some(profile.context_revision),
        };
        let prepared = self.prepare_current(request)?;
        wanted.iter().map(|(item, attribute)| prepared.world.attribute(*item, *attribute)).collect()
    }
    /// The simulation time now, as godma's attribute changes carry it.
    pub(crate) fn sim_time_now(&self) -> Result<i64> {
        Ok(self.deps.clock.now()?)
    }
    /// What space needs of the pilot's active ship, from its cached dogma world: the
    /// evaluated movement attributes, the fitted modules its slim shows, and its
    /// combat seat (evaluated profile; capacitor and shield from their stored samples
    /// at the simulation time now; armor and hull damage from the ship's condition).
    pub(crate) fn space_ship_facts(&self, profile: &CharacterStateSnapshot) -> Result<SpaceShipFacts> {
        let at = self.deps.clock.now()?;
        let request = SkillRequest {
            account_id: profile.account_id,
            character_id: profile.character_id,
            now_filetime: filetime_now()?,
            at_sim_time: at,
            expected_context_revision: Some(profile.context_revision),
        };
        let prepared = self.prepare_current(request)?;
        let ProfileUpdate { profile: combat, world, .. } =
            pilot_profile(&prepared.world, &prepared.snapshot, &self.deps.catalogs, &[], &[], None)?;
        let motion = combat.motion.context("pilot profile has no motion")?;
        let stored = |attribute: u32| -> Result<f64> {
            prepared
                .charges
                .samples
                .iter()
                .find(|c| c.spec.charge_attribute == attribute)
                .context("stored ship charge missing")?
                .value_at(at)
                .map_err(Into::into)
        };
        let condition = prepared.snapshot.ship_condition;
        let seat = SeatEntry {
            capacitor: stored(super::CHARGE_ATTRIBUTE)?,
            shield: stored(super::SHIELD_CHARGE_ATTRIBUTE)?,
            armor_damage: condition.armor_damage,
            hull_damage: condition.hull_damage,
            slots: Slot::stored(&combat),
            banks: crate::fitting::banks::WeaponBanks::from_rows(&prepared.snapshot.banks),
            heat: crate::space::combat::heat::Heat::default(),
            world: Some(world),
            profile: combat,
        };
        Ok(SpaceShipFacts {
            motion,
            modules: super::slim_modules(&prepared.snapshot, &self.deps.catalogs.types)?,
            seat,
        })
    }
    /// A pilot's ship in space evaluated with `active` modules running,
    /// for a profile job on a worker: the kept state when current, else read.
    pub(crate) fn space_profile(
        &self,
        profile: &CharacterStateSnapshot,
        active: &[(u64, u32)],
        incoming: &[crate::space::combat::Incoming],
        previous: Option<&DogmaWorld>,
    ) -> Result<ProfileUpdate> {
        let prepared = self.fitting_state(profile)?;
        pilot_profile(&prepared.world, &prepared.snapshot, &self.deps.catalogs, active, incoming, previous)
    }
    /// A type's own combat hull and motion, with no pilot, skills or fitting: a GM
    /// dummy target. Read from the type's values and the attributes'
    /// defaults, through the same profile reader a pilot's ship uses.
    pub(crate) fn type_combat_facts(&self, type_id: u32) -> Result<(super::ShipMotion, HullProfile)> {
        let dogma = &self.deps.catalogs.dogma;
        let columns = self.deps.catalogs.types.columns(u64::from(type_id))?;
        let read = |attribute: u32| -> Result<f64> {
            dogma
                .type_base_or_default(type_id, attribute)?
                .with_context(|| format!("type {type_id} has no value for attribute {attribute}"))
        };
        let motion = super::ShipMotion {
            mass: columns.mass,
            max_velocity: read(super::MAX_VELOCITY_ATTRIBUTE)?,
            agility: read(super::AGILITY_ATTRIBUTE)?,
            radius: columns.radius,
            shield_recharge_ms: read(super::SHIELD_RECHARGE_ATTRIBUTE)?,
            base_warp_speed: read(super::BASE_WARP_SPEED_ATTRIBUTE)?,
            warp_speed_multiplier: read(super::WARP_SPEED_MULTIPLIER_ATTRIBUTE)?,
        };
        Ok((motion, HullProfile::read(read)?))
    }
    /// The pilot's current prepared dogma state (kept, or read and built), for a
    /// fitting plan. Runs on a bounded worker.
    pub(crate) fn fitting_state(&self, profile: &CharacterStateSnapshot) -> Result<Arc<PreparedDockedDogma>> {
        self.prepare_current(SkillRequest {
            account_id: profile.account_id,
            character_id: profile.character_id,
            now_filetime: filetime_now()?,
            at_sim_time: self.deps.clock.now()?,
            expected_context_revision: Some(profile.context_revision),
        })
    }
    /// A kit builds a different hull, so it needs the settled inputs but does
    /// not need to build or encode the active hull's world first.
    pub(crate) fn kit_snapshot(&self, profile: &CharacterStateSnapshot, at_sim_time: i64) -> Result<crucysian_storage::dogma::DockedDogmaSnapshot> {
        let request = SkillRequest {
            account_id: profile.account_id,
            character_id: profile.character_id,
            now_filetime: filetime_now()?,
            at_sim_time,
            expected_context_revision: Some(profile.context_revision),
        };
        Ok(self.storage.docked_dogma_snapshot(request, profile.context_revision, Arc::clone(&self.deps.skill_rules), self.max_items)?)
    }
    pub(crate) fn dependencies(&self) -> &Arc<DogmaDependencies> {
        &self.deps
    }
    pub(crate) fn install_fitting(&self, fitting: Arc<crate::fitting::FittingService>) -> Result<()> {
        self.fitting
            .set(Arc::downgrade(&fitting))
            .map_err(|_| anyhow::anyhow!("fitting already installed"))
    }
    pub(crate) fn install_space(&self, space: &Arc<crate::space::SpaceService>) -> Result<()> {
        self.space
            .set(Arc::downgrade(space))
            .map_err(|_| anyhow::anyhow!("space already installed"))
    }
    pub(crate) fn space(&self) -> Option<Arc<crate::space::SpaceService>> {
        self.space.get().and_then(std::sync::Weak::upgrade)
    }
    /// GetTargets / GetTargeters: the pilot's ship's locks or lockers
    /// from its solar system; empty when docked or without space.
    async fn target_list(&self, profile: &CharacterStateSnapshot, targeters: bool) -> Result<ServiceReply> {
        let ids = match self.space() {
            Some(space) => space.targets(profile, targeters).await?,
            None => Vec::new(),
        };
        Ok(ServiceReply::graph(Arc::new(int_list(&ids))))
    }
    pub(crate) fn fitting(&self) -> Result<Arc<crate::fitting::FittingService>> {
        self.fitting
            .get()
            .and_then(std::sync::Weak::upgrade)
            .context("fitting unavailable")
    }
    pub(crate) fn requirements(&self) -> &crate::type_requirements::TypeRequirements {
        &self.requirements
    }
    /// After a committed fitting change: read the committed state, keep the world
    /// derived for it, and keep the prepared state, so the client's next
    /// `ItemGetInfo` and `GetAllInfo` reuse it. Runs on a bounded worker.
    pub(crate) fn adopt_fitted(
        &self,
        profile: &CharacterStateSnapshot,
        world: Arc<DogmaWorld>,
    ) -> Result<Arc<PreparedDockedDogma>> {
        let request = SkillRequest {
            account_id: profile.account_id,
            character_id: profile.character_id,
            now_filetime: filetime_now()?,
            at_sim_time: self.deps.clock.now()?,
            expected_context_revision: Some(profile.context_revision),
        };
        let (snapshot, charges) = self.storage.current_dogma_with_charges(
            request,
            Arc::clone(&self.deps.skill_rules),
            self.max_items,
        )?;
        let damage = snapshot.ship_items.iter().filter_map(|item| {
            snapshot.crystal_damage.get(&item.item.id).map(|&value| (item.item.id, vec![(super::DAMAGE_ATTRIBUTE, value)]))
        }).collect::<Vec<_>>();
        let world = if damage.is_empty() { world } else { Arc::new(world.with_instance_values(&damage)?) };
        self.deps.worlds.adopt(&snapshot, world);
        prepared_from(&self.deps, snapshot, charges)
    }
    fn binding(&self, session: &LoginSession, g: &Graph, node: NodeId) -> Result<DogmaBinding> {
        let binding = DogmaBinding::from_session(session)?;
        binding.validate(session, &self.storage)?;
        let args = tuple(g, node)?;
        ensure!(
            args.len() == 2
                && (integer(g, args[0])?, integer(g, args[1])?)
                    == crate::bindings::location_bind_params(binding.context.profile())?,
            "invalid dogma bind location"
        );
        Ok(binding)
    }
    async fn projected(
        &self,
        session: &LoginSession,
        binding: &DogmaBinding,
        (get_character, get_ship): (bool, bool),
        encode_result: bool,
    ) -> Result<(Arc<Graph>, Option<Vec<u8>>, crucysian_storage::CharacterPublicationGuard)> {
        binding.validate(session, &self.storage)?;
        let selected = binding.context.profile_arc();
        let deps = Arc::clone(&self.deps);
        let storage = self.storage.clone();
        let expected = Arc::clone(&selected);
        let max = self.max_items;
        let (graph, encoded, guard) = self
            .work
            .submit(move || -> Result<_> {
                let mut timer =
                    PhaseTimer::start(format!("dogma all-info for {}", expected.character_id));
                let at = deps.clock.now()?;
                // Selection already settled and queued this character. A read
                // must not settle again: nothing would publish that transition,
                // and every later skill operation would wait on it.
                let prepared = prepare_current(
                    &storage,
                    &deps,
                    max,
                    SkillRequest {
                        account_id: expected.account_id,
                        character_id: expected.character_id,
                        now_filetime: filetime_now()?,
                        at_sim_time: at,
                        expected_context_revision: Some(expected.context_revision),
                    },
                    None,
                )?;
                ensure!(
                    same_inventory_context(&expected, &prepared.snapshot.profile),
                    "selected dogma context changed"
                );
                timer.mark("prepare");
                let graph = super::project_all_info_for(
                    &prepared,
                    &deps,
                    at,
                    get_character,
                    get_ship,
                    deps.wire_limits,
                    &mut timer,
                )?;
                // A bind adds its moniker before encoding; the complete result
                // is validated once there. Unbound GetAllInfo retains its own
                // already validated bytes through dispatch.
                let encoded = if encode_result {
                    let encoded = crucysian_protocol::encode_legacy(&graph, deps.wire_limits)?;
                    timer.mark("size check");
                    Some(encoded)
                } else { None };
                let guard = reserve_projected_read(&storage, &expected, &prepared.snapshot.profile)?;
                timer.mark("publication");
                timer.finish();
                Ok((Arc::new(graph), encoded, guard))
            })?
            .await??;
        binding.validate(session, &self.storage)?;
        Ok((graph, encoded, guard))
    }
    /// Bounded-worker read of current committed dogma without settling training.
    pub fn current_transition_events(
        &self,
        request: SkillRequest,
    ) -> Result<(
        crucysian_storage::dogma::PendingDogmaTransition,
        Vec<Arc<crate::outbound::SelectedEvent>>,
        crucysian_storage::CharacterPublicationGuard,
    )> {
        let expected = request
            .expected_context_revision
            .context("selected dogma context required")?;
        let pending = self
            .storage
            .pending_dogma_transition(request.account_id, request.character_id, expected)?
            .context("no pending dogma transition")?;
        let prepared = self.prepare_current(request)?;
        let events = super::wire::project_transition_events(
            &prepared,
            &self.deps,
            &pending,
            self.deps.wire_limits,
        )?;
        let (profile, guard) = self
            .storage
            .reserve_character_publication(request.account_id, request.character_id)?;
        ensure!(
            profile.context_revision == expected && profile.data_revision == pending.data_revision,
            "dogma event changed before publication"
        );
        Ok((pending, events, guard))
    }
    fn prepare_current(&self, request: SkillRequest) -> Result<Arc<PreparedDockedDogma>> {
        prepare_current(&self.storage, &self.deps, self.max_items, request, None)
    }
    async fn projected_item(
        &self,
        session: &LoginSession,
        binding: &DogmaBinding,
        item: u64,
    ) -> Result<(Arc<Graph>, crucysian_storage::CharacterPublicationGuard)> {
        binding.validate(session, &self.storage)?;
        let selected = binding.context.profile_arc();
        let db = self.storage.clone();
        let deps = Arc::clone(&self.deps);
        let max = self.max_items;
        let result = self
            .work
            .submit(move || -> Result<_> {
                let request = SkillRequest {
                    account_id: selected.account_id,
                    character_id: selected.character_id,
                    now_filetime: filetime_now()?,
                    at_sim_time: deps.clock.now()?,
                    expected_context_revision: Some(selected.context_revision),
                };
                let prepared = prepare_current(&db, &deps, max, request, None)?;
                let graph = super::wire::project_item_info(
                    &prepared,
                    &deps,
                    item,
                    deps.clock.now()?,
                    deps.wire_limits,
                )?;
                let guard = reserve_projected_read(&db, &selected, &prepared.snapshot.profile)?;
                Ok((Arc::new(graph), guard))
            })?
            .await??;
        binding.validate(session, &self.storage)?;
        Ok(result)
    }
    pub fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a DogmaBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        self.call_bound_method(session, binding, request.graph(), request.method(), request.args(), request.kwargs(), true)
    }
    fn call_bound_method<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a DogmaBinding,
        g: &'a Graph,
        method: NodeId,
        args: NodeId,
        kwargs: Option<NodeId>,
        encode_result: bool,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            binding.validate(session, &self.storage)?;
            let method = crate::bulk_service::ascii(g, method, &self.deps.strings)?;
            if method != b"LoadAmmoToModules" {
                empty_keywords(g, kwargs)?;
            }
            match method {
                // A charge load: `LoadAmmoToBank(shipID, masterID,
                // chargeTypeID, itemIDs, chargeLocationID, qty)` (00612:788-828) and
                // `LoadAmmoToModules(shipID, moduleIDs, chargeTypeID, itemID,
                // ammoLocationID; qty=)` (00612:830-833).
                b"LoadAmmoToBank" | b"LoadAmmoToModules" => {
                    let args = tuple(g, args)?;
                    let bank = method == b"LoadAmmoToBank";
                    ensure!(args.len() == if bank { 6 } else { 5 }, "invalid charge load arguments");
                    let profile = binding.context.profile_arc();
                    let ship = u64::try_from(integer(g, args[0])?)?;
                    let charge_type = u32::try_from(integer(g, args[2])?)?;
                    let ids = |node| -> Result<Vec<u64>> {
                        match g.nodes.get(node) {
                            Some(Value::List(items) | Value::Tuple(items)) => {
                                items.iter().map(|item| Ok(u64::try_from(integer(g, *item)?)?)).collect()
                            }
                            _ => Ok(vec![u64::try_from(integer(g, node)?)?]),
                        }
                    };
                    let modules = if bank { vec![u64::try_from(integer(g, args[1])?)?] } else { ids(args[1])? };
                    let sources = ids(args[3])?;
                    let quantity_node = if bank {
                        Some(args[5])
                    } else {
                        keyword(g, kwargs, b"qty", &self.deps.strings)?
                    };
                    let quantity = match quantity_node.and_then(|node| g.nodes.get(node)) {
                        None | Some(Value::None) => None,
                        Some(value) => Some(u64::try_from(crate::bulk_service::integer(value)?)?).filter(|q| *q > 0),
                    };
                    if ship != profile.ship_item_id || modules.is_empty() || sources.is_empty() {
                        return Ok(ServiceReply::public_error(crucysian_protocol::exceptions::PublicError::BadRequest));
                    }
                    let request = crate::fitting::FitRequest::Load { modules, charge_type, sources, quantity };
                    Ok(match self.fitting()?.execute(session, &profile, request).await? {
                        Ok(_) => ServiceReply::graph(Arc::new(Graph { root: 0, nodes: vec![Value::None] })),
                        Err(reply) => reply,
                    })
                }
                // Weapon grouping (`DogmaLocation`, 00612:551-600,
                // 661-664): `(shipID, masterID, moduleID)`, `(shipID, masterID,
                // otherMasterID)`, `(shipID, masterID)` or `(shipID)`.
                b"LinkWeapons" | b"MergeModuleGroups" | b"PeelAndLink" | b"UnlinkModule" | b"DestroyWeaponBank"
                | b"LinkAllWeapons" | b"UnlinkAllModules" => {
                    use crate::fitting::banks::BankRequest;
                    let args = tuple(g, args)?;
                    let id = |index: usize| -> Result<u64> { Ok(u64::try_from(integer(g, *args.get(index).context("grouping argument")?)?)?) };
                    let (count, bank) = match method {
                        b"LinkWeapons" => (3, BankRequest::Link { master: id(1)?, module: id(2)? }),
                        b"MergeModuleGroups" => (3, BankRequest::Merge { master: id(1)?, other: id(2)? }),
                        b"PeelAndLink" => (3, BankRequest::Peel { master: id(1)?, other: id(2)? }),
                        b"UnlinkModule" => (2, BankRequest::Unlink { master: id(1)? }),
                        b"DestroyWeaponBank" => (2, BankRequest::Destroy { master: id(1)? }),
                        b"LinkAllWeapons" => (1, BankRequest::LinkAll),
                        _ => (1, BankRequest::UnlinkAll),
                    };
                    ensure!(args.len() == count, "invalid grouping arguments");
                    let profile = binding.context.profile_arc();
                    self.fitting()?.banks(session, &profile, id(0)?, bank).await
                }
                // The fitting window's online toggle and the client's own online
                // after a fit (00612:502-527): (shipID, moduleID).
                b"SetModuleOnline" | b"TakeModuleOffline" => {
                    let args = tuple(g, args)?;
                    ensure!(args.len() == 2, "invalid online arguments");
                    let ship = u64::try_from(integer(g, args[0])?)?;
                    let module = u64::try_from(integer(g, args[1])?)?;
                    let profile = binding.context.profile_arc();
                    self.fitting()?
                        .set_online(session, &profile, ship, module, method == b"SetModuleOnline")
                        .await
                }
                // Godma's effect calls from the HUD (00109:2031-2046, 2073-2085):
                // `Activate(itemID, effectName, target, repeat)` and
                // `Deactivate(itemID, effectName)`. `online` is fitting; every other
                // effect runs in the pilot's solar system, whose answer
                // is None (the client does not read it, 00109:2046-2049).
                b"Activate" | b"Deactivate" => {
                    let args = tuple(g, args)?;
                    let activate = method == b"Activate";
                    ensure!(args.len() == if activate { 4 } else { 2 }, "invalid effect arguments");
                    let effect = crate::bulk_service::ascii(g, args[1], &self.deps.strings)?;
                    let module = u64::try_from(integer(g, args[0])?)?;
                    let profile = binding.context.profile_arc();
                    if effect == b"online" {
                        return self.fitting()?.set_online(session, &profile, profile.ship_item_id, module, activate).await;
                    }
                    let effect = effect.to_vec();
                    let Some(space) = self.space() else { return activation_refusal(ActivationRefusal::Invalid) };
                    let answer = if activate {
                        let target = match g.nodes.get(args[2]) {
                            Some(Value::None) => None,
                            _ => Some(integer(g, args[2])?),
                        };
                        let repeat = integer(g, args[3])?;
                        space.activate(&profile, module, effect, target, repeat).await?
                    } else {
                        space.deactivate(&profile, module, effect).await?
                    };
                    match answer {
                        None => activation_refusal(ActivationRefusal::Invalid),
                        Some(Err(refusal)) => activation_refusal(refusal),
                        Some(Ok(())) => Ok(ServiceReply::graph(Arc::new(Graph { root: 0, nodes: vec![Value::None] }))),
                    }
                }
                // Heat (00109:2058-2110, 2176-2206): a module's overload, its rack's,
                // and its repair with paste, each by item ID.
                b"Overload" | b"StopOverload" | b"CancelOverloading" | b"CancelStopOverloading" | b"OverloadRack"
                | b"StopOverloadRack" | b"InitiateModuleRepair" | b"StopModuleRepair" => {
                    use crate::space::system::HeatAction;
                    let args = tuple(g, args)?;
                    let module = u64::try_from(integer(g, *args.first().context("heat argument")?)?)?;
                    let profile = binding.context.profile_arc();
                    let Some(space) = self.space() else { return activation_refusal(ActivationRefusal::Invalid) };
                    let action = match method {
                        b"Overload" => HeatAction::Overload,
                        b"StopOverload" => HeatAction::StopOverload,
                        b"CancelOverloading" => HeatAction::CancelOverload,
                        b"CancelStopOverloading" => HeatAction::CancelStopOverload,
                        b"OverloadRack" => HeatAction::OverloadRack,
                        b"StopOverloadRack" => HeatAction::StopOverloadRack,
                        _ => HeatAction::StopRepair,
                    };
                    let answer = match method {
                        b"InitiateModuleRepair" => space.repair_module(&profile, module).await?,
                        _ => space.heat(&profile, module, action).await?,
                    };
                    let modules = match answer {
                        None => return activation_refusal(ActivationRefusal::Invalid),
                        Some(Err(refusal)) => return activation_refusal(refusal),
                        Some(Ok(modules)) => modules,
                    };
                    let graph = match method {
                        b"OverloadRack" | b"StopOverloadRack" => {
                            int_list(&modules.into_iter().map(i64::try_from).collect::<std::result::Result<Vec<_>, _>>()?)
                        }
                        b"InitiateModuleRepair" => Graph { root: 0, nodes: vec![Value::Int(1)] },
                        _ => Graph { root: 0, nodes: vec![Value::None] },
                    };
                    Ok(ServiceReply::graph(Arc::new(graph)))
                }
                b"GetAllInfo" => {
                    let flags = all_info_arguments(g, args)?;
                    let (graph, encoded, guard) = self.projected(session, binding, flags, encode_result).await?;
                    Ok(match encoded {
                        Some(encoded) => ServiceReply::guarded_encoded_graph(graph, encoded, guard),
                        None => ServiceReply::guarded_graph(graph, guard),
                    })
                }
                b"ItemGetInfo" => {
                    let args = tuple(g, args)?;
                    ensure!(args.len() == 1, "invalid ItemGetInfo arguments");
                    let item = u64::try_from(integer(g, args[0])?)?;
                    let (graph, guard) = self.projected_item(session, binding, item).await?;
                    Ok(ServiceReply::guarded_graph(graph, guard))
                }
                // The neural remap window's base values (00531:57-73): the stored
                // remap attributes, never implant-modified.
                b"GetCharacterBaseAttributes" => {
                    ensure!(tuple(g, args)?.is_empty(), "GetCharacterBaseAttributes takes no arguments");
                    let profile = binding.context.profile_arc();
                    let storage = self.storage.clone();
                    let values = self
                        .work
                        .submit(move || storage.base_attributes(profile.account_id, profile.character_id))?
                        .await??;
                    let mut graph = Graph { root: 0, nodes: vec![Value::Dict(Vec::new())] };
                    let mut entries = Vec::with_capacity(5);
                    for (attribute, value) in (164_i64..).zip(values.values()) {
                        let key = graph.nodes.len();
                        graph.nodes.push(Value::Int(attribute));
                        let item = graph.nodes.len();
                        // Remap values are whole numbers (17-27); the window counts in them.
                        graph.nodes.push(if value.fract() == 0.0 {
                            Value::Int(*value as i64)
                        } else {
                            Value::Float(*value)
                        });
                        entries.push((key, item));
                    }
                    graph.nodes[0] = Value::Dict(entries);
                    Ok(ServiceReply::graph(Arc::new(graph)))
                }
                b"GetTargets" | b"GetTargeters" => {
                    ensure!(tuple(g, args)?.is_empty(), "target lists take no arguments");
                    let profile = binding.context.profile_arc();
                    self.target_list(&profile, method == b"GetTargeters").await
                }
                // Targeting (00964:774-880): `AddTarget(tid)`,
                // `RemoveTarget(tid)`, `ClearTargets()`.
                b"AddTarget" => {
                    let args = tuple(g, args)?;
                    ensure!(args.len() == 1, "invalid AddTarget arguments");
                    let target = integer(g, args[0])?;
                    let profile = binding.context.profile_arc();
                    let Some(space) = self.space() else { return target_refusal(TargetRefusal::CantValidate) };
                    match space.lock(&profile, target).await? {
                        None => target_refusal(TargetRefusal::CantValidate),
                        Some(Err(refusal)) => target_refusal(refusal),
                        Some(Ok(LockStart::Locked(ids))) => Ok(ServiceReply::graph(Arc::new(lock_reply(&ids)))),
                        // The reply waits for the lock (`flag` false = locked now,
                        // 00964:784-786), bounded by the lock time plus a margin.
                        Some(Ok(LockStart::Held { wait, done })) => Ok(ServiceReply::deferred(
                            async move {
                                match done.await {
                                    Ok(Ok(ids)) => Ok(ServiceReply::graph(Arc::new(lock_reply(&ids)))),
                                    Ok(Err(refusal)) => target_refusal(refusal),
                                    Err(_) => target_refusal(TargetRefusal::CantValidate),
                                }
                            },
                            wait + HELD_LOCK_MARGIN,
                        )),
                    }
                }
                b"RemoveTarget" | b"ClearTargets" => {
                    let args = tuple(g, args)?;
                    let target = if method == b"RemoveTarget" {
                        ensure!(args.len() == 1, "invalid RemoveTarget arguments");
                        Some(integer(g, args[0])?)
                    } else {
                        ensure!(args.is_empty(), "ClearTargets takes no arguments");
                        None
                    };
                    let profile = binding.context.profile_arc();
                    if let Some(space) = self.space() {
                        space.unlock(&profile, target).await?;
                    }
                    Ok(ServiceReply::graph(Arc::new(Graph { root: 0, nodes: vec![Value::None] })))
                }
                _ => bail!("unsupported bound dogma method"),
            }
        })
    }
}
/// How long past its lock time a held AddTarget may wait.
const HELD_LOCK_MARGIN: std::time::Duration = std::time::Duration::from_secs(5);
/// A list of IDs (GetTargets, GetTargeters).
fn int_list(ids: &[i64]) -> Graph {
    let mut nodes: Vec<Value> = ids.iter().map(|id| Value::Int(*id)).collect();
    nodes.push(Value::List((0..ids.len()).collect()));
    Graph { root: nodes.len() - 1, nodes }
}
/// AddTarget's answer once locked: `(flag, targetList)` with `flag` false, "locked
/// now" (00964:784-786).
fn lock_reply(ids: &[i64]) -> Graph {
    let mut g = int_list(ids);
    let list = g.root;
    g.nodes.push(Value::Bool(false));
    g.nodes.push(Value::Tuple(vec![g.nodes.len() - 1, list]));
    g.root = g.nodes.len() - 1;
    g
}

impl BoundService for DogmaService {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        match binding {
            SessionBinding::Dogma(binding) => self.call_bound(session, binding, request),
            _ => Box::pin(async { bail!("wrong dogma bound capability") }),
        }
    }
}
impl ServiceHandler for DogmaService {
    fn call<'a>(
        &'a self,
        _session: &'a LoginSession,
        _request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async { bail!("dogma binding requires reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let g = request.graph();
            empty_keywords(g, request.kwargs())?;
            let method = crate::bulk_service::ascii(g, request.method(), &self.deps.strings)?;
            let args = tuple(g, request.args())?;
            match method {
                b"MachoResolveObject" => {
                    ensure!(
                        args.len() == 2 && matches!(integer(g, args[1])?, 0 | 1),
                        "invalid dogma resolve arguments"
                    );
                    let binding = self.binding(session, g, args[0])?;
                    // Fresh storage context is checked without creating state.
                    let db = self.storage.clone();
                    let profile = binding.context.profile_arc();
                    let expected = Arc::clone(&profile);
                    let current = self
                        .work
                        .submit(move || {
                            db.character_state_snapshot(expected.account_id, expected.character_id)
                        })?
                        .await??;
                    ensure!(
                        same_inventory_context(&profile, &current),
                        "dogma resolve context changed"
                    );
                    binding.validate(session, &self.storage)?;
                    Ok(ServiceReply::graph(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
                    })))
                }
                b"MachoBindObject" => {
                    ensure!(args.len() == 2, "invalid dogma bind arguments");
                    let binding = self.binding(session, g, args[0])?;
                    // Monikers can send the first object call with the bind.
                    let reply = match g.nodes.get(args[1]) {
                        Some(Value::None) => ServiceReply::graph(Arc::new(Graph {
                            root: 0,
                            nodes: vec![Value::None],
                        })),
                        Some(_) => {
                            let call = request.nested_call(args[1], &self.deps.strings)?;
                            self.call_bound_method(
                                session, &binding, call.graph(), call.method(),
                                call.args(), call.kwargs(), false,
                            ).await?
                        }
                        None => bail!("dogma bind payload missing"),
                    };
                    binding.validate(session, &self.storage)?;
                    let reference = session.next_bound_reference_id(filetime_now()?)?;
                    let pending = session.bound_objects().reserve_cached(
                        binding.cache_key(),
                        Arc::new(SessionBinding::Dogma(binding)),
                        reference,
                    )?;
                    let batch = PendingBoundBatch::new(vec![pending])?;
                    let strings = Arc::clone(&self.deps.strings);
                    let limits = self.deps.wire_limits;
                    self.work.submit(move || reply.wrap_bound_encoded(batch, strings, limits))?.await?
                }
                _ => bail!("unsupported dogma service method"),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::character_service::tests::{command, fixture};
    use crucysian_storage::{Error, wallet_ledger::PersonalTransferRequest};

    #[test]
    fn dogma_read_after_a_concurrent_payment_requires_a_fresh_projection() -> Result<()> {
        let f = fixture()?;
        let db = &f.storage;
        let peer = db.lookup_or_create_development_account("peer".into())?;
        let payer = db.create_character_transaction(command(
            peer.id,
            "Paying Pilot",
            Arc::clone(&f.manifest),
        ))?;
        let selected = db.character_state_snapshot(f.account, f.character)?;
        let read = |at: u32| {
            db.current_docked_dogma_snapshot(
                SkillRequest {
                    account_id: f.account,
                    character_id: f.character,
                    expected_context_revision: Some(selected.context_revision),
                    now_filetime: at.into(),
                    at_sim_time: at.into(),
                },
                Arc::clone(&f.rules),
                64,
            )
        };
        let stale = read(100)?.profile;
        db.personal_isk_transfer(
            PersonalTransferRequest {
                account_id: peer.id,
                character_id: payer.character_id,
                context_revision: 1,
                recipient_id: f.character,
                amount_minor: 100,
                occurred_filetime: 200,
            },
            "Payment during dogma read".into(),
            |_| Ok(()),
        )?;
        let refused = reserve_projected_read(db, &selected, &stale)
            .err()
            .expect("stale read");
        assert!(
            matches!(
                refused.downcast_ref::<Error>(),
                Some(Error::PublicationBusy)
            ),
            "{refused:#}"
        );
        let fresh = read(300)?.profile;
        assert_eq!(fresh.wallet_balance, stale.wallet_balance + 100);
        assert!(fresh.data_revision > stale.data_revision);
        let guard = reserve_projected_read(db, &selected, &fresh)?;
        assert!(matches!(db.shutdown(), Err(Error::Conflict(_))));
        drop(guard);
        let mut moved = selected.clone();
        moved.context_revision += 1;
        let mut future = fresh.clone();
        future.data_revision += 1;
        for (binding, projection) in [(&moved, &moved), (&selected, &moved), (&selected, &future)] {
            let rejected = reserve_projected_read(db, binding, projection)
                .err()
                .expect("invalid read");
            assert!(!matches!(
                rejected.downcast_ref::<Error>(),
                Some(Error::PublicationBusy)
            ));
        }
        db.shutdown()?;
        Ok(())
    }
}

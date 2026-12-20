//! Target location-bound skill calls, backed by the one persistent authority.
//! The required updater is invoked inside admitted work, even if its RPC goes away.
mod params;
pub(crate) mod wire;

use crate::{
    bindings::{BoundService, SessionBinding, SkillBinding},
    blocking_work::BlockingWork,
    bound_objects::PendingBoundBatch,
    login::LoginSession,
    outbound::OutboundIdentity,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    skill_catalog::SkillCatalog,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    clock::filetime_now,
    compatibility::matches_target_marshal_table,
    roles::ROLE_ADMIN,
    simulation_clock::SimulationClock,
    skills::{SkillGrant, SkillRejection, SkillRules, StarterSkillManifest, TrainingAttributes},
};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy,
    exceptions::{PublicError, UserError, UserErrorArgs as Args, UserErrorCode as Code},
    object_refs::build_reference,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{
    Storage,
    skills::{BoosterDraws, GrantSkills, QueueUpdate, SkillRequest, SkillSnapshot, RehearsedChange},
};
use params::Action;
use std::{collections::BTreeMap, sync::Arc};

/// No retained LoginSession, SQL or blocking sends on a network thread.
/// Failure after commit must revoke this selected stream so reconnect reprimes.
pub trait SkillUpdateWake: Send + Sync + 'static {
    /// Schedule the pilot's next settlement: a training end or a booster expiry.
    fn wake_training(
        &self,
        identity: OutboundIdentity,
        context_revision: u64,
        character_id: u64,
        training_ends: Option<u64>,
    ) -> Result<()>;
    fn wake(
        &self,
        identity: OutboundIdentity,
        context_revision: u64,
        snapshot: &SkillSnapshot,
    ) -> Result<()> {
        self.wake_training(
            identity,
            context_revision,
            snapshot.character_id,
            snapshot.next_wake(),
        )
    }
    /// Reserve a context retarget before SQL commit; publish it only after the
    /// ordered session change. A full queue must fail admission, not lose timers.
    fn reserve_retarget(&self, _: OutboundIdentity, _: crate::outbound::SelectedIdentity)
        -> Result<Box<dyn crate::service_registry::ReplyCommit>> {
        anyhow::bail!("skill retarget admission unavailable")
    }
    fn subscribe_drain(&self, _: OutboundIdentity) -> Result<tokio::sync::watch::Receiver<u64>> {
        anyhow::bail!("skill drain notifications unavailable")
    }
    /// Required wake for a caller waiting on committed skills. The caller
    /// bounds admission with the same deadline as the publication it needs.
    fn request_drain(&self, identity: OutboundIdentity, selected: crate::outbound::SelectedIdentity)
        -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + '_>> {
        self.wake_selected(identity, selected);
        Box::pin(std::future::ready(Ok(())))
    }
    /// Ask the worker to publish a selected character's pending frontier. Best
    /// effort: a full wake queue already has the worker draining it.
    fn wake_selected(&self, _: OutboundIdentity, _: crate::outbound::SelectedIdentity) {}
}

/// Wait for the selected character's durable Dogma frontier to be acknowledged
/// by the existing socket-delivery worker. No transition locks are held here.
pub(crate) async fn drain_dogma_frontier(
    storage: &Storage,
    work: &crate::blocking_work::BlockingWork,
    updates: &dyn SkillUpdateWake,
    hub: &crate::outbound::OutboundHub,
    identity: OutboundIdentity,
    selected: crate::outbound::SelectedIdentity,
    deadline: tokio::time::Instant,
) -> Result<bool> {
    let mut changes = updates.subscribe_drain(identity)?;
    loop {
        if hub.live_selected(identity) != Some(selected) {
            return Ok(false);
        }
        changes.borrow_and_update();
        let db = storage.clone();
        let job = work.submit(move || {
            db.docked_dogma_pending(
                identity.account_id,
                selected.character_id,
                selected.context_revision,
            )
        })?;
        let pending = match tokio::time::timeout_at(deadline, job).await {
            Ok(result) => result??,
            Err(_) => return Ok(false),
        };
        if !pending {
            return Ok(hub.live_selected(identity) == Some(selected));
        }
        // Waiting alone cannot finish: make sure this frontier is being published.
        match tokio::time::timeout_at(deadline, updates.request_drain(identity, selected)).await {
            Ok(admitted) => admitted?,
            Err(_) => return Ok(false),
        }
        let notified = async {
            loop {
                let capacity_revision = hub.capacity_revision();
                if hub.live_selected(identity) != Some(selected) {
                    return Ok(false);
                }
                tokio::select! {
                    result = changes.changed() => {
                        result.map_err(|_| anyhow::anyhow!("skill drain notifications closed"))?;
                        return Ok(true);
                    }
                    _ = hub.wait_session_closed(identity) => return Ok(false),
                    _ = hub.wait_capacity_change(capacity_revision) => {}
                }
            }
        };
        match tokio::time::timeout_at(deadline, notified).await {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return Ok(false),
            Ok(Err(error)) => return Err(error),
            Err(_) => return Ok(false),
        }
    }
}

#[cfg(test)]
mod drain_tests {
    use super::*;
    use crate::{
        chat::ChatSelectionMarker,
        outbound::{OutboundHub, SelectedIdentity},
    };
    use std::time::Duration;
    use tokio::sync::{mpsc, watch};

    struct WakeProbe {
        generation: watch::Sender<u64>,
        subscribed: mpsc::UnboundedSender<()>,
        woken: mpsc::UnboundedSender<SelectedIdentity>,
    }
    impl SkillUpdateWake for WakeProbe {
        fn wake_training(&self, _: OutboundIdentity, _: u64, _: u64, _: Option<u64>) -> Result<()> {
            Ok(())
        }
        fn subscribe_drain(&self, _: OutboundIdentity) -> Result<watch::Receiver<u64>> {
            let receiver = self.generation.subscribe();
            let _ = self.subscribed.send(());
            Ok(receiver)
        }
        fn wake_selected(&self, _: OutboundIdentity, selected: SelectedIdentity) {
            let _ = self.woken.send(selected);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn frontier_wait_observes_ack_and_selection_close_without_lost_wake() -> Result<()> {
        let fixture = crate::character_service::tests::fixture()?;
        let storage = fixture.storage.clone();
        let profile = storage.character_state_snapshot(fixture.account, fixture.character)?;
        let work = crate::blocking_work::BlockingWork::new(2)?;
        let hub = OutboundHub::new(42, 2, Arc::from([]), Limits::default())?;
        let identity = OutboundIdentity {
            session_id: 1,
            client_id: 10_000_000_042,
            account_id: fixture.account,
        };
        let selected = SelectedIdentity {
            character_id: fixture.character,
            context_revision: profile.context_revision,
        };
        let session = hub.register(identity)?;
        let marker = ChatSelectionMarker::test_new();
        session.bind_chat(
            selected.character_id,
            selected.context_revision,
            Arc::downgrade(&marker),
        )?;
        let (generation, _) = watch::channel(0u64);
        let (subscribed, mut subscriptions) = mpsc::unbounded_channel();
        let (woken, mut wakes) = mpsc::unbounded_channel();
        let updates = Arc::new(WakeProbe {
            generation,
            subscribed,
            woken,
        });
        let conn = rusqlite::Connection::open(&fixture.path)?;
        crucysian_storage::character_publication::register_unfenced(&conn)?;
        let insert = |event: i64| -> Result<()> {
            conn.execute("INSERT INTO dogma_transition_outbox(event_id,character_id,sim_time,data_revision,through_skill_event_id,delivered) VALUES(?1,?2,1,?3,0,0)", rusqlite::params![event, fixture.character as i64, profile.data_revision as i64])?;
            Ok(())
        };
        let ack = |event: u64| {
            storage.acknowledge_dogma_transition(
                fixture.account,
                fixture.character,
                selected.context_revision,
                event,
                profile.data_revision,
            )
        };
        let start = || {
            let (db, work, hub, updates) = (
                storage.clone(),
                work.clone(),
                Arc::clone(&hub),
                Arc::clone(&updates),
            );
            tokio::spawn(async move {
                drain_dogma_frontier(
                    &db,
                    &work,
                    updates.as_ref(),
                    &hub,
                    identity,
                    selected,
                    tokio::time::Instant::now() + Duration::from_secs(2),
                )
                .await
            })
        };

        insert(101)?;
        ack(101)?;
        let completed_before_subscribe = start();
        subscriptions.recv().await.context("first subscription")?;
        assert!(completed_before_subscribe.await??);

        insert(102)?;
        let waiting = start();
        subscriptions.recv().await.context("second subscription")?;
        // The real failure: a frontier nobody was asked to publish waited forever.
        assert_eq!(wakes.recv().await, Some(selected));
        ack(102)?;
        updates
            .generation
            .send_modify(|generation| *generation += 1);
        assert!(waiting.await??);

        insert(103)?;
        let stale = start();
        subscriptions.recv().await.context("third subscription")?;
        hub.close_selected_at(identity, selected);
        assert!(!stale.await??);
        Ok(())
    }
}

pub struct SkillService {
    storage: Storage,
    work: BlockingWork,
    rules: Arc<SkillRules>,
    clock: Arc<SimulationClock>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    updates: Arc<dyn SkillUpdateWake>,
    hub: Option<Arc<crate::outbound::OutboundHub>>,
    all_resolved: Arc<StarterSkillManifest>,
    gm_manifest: Option<Arc<StarterSkillManifest>>,
    /// Implant types' attribute bonuses, for `GetCharacterAttributeModifiers`.
    implant_types: Option<Arc<crate::dogma_static::DogmaStaticCatalog>>,
}
impl SkillService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        rules: Arc<SkillRules>,
        clock: Arc<SimulationClock>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        updates: Arc<dyn SkillUpdateWake>,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "skill marshal table mismatch"
        );
        let grants = rules
            .type_ids()
            .map(|type_id| SkillGrant { type_id, level: 5 })
            .collect();
        let all_resolved = Arc::new(StarterSkillManifest::new(
            1,
            Arc::clone(&rules),
            grants,
            TrainingAttributes::new([19.0, 20.0, 20.0, 20.0, 20.0])?,
        )?);
        Ok(Self {
            storage,
            work,
            rules,
            clock,
            strings,
            limits,
            updates,
            hub: None,
            all_resolved,
            gm_manifest: None,
            implant_types: None,
        })
    }
    pub fn with_implant_types(
        mut self,
        catalog: Arc<crate::dogma_static::DogmaStaticCatalog>,
    ) -> Result<Self> {
        ensure!(self.implant_types.is_none(), "implant catalog already installed");
        self.implant_types = Some(catalog);
        Ok(self)
    }
    /// `(itemID, typeID, operation, value)` for each installed implant that raises
    /// this attribute: the type's own bonus (charismaBonus 175 ... willpowerBonus
    /// 179, for charisma 164 ... willpower 168), added (dogma operation 2, ModAdd).
    async fn attribute_modifiers(&self, binding: &SkillBinding, attribute: u32) -> Result<Arc<Graph>> {
        const MOD_ADD: i64 = 2;
        let catalog = Arc::clone(self.implant_types.as_ref().context("implant catalog not installed")?);
        let profile = binding.context.profile_arc();
        let storage = self.storage.clone();
        let implants = self
            .work
            .submit(move || storage.installed_implants(profile.account_id, profile.character_id))?
            .await??;
        let bonus = attribute + 11;
        let mut graph = Graph { root: 0, nodes: vec![Value::List(Vec::new())] };
        let mut rows = Vec::new();
        for (item, type_id) in implants {
            let Some(value) = catalog
                .type_attributes(type_id)?
                .iter()
                .find(|a| a.attribute_id == bonus)
                .map(|a| a.value)
                .filter(|v| *v != 0.0)
            else {
                continue;
            };
            let first = graph.nodes.len();
            graph.nodes.extend([
                Value::Int(i64::try_from(item)?),
                Value::Int(i64::from(type_id)),
                Value::Int(MOD_ADD),
                Value::Float(value),
            ]);
            rows.push(graph.nodes.len());
            graph.nodes.push(Value::Tuple((first..first + 4).collect()));
        }
        graph.nodes[0] = Value::List(rows);
        Ok(Arc::new(graph))
    }
    pub fn with_outbound_hub(mut self, hub: Arc<crate::outbound::OutboundHub>) -> Result<Self> {
        ensure!(self.hub.is_none(), "skill outbound hub already installed");
        self.hub = Some(hub);
        Ok(self)
    }
    /// Install every verified unpublished category-16 skill once at preparation.
    /// A missing/unresolved GM definition fails preparation instead of silently
    /// skipping a requested grant or assigning a fabricated training rank.
    pub fn with_gm_catalog(mut self, catalog: &SkillCatalog) -> Result<Self> {
        ensure!(
            self.gm_manifest.is_none()
                && catalog.matches_storage(&self.storage)?
                && catalog.generation() == self.rules.generation()
                && catalog.manifest_sha256() == self.rules.manifest_hex(),
            "GM skill catalog publication mismatch"
        );
        let grants = catalog
            .unpublished_skill_type_ids()
            .iter()
            .map(|&type_id| SkillGrant { type_id, level: 5 })
            .collect::<Vec<_>>();
        ensure!(
            !grants.is_empty(),
            "verified unpublished skill set is empty"
        );
        self.gm_manifest = Some(Arc::new(self.manifest_with_prerequisites(grants)?));
        Ok(self)
    }
    fn manifest_with_prerequisites(&self, grants: Vec<SkillGrant>) -> Result<StarterSkillManifest> {
        let mut levels = grants
            .into_iter()
            .map(|g| (g.type_id, g.level))
            .collect::<BTreeMap<_, _>>();
        let mut pending = levels.keys().copied().collect::<Vec<_>>();
        while let Some(ty) = pending.pop() {
            self.rules.grant_points(ty, levels[&ty])?;
            for p in self.rules.prerequisites(ty)? {
                if levels.get(&p.type_id).copied().unwrap_or(0) < p.level {
                    levels.insert(p.type_id, p.level);
                    pending.push(p.type_id);
                }
            }
        }
        Ok(StarterSkillManifest::new(
            1,
            Arc::clone(&self.rules),
            levels
                .into_iter()
                .map(|(type_id, level)| SkillGrant { type_id, level })
                .collect(),
            TrainingAttributes::new([19.0, 20.0, 20.0, 20.0, 20.0])?,
        )?)
    }
    fn binding(&self, session: &LoginSession, g: &Graph, node: NodeId) -> Result<SkillBinding> {
        let binding = SkillBinding::from_session(session)?;
        binding.validate(session, &self.storage)?;
        let args = params::tuple(g, node)?;
        let profile = binding.context.profile();
        ensure!(
            args.len() == 2
                && (params::integer(g, args[0])?, params::integer(g, args[1])?)
                    == crate::bindings::location_bind_params(profile)?,
            "invalid skill bind location"
        );
        ensure!(
            profile.catalog_generation == self.rules.generation()
                && profile.catalog_manifest_sha256 == *self.rules.manifest_sha256(),
            "skill source publication mismatch"
        );
        Ok(binding)
    }
    async fn validate_fresh_context(
        &self,
        session: &LoginSession,
        binding: &SkillBinding,
    ) -> Result<()> {
        binding.validate(session, &self.storage)?;
        let (storage, rules, clock) = (
            self.storage.clone(),
            Arc::clone(&self.rules),
            Arc::clone(&self.clock),
        );
        let profile = binding.context.profile_arc();
        self.work
            .submit(move || -> Result<()> {
                storage.current_skill_revision(
                    SkillRequest {
                        account_id: profile.account_id,
                        character_id: profile.character_id,
                        now_filetime: filetime_now()?,
                        at_sim_time: clock.now()?,
                        expected_context_revision: Some(profile.context_revision),
                    },
                    rules,
                )?;
                Ok(())
            })?
            .await??;
        binding.validate(session, &self.storage)
    }
    async fn execute(
        &self,
        session: &LoginSession,
        binding: &SkillBinding,
        action: Action,
    ) -> Result<Arc<Graph>> {
        binding.validate(session, &self.storage)?;
        if let Action::AttributeModifiers(attribute) = action {
            return self.attribute_modifiers(binding, attribute).await;
        }
        let identity = session.outbound_identity();
        let profile = binding.context.profile_arc();
        let selected = crate::outbound::SelectedIdentity {
            character_id: profile.character_id,
            context_revision: profile.context_revision,
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let (storage, rules, clock) = (
            self.storage.clone(),
            Arc::clone(&self.rules),
            Arc::clone(&self.clock),
        );
        let request = SkillRequest {
                account_id: identity.account_id,
                character_id: profile.character_id,
                now_filetime: filetime_now()?,
                at_sim_time: clock.now()?,
                expected_context_revision: Some(profile.context_revision),
            };
        // Read actions obtain their authoritative snapshot in their own arm.
        // Only edits need a prior revision. Avoid reading all skills and
        // scheduling another worker merely to discard that first snapshot.
        let (revision, before) = if matches!(action, Action::Queue | Action::End | Action::RemapInfo | Action::History) {
            (0, None)
        } else {
            let needs_facts = matches!(action, Action::StartItem { .. });
            let initial = self.work.submit(move || {
                if needs_facts {
                    let snapshot = storage.current_skills_snapshot(request, rules)?;
                    Ok((snapshot.revision, Some(Arc::new(snapshot))))
                } else {
                    storage.current_skill_revision(request, rules).map(|revision| (revision, None))
                }
            })?;
            match tokio::time::timeout_at(deadline, initial).await {
            Ok(result) => result??,
            Err(_) => {
                return Err(crucysian_storage::Error::SkillRejected(
                    SkillRejection::EventBackpressure,
                )
                .into());
            }
            }
        };
        let limits = self.limits;
        let mut attempts = 0;
        let graph = loop {
            attempts += 1;
            binding.validate(session, &self.storage)?;
            if attempts > 16 || tokio::time::Instant::now() >= deadline {
                return Err(crucysian_storage::Error::SkillRejected(
                    SkillRejection::EventBackpressure,
                )
                .into());
            }
            let (storage, rules, updates) = (
                self.storage.clone(),
                Arc::clone(&self.rules),
                Arc::clone(&self.updates),
            );
            let profile = Arc::clone(&profile);
            let before = before.clone();
            let action = action.clone();
            let job = self.work.submit(move || -> Result<_> {
                // Zero is unused by the read-only arms. Edits validate their
                // captured revision atomically; only item-start needs facts.
                let (snapshot, graph) = match action {
                    // Answered before any skill transaction (`execute`).
                    Action::AttributeModifiers(_) => {
                        bail!("attribute modifiers are read without a skill transaction")
                    }
                    Action::Queue => {
                        let s = storage.skills_snapshot(request, Arc::clone(&rules))?;
                        let g = wire::queue(&s)?;
                        (s, g)
                    }
                    Action::End => {
                        let s = storage.skills_snapshot(request, Arc::clone(&rules))?;
                        let g = wire::end(&s)?;
                        (s, g)
                    }
                    Action::RemapInfo => {
                        let s = storage.skills_snapshot(request, Arc::clone(&rules))?;
                        let g = wire::remap(&s)?;
                        (s, g)
                    }
                    Action::History => {
                        let rows = storage.skill_history(request, Arc::clone(&rules))?;
                        let s = storage.current_skills_snapshot(request, Arc::clone(&rules))?;
                        (s, wire::history(&rows, limits)?)
                    }
                    Action::Save(queue) => (
                        storage.replace_skill_queue(
                            QueueUpdate {
                                request,
                                expected_revision: revision,
                                queue,
                            },
                            Arc::clone(&rules),
                        )?,
                        wire::none(),
                    ),
                    Action::Append(entry) => (
                        storage.append_skill_queue(request, revision, entry, Arc::clone(&rules))?,
                        wire::none(),
                    ),
                    Action::StartType(type_id) => (
                        storage.start_skill_training(
                            request,
                            revision,
                            type_id,
                            Arc::clone(&rules),
                        )?,
                        wire::none(),
                    ),
                    Action::StartItem { item, location } => {
                        ensure!(
                            location == request.character_id,
                            "skill item location mismatch"
                        );
                        let type_id = before.as_ref().context("skill edit baseline missing")?
                            .skills
                            .iter()
                            .find(|s| s.item_id == item)
                            .context("skill item is not owned/injected")?
                            .type_id;
                        (
                            storage.start_skill_training(
                                request,
                                revision,
                                type_id,
                                Arc::clone(&rules),
                            )?,
                            wire::none(),
                        )
                    }
                    Action::Stop => (
                        storage.pause_skill_training(request, revision, Arc::clone(&rules))?,
                        wire::none(),
                    ),
                    Action::ApplyFree { type_id, points } => {
                        let snapshot = storage.apply_free_skill_points(
                            request,
                            revision,
                            type_id,
                            points,
                            Arc::clone(&rules),
                        )?;
                        let graph = Graph {
                            root: 0,
                            nodes: vec![Value::Int(i64::try_from(snapshot.free_skill_points)?)],
                        };
                        (snapshot, graph)
                    }
                    Action::InjectBooks { items, location } => (
                        storage.inject_skill_books(
                            request,
                            revision,
                            location,
                            items,
                            Arc::clone(&rules),
                        )?,
                        wire::none(),
                    ),
                    // Each worn-item change is rehearsed here first, so the world it
                    // gives is built on this thread rather than inside the writer.
                    Action::AddImplant(item) => {
                        let _ = storage.rehearse_dogma_change(request, Arc::clone(&rules), RehearsedChange::Install(item));
                        (
                            storage.install_implant(request, revision, item, Arc::clone(&rules))?,
                            wire::none(),
                        )
                    }
                    Action::RemoveImplant(item) => {
                        let _ = storage.rehearse_dogma_change(request, Arc::clone(&rules), RehearsedChange::Remove(item));
                        (
                            storage.remove_implant(request, revision, item, Arc::clone(&rules))?,
                            wire::none(),
                        )
                    }
                    Action::UseBooster { item, location } => {
                        let draws = BoosterDraws::draw()?;
                        let _ = storage.rehearse_dogma_change(request, Arc::clone(&rules), RehearsedChange::Consume(item, draws));
                        (
                            storage.consume_booster(
                                request,
                                revision,
                                item,
                                location,
                                Arc::clone(&rules),
                                draws,
                            )?,
                            wire::none(),
                        )
                    }
                    Action::Remap(attributes) => {
                        let _ = storage.rehearse_dogma_change(request, Arc::clone(&rules), RehearsedChange::Remap(attributes));
                        (
                            storage.respec_character(
                                request,
                                revision,
                                attributes,
                                Arc::clone(&rules),
                            )?,
                            wire::none(),
                        )
                    }
                };
                updates.wake(identity, profile.context_revision, &snapshot)?;
                encode_legacy(&graph, limits)?;
                Ok(Arc::new(graph))
            })?;
            // Once admitted, finish observing the result: the job may commit
            // even if its caller's wait deadline expires.
            let attempted = job.await?;
            match attempted {
                Ok(graph) => break graph,
                Err(error)
                    if matches!(
                        error.downcast_ref::<crucysian_storage::Error>(),
                        Some(crucysian_storage::Error::PendingDogmaTransition)
                    ) =>
                {
                    if !self.wait_for_frontier(identity, selected, deadline).await? {
                        return Err(crucysian_storage::Error::SkillRejected(
                            SkillRejection::EventBackpressure,
                        )
                        .into());
                    }
                }
                Err(error) => return Err(error),
            }
        };
        binding.validate(session, &self.storage)?;
        Ok(graph)
    }
    pub(crate) async fn wait_for_frontier(
        &self,
        identity: OutboundIdentity,
        selected: crate::outbound::SelectedIdentity,
        deadline: tokio::time::Instant,
    ) -> Result<bool> {
        let hub = self
            .hub
            .as_ref()
            .context("skill outbound hub unavailable")?;
        drain_dogma_frontier(
            &self.storage,
            &self.work,
            self.updates.as_ref(),
            hub,
            identity,
            selected,
            deadline,
        )
        .await
    }
    pub async fn grant_manifest(
        &self,
        session: &LoginSession,
        operation: String,
        manifest: Arc<StarterSkillManifest>,
    ) -> Result<SkillSnapshot> {
        ensure!(
            session.roles().contains_all(ROLE_ADMIN),
            "skill grant requires administrator"
        );
        let binding = SkillBinding::from_session(session)?;
        binding.validate(session, &self.storage)?;
        ensure!(
            manifest.rules().identity() == self.rules.identity(),
            "grant source rules mismatch"
        );
        let identity = session.outbound_identity();
        let profile = binding.context.profile_arc();
        let selected = crate::outbound::SelectedIdentity {
            character_id: profile.character_id,
            context_revision: profile.context_revision,
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let (storage, rules, clock) = (
            self.storage.clone(),
            Arc::clone(&self.rules),
            Arc::clone(&self.clock),
        );
        let context = Arc::clone(&profile);
        let initial = self.work.submit(move || -> Result<_> {
            let request = SkillRequest {
                account_id: identity.account_id,
                character_id: context.character_id,
                now_filetime: filetime_now()?,
                at_sim_time: clock.now()?,
                expected_context_revision: Some(context.context_revision),
            };
            let revision = storage.current_skill_revision(request, rules)?;
            Ok((request, revision))
        })?;
        let (request, revision) = match tokio::time::timeout_at(deadline, initial).await {
            Ok(result) => result??,
            Err(_) => {
                return Err(crucysian_storage::Error::SkillRejected(
                    SkillRejection::EventBackpressure,
                )
                .into());
            }
        };
        let mut attempts = 0;
        let result = loop {
            attempts += 1;
            binding.validate(session, &self.storage)?;
            if attempts > 16 || tokio::time::Instant::now() >= deadline {
                return Err(crucysian_storage::Error::SkillRejected(
                    SkillRejection::EventBackpressure,
                )
                .into());
            }
            let storage = self.storage.clone();
            let updates = Arc::clone(&self.updates);
            let operation = operation.clone();
            let manifest = Arc::clone(&manifest);
            let context_revision = profile.context_revision;
            let job = self.work.submit(move || -> Result<_> {
                let result = storage.grant_skills(GrantSkills {
                    request,
                    expected_revision: revision,
                    operation,
                    manifest,
                })?;
                updates.wake(identity, context_revision, &result)?;
                Ok(result)
            })?;
            // Once admitted, finish observing the result: the job may commit
            // even if its caller's wait deadline expires.
            let attempted = job.await?;
            match attempted {
                Ok(result) => break result,
                Err(error)
                    if matches!(
                        error.downcast_ref::<crucysian_storage::Error>(),
                        Some(crucysian_storage::Error::PendingDogmaTransition)
                    ) =>
                {
                    if !self.wait_for_frontier(identity, selected, deadline).await? {
                        return Err(crucysian_storage::Error::SkillRejected(
                            SkillRejection::EventBackpressure,
                        )
                        .into());
                    }
                }
                Err(error) => return Err(error),
            }
        };
        binding.validate(session, &self.storage)?;
        Ok(result)
    }
    pub async fn grant_all_resolved(
        &self,
        session: &LoginSession,
        operation: String,
    ) -> Result<SkillSnapshot> {
        self.grant_manifest(session, operation, Arc::clone(&self.all_resolved))
            .await
    }
    pub async fn grant_gm_skills(
        &self,
        session: &LoginSession,
        operation: String,
    ) -> Result<SkillSnapshot> {
        let manifest = self
            .gm_manifest
            .as_ref()
            .context("GM skill source catalog not installed")?;
        self.grant_manifest(session, operation, Arc::clone(manifest))
            .await
    }
    /// A single administrator grant includes the real prerequisite closure.
    pub async fn grant_one(
        &self,
        session: &LoginSession,
        operation: String,
        type_id: u32,
        level: u8,
    ) -> Result<SkillSnapshot> {
        let manifest =
            Arc::new(self.manifest_with_prerequisites(vec![SkillGrant { type_id, level }])?);
        self.grant_manifest(session, operation, manifest).await
    }
    pub fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SkillBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let g = request.graph();
            params::empty_keywords(g, request.kwargs())?;
            let action = match params::parse(
                g,
                crate::bulk_service::ascii(g, request.method(), &self.strings)?,
                request.args(),
            ) {
                Ok(action) => action,
                Err(error) => return gameplay_error(error),
            };
            match self.execute(session, binding, action).await {
                Ok(graph) => Ok(ServiceReply::graph(graph)),
                Err(error) => gameplay_error(error),
            }
        })
    }
}
/// The client's own messages for a refused booster. The client has none for missing
/// skills or for a type with no duration; those two say so in fixed server text
/// (our reading, not recovered TQ wording).
fn booster_refusal(refusal: crucysian_storage::skills::BoosterRefusal) -> Result<UserError> {
    use crucysian_storage::skills::BoosterRefusal;
    Ok(match refusal {
        BoosterRefusal::SkillTraining => UserError::new(Code::Named("FailedBoosterConsume"), Args::None)?,
        BoosterRefusal::PastMaxAge => UserError::new(Code::Named("BoosterPastMaxCharAge"), Args::None)?,
        BoosterRefusal::SlotOccupied { booster, active } => UserError::new(
            Code::Named("OnlyOneBoosterActive"),
            Args::TypeNames {
                names: ["typeName", "typeName2"],
                type_ids: [booster, active],
            },
        )?,
        BoosterRefusal::MissingSkills => UserError::new(
            Code::CustomInfo,
            Args::Info("You do not have the skills this booster requires."),
        )?,
        BoosterRefusal::UnknownDuration => UserError::new(
            Code::CustomInfo,
            Args::Info("This booster's duration is not known to this server, so it cannot be consumed yet."),
        )?,
    })
}
impl BoundService for SkillService {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        match binding {
            SessionBinding::Skill(binding) => self.call_bound(session, binding, request),
            _ => Box::pin(async { bail!("wrong bound skill capability") }),
        }
    }
}
impl ServiceHandler for SkillService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("skill binding requires reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let g = request.graph();
            params::empty_keywords(g, request.kwargs())?;
            let args = params::tuple(g, request.args())?;
            let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
            ensure!(args.len() == 2, "invalid skill binding arity");
            let binding = self.binding(session, g, args[0])?;
            match method {
                b"MachoResolveObject" => {
                    ensure!(
                        matches!(params::integer(g, args[1])?, 0 | 1),
                        "invalid skill resolve query"
                    );
                    // This authority read also checks the captured location in SQL.
                    self.validate_fresh_context(session, &binding).await?;
                    Ok(ServiceReply::graph(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
                    })))
                }
                b"MachoBindObject" => {
                    let nested = match g.nodes.get(args[1]) {
                        Some(Value::None) => None,
                        Some(_) => {
                            let call = request.nested_call(args[1], &self.strings)?;
                            params::empty_keywords(call.graph(), call.kwargs())?;
                            Some(
                                match params::parse(
                                    call.graph(),
                                    crate::bulk_service::ascii(
                                        call.graph(),
                                        call.method(),
                                        &self.strings,
                                    )?,
                                    call.args(),
                                ) {
                                    Ok(action) => action,
                                    Err(error) => return gameplay_error(error),
                                },
                            )
                        }
                        None => bail!("missing nested skill call"),
                    };
                    let mut graph = match nested {
                        Some(action) => match self.execute(session, &binding, action).await {
                            Ok(graph) => (*graph).clone(),
                            Err(error) => return gameplay_error(error),
                        },
                        None => {
                            self.validate_fresh_context(session, &binding).await?;
                            wire::none()
                        }
                    };
                    binding.validate(session, &self.storage)?;
                    let pending = session.bound_objects().reserve_cached(
                        binding.cache_key(),
                        Arc::new(SessionBinding::Skill(binding)),
                        session.next_bound_reference_id(filetime_now()?)?,
                    )?;
                    let batch = PendingBoundBatch::new(vec![pending])?;
                    let (id, reference) = batch
                        .references()
                        .next()
                        .context("missing skill reference")?;
                    let nested_result = graph.root;
                    let object = wire::push(&mut graph, Value::Bytes(id.to_string().into_bytes()));
                    let reference = wire::push(&mut graph, Value::Int(i64::try_from(reference)?));
                    let overlay = build_reference(
                        &graph,
                        object,
                        None,
                        reference,
                        &self.strings,
                        self.limits,
                        8,
                    )?;
                    graph.nodes.extend(overlay.nodes);
                    graph.root =
                        wire::push(&mut graph, Value::Tuple(vec![overlay.root, nested_result]));
                    encode_legacy(&graph, self.limits)?;
                    ServiceReply::bound(Arc::new(graph), batch)
                }
                _ => bail!("unsupported skill service method"),
            }
        })
    }
}
fn gameplay_error(error: anyhow::Error) -> Result<ServiceReply> {
    match error.downcast_ref::<crucysian_storage::Error>() {
        // A rule refused it in the client's own words.
        Some(crucysian_storage::Error::Refused(key)) => {
            return Ok(ServiceReply::user_error(UserError::new(Code::Named(key), Args::None)?));
        }
        Some(crucysian_storage::Error::BoosterRefused(refusal)) => {
            return Ok(ServiceReply::user_error(booster_refusal(*refusal)?));
        }
        // The client's own words for an implant it lacks the skills for, with the
        // arguments its CheckSkillRequirementsForType gives them (00612.py:287-290).
        Some(crucysian_storage::Error::MissingSkills { item, skills, count }) => {
            return Ok(ServiceReply::user_error(UserError::new(
                Code::Named("ImplantHasSkillPrerequisites"),
                Args::SkillPrerequisites {
                    item: *item,
                    skills: *skills,
                    count: *count,
                },
            )?));
        }
        _ => {}
    }
    let Some(crucysian_storage::Error::SkillRejected(reason)) =
        error.downcast_ref::<crucysian_storage::Error>()
    else {
        return Err(error);
    };
    let (code, args) = match *reason {
        SkillRejection::StaleSnapshot | SkillRejection::EventBackpressure => {
            return Ok(ServiceReply::public_error(PublicError::Busy));
        }
        SkillRejection::SubscriptionExpired | SkillRejection::TrialRestricted => {
            return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
        }
        SkillRejection::QueueTooLong => (Code::QueueTooLong, Args::None),
        SkillRejection::QueueTooManySkills { max } => {
            (Code::QueueTooManySkills, Args::QueueLimit { maximum: max })
        }
        SkillRejection::QueueSkillAlreadyPresent => (Code::QueueSkillAlreadyPresent, Args::None),
        SkillRejection::QueueSkillNotUploaded => (Code::QueueSkillNotUploaded, Args::None),
        SkillRejection::QueuePreviouslyTrained => (Code::QueuePreviouslyTrained, Args::None),
        SkillRejection::QueuePastMaximum { type_id } => {
            (Code::QueuePastMaximum, Args::TypeName { type_id })
        }
        SkillRejection::QueueLevelsOutOfOrder => (Code::QueueLevelsOutOfOrder, Args::None),
        SkillRejection::QueuePrerequisites { skill, level } => (
            Code::QueuePrerequisites,
            Args::Prerequisite {
                skill_type: skill,
                level,
            },
        ),
        SkillRejection::AccountAlreadyTraining => (Code::AccountAlreadyTraining, Args::None),
        SkillRejection::RespecTooSoon { next_time } => (
            Code::RespecTooSoon,
            Args::RespecTime {
                filetime: next_time,
            },
        ),
        SkillRejection::RespecAttributesTooLow => (Code::RespecAttributesTooLow, Args::None),
        SkillRejection::RespecAttributesTooHigh => (Code::RespecAttributesTooHigh, Args::None),
        SkillRejection::RespecAttributesMisallocated => {
            (Code::RespecAttributesMisallocated, Args::None)
        }
    };
    Ok(ServiceReply::user_error(UserError::new(code, args)?))
}

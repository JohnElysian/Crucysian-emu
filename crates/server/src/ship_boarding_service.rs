//! Docked, owned assembled-ship activation through the single selected lease.
use crate::{
    bindings::{BoundService, SelectedContext, SessionBinding, ShipBinding},
    blocking_work::BlockingWork,
    bound_objects::PendingBoundBatch,
    character_control::PendingCharacterSwitch,
    dogma_service::{DogmaService, PreparedDockedDogma, project_ship_prime, project_ship_state},
    inventory_service::same_inventory_context,
    login::LoginSession,
    outbound::{OutboundHub, OutboundIdentity, SelectedIdentity, SelectedTransition},
    service_registry::{HandlerFuture, ReplyCommit, ReplyFuture, ServiceHandler, ServiceReply},
    skills_service::SkillUpdateWake,
    type_requirements::TypeRequirements,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    clock::filetime_now, simulation_clock::SimulationClock, skills::SkillRules,
};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy,
    exceptions::PublicError,
    object_refs::build_reference,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{
    Storage,
    character_publication::CharacterPublicationGuard,
    docked_ship_transitions::{
        BoardingCommit, BoardingPreview, BoardingPublication, DockedShipRequest, require_ship_skills,
    },
    skills::SkillSnapshot,
};
use rsa::rand_core::{OsRng, RngCore};
use std::{sync::Arc, time::Duration};

pub const SHIP_METHODS: &[&str] = &["MachoResolveObject", "MachoBindObject"];
pub struct ShipBoardingService {
    storage: Storage,
    work: BlockingWork,
    dogma: Arc<DogmaService>,
    requirements: Arc<TypeRequirements>,
    rules: Arc<SkillRules>,
    clock: Arc<SimulationClock>,
    hub: Arc<OutboundHub>,
    updates: Arc<dyn SkillUpdateWake>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    packaging: Option<Arc<crate::item_packaging_service::ItemPackaging>>,
    /// Space, where `Undock` takes the pilot; None runs the server docked only.
    space: Option<Arc<crate::space::SpaceService>>,
    /// The one move path a jettison goes through.
    moves: Option<Arc<crate::item_move_service::ItemMoves>>,
}
/// Target `const.groupStation` and `const.groupSolarSystem`: the ship moniker is
/// `(stationID, groupStation)` docked and `(solarsystemID, groupSolarSystem)` in
/// space (`GetShipAccess`, 00767:40-46).
const GROUP_STATION: i64 = 15;
const GROUP_SOLAR_SYSTEM: i64 = 5;
impl ShipBoardingService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        dogma: Arc<DogmaService>,
        requirements: Arc<TypeRequirements>,
        rules: Arc<SkillRules>,
        clock: Arc<SimulationClock>,
        hub: Arc<OutboundHub>,
        updates: Arc<dyn SkillUpdateWake>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            crucysian_domain::compatibility::matches_target_marshal_table(&strings),
            "ship marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            dogma,
            requirements,
            rules,
            clock,
            hub,
            updates,
            strings,
            limits,
            packaging: None,
            space: None,
            moves: None,
        })
    }
    pub fn with_space(mut self, space: Arc<crate::space::SpaceService>) -> Self {
        self.space = Some(space);
        self
    }
    pub fn with_moves(mut self, moves: Arc<crate::item_move_service::ItemMoves>) -> Self {
        self.moves = Some(moves);
        self
    }
    /// `Jettison(itemIDs)`: one positional list of item IDs, no keywords; the
    /// reply is None and the client does not read it (00803:5220-5230).
    async fn jettison(&self, session: &LoginSession, binding: &ShipBinding, g: &Graph, args: usize) -> Result<ServiceReply> {
        let Some(moves) = &self.moves else {
            return Ok(ServiceReply::public_error(PublicError::Unavailable));
        };
        let a = tuple(g, args)?;
        let Some(items) = (a.len() == 1).then(|| crate::inventory_service::id_list(g, a[0])).flatten() else {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        };
        Ok(match moves.jettison(session, &binding.context.profile_arc(), items).await? {
            Ok(()) => ServiceReply::graph(Arc::new(Graph { root: 0, nodes: vec![Value::None] })),
            Err(reply) => reply,
        })
    }
    /// `Undock(shipID, ignoreContraband, onlineModules=...)` (00090:677-679).
    /// Module onlining is not modelled: it does not change the move.
    async fn undock(&self, session: &LoginSession, g: &Graph, args: usize) -> Result<ServiceReply> {
        let Some(space) = &self.space else {
            eprintln!("ship.Undock refused: space is not configured");
            return Ok(ServiceReply::public_error(PublicError::Unavailable));
        };
        let a = tuple(g, args)?;
        ensure!(matches!(a.len(), 1 | 2), "invalid undock arguments");
        let ignore_contraband = a.get(1).is_some_and(|node| matches!(g.nodes.get(*node), Some(Value::Bool(true) | Value::Int(1))));
        space.undock(session, u64::try_from(integer(g, a[0])?)?, ignore_contraband).await
    }
    pub fn with_packaging(
        mut self,
        packaging: Arc<crate::item_packaging_service::ItemPackaging>,
    ) -> Self {
        self.packaging = Some(packaging);
        self
    }
    /// Stock `AssembleShip(itemIDs)` (target 00803:5392). The `subSystems` form is
    /// modular ship assembly, which belongs with fitting and is not implemented.
    async fn assemble(
        &self,
        session: &LoginSession,
        binding: &ShipBinding,
        g: &Graph,
        args: usize,
        kwargs: Option<usize>,
    ) -> Result<Option<ServiceReply>> {
        let Some(packaging) = &self.packaging else {
            return Ok(Some(ServiceReply::public_error(PublicError::Unavailable)));
        };
        if kwargs.is_some_and(|n| !matches!(g.nodes.get(n), Some(Value::Dict(v)) if v.is_empty())) {
            return Ok(Some(ServiceReply::public_error(PublicError::Unavailable)));
        }
        binding.validate(session, &self.storage)?;
        let args = tuple(g, args)?;
        ensure!(args.len() == 1, "invalid ship assembly arguments");
        let items = match g.nodes.get(args[0]) {
            Some(Value::List(items)) => items
                .iter()
                .map(|item| Ok(u64::try_from(integer(g, *item)?)?))
                .collect::<Result<Vec<_>>>()?,
            _ => vec![u64::try_from(integer(g, args[0])?)?],
        };
        packaging
            .assemble(session, binding.context.profile_arc(), items)
            .await
    }
    /// Target Leave Ship returns the capsule, and the client then boards it with
    /// `ActivateShip` (00090:298-300). Nothing about the pilot changes here.
    async fn capsule(
        &self,
        session: &LoginSession,
        binding: &ShipBinding,
        g: &Graph,
        args: usize,
    ) -> Result<std::result::Result<crucysian_storage::docked_capsule::DockedCapsule, ServiceReply>> {
        binding.validate(session, &self.storage)?;
        let args = tuple(g, args)?;
        ensure!(args.len() == 1, "invalid leave ship arguments");
        let ship = u64::try_from(integer(g, args[0])?)?;
        let profile = binding.context.profile_arc();
        if ship != profile.ship_item_id {
            return Ok(Err(ServiceReply::public_error(PublicError::BadRequest)));
        }
        let storage = self.storage.clone();
        let outcome = self
            .work
            .submit(move || {
                storage.docked_capsule(
                    profile.account_id,
                    profile.character_id,
                    profile.context_revision,
                    profile.docked_station()?,
                )
            })?
            .await?;
        match outcome {
            Ok(capsule) => Ok(Ok(capsule)),
            Err(crucysian_storage::Error::Conflict(reason)) => {
                Ok(Err(refused(&format!("capsule: {reason}"))))
            }
            Err(error) => Err(error.into()),
        }
    }
    /// An inventory change of the pilot's capsule, encoded to travel just before the
    /// reply: the client's hangar list must hold the capsule once the pilot sits
    /// in it, and drop it once they board another ship (see storage docked_capsule).
    fn capsule_frame(
        &self,
        session: &LoginSession,
        capsule: &crucysian_storage::inventory::InventoryItem,
        change: &[(i64, Option<i64>)],
    ) -> Result<Vec<u8>> {
        let deps = self.dogma.boarding_dependencies();
        let event = crate::item_packaging_service::item_event(
            std::slice::from_ref(capsule),
            change,
            &deps.descriptor,
            &deps.catalogs.types,
            self.limits,
        )?;
        crate::broadcast::PreparedBroadcast::new(
            event.name,
            Arc::clone(&event.arguments),
            session.proxy_node_id(),
            Arc::clone(&self.strings),
            self.limits,
        )?
        .encode(session.client_id(), session.account().id, self.limits)
    }
    /// What Leave Ship tells the client's inventory before its reply: the capsule
    /// now in the hangar, if this call put it there.
    fn brought_out(
        &self,
        session: &LoginSession,
        capsule: &crucysian_storage::docked_capsule::DockedCapsule,
    ) -> Result<Vec<Vec<u8>>> {
        use crate::item_packaging_service::{IX_FLAG, IX_LOCATION};
        use crucysian_storage::docked_capsule::CapsulePlacement;
        let change = match capsule.placement {
            CapsulePlacement::Unchanged => return Ok(Vec::new()),
            CapsulePlacement::Created => vec![(IX_LOCATION, None), (IX_FLAG, None)],
            CapsulePlacement::Moved { location, flag } => vec![
                (IX_LOCATION, Some(i64::try_from(location)?)),
                (IX_FLAG, Some(i64::from(flag))),
            ],
            CapsulePlacement::Shown { flag } => vec![(IX_FLAG, Some(i64::from(flag)))],
        };
        Ok(vec![self.capsule_frame(session, &capsule.item, &change)?])
    }
    /// The bound-object reply carrying `None`, ready before a mutation commits.
    fn bind_none(
        &self,
        session: &LoginSession,
        binding: ShipBinding,
    ) -> Result<(Graph, PendingBoundBatch<SessionBinding>)> {
        self.bind_value(session, binding, Value::None)
    }
    fn bind_value(
        &self,
        session: &LoginSession,
        binding: ShipBinding,
        value: Value,
    ) -> Result<(Graph, PendingBoundBatch<SessionBinding>)> {
        let bound = session.bound_objects();
        let reference = session.next_bound_reference_id(filetime_now()?)?;
        let pending = bound.reserve_cached(
            binding.cache_key(),
            Arc::new(SessionBinding::Ship(binding)),
            reference,
        )?;
        let batch = PendingBoundBatch::new(vec![pending])?;
        let mut graph = Graph {
            root: 0,
            nodes: vec![value],
        };
        let result = graph.root;
        let (object, id) = batch
            .references()
            .next()
            .context("ship reference missing")?;
        let obj = graph.nodes.len();
        graph
            .nodes
            .push(Value::Bytes(object.to_string().into_bytes()));
        let id_node = graph.nodes.len();
        graph.nodes.push(Value::Int(i64::try_from(id)?));
        let overlay = build_reference(&graph, obj, None, id_node, &self.strings, self.limits, 8)?;
        graph.nodes.extend(overlay.nodes);
        graph.root = graph.nodes.len();
        graph.nodes.push(Value::Tuple(vec![overlay.root, result]));
        encode_legacy(&graph, self.limits)?;
        Ok((graph, batch))
    }
    fn binding(&self, session: &LoginSession, g: &Graph, node: usize) -> Result<ShipBinding> {
        let binding = ShipBinding::from_session(session)?;
        binding.validate(session, &self.storage)?;
        let args = tuple(g, node)?;
        let profile = binding.context.profile();
        let (location, group) = if profile.is_in_space() {
            (profile.solar_system_id, GROUP_SOLAR_SYSTEM)
        } else {
            (profile.docked_station()?, GROUP_STATION)
        };
        ensure!(
            args.len() == 2 && integer(g, args[0])? == i64::try_from(location)? && integer(g, args[1])? == group,
            "invalid ship binding"
        );
        Ok(binding)
    }
    /// In space the ship moniker carries only `Jettison`; the rest are a
    /// station's.
    fn require_method_here(binding: &ShipBinding, method: &[u8]) -> Result<()> {
        ensure!(
            (method == b"Jettison") == binding.context.profile().is_in_space(),
            "ship method not available here"
        );
        Ok(())
    }
    async fn activate(
        &self,
        session: &LoginSession,
        binding: &ShipBinding,
        new_ship: u64,
        old_ship: u64,
        nested: bool,
    ) -> Result<ServiceReply> {
        binding.validate(session, &self.storage)?;
        let selected = binding.context.profile_arc();
        if new_ship == 0 || old_ship != selected.ship_item_id || new_ship == old_ship {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        }
        let identity = session.outbound_identity();
        let old_identity = SelectedIdentity {
            character_id: selected.character_id,
            context_revision: selected.context_revision,
        };
        let storage = self.storage.clone();
        let expected = Arc::clone(&selected);
        let clock = Arc::clone(&self.clock);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let initial = self.work.submit(move || -> Result<_> {
            let current =
                storage.character_state_snapshot(expected.account_id, expected.character_id)?;
            ensure!(
                same_inventory_context(&expected, &current),
                "selected ship context changed"
            );
            Ok(DockedShipRequest {
                account_id: current.account_id,
                character_id: current.character_id,
                expected_context_revision: current.context_revision,
                expected_data_revision: current.data_revision,
                old_ship_id: old_ship,
                new_ship_id: new_ship,
                now_filetime: filetime_now()?,
                at_sim_time: clock.now()?,
            })
        })?;
        let mut request = match tokio::time::timeout_at(deadline, initial).await {
            Ok(result) => result??,
            Err(_) => return Ok(refused("the request could not be prepared in time")),
        };
        let (before, after, grant_nonce) = loop {
            if tokio::time::Instant::now() >= deadline {
                return Ok(refused("the deadline passed before a preview"));
            }
            if !session
                .selected_character()?
                .is_some_and(|current| Arc::ptr_eq(&current, &selected))
            {
                return Ok(refused("the selected character changed"));
            }
            let storage = self.storage.clone();
            let rules = Arc::clone(&self.rules);
            let updates = Arc::clone(&self.updates);
            let current_request = request;
            let job = self.work.submit(move || -> Result<_> {
                let preview = storage.preview_docked_ship(current_request, rules)?;
                if let BoardingPreview::SettlementPending { snapshot, .. } = &preview {
                    updates.wake(identity, old_identity.context_revision, snapshot)?;
                }
                Ok(preview)
            })?;
            let attempted = match tokio::time::timeout_at(deadline, job).await {
                Ok(result) => result?,
                Err(_) => return Ok(refused("the preview did not finish in time")),
            };
            let preview = match attempted {
                Ok(value) => value,
                Err(error)
                    if matches!(
                        error.downcast_ref::<crucysian_storage::Error>(),
                        Some(crucysian_storage::Error::Conflict(_))
                    ) =>
                {
                    return Ok(refused(&format!("preview: {error:#}")));
                }
                Err(error) => return Err(error),
            };
            match preview {
                BoardingPreview::SettlementPending { data_revision, .. } => {
                    request.expected_data_revision = data_revision;
                    if !crate::skills_service::drain_dogma_frontier(
                        &self.storage,
                        &self.work,
                        self.updates.as_ref(),
                        &self.hub,
                        identity,
                        old_identity,
                        deadline,
                    )
                    .await?
                    {
                        return Ok(refused("a pending skill frontier was not delivered in time"));
                    }
                }
                BoardingPreview::Ready {
                    before,
                    after,
                    grant_nonce,
                } => break (before, after, grant_nonce),
            }
        };
        let dogma = Arc::clone(&self.dogma);
        let requirements = Arc::clone(&self.requirements);
        let (before, after, plan, world, required) = self
            .work
            .submit(move || -> Result<_> {
                let deps = dogma.boarding_dependencies();
                if deps.catalogs.types.classify(after.profile.ship_type_id)?.category_id != 6 {
                    return Err(
                        crucysian_storage::Error::Invalid("target is not a verified ship").into(),
                    );
                }
                let required = requirements.direct(u32::try_from(after.profile.ship_type_id)?)?;
                require_ship_skills(&before.skills, &required)?;
                let (plan, world) = dogma.boarding_plan(&before, &after)?;
                Ok((before, after, plan, world, required))
            })?
            .await??;
        binding.validate(session, &self.storage)?;
        let barrier = match self.hub.begin_selected_transition(identity, old_identity) {
            Ok(barrier) => barrier,
            Err(_) => return Ok(refused("a session transition is already in progress")),
        };
        loop {
            let revision = self.hub.capacity_revision();
            if barrier.try_seal()? {
                break;
            }
            if tokio::time::timeout_at(deadline, self.hub.wait_capacity_change(revision))
                .await
                .is_err()
            {
                return Ok(refused("the outbound stream could not be sealed in time"));
            }
        }
        let control = match session.character_control().begin_ship_switch(&selected) {
            Ok(control) => control,
            Err(_) => return Ok(refused("the ship switch could not begin")),
        };
        let bound = if nested {
            Some(session.bound_objects())
        } else {
            None
        };
        let reference = if nested {
            Some(session.next_bound_reference_id(filetime_now()?)?)
        } else {
            None
        };
        let mut operation = [0u8; 16];
        OsRng.try_fill_bytes(&mut operation)?;
        let command = BoardingCommit {
            operation,
            request,
            before,
            after: after.clone(),
            grant_nonce,
            plan,
            requirements: required,
        };
        let storage = self.storage.clone();
        let strings = Arc::clone(&self.strings);
        let hub = Arc::clone(&self.hub);
        let updates = Arc::clone(&self.updates);
        let deps = self.dogma.boarding_dependencies();
        let limits = self.limits;
        let sid = session.session_id();
        let client = session.client_id();
        let account = session.account().id;
        let proxy = session.proxy_node_id();
        let execution =
            self.work
                .submit(move || {
                    storage.commit_docked_ship(command, move |profile, charges, condition, module_states| {
                        let mut after = *after;
                        after.profile = profile.clone();
                        after.ship_condition = *condition;
                        // The module states as committed: a stored-online module that
                        // no longer fits CPU or power came aboard offline, as the
                        // boarding world (`DogmaService::boarding_plan`) has it, so the
                        // reply's state, its prime and the pilot's kept world agree.
                        after.module_states = module_states.to_vec();
                        deps.worlds.adopt(&after, Arc::clone(&world));
                        let skill_snapshot = after.skills.clone();
                        let prepared = PreparedDockedDogma {
                            snapshot: after,
                            charges: charges.clone(),
                            world,
                        };
                        let mut graph = project_ship_state(&prepared, request.at_sim_time, limits)
                            .map_err(|error| {
                                eprintln!("boarding {new_ship}: ship state projection failed: {error:#}");
                                crucysian_storage::Error::Invalid("ship response projection failed")
                            })?;
                        // Classic Godma must hold the new hull before ActivateShip
                        // returns. The client defers notifications during ApplyRemoteAttributeChanges
                        // by 500 ms (LockSession), so send this in the old session version.
                        // PurgeInventories keeps the newly selected hull and its fitted items.
                        let prime_arguments = Arc::new(
                            project_ship_prime(&prepared, &deps, request.at_sim_time, limits)
                                .map_err(|error| {
                                    eprintln!("boarding {new_ship}: ship prime projection failed: {error:#}");
                                    crucysian_storage::Error::Invalid(
                                        "ship prime projection failed",
                                    )
                                })?,
                        );
                        let prime = crate::broadcast::PreparedBroadcast::new(
                            "ProcessGodmaPrimeLocation",
                            prime_arguments,
                            proxy,
                            Arc::clone(&strings),
                            limits,
                        )
                        .and_then(|prepared| prepared.encode(client, account, limits))
                        .map_err(|_| {
                            crucysian_storage::Error::Invalid("ship prime encoding failed")
                        })?;
                        let profile = Arc::new(profile.clone());
                        let mut control = control;
                        control.set_profile(Arc::clone(&profile)).map_err(|_| {
                            crucysian_storage::Error::Conflict("ship lease changed")
                        })?;
                        let mut bound_batch = None;
                        let mut references = Vec::new();
                        if let (Some(bound), Some(reference)) = (bound, reference) {
                            let target = ShipBinding {
                                context: SelectedContext::from_profile(Arc::clone(&profile)),
                            };
                            let pending = bound
                                .reserve_cached(
                                    target.cache_key(),
                                    Arc::new(SessionBinding::Ship(target)),
                                    reference,
                                )
                                .map_err(|_| {
                                    crucysian_storage::Error::Conflict(
                                        "ship bound reference unavailable",
                                    )
                                })?;
                            let batch = PendingBoundBatch::new(vec![pending]).map_err(|_| {
                                crucysian_storage::Error::Invalid("ship bound reference invalid")
                            })?;
                            let (object, id) = batch.references().next().ok_or(
                                crucysian_storage::Error::Invalid("ship bound reference missing"),
                            )?;
                            references.push((object.to_string(), id));
                            let result = graph.root;
                            let object_node = graph.nodes.len();
                            graph
                                .nodes
                                .push(Value::Bytes(object.to_string().into_bytes()));
                            let id_node = graph.nodes.len();
                            graph.nodes.push(Value::Int(i64::try_from(id).map_err(|_| {
                                crucysian_storage::Error::Invalid("ship reference overflow")
                            })?));
                            let overlay = build_reference(
                                &graph,
                                object_node,
                                None,
                                id_node,
                                &strings,
                                limits,
                                8,
                            )
                            .map_err(|_| {
                                crucysian_storage::Error::Invalid("ship reference encoding failed")
                            })?;
                            graph.nodes.extend(overlay.nodes);
                            graph.root = graph.nodes.len();
                            graph.nodes.push(Value::Tuple(vec![overlay.root, result]));
                            bound_batch = Some(batch);
                        }
                        encode_legacy(&graph, limits).map_err(|_| {
                            crucysian_storage::Error::Invalid("ship response exceeds wire limits")
                        })?;
                        let notification =
                            crate::character_session_notification::ship_change_graph(
                                sid, client, account, proxy, old_ship, new_ship, limits,
                            )
                            .map_err(|_| {
                                crucysian_storage::Error::Invalid(
                                    "ship session change encoding failed",
                                )
                            })?;
                        Ok(SwitchPublication {
                            control,
                            barrier: Some(barrier),
                            hub,
                            identity,
                            old: old_identity,
                            new: SelectedIdentity {
                                character_id: profile.character_id,
                                context_revision: profile.context_revision,
                            },
                            updates,
                            skill_snapshot,
                            bound_batch,
                            references,
                            response: Arc::new(graph),
                            notification: Arc::new(notification),
                            prime,
                            guard: None,
                            armed: false,
                            done: false,
                        })
                    })
                })?
                .await??;
        let stowed_capsule = execution.stowed_capsule;
        let mut publication = execution.prepared;
        publication.guard = Some(execution.publication);
        let response = Arc::clone(&publication.response);
        let notification = Arc::clone(&publication.notification);
        let references = publication.references.clone();
        let prime = std::mem::take(&mut publication.prime);
        let mut reply =
            ServiceReply::session_transition(response, notification, Box::new(publication));
        reply.object_references = references;
        reply.pre_session_change = Some(crate::service_registry::PreSessionChange {
            frame: prime,
            playback: std::time::Duration::ZERO,
        });
        if let Some(capsule) = stowed_capsule {
            use crate::item_packaging_service::IX_FLAG;
            let flag = i64::from(crucysian_storage::docked_capsule::HANGAR_FLAG);
            reply.pre_response.push(self.capsule_frame(session, &capsule, &[(IX_FLAG, Some(flag))])?);
        }
        Ok(reply)
    }
}
struct SwitchPublication {
    control: PendingCharacterSwitch,
    barrier: Option<SelectedTransition>,
    hub: Arc<OutboundHub>,
    identity: OutboundIdentity,
    old: SelectedIdentity,
    new: SelectedIdentity,
    updates: Arc<dyn SkillUpdateWake>,
    skill_snapshot: SkillSnapshot,
    bound_batch: Option<PendingBoundBatch<SessionBinding>>,
    references: Vec<(String, u64)>,
    response: Arc<Graph>,
    notification: Arc<Graph>,
    /// Encoded ProcessGodmaPrimeLocation, moved into the reply's frames.
    prime: Vec<u8>,
    guard: Option<CharacterPublicationGuard>,
    armed: bool,
    done: bool,
}
impl BoardingPublication for SwitchPublication {
    fn committed(&mut self) {
        self.armed = true;
    }
}
impl ReplyCommit for SwitchPublication {
    fn commit(mut self: Box<Self>) {
        let success = self.control.commit_switch().is_ok()
            && self
                .barrier
                .take()
                .is_some_and(|barrier| barrier.commit(self.new).is_ok());
        if success {
            if let Some(batch) = self.bound_batch.take() {
                Box::new(batch).commit();
            }
            if self
                .updates
                .wake(
                    self.identity,
                    self.new.context_revision,
                    &self.skill_snapshot,
                )
                .is_ok()
            {
                self.done = true;
            }
        }
    }
}
impl Drop for SwitchPublication {
    fn drop(&mut self) {
        if self.armed && !self.done {
            self.hub.close_selected_at(self.identity, self.old);
            self.hub.close_selected_at(self.identity, self.new);
        }
    }
}

impl ServiceHandler for ShipBoardingService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("ship service requires reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let g = request.graph();
            empty_keywords(g, request.kwargs())?;
            let args = tuple(g, request.args())?;
            ensure!(args.len() == 2, "invalid ship moniker arity");
            let binding = self.binding(session, g, args[0])?;
            match crate::bulk_service::ascii(g, request.method(), &self.strings)? {
                b"MachoResolveObject" => {
                    ensure!(
                        matches!(integer(g, args[1])?, 0 | 1),
                        "invalid ship resolve mode"
                    );
                    Ok(ServiceReply::graph(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
                    })))
                }
                b"MachoBindObject" => {
                    if matches!(g.nodes.get(args[1]), Some(Value::None)) {
                        let (graph, batch) = self.bind_none(session, binding)?;
                        ServiceReply::bound(Arc::new(graph), batch)
                    } else {
                        let call = request.nested_call(args[1], &self.strings)?;
                        let method = crate::bulk_service::ascii(call.graph(), call.method(), &self.strings)?;
                        Self::require_method_here(&binding, method)?;
                        if method == b"Jettison" {
                            empty_keywords(call.graph(), call.kwargs())?;
                            let target = self.binding(session, g, args[0])?;
                            let (_, batch) = self.bind_none(session, binding)?;
                            return self
                                .jettison(session, &target, call.graph(), call.args())
                                .await?
                                .wrap_bound(batch, Arc::clone(&self.strings), self.limits);
                        }
                        if crate::bulk_service::ascii(call.graph(), call.method(), &self.strings)?
                            == b"Undock"
                        {
                            // The moniker is bound by this first call; the reply carries it.
                            let (_, batch) = self.bind_none(session, binding)?;
                            return self
                                .undock(session, call.graph(), call.args())
                                .await?
                                .wrap_bound(batch, Arc::clone(&self.strings), self.limits);
                        }
                        if crate::bulk_service::ascii(call.graph(), call.method(), &self.strings)?
                            == b"AssembleShip"
                        {
                            let target = self.binding(session, g, args[0])?;
                            let (graph, batch) = self.bind_none(session, binding)?;
                            if let Some(rejection) = self
                                .assemble(session, &target, call.graph(), call.args(), call.kwargs())
                                .await?
                            {
                                return Ok(rejection);
                            }
                            return ServiceReply::bound(Arc::new(graph), batch);
                        }
                        empty_keywords(call.graph(), call.kwargs())?;
                        if crate::bulk_service::ascii(call.graph(), call.method(), &self.strings)?
                            == b"LeaveShip"
                        {
                            let capsule = match self
                                .capsule(session, &binding, call.graph(), call.args())
                                .await?
                            {
                                Ok(capsule) => capsule,
                                Err(reply) => return Ok(reply),
                            };
                            let frames = self.brought_out(session, &capsule)?;
                            let (graph, batch) = self.bind_value(
                                session,
                                binding,
                                Value::Int(i64::try_from(capsule.item.item.id)?),
                            )?;
                            let mut reply = ServiceReply::bound(Arc::new(graph), batch)?;
                            reply.pre_response = frames;
                            return Ok(reply);
                        }
                        ensure!(
                            crate::bulk_service::ascii(call.graph(), call.method(), &self.strings)?
                                == b"ActivateShip",
                            "unsupported nested ship method"
                        );
                        let a = tuple(call.graph(), call.args())?;
                        ensure!(a.len() == 2, "invalid ship activation arguments");
                        map_activation(
                            self.activate(
                                session,
                                &binding,
                                u64::try_from(integer(call.graph(), a[0])?)?,
                                u64::try_from(integer(call.graph(), a[1])?)?,
                                true,
                            )
                            .await,
                        )
                    }
                }
                _ => Ok(ServiceReply::public_error(PublicError::Unavailable)),
            }
        })
    }
}
impl BoundService for ShipBoardingService {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let SessionBinding::Ship(binding) = binding else {
                bail!("wrong ship binding")
            };
            if binding.validate(session, &self.storage).is_err() {
                return Ok(ServiceReply::public_error(PublicError::Unavailable));
            }
            let g = request.graph();
            let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
            Self::require_method_here(binding, method)?;
            if method == b"Jettison" {
                empty_keywords(g, request.kwargs())?;
                return self.jettison(session, binding, g, request.args()).await;
            }
            if method == b"Undock" {
                return self.undock(session, g, request.args()).await;
            }
            if method == b"AssembleShip" {
                return Ok(self
                    .assemble(session, binding, g, request.args(), request.kwargs())
                    .await?
                    .unwrap_or_else(|| {
                        ServiceReply::graph(Arc::new(Graph {
                            root: 0,
                            nodes: vec![Value::None],
                        }))
                    }));
            }
            empty_keywords(g, request.kwargs())?;
            if crate::bulk_service::ascii(g, request.method(), &self.strings)? == b"LeaveShip" {
                return Ok(
                    match self.capsule(session, binding, g, request.args()).await? {
                        Ok(capsule) => {
                            let mut reply = ServiceReply::graph(Arc::new(Graph {
                                root: 0,
                                nodes: vec![Value::Int(i64::try_from(capsule.item.item.id)?)],
                            }));
                            reply.pre_response = self.brought_out(session, &capsule)?;
                            reply
                        }
                        Err(reply) => reply,
                    },
                );
            }
            ensure!(
                crate::bulk_service::ascii(g, request.method(), &self.strings)? == b"ActivateShip",
                "unsupported ship method"
            );
            let args = tuple(g, request.args())?;
            ensure!(args.len() == 2, "invalid ship activation arguments");
            map_activation(
                self.activate(
                    session,
                    binding,
                    u64::try_from(integer(g, args[0])?)?,
                    u64::try_from(integer(g, args[1])?)?,
                    false,
                )
                .await,
            )
        })
    }
}
fn tuple(g: &Graph, node: usize) -> Result<&[usize]> {
    match g.nodes.get(node) {
        Some(Value::Tuple(v)) => Ok(v),
        _ => bail!("expected tuple"),
    }
}
fn integer(g: &Graph, node: usize) -> Result<i64> {
    crate::bulk_service::integer(g.nodes.get(node).context("missing integer")?)
}
fn empty_keywords(g: &Graph, node: Option<usize>) -> Result<()> {
    if let Some(node) = node {
        ensure!(
            matches!(g.nodes.get(node),Some(Value::Dict(v)) if v.is_empty()),
            "ship call does not take keywords"
        );
    }
    Ok(())
}
/// A ship switch the client is told is busy: the client shows nothing, so the log
/// says why (a refused Leave Ship once left no trace at all).
fn refused(reason: &str) -> ServiceReply {
    eprintln!("ship switch refused: {reason}");
    ServiceReply::public_error(PublicError::Busy)
}
fn map_activation(result: Result<ServiceReply>) -> Result<ServiceReply> {
    match result {
        Ok(reply) => Ok(reply),
        Err(error) => match error.downcast_ref::<crucysian_storage::Error>() {
            Some(
                crucysian_storage::Error::PublicationBusy
                | crucysian_storage::Error::PendingDogmaTransition,
            ) => Err(error),
            Some(
                crucysian_storage::Error::Conflict(_) | crucysian_storage::Error::SkillRejected(_),
            ) => Ok(refused(&format!("{error:#}"))),
            Some(crucysian_storage::Error::Invalid(_) | crucysian_storage::Error::NotFound) => {
                eprintln!("ship switch refused as a bad request: {error:#}");
                Ok(ServiceReply::public_error(PublicError::BadRequest))
            }
            _ => Err(error),
        },
    }
}

//! Authority-backed docked inventory context and snapshot preparation.
//! Binding and dispatch use this backend; it does not select a character.
use crate::{
    bindings::{BoundService, SessionBinding},
    blocking_work::BlockingWork,
    bound_objects::{BoundCacheKey, BoundObjectId, PendingBoundBatch},
    character_type_catalog::CharacterTypeCatalog,
    inventory_descriptor::InventoryDescriptorService,
    inventory_trash_service::InventoryTrashService,
    item_move_service::ItemMoves,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    static_catalog::InventoryTypeCatalog,
    station_map_service::StationMapService,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::{matches_target_marshal_table, sha256_matches_hex};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy,
    exceptions::PublicError,
    object_refs::build_reference,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{
    CharacterStateSnapshot, Error as StorageError, Storage,
    aurum_conversion::AurumSource,
    docked_inventory::DockedContainer,
    inventory::InventoryItem,
    item_moves::{ItemMerge, ItemMove, MoveTarget},
};
use std::sync::{Arc, OnceLock};

/// One call on a bound inventory object: a direct object call, or the first call a
/// `MachoBindObject` carries, which may be any method of the new object (the client's
/// moniker sends its first call that way, as `ConvertPlexToCurrency` does on a fresh
/// inventory manager).
#[derive(Clone, Copy)]
struct BoundCall<'a> {
    graph: &'a Graph,
    method: NodeId,
    args: NodeId,
    kwargs: Option<NodeId>,
}
impl<'a> From<&'a ObjectRequest> for BoundCall<'a> {
    fn from(request: &'a ObjectRequest) -> Self {
        Self {
            graph: request.graph(),
            method: request.method(),
            args: request.args(),
            kwargs: request.kwargs(),
        }
    }
}
impl<'a> From<&'a ServiceRequest> for BoundCall<'a> {
    fn from(request: &'a ServiceRequest) -> Self {
        Self {
            graph: request.graph(),
            method: request.method(),
            args: request.args(),
            kwargs: request.kwargs(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InventoryBindingKind {
    StationManager,
    PersonalHangar,
    Character,
    /// A ship or cargo container. A moniker keeps naming its own item across a
    /// ship change, and the pilot's reach to it is rechecked on every use.
    Container(u64),
    /// An NPC wreck opened within reach: a transient ball with no
    /// item, which holds nothing. Its type and owner are the system's facts of it.
    TransientWreck { item: u64, type_id: u32, owner: u64 },
}

/// A binding retains facts, not control. Every use rechecks the live selected
/// profile, so an old binding cannot authorize a later selected context.
pub struct InventoryBinding {
    kind: InventoryBindingKind,
    profile: Arc<CharacterStateSnapshot>,
}

pub(crate) fn same_inventory_context(
    selected: &CharacterStateSnapshot,
    current: &CharacterStateSnapshot,
) -> bool {
    current.account_id == selected.account_id
        && current.character_id == selected.character_id
        && current.corporation_id == selected.corporation_id
        && current.context_revision == selected.context_revision
        && current.station_id == selected.station_id
        && current.solar_system_id == selected.solar_system_id
        && current.constellation_id == selected.constellation_id
        && current.region_id == selected.region_id
        && current.ship_item_id == selected.ship_item_id
        && current.ship_location_id == selected.ship_location_id
        && current.ship_owner_id == selected.ship_owner_id
}
impl InventoryBinding {
    fn cache_key(&self) -> BoundCacheKey {
        let profile = Arc::clone(&self.profile);
        match self.kind {
            InventoryBindingKind::StationManager => BoundCacheKey::new(1, profile),
            InventoryBindingKind::PersonalHangar => BoundCacheKey::new(2, profile),
            InventoryBindingKind::Character => BoundCacheKey::new(3, profile),
            InventoryBindingKind::Container(item) => BoundCacheKey::for_item(4, item, profile),
            InventoryBindingKind::TransientWreck { item, .. } => BoundCacheKey::for_item(5, item, profile),
        }
    }
    pub(crate) fn profile_arc(&self) -> Arc<CharacterStateSnapshot> {
        Arc::clone(&self.profile)
    }
    pub(crate) fn rebased(&self, profile: Arc<CharacterStateSnapshot>) -> Self {
        Self {
            kind: self.kind,
            profile,
        }
    }
    fn docked_container(&self) -> Option<DockedContainer> {
        match self.kind {
            InventoryBindingKind::StationManager | InventoryBindingKind::TransientWreck { .. } => None,
            InventoryBindingKind::PersonalHangar => Some(DockedContainer::Hangar),
            InventoryBindingKind::Character => Some(DockedContainer::Character),
            InventoryBindingKind::Container(item) => Some(DockedContainer::Item(item)),
        }
    }
    fn move_target(&self, flag: Option<u32>) -> Option<MoveTarget> {
        match self.kind {
            InventoryBindingKind::PersonalHangar => Some(MoveTarget::Hangar),
            InventoryBindingKind::Container(item_id) | InventoryBindingKind::TransientWreck { item: item_id, .. } => Some(MoveTarget::Item {
                item_id,
                flag,
                capacity: None,
            }),
            _ => None,
        }
    }

    pub fn from_session(session: &LoginSession, kind: InventoryBindingKind) -> Result<Self> {
        let profile = session
            .selected_character()?
            .context("no selected character")?;
        ensure!(
            profile.account_id == session.account().id
                && (profile.is_in_space()
                    || (profile.station_id.is_some()
                        && Some(profile.ship_location_id) == profile.station_id)),
            "inventory requires the selected character in a station or its ship"
        );
        Ok(Self { kind, profile })
    }
    pub fn kind(&self) -> InventoryBindingKind {
        self.kind
    }
    pub fn character_id(&self) -> u64 {
        self.profile.character_id
    }
    pub fn station_id(&self) -> u64 {
        // from_session admits docked pilots only.
        self.profile.station_id.unwrap_or_default()
    }
    fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        ensure!(
            session.uses_storage(storage),
            "inventory authority mismatch"
        );
        let selected = session
            .selected_character()?
            .context("no selected character")?;
        ensure!(
            Arc::ptr_eq(&selected, &self.profile)
                && self.profile.account_id == session.account().id,
            "inventory binding no longer matches selected character"
        );
        Ok(())
    }
}

pub struct InventoryService {
    storage: Storage,
    work: BlockingWork,
    types: Arc<InventoryTypeCatalog>,
    descriptor: Arc<InventoryDescriptorService>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    max_items: usize,
    character_types: Option<Arc<CharacterTypeCatalog>>,
    station_map: Option<Arc<StationMapService>>,
    trash: Option<InventoryTrashService>,
    // Moves evaluate hulls and settle skills, both of which start after this.
    moves: OnceLock<Arc<ItemMoves>>,
    index: Option<Arc<crate::item_index::ItemIndex>>,
}
impl InventoryService {
    pub fn install_moves(&self, moves: Arc<ItemMoves>) -> Result<()> {
        self.moves
            .set(moves)
            .map_err(|_| anyhow::anyhow!("item moves already installed"))
    }
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        types: Arc<InventoryTypeCatalog>,
        descriptor: Arc<InventoryDescriptorService>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        max_items: usize,
    ) -> Result<Self> {
        ensure!(
            types.matches_storage(&storage)?,
            "inventory catalog authority mismatch"
        );
        ensure!(
            matches_target_marshal_table(&strings),
            "marshal string table mismatch"
        );
        ensure!(max_items > 0, "invalid inventory snapshot capacity");
        Ok(Self {
            storage,
            work,
            types,
            descriptor,
            strings,
            limits,
            max_items,
            character_types: None,
            station_map: None,
            trash: None,
            moves: OnceLock::new(),
            index: None,
        })
    }

    pub fn with_character_types(mut self, catalog: Arc<CharacterTypeCatalog>) -> Result<Self> {
        ensure!(
            catalog.matches_storage(&self.storage)?
                && catalog.generation() == self.types.generation()
                && catalog.manifest_sha256() == self.types.manifest_sha256(),
            "character inventory publication mismatch"
        );
        ensure!(
            self.character_types.is_none(),
            "character types already installed"
        );
        self.character_types = Some(catalog);
        Ok(self)
    }

    pub fn with_station_map(mut self, map: Arc<StationMapService>) -> Result<Self> {
        ensure!(
            map.uses_storage(&self.storage),
            "inventory station-map authority mismatch"
        );
        ensure!(
            self.station_map.is_none(),
            "inventory station map already installed"
        );
        self.station_map = Some(map);
        Ok(self)
    }

    pub fn with_item_index(mut self, index: Arc<crate::item_index::ItemIndex>) -> Result<Self> {
        ensure!(self.index.is_none(), "item index already installed");
        self.index = Some(index);
        Ok(self)
    }
    pub fn with_outbound(mut self, hub: Arc<crate::outbound::OutboundHub>) -> Result<Self> {
        ensure!(
            self.trash.is_none(),
            "inventory trash publication already configured"
        );
        self.trash = Some(InventoryTrashService::new(
            self.storage.clone(),
            self.work.clone(),
            Arc::clone(&self.types),
            Arc::clone(&self.descriptor),
            hub,
            self.limits,
        ));
        Ok(self)
    }

    /// Prepare all station-location flags; the target applies its default
    /// hangar/type filters locally. SQL and encoding stay on the bounded worker.
    pub async fn list(
        &self,
        session: &LoginSession,
        binding: &InventoryBinding,
    ) -> Result<Arc<Graph>> {
        binding.validate(session, &self.storage)?;
        ensure!(
            binding.profile.catalog_generation == self.types.generation()
                && sha256_matches_hex(
                    &binding.profile.catalog_manifest_sha256,
                    self.types.manifest_sha256()
                ),
            "inventory profile publication differs from type catalog"
        );
        let (account, character, context_revision) = (
            session.account().id,
            binding.character_id(),
            binding.profile.context_revision,
        );
        let container = binding
            .docked_container()
            .context("binding is not an inventory container")?;
        let (storage, types, descriptor) = (
            self.storage.clone(),
            Arc::clone(&self.types),
            Arc::clone(&self.descriptor),
        );
        let (limits, max_items) = (self.limits, self.max_items);
        let graph = self
            .work
            .submit(move || -> Result<_> {
                let rows = storage.selected_inventory_snapshot(
                    account,
                    character,
                    context_revision,
                    container,
                    max_items,
                )?;
                // Ammunition loaded in a module is a DB-less sublocation to the
                // client, which merges it from godma (invCacheContainer.List,
                // 00299:962-997): a stack in a slot is never listed. Modules,
                // crystals and scripts in a slot are singletons and are listed.
                let items: Vec<_> = rows
                    .items
                    .into_iter()
                    .filter(|item| !(crucysian_domain::flags::is_fitted(item.flag_id) && item.encoded_singleton == 0))
                    .collect();
                descriptor.rowset(&types, &items, limits)
            })?
            .await??;
        binding.validate(session, &self.storage)?;
        Ok(Arc::new(graph))
    }

    pub async fn item(
        &self,
        session: &LoginSession,
        binding: &InventoryBinding,
    ) -> Result<ServiceReply> {
        binding.validate(session, &self.storage)?;
        let container = binding
            .docked_container()
            .context("container has no owned item projection")?;
        let (storage, types, descriptor, character_types, station_map, expected) = (
            self.storage.clone(),
            Arc::clone(&self.types),
            Arc::clone(&self.descriptor),
            self.character_types.clone(),
            self.station_map.clone(),
            Arc::clone(&binding.profile),
        );
        let (account, character, revision, limits, max_items) = (
            session.account().id,
            binding.character_id(),
            binding.profile.context_revision,
            self.limits,
            self.max_items,
        );
        let reply = self
            .work
            .submit(move || -> Result<_> {
                let (current, guard) = storage.reserve_character_publication(account, character)?;
                ensure!(
                    same_inventory_context(&expected, &current),
                    "inventory item selected context changed"
                );
                ensure!(
                    current.catalog_generation == types.generation()
                        && sha256_matches_hex(
                            &current.catalog_manifest_sha256,
                            types.manifest_sha256()
                        ),
                    "inventory item publication differs from type catalog"
                );
                let item = if container == DockedContainer::Hangar {
                    let map = station_map.context("inventory station map not installed")?;
                    let item = map.selected_station_inventory_item(&current)?;
                    ensure!(
                        types.classify(item.item.type_id)?.group_id == 15,
                        "personal hangar parent is not a station"
                    );
                    item
                } else {
                    let snapshot = storage.selected_inventory_snapshot(
                        account, character, revision, container, max_items,
                    )?;
                    ensure!(
                        same_inventory_context(&current, &snapshot.profile)
                            && current.data_revision == snapshot.profile.data_revision,
                        "inventory item changed during preparation"
                    );
                    if container == DockedContainer::Character {
                        let catalog =
                            character_types.context("character inventory types not installed")?;
                        let type_id = catalog
                            .type_for_bloodline(u32::try_from(snapshot.profile.bloodline_id)?)?;
                        crate::inventory_descriptor::cold_character_item(&snapshot.profile, type_id)
                    } else {
                        snapshot.ship
                    }
                };
                let graph = descriptor.item(&types, &item, limits)?;
                Ok(ServiceReply::guarded_graph(Arc::new(graph), guard))
            })?
            .await??;
        binding.validate(session, &self.storage)?;
        Ok(reply)
    }

    fn manager_binding(
        &self,
        session: &LoginSession,
        graph: &Graph,
        node: NodeId,
    ) -> Result<InventoryBinding> {
        let binding =
            InventoryBinding::from_session(session, InventoryBindingKind::StationManager)?;
        binding.validate(session, &self.storage)?;
        let values = tuple(graph, node)?;
        ensure!(values.len() == 2, "invalid inventory bind parameters");
        // GetInventoryMgr (00767:116-124) binds where the pilot is.
        ensure!(
            (number(graph, values[0])?, number(graph, values[1])?)
                == crate::bindings::location_bind_params(&binding.profile)?,
            "inventory location binding mismatch"
        );
        Ok(binding)
    }

    fn reserve_binding(
        &self,
        session: &LoginSession,
        source: &InventoryBinding,
        kind: InventoryBindingKind,
    ) -> Result<crate::bound_objects::PendingBoundReference<SessionBinding>> {
        source.validate(session, &self.storage)?;
        let binding = InventoryBinding {
            kind,
            profile: Arc::clone(&source.profile),
        };
        binding.validate(session, &self.storage)?;
        let key = binding.cache_key();
        let reference = session.next_bound_reference_id(crate::clock::filetime_now()?)?;
        session.bound_objects().reserve_cached(
            key,
            Arc::new(SessionBinding::Inventory(binding)),
            reference,
        )
    }

    /// Check persisted context on a bounded worker, without retaining a registry
    /// lock while reading SQLite. Non-context data revisions do not invalidate
    /// an otherwise current binding.
    async fn validate_fresh_context(
        &self,
        session: &LoginSession,
        binding: &InventoryBinding,
    ) -> Result<()> {
        binding.validate(session, &self.storage)?;
        let storage = self.storage.clone();
        let account = session.account().id;
        let character = binding.character_id();
        let current = self
            .work
            .submit(move || storage.character_state_snapshot(account, character))?
            .await??;
        ensure!(
            same_inventory_context(&binding.profile, &current),
            "inventory context has changed"
        );
        binding.validate(session, &self.storage)
    }

    /// Bind the station's inventory manager and run the bind's first call on it.
    async fn bind_and_call(
        &self,
        session: &LoginSession,
        source: &InventoryBinding,
        call: &ServiceRequest,
    ) -> Result<ServiceReply> {
        self.validate_fresh_context(session, source).await?;
        let kind = InventoryBindingKind::StationManager;
        let manager = InventoryBinding {
            kind,
            profile: Arc::clone(&source.profile),
        };
        let batch = PendingBoundBatch::new(vec![self.reserve_binding(session, source, kind)?])?;
        let result = self.serve_bound(session, &manager, BoundCall::from(call)).await?;
        result.wrap_bound(batch, Arc::clone(&self.strings), self.limits)
    }
    fn bound_reply(
        &self,
        pending: Vec<crate::bound_objects::PendingBoundReference<SessionBinding>>,
        pair: bool,
    ) -> Result<ServiceReply> {
        let batch = PendingBoundBatch::new(pending)?;
        let graph = reference_reply(batch.references(), pair, &self.strings, self.limits)?;
        ServiceReply::bound(Arc::new(graph), batch)
    }

    /// Handle a direct call only after the dispatcher identifies this
    /// session's registry. Object IDs alone never authorize the request.
    pub fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a InventoryBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        self.serve_bound(session, binding, BoundCall::from(request))
    }
    /// Every method of a bound inventory object, reached directly or as the first call a
    /// bind carries.
    fn serve_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a InventoryBinding,
        call: BoundCall<'a>,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let graph = call.graph;
            binding.validate(session, &self.storage)?;
            let method = crate::bulk_service::ascii(graph, call.method, &self.strings)?;
            if matches!(method, b"Add" | b"MultiAdd" | b"StackAll") {
                return self.call_move(session, binding, call, method).await;
            }
            // Loaded ammunition made real again (`MakeDBLessItemReal`, 00299:733-748):
            // `RemoveChargeToCargo((shipID, flagID, typeID), quantity; preferMerge=)`
            // and `RemoveChargeToHangar((shipID, flagID, typeID), quantity)` on the
            // ship's inventory; the reply is the item the charges now are.
            if matches!(method, b"RemoveChargeToCargo" | b"RemoveChargeToHangar") {
                return self.remove_charge(session, binding, call, method == b"RemoveChargeToCargo").await;
            }
            empty_keywords(graph, call.kwargs)?;
            if matches!(
                method,
                b"MultiMerge"
                    | b"SplitStack"
                    | b"ConvertPlexToCurrency"
                    | b"ConvertAurTokenToCurrency"
                    | b"AssembleCargoContainer"
                    | b"SetLabel"
                    | b"GetContainerContents"
            ) {
                return self.call_move(session, binding, call, method).await;
            }
            match (binding.kind(), method) {
                (InventoryBindingKind::StationManager, b"TrashItems") => {
                    let args = tuple(graph, call.args)?;
                    if args.len() != 2
                        || number(graph, args[1])? != i64::try_from(binding.station_id())?
                    {
                        return Ok(ServiceReply::public_error(PublicError::BadRequest));
                    }
                    let Some(Value::List(items)) = graph.nodes.get(args[0]) else {
                        return Ok(ServiceReply::public_error(PublicError::BadRequest));
                    };
                    if items.is_empty()
                        || items.len() > crucysian_storage::inventory_trash::MAX_TRASH_ITEMS
                    {
                        return Ok(ServiceReply::public_error(PublicError::BadRequest));
                    }
                    let mut ids = Vec::with_capacity(items.len());
                    for node in items {
                        let item = number(graph, *node)?;
                        if item <= 0 {
                            return Ok(ServiceReply::public_error(PublicError::BadRequest));
                        }
                        ids.push(item as u64);
                    }
                    let Some(trash) = &self.trash else {
                        return Ok(ServiceReply::public_error(PublicError::Unavailable));
                    };
                    trash
                        .trash(session, Arc::clone(&binding.profile), ids)
                        .await
                }
                (InventoryBindingKind::StationManager, b"GetInventory") => {
                    validate_get_inventory(graph, call.args)?;
                    if !binding.profile.is_docked() {
                        // There is no personal hangar in space.
                        return Ok(ServiceReply::public_error(PublicError::BadRequest));
                    }
                    self.validate_fresh_context(session, binding).await?;
                    let container = self.reserve_binding(
                        session,
                        binding,
                        InventoryBindingKind::PersonalHangar,
                    )?;
                    self.bound_reply(vec![container], false)
                }
                (InventoryBindingKind::StationManager, b"GetInventoryFromId") => {
                    let kind = self.inventory_kind_from_id(binding, graph, call.args).await?;
                    if let Some(refusal) = self.container_refusal(binding, kind).await? {
                        return Ok(refusal);
                    }
                    self.validate_fresh_context(session, binding).await?;
                    let container = self.reserve_binding(session, binding, kind)?;
                    self.bound_reply(vec![container], false)
                }
                (
                    InventoryBindingKind::PersonalHangar
                    | InventoryBindingKind::Character
                    | InventoryBindingKind::Container(_),
                    b"List",
                ) => {
                    ensure!(
                        tuple(graph, call.args)?.is_empty(),
                        "List takes no arguments"
                    );
                    // A hangar is one owner's rows in one station, which the index
                    // already holds ready to send. Others check reachability first.
                    if let (DockedContainer::Hangar, Some(index)) =
                        (binding.docked_container().context("not a container")?, &self.index)
                    {
                        binding.validate(session, &self.storage)?;
                        let (owner, station) = (binding.character_id(), binding.profile.docked_station()?);
                        let rows = index
                            .read_consistent(owner, || Ok(index.location(owner, station)?))
                            .await?;
                        return Ok(ServiceReply::rows(index.plain_reply(rows)));
                    }
                    match self.list(session, binding).await {
                        Ok(graph) => Ok(ServiceReply::graph(graph)),
                        Err(error) => refused(error),
                    }
                }
                (
                    InventoryBindingKind::PersonalHangar
                    | InventoryBindingKind::Character
                    | InventoryBindingKind::Container(_),
                    b"GetItem",
                ) => {
                    ensure!(
                        tuple(graph, call.args)?.is_empty(),
                        "GetItem takes no arguments"
                    );
                    match self.item(session, binding).await {
                        Ok(reply) => Ok(reply),
                        Err(error) => refused(error),
                    }
                }
                // An NPC wreck holds nothing: an empty rowset, and
                // itself as it stands in the pilot's system.
                (InventoryBindingKind::TransientWreck { item, type_id, owner }, b"List" | b"GetItem") => {
                    ensure!(tuple(graph, call.args)?.is_empty(), "takes no arguments");
                    let graph = if method == b"List" {
                        self.descriptor.rowset(&self.types, &[], self.limits)?
                    } else {
                        let wreck = transient_wreck_item(&binding.profile, item, type_id, owner);
                        self.descriptor.item(&self.types, &wreck, self.limits)?
                    };
                    Ok(ServiceReply::graph(Arc::new(graph)))
                }
                // A rig leaves its ship only destroyed (00416:552-556); the client
                // reads no value back.
                (InventoryBindingKind::Container(ship), b"DestroyFitting")
                    if ship == binding.profile.ship_item_id =>
                {
                    let args = tuple(graph, call.args)?;
                    let (Some(item), 1) = (args.first().and_then(|node| positive(graph, *node)), args.len()) else {
                        return Ok(ServiceReply::public_error(PublicError::BadRequest));
                    };
                    let Some(moves) = self.moves.get() else {
                        return Ok(ServiceReply::public_error(PublicError::Unavailable));
                    };
                    Ok(match moves.destroy_fitting(session, &binding.profile, item).await? {
                        Ok(_) => none_reply(),
                        Err(reply) => reply,
                    })
                }
                _ => Ok(ServiceReply::public_error(PublicError::Unavailable)),
            }
        })
    }

    async fn remove_charge(
        &self,
        session: &LoginSession,
        binding: &InventoryBinding,
        call: BoundCall<'_>,
        to_cargo: bool,
    ) -> Result<ServiceReply> {
        let graph = call.graph;
        let args = tuple(graph, call.args)?;
        let ship = binding.profile.ship_item_id;
        let mut prefer_merge = false;
        if let Some(kwargs) = call.kwargs {
            let Some(Value::Dict(entries)) = graph.nodes.get(kwargs) else {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            };
            for (key, value) in entries {
                match (crate::bulk_service::ascii(graph, *key, &self.strings)?, to_cargo) {
                    (b"preferMerge", true) => {
                        prefer_merge = matches!(graph.nodes.get(*value), Some(Value::Bool(true) | Value::Int(1)));
                    }
                    _ => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
                }
            }
        }
        let key = match args.first().and_then(|node| graph.nodes.get(*node)) {
            Some(Value::Tuple(parts) | Value::List(parts)) if parts.len() == 3 => {
                parts.iter().map(|part| positive(graph, *part)).collect::<Option<Vec<u64>>>()
            }
            _ => None,
        };
        let (Some(key), 2, InventoryBindingKind::Container(container)) = (key, args.len(), binding.kind()) else {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        };
        if key[0] != ship || container != ship {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        }
        let quantity = match graph.nodes.get(args[1]) {
            Some(Value::None) | None => None,
            Some(_) => match positive(graph, args[1]) {
                Some(quantity) => Some(quantity),
                None => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
            },
        };
        let Some(moves) = self.moves.get() else {
            return Ok(ServiceReply::public_error(PublicError::Unavailable));
        };
        let request = crate::fitting::FitRequest::Unload {
            flag: u32::try_from(key[1])?,
            charge_type: u32::try_from(key[2])?,
            quantity,
            to: if to_cargo { crate::fitting::UnfitTarget::Cargo } else { crate::fitting::UnfitTarget::Hangar },
            prefer_merge,
        };
        Ok(match moves.fitting().execute(session, &binding.profile, request).await? {
            Ok(placed) => id_reply(placed.first().copied().context("unloaded charge")?)?,
            Err(reply) => reply,
        })
    }
    async fn inventory_kind_from_id(
        &self,
        binding: &InventoryBinding,
        graph: &Graph,
        args: NodeId,
    ) -> Result<InventoryBindingKind> {
        let kind = validate_get_inventory_from_id(graph, args, binding)?;
        if let (InventoryBindingKind::Container(item), Some(moves)) = (kind, self.moves.get())
            && let Some((type_id, owner)) = moves.transient_wreck(&binding.profile, item).await?
        {
            return Ok(InventoryBindingKind::TransientWreck { item, type_id, owner });
        }
        Ok(kind)
    }

    /// A reply when the pilot cannot open this item as a container.
    async fn container_refusal(
        &self,
        binding: &InventoryBinding,
        kind: InventoryBindingKind,
    ) -> Result<Option<ServiceReply>> {
        let InventoryBindingKind::Container(item) = kind else {
            return Ok(None);
        };
        let Some(moves) = self.moves.get() else {
            return Ok(Some(ServiceReply::public_error(PublicError::Unavailable)));
        };
        moves.check_reachable(&binding.profile, item).await
    }

    /// Target invCacheContainer's move methods and the manager's SplitStack.
    async fn call_move(
        &self,
        session: &LoginSession,
        binding: &InventoryBinding,
        call: BoundCall<'_>,
        method: &[u8],
    ) -> Result<ServiceReply> {
        let Some(moves) = self.moves.get() else {
            return Ok(ServiceReply::public_error(PublicError::Unavailable));
        };
        let graph = call.graph;
        let args = tuple(graph, call.args)?;
        let expected = &binding.profile;
        if method == b"SplitStack" {
            if binding.kind != InventoryBindingKind::StationManager || args.len() != 4 {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            }
            let (Some(station), Some(item), Some(quantity), Some(owner)) = (
                positive(graph, args[0]),
                positive(graph, args[1]),
                positive(graph, args[2]),
                positive(graph, args[3]),
            ) else {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            };
            if Some(station) != expected.station_id {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            }
            if owner != expected.character_id {
                return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
            }
            return Ok(match moves.split_stack(session, expected, item, quantity).await? {
                Ok(_) => none_reply(),
                Err(reply) => reply,
            });
        }
        if matches!(
            method,
            b"AssembleCargoContainer" | b"SetLabel" | b"GetContainerContents"
        ) {
            if binding.kind != InventoryBindingKind::StationManager {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            }
            let Some(item) = args.first().and_then(|node| positive(graph, *node)) else {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            };
            return match method {
                // The client always sends no password and no password hash here
                // (00803:5352). Audit containers are what would use them.
                b"AssembleCargoContainer" if args.len() == 3 => Ok(moves
                    .assemble_container(session, expected, item)
                    .await?
                    .unwrap_or_else(none_reply)),
                b"SetLabel" if args.len() == 2 => {
                    let label = crate::wire::client_text(graph, args[1], &self.strings)?;
                    Ok(moves
                        .set_label(session, expected, item, label)
                        .await?
                        .unwrap_or_else(none_reply))
                }
                b"GetContainerContents" if args.len() == 2 => {
                    if positive(graph, args[1]) != expected.station_id {
                        return Ok(ServiceReply::public_error(PublicError::BadRequest));
                    }
                    let (storage, types, descriptor) = (
                        self.storage.clone(),
                        Arc::clone(&self.types),
                        Arc::clone(&self.descriptor),
                    );
                    let (account, character, revision, limits, max_items) = (
                        expected.account_id,
                        expected.character_id,
                        expected.context_revision,
                        self.limits,
                        self.max_items,
                    );
                    let contents = self
                        .work
                        .submit(move || -> Result<Graph> {
                            let rows = storage.selected_inventory_snapshot(
                                account,
                                character,
                                revision,
                                DockedContainer::Item(item),
                                max_items,
                            )?;
                            descriptor.rowset(&types, &rows.items, limits)
                        })?
                        .await?;
                    match contents {
                        Ok(graph) => Ok(ServiceReply::graph(Arc::new(graph))),
                        Err(error) => refused(error),
                    }
                }
                _ => Ok(ServiceReply::public_error(PublicError::BadRequest)),
            };
        }
        if matches!(method, b"ConvertPlexToCurrency" | b"ConvertAurTokenToCurrency") {
            let (Some(stacks), Some(quantity), InventoryBindingKind::StationManager, 2) = (
                args.first().and_then(|node| id_list(graph, *node)),
                args.get(1).and_then(|node| positive(graph, *node)),
                binding.kind,
                args.len(),
            ) else {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            };
            let source = if method == b"ConvertPlexToCurrency" {
                AurumSource::Plex
            } else {
                AurumSource::Token
            };
            return Ok(
                match moves
                    .convert_to_aurum(session, expected, source, stacks, quantity)
                    .await?
                {
                    Ok(_) => none_reply(),
                    Err(reply) => reply,
                },
            );
        }
        let options = move_options(graph, call.kwargs, &self.strings)?;
        let flag = match (method, args.len()) {
            (b"StackAll", 1) => positive(graph, args[0]).and_then(|flag| u32::try_from(flag).ok()),
            _ => options.flag,
        };
        let Some(target) = binding.move_target(flag) else {
            return Ok(ServiceReply::public_error(PublicError::Unavailable));
        };
        match method {
            b"Add" => {
                let (Some(item), Some(source)) = (
                    args.first().and_then(|node| positive(graph, *node)),
                    args.get(1).and_then(|node| positive(graph, *node)),
                ) else {
                    return Ok(ServiceReply::public_error(PublicError::BadRequest));
                };
                let moved = ItemMove {
                    item_id: item,
                    source_id: source,
                    quantity: options.quantity,
                };
                Ok(
                    match moves.move_items(session, expected, target, vec![moved]).await? {
                        Ok(placed) => id_reply(placed.first().copied().unwrap_or(item))?,
                        Err(reply) => reply,
                    },
                )
            }
            b"MultiAdd" => {
                let (Some(items), Some(source)) = (
                    args.first().and_then(|node| id_list(graph, *node)),
                    args.get(1).and_then(|node| positive(graph, *node)),
                ) else {
                    return Ok(ServiceReply::public_error(PublicError::BadRequest));
                };
                let items = items
                    .into_iter()
                    .map(|item_id| ItemMove {
                        item_id,
                        source_id: source,
                        quantity: options.quantity,
                    })
                    .collect();
                Ok(match moves.move_items(session, expected, target, items).await? {
                    Ok(_) => none_reply(),
                    Err(reply) => reply,
                })
            }
            b"MultiMerge" => {
                let (Some(merges), Some(source)) = (
                    args.first().and_then(|node| merge_list(graph, *node)),
                    args.get(1).and_then(|node| positive(graph, *node)),
                ) else {
                    return Ok(ServiceReply::public_error(PublicError::BadRequest));
                };
                Ok(
                    match moves
                        .merge_items(session, expected, target, source, merges)
                        .await?
                    {
                        Ok(_) => none_reply(),
                        Err(reply) => reply,
                    },
                )
            }
            b"StackAll" => Ok(match moves.stack_all(session, expected, target).await? {
                Ok(_) => none_reply(),
                Err(reply) => reply,
            }),
            _ => Ok(ServiceReply::public_error(PublicError::Unavailable)),
        }
    }
}

/// A storage refusal on a container read reaches the client as a reply.
fn refused(error: anyhow::Error) -> Result<ServiceReply> {
    match error.downcast::<StorageError>() {
        Ok(error) => crate::item_move_service::storage_reply(error),
        Err(error) => Err(error),
    }
}
fn none_reply() -> ServiceReply {
    ServiceReply::graph(Arc::new(Graph {
        root: 0,
        nodes: vec![Value::None],
    }))
}
fn id_reply(item: u64) -> Result<ServiceReply> {
    Ok(ServiceReply::graph(Arc::new(Graph {
        root: 0,
        nodes: vec![Value::Int(i64::try_from(item)?)],
    })))
}
fn positive(graph: &Graph, node: NodeId) -> Option<u64> {
    let value = crate::bulk_service::integer(graph.nodes.get(node)?).ok()?;
    u64::try_from(value).ok().filter(|value| *value > 0)
}
pub(crate) fn id_list(graph: &Graph, node: NodeId) -> Option<Vec<u64>> {
    let (Value::List(items) | Value::Tuple(items)) = graph.nodes.get(node)? else {
        return None;
    };
    items.iter().map(|item| positive(graph, *item)).collect()
}
fn merge_list(graph: &Graph, node: NodeId) -> Option<Vec<ItemMerge>> {
    let (Value::List(operations) | Value::Tuple(operations)) = graph.nodes.get(node)? else {
        return None;
    };
    operations
        .iter()
        .map(|operation| {
            let (Value::List(fields) | Value::Tuple(fields)) = graph.nodes.get(*operation)? else {
                return None;
            };
            let [source, destination, quantity] = fields.as_slice() else {
                return None;
            };
            Some(ItemMerge {
                source_id: positive(graph, *source)?,
                destination_id: positive(graph, *destination)?,
                quantity: positive(graph, *quantity)?,
            })
        })
        .collect()
}
#[derive(Default)]
struct MoveOptions {
    flag: Option<u32>,
    quantity: Option<u64>,
}
/// The client's `capacity` is what its own godma worked out (00299:956). The
/// server evaluates the hull itself, so that argument carries no authority.
fn move_options(graph: &Graph, kwargs: Option<NodeId>, table: &[Vec<u8>]) -> Result<MoveOptions> {
    let mut options = MoveOptions::default();
    let Some(kwargs) = kwargs else {
        return Ok(options);
    };
    let Some(Value::Dict(entries)) = graph.nodes.get(kwargs) else {
        bail!("inventory keywords must be a dictionary");
    };
    for (key, value) in entries {
        let present = !matches!(graph.nodes.get(*value), Some(Value::None) | None);
        match crate::bulk_service::ascii(graph, *key, table)? {
            b"flag" if present => options.flag = Some(u32::try_from(number(graph, *value)?)?),
            b"qty" if present => {
                options.quantity =
                    Some(positive(graph, *value).context("invalid inventory quantity")?);
            }
            b"flag" | b"qty" | b"capacity" | b"fromManyFlags" | b"securityCode" => {}
            _ => bail!("unsupported inventory keyword"),
        }
    }
    Ok(options)
}

impl ServiceHandler for InventoryService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        // A binding needs a commit token, so it is available only through
        // call_reply rather than the graph-only compatibility interface.
        Box::pin(async move {
            let method =
                crate::bulk_service::ascii(request.graph(), request.method(), &self.strings)?;
            ensure!(
                method == b"GetItemDescriptor",
                "inventory method requires reply lifecycle"
            );
            self.descriptor.call(session, request).await
        })
    }

    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let graph = request.graph();
            let method = crate::bulk_service::ascii(graph, request.method(), &self.strings)?;
            if method == b"GetItemDescriptor" {
                return Ok(ServiceReply::graph(
                    self.descriptor.call(session, request).await?,
                ));
            }
            empty_keywords(graph, request.kwargs())?;
            let args = tuple(graph, request.args())?;
            match method {
                b"MachoResolveObject" => {
                    ensure!(args.len() == 2, "invalid inventory resolve arity");
                    let binding = self.manager_binding(session, graph, args[0])?;
                    ensure!(
                        matches!(number(graph, args[1])?, 0 | 1),
                        "invalid inventory resolve query flag"
                    );
                    self.validate_fresh_context(session, &binding).await?;
                    Ok(ServiceReply::graph(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
                    })))
                }
                b"MachoBindObject" => {
                    ensure!(args.len() == 2, "invalid inventory bind arity");
                    let binding = self.manager_binding(session, graph, args[0])?;
                    let nested = match graph.nodes.get(args[1]) {
                        Some(Value::None) => None,
                        Some(_) => {
                            let nested = request.nested_call(args[1], &self.strings)?;
                            let method = crate::bulk_service::ascii(
                                nested.graph(),
                                nested.method(),
                                &self.strings,
                            )?;
                            match method {
                                b"GetInventory" => {
                                    empty_keywords(nested.graph(), nested.kwargs())?;
                                    validate_get_inventory(nested.graph(), nested.args())?;
                                    Some(InventoryBindingKind::PersonalHangar)
                                }
                                b"GetInventoryFromId" => {
                                    empty_keywords(nested.graph(), nested.kwargs())?;
                                    Some(self.inventory_kind_from_id(&binding, nested.graph(), nested.args()).await?)
                                }
                                // Any other method runs on the new manager itself, and
                                // the reply carries its result beside the reference.
                                _ => return self.bind_and_call(session, &binding, &nested).await,
                            }
                        }
                        None => bail!("invalid inventory nested call"),
                    };
                    if let Some(kind) = nested
                        && let Some(refusal) = self.container_refusal(&binding, kind).await?
                    {
                        return Ok(refusal);
                    }
                    self.validate_fresh_context(session, &binding).await?;
                    let manager = self.reserve_binding(
                        session,
                        &binding,
                        InventoryBindingKind::StationManager,
                    )?;
                    let mut pending = vec![manager];
                    if let Some(kind) = nested {
                        pending.push(self.reserve_binding(session, &binding, kind)?);
                    }
                    self.bound_reply(pending, true)
                }
                _ => bail!("unsupported inventory service method"),
            }
        })
    }
}

impl BoundService for InventoryService {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        match binding {
            SessionBinding::Inventory(inventory) => self.call_bound(session, inventory, request),
            _ => Box::pin(async { bail!("wrong service for bound inventory capability") }),
        }
    }
}

fn tuple(graph: &Graph, node: NodeId) -> Result<&[NodeId]> {
    match graph.nodes.get(node) {
        Some(Value::Tuple(values)) => Ok(values),
        _ => bail!("expected inventory argument tuple"),
    }
}
fn number(graph: &Graph, node: NodeId) -> Result<i64> {
    crate::bulk_service::integer(graph.nodes.get(node).context("invalid integer node")?)
}
fn empty_keywords(graph: &Graph, kwargs: Option<NodeId>) -> Result<()> {
    if let Some(id) = kwargs {
        ensure!(
            matches!(graph.nodes.get(id), Some(Value::Dict(entries)) if entries.is_empty()),
            "inventory keyword arguments are unsupported"
        );
    }
    Ok(())
}
fn validate_get_inventory(graph: &Graph, args: NodeId) -> Result<()> {
    let args = tuple(graph, args)?;
    ensure!(
        args.len() == 2
            && number(graph, args[0])? == 10004
            && matches!(graph.nodes.get(args[1]), Some(Value::None)),
        "unsupported inventory container"
    );
    Ok(())
}
/// An NPC wreck's row: the transient ball as an item standing
/// in the pilot's system, flag 0 and a singleton.
fn transient_wreck_item(profile: &CharacterStateSnapshot, item: u64, type_id: u32, owner: u64) -> InventoryItem {
    InventoryItem {
        item: crucysian_storage::Item {
            id: item,
            type_id: u64::from(type_id),
            owner_id: owner,
            location_id: profile.solar_system_id,
            quantity: 1,
        },
        flag_id: 0,
        encoded_singleton: 1,
    }
}

fn validate_get_inventory_from_id(
    graph: &Graph,
    args: NodeId,
    binding: &InventoryBinding,
) -> Result<InventoryBindingKind> {
    let args = tuple(graph, args)?;
    ensure!(
        args.len() == 2 && matches!(number(graph, args[1])?, 0 | 1),
        "invalid inventory item binding"
    );
    let item = u64::try_from(number(graph, args[0])?)?;
    if item == binding.profile.character_id {
        Ok(InventoryBindingKind::Character)
    } else if Some(item) == binding.profile.station_id {
        // Dropping one stack on another asks for the stack's location (00565:492).
        Ok(InventoryBindingKind::PersonalHangar)
    } else {
        Ok(InventoryBindingKind::Container(item))
    }
}

fn reference_reply(
    references: impl Iterator<Item = (BoundObjectId, u64)>,
    pair: bool,
    table: &[Vec<u8>],
    limits: Limits,
) -> Result<Graph> {
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut callbacks = Vec::new();
    for (id, reference_id) in references {
        ensure!(callbacks.len() < 2, "too many inventory references");
        let object = graph.nodes.len();
        graph.nodes.push(Value::Bytes(id.to_string().into_bytes()));
        let reference = graph.nodes.len();
        graph.nodes.push(Value::Int(i64::try_from(reference_id)?));
        let overlay = build_reference(&graph, object, None, reference, table, limits, 8)?;
        graph.nodes.extend(overlay.nodes);
        callbacks.push(overlay.root);
    }
    graph.root = if pair {
        ensure!(
            (1..=2).contains(&callbacks.len()),
            "invalid bind reference count"
        );
        let nested = if callbacks.len() == 2 {
            callbacks[1]
        } else {
            let id = graph.nodes.len();
            graph.nodes.push(Value::None);
            id
        };
        let root = graph.nodes.len();
        graph.nodes.push(Value::Tuple(vec![callbacks[0], nested]));
        root
    } else {
        ensure!(callbacks.len() == 1, "invalid container reference count");
        callbacks[0]
    };
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

#[cfg(test)]
pub(crate) mod private_wire;

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{
        decode,
        object_refs::{NestedBudget, Reference, positive_ref_id},
        resolve_bytes,
    };

    #[test]
    fn nested_container_arguments_and_keywords_are_exact() -> Result<()> {
        let graph = Graph {
            root: 0,
            nodes: vec![
                Value::Tuple(vec![1, 2]),
                Value::Int(10004),
                Value::None,
                Value::Dict(vec![]),
                Value::Dict(vec![(1, 2)]),
                Value::Tuple(vec![1]),
                Value::Tuple(vec![1, 1]),
            ],
        };
        validate_get_inventory(&graph, 0)?;
        empty_keywords(&graph, Some(3))?;
        assert!(empty_keywords(&graph, Some(4)).is_err());
        assert!(validate_get_inventory(&graph, 5).is_err());
        assert!(validate_get_inventory(&graph, 6).is_err());
        Ok(())
    }

    #[test]
    fn bound_reply_callbacks_preserve_both_ids_and_reference_values() -> Result<()> {
        let limits = Limits {
            bytes: 1024 * 1024,
            nodes: 10_000,
            depth: 32,
            container_items: 1000,
            shared: 1000,
        };
        let first = BoundObjectId::parse("N=17:1")?;
        let second = BoundObjectId::parse("N=17:2")?;
        let result = reference_reply([(first, 100), (second, 101)].into_iter(), true, &[], limits)?;
        let decoded = decode(&encode_legacy(&result, limits)?, limits)?;
        let Value::Tuple(fields) = &decoded.nodes[decoded.root] else {
            bail!("expected bind tuple")
        };
        assert_eq!(fields.len(), 2);
        let mut budget = NestedBudget::new(
            limits,
            limits.bytes,
            limits.nodes,
            1024 * 1024,
            128 * 1024,
            2,
        )?;
        for (&id, (expected, reference_id)) in fields
            .iter()
            .zip([(b"N=17:1".as_slice(), 100), (b"N=17:2".as_slice(), 101)])
        {
            let view = Reference::decode(&decoded, id, &[], &mut budget, 8)?;
            assert_eq!(
                resolve_bytes(view.graph(), view.object_id(), &[])?,
                expected
            );
            assert_eq!(positive_ref_id(view.graph(), view.ref_id())?, reference_id);
            assert!(view.public_attributes().is_none());
        }
        let single = reference_reply([(first, 100)].into_iter(), true, &[], limits)?;
        let Value::Tuple(fields) = &single.nodes[single.root] else {
            bail!("expected bind tuple")
        };
        assert!(matches!(single.nodes[fields[1]], Value::None));
        Ok(())
    }
}

//! Stock ship assembly and item repackaging, shared by the ship and repair
//! services. All work runs on the bounded blocking worker in writer-sized
//! chunks, with notifications reserved before each chunk commits.
use crate::{
    bindings::{BoundService, RepairBinding, SessionBinding},
    blocking_work::BlockingWork,
    bound_objects::PendingBoundBatch,
    dogma_static::DogmaStaticCatalog,
    inventory_descriptor::InventoryDescriptorService,
    login::LoginSession,
    outbound::{OutboundHub, SelectedEvent, SelectedIdentity},
    service_registry::{HandlerFuture, ReplyBody, ReplyFuture, ServiceHandler, ServiceReply},
    skills_service::SkillUpdateWake,
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{clock::filetime_now, compatibility::matches_target_marshal_table};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    object_refs::build_reference,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{
    CharacterStateSnapshot, Error as StorageError, Storage,
    inventory::InventoryItem,
    item_packaging::{
        PACKAGING_CHUNK_ITEMS, PackagingReceipt, PackagingRejection, PackagingRequest,
        RepackageItem,
    },
    station_services::{MAX_REPAIR_ITEMS, RepairLine, RepairSnapshot, StationServiceRequest},
};
use std::{sync::Arc, time::Duration};

pub const REPAIR_METHODS: &[&str] = &["MachoResolveObject", "MachoBindObject", "UnasembleItems"];
/// Target const.attributeRepairCostMultiplier: a pilot attribute (0.1 for
/// Sol, live godma feed). A full repair costs the type's base price times it
/// (reconstruction; the client only shows the quote).
const REPAIR_COST_MULTIPLIER_ATTRIBUTE: u32 = 187;
const MAX_REQUEST_ITEMS: usize = 65_536;
const CHUNK_DEADLINE: Duration = Duration::from_secs(10);
const FENCE_RETRY: Duration = Duration::from_millis(50);
// Target const.ixLocationID..ixSingleton (01750:2266-2273).
pub(crate) const IX_OWNER: i64 = 2;
pub(crate) const IX_LOCATION: i64 = 3;
pub(crate) const IX_FLAG: i64 = 4;
pub(crate) const IX_STACK_SIZE: i64 = 9;
const IX_SINGLETON: i64 = 10;

#[derive(Clone)]
enum Chunk {
    Assemble(Vec<u64>),
    AssembleContainers(Vec<u64>),
    Repackage(Vec<RepackageItem>),
}

pub struct ItemPackaging {
    storage: Storage,
    work: BlockingWork,
    descriptor: Arc<InventoryDescriptorService>,
    types: Arc<InventoryTypeCatalog>,
    hub: Arc<OutboundHub>,
    updates: Arc<dyn SkillUpdateWake>,
    limits: Limits,
}
impl ItemPackaging {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        descriptor: Arc<InventoryDescriptorService>,
        types: Arc<InventoryTypeCatalog>,
        hub: Arc<OutboundHub>,
        updates: Arc<dyn SkillUpdateWake>,
        limits: Limits,
    ) -> Self {
        Self {
            storage,
            work,
            descriptor,
            types,
            hub,
            updates,
            limits,
        }
    }
    /// A rejection reply when the target would refuse, otherwise None.
    pub async fn assemble(
        &self,
        session: &LoginSession,
        expected: Arc<CharacterStateSnapshot>,
        items: Vec<u64>,
    ) -> Result<Option<ServiceReply>> {
        ensure!(items.len() <= MAX_REQUEST_ITEMS, "too many ships to assemble");
        for chunk in items.chunks(PACKAGING_CHUNK_ITEMS) {
            if let Some(rejection) = self
                .run_chunk(session, &expected, Chunk::Assemble(chunk.to_vec()))
                .await?
            {
                return Ok(Some(rejection));
            }
            tokio::task::yield_now().await;
        }
        Ok(None)
    }
    /// Target `AssembleCargoContainer`, one container per menu selection.
    pub async fn assemble_container(
        &self,
        session: &LoginSession,
        expected: Arc<CharacterStateSnapshot>,
        item: u64,
    ) -> Result<Option<ServiceReply>> {
        self.run_chunk(session, &expected, Chunk::AssembleContainers(vec![item]))
            .await
    }
    pub async fn repackage(
        &self,
        session: &LoginSession,
        expected: Arc<CharacterStateSnapshot>,
        items: Vec<RepackageItem>,
    ) -> Result<Option<ServiceReply>> {
        ensure!(items.len() <= MAX_REQUEST_ITEMS, "too many items to repackage");
        for chunk in items.chunks(PACKAGING_CHUNK_ITEMS) {
            if let Some(rejection) = self
                .run_chunk(session, &expected, Chunk::Repackage(chunk.to_vec()))
                .await?
            {
                return Ok(Some(rejection));
            }
            tokio::task::yield_now().await;
        }
        Ok(None)
    }
    async fn run_chunk(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        chunk: Chunk,
    ) -> Result<Option<ServiceReply>> {
        let identity = session.outbound_identity();
        let selected = SelectedIdentity {
            character_id: expected.character_id,
            context_revision: expected.context_revision,
        };
        let deadline = tokio::time::Instant::now() + CHUNK_DEADLINE;
        loop {
            let current = session
                .selected_character()?
                .context("packaging requires a selected character")?;
            ensure!(
                Arc::ptr_eq(&current, expected),
                "packaging selected character changed"
            );
            let capacity = self.hub.capacity_revision();
            let request = PackagingRequest {
                account_id: expected.account_id,
                character_id: expected.character_id,
                expected_context_revision: expected.context_revision,
                station_id: expected.docked_station()?,
                now_filetime: filetime_now()?,
            };
            let (storage, hub, descriptor, types, limits, attempt) = (
                self.storage.clone(),
                Arc::clone(&self.hub),
                Arc::clone(&self.descriptor),
                Arc::clone(&self.types),
                self.limits,
                chunk.clone(),
            );
            let outcome = self
                .work
                .submit(move || -> crucysian_storage::Result<()> {
                    let prepare = move |receipt: &PackagingReceipt| {
                        let events = item_events(receipt, &descriptor, &types, limits)
                            .map_err(|_| StorageError::Invalid("packaging notification failed"))?;
                        hub.try_reserve_selected_at(identity, selected, &events)
                            .map_err(|_| StorageError::PublicationBusy)
                    };
                    let publication = match attempt {
                        Chunk::Assemble(items) => {
                            storage
                                .assemble_personal_ships(request, items, prepare)?
                                .publication
                        }
                        Chunk::AssembleContainers(items) => {
                            storage
                                .assemble_personal_containers(request, items, prepare)?
                                .publication
                        }
                        Chunk::Repackage(items) => {
                            storage
                                .repackage_personal_items(request, items, prepare)?
                                .publication
                        }
                    };
                    publication.commit();
                    Ok(())
                })?
                .await?;
            match outcome {
                Ok(()) => return Ok(None),
                Err(StorageError::PackagingRejected(rejection)) => {
                    return Ok(Some(ServiceReply::user_error(UserError::new(
                        rejection_code(rejection),
                        UserErrorArgs::None,
                    )?)));
                }
                Err(StorageError::PendingDogmaTransition) => {
                    if !crate::skills_service::drain_dogma_frontier(
                        &self.storage,
                        &self.work,
                        self.updates.as_ref(),
                        &self.hub,
                        identity,
                        selected,
                        deadline,
                    )
                    .await?
                    {
                        return Ok(Some(ServiceReply::public_error(PublicError::Busy)));
                    }
                }
                Err(StorageError::PublicationBusy) => {
                    // Either a guarded reply holds the fence until its write ends,
                    // or the outbound queue is full. Both clear on their own.
                    if tokio::time::Instant::now() >= deadline {
                        return Ok(Some(ServiceReply::public_error(PublicError::Busy)));
                    }
                    let _ = tokio::time::timeout(
                        FENCE_RETRY,
                        self.hub.wait_capacity_change(capacity),
                    )
                    .await;
                }
                Err(StorageError::Invalid(_)) => {
                    return Ok(Some(ServiceReply::public_error(PublicError::BadRequest)));
                }
                Err(StorageError::NotFound) => {
                    return Ok(Some(ServiceReply::public_error(
                        PublicError::PermissionDenied,
                    )));
                }
                Err(StorageError::Conflict(_)) => {
                    return Ok(Some(ServiceReply::public_error(PublicError::Busy)));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}
fn rejection_code(rejection: PackagingRejection) -> UserErrorCode {
    match rejection {
        PackagingRejection::NotAShip => UserErrorCode::AssembleShipsOnly,
        PackagingRejection::NotAContainer => UserErrorCode::MoveNotAContainer,
        PackagingRejection::NotOwnedShip => UserErrorCode::AssembleOwnShipsOnly,
        PackagingRejection::ShipNotInHangar => UserErrorCode::AssembleShipInStation,
        PackagingRejection::NotRepackable => UserErrorCode::RepackageItemType,
        PackagingRejection::RepackageLocation => UserErrorCode::RepackageItemLocation,
        PackagingRejection::Damaged => UserErrorCode::RepackageDamagedItem,
    }
}
pub(crate) fn item_event(
    items: &[InventoryItem],
    change: &[(i64, Option<i64>)],
    descriptor: &InventoryDescriptorService,
    types: &InventoryTypeCatalog,
    limits: Limits,
) -> Result<Arc<SelectedEvent>> {
    let mut graph = descriptor.rowset(types, items, limits)?;
    let rows = graph.root;
    let mut entries = Vec::with_capacity(change.len());
    for (index, old) in change {
        let key = graph.nodes.len();
        graph.nodes.push(Value::Int(*index));
        let value = graph.nodes.len();
        graph.nodes.push(old.map_or(Value::None, Value::Int));
        entries.push((key, value));
    }
    let change = graph.nodes.len();
    graph.nodes.push(Value::Dict(entries));
    graph.root = graph.nodes.len();
    graph.nodes.push(Value::Tuple(vec![rows, change]));
    encode_legacy(&graph, limits)?;
    Ok(Arc::new(SelectedEvent {
        name: "OnItemsChanged",
        arguments: Arc::new(graph),
    }))
}
fn item_events(
    receipt: &PackagingReceipt,
    descriptor: &InventoryDescriptorService,
    types: &InventoryTypeCatalog,
    limits: Limits,
) -> Result<Vec<Arc<SelectedEvent>>> {
    // Target invCache rejects ixQuantity on singletons (00299:171-174) and folds
    // ixSingleton and ixStackSize into the old quantity itself.
    let mut events = Vec::new();
    let (assembled, repackaged): (Vec<_>, Vec<_>) = receipt
        .changed
        .iter()
        .cloned()
        .partition(|item| item.encoded_singleton != 0);
    if !assembled.is_empty() {
        events.push(item_event(
            &assembled,
            &[(IX_SINGLETON, Some(0))],
            descriptor,
            types,
            limits,
        )?);
    }
    if !repackaged.is_empty() {
        events.push(item_event(
            &repackaged,
            &[(IX_SINGLETON, Some(1))],
            descriptor,
            types,
            limits,
        )?);
    }
    for (item, previous) in &receipt.reduced {
        let previous = i64::try_from(*previous)?;
        events.push(item_event(
            std::slice::from_ref(item),
            &[(IX_STACK_SIZE, Some(previous))],
            descriptor,
            types,
            limits,
        )?);
    }
    if !receipt.created.is_empty() {
        events.push(item_event(
            &receipt.created,
            &[(IX_LOCATION, None), (IX_FLAG, None)],
            descriptor,
            types,
            limits,
        )?);
    }
    Ok(events)
}

enum RepairAction {
    Bind,
    Quote(Vec<u64>),
    /// The items and the ISK the pilot agreed to pay (00199:236-266).
    Repair(Vec<u64>, f64),
}
/// Target `repairSvc`: the stock Repackage menu calls it unbound, and the repair
/// shop window binds it per station (00199:19). A ship's quote is its hull and
/// armor damage as one row, and a row for each damaged module on it (00199:176-184);
/// `RepairItems` names the rows, charges what the pilot agreed to, at most the total,
/// and repairs that share of the damage. `DamageModules` stays unavailable.
pub struct RepairService {
    packaging: Arc<ItemPackaging>,
    storage: Storage,
    work: BlockingWork,
    types: Arc<InventoryTypeCatalog>,
    dogma: Arc<DogmaStaticCatalog>,
    live: Arc<crate::dogma_service::DogmaService>,
    hub: Arc<OutboundHub>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
/// One quoted item: its stored damage, the health that damage is out of and what
/// one unit of it costs in ISK.
struct QuoteLine {
    asked: u64,
    item_id: u64,
    type_id: u32,
    hull_damage: f64,
    armor_damage: f64,
    max_health: f64,
    isk_per_unit: f64,
}
/// The quote for a snapshot. The active hull's health is evaluated (skills and
/// fitting); another hull's is its type's. Health never reads below the damage.
fn quote_lines(
    snapshot: &RepairSnapshot,
    live: &crate::dogma_service::DogmaService,
    statics: &DogmaStaticCatalog,
) -> Result<Vec<QuoteLine>> {
    use crate::dogma_service::{ARMOR_HP_ATTRIBUTE, HP_ATTRIBUTE};
    let profile = &snapshot.profile;
    let (ship, character) = (profile.ship_item_id, profile.character_id);
    let active = live.effective_attributes(
        profile,
        &[(ship, HP_ATTRIBUTE), (ship, ARMOR_HP_ATTRIBUTE), (character, REPAIR_COST_MULTIPLIER_ATTRIBUTE)],
    )?;
    let multiplier = active[2];
    let base = |type_id: u32, attribute: u32| -> Result<f64> { Ok(statics.type_base_or_default(type_id, attribute)?.unwrap_or(0.0)) };
    snapshot
        .items
        .iter()
        .map(|item| {
            let health = if item.item_id == ship {
                active[0] + active[1]
            } else {
                base(item.type_id, HP_ATTRIBUTE)? + base(item.type_id, ARMOR_HP_ATTRIBUTE)?
            };
            let damage = item.hull_damage + item.armor_damage;
            let max_health = health.max(damage);
            let isk_per_unit = if max_health > 0.0 { item.base_price * multiplier / max_health } else { 0.0 };
            Ok(QuoteLine {
                asked: item.asked,
                item_id: item.item_id,
                type_id: item.type_id,
                hull_damage: item.hull_damage,
                armor_damage: item.armor_damage,
                max_health,
                isk_per_unit: if isk_per_unit.is_finite() { isk_per_unit.max(0.0) } else { 0.0 },
            })
        })
        .collect()
}
impl RepairService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        packaging: Arc<ItemPackaging>,
        storage: Storage,
        work: BlockingWork,
        types: Arc<InventoryTypeCatalog>,
        dogma: Arc<DogmaStaticCatalog>,
        live: Arc<crate::dogma_service::DogmaService>,
        hub: Arc<OutboundHub>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "repair marshal table mismatch"
        );
        Ok(Self {
            packaging,
            storage,
            work,
            types,
            dogma,
            live,
            hub,
            strings,
            limits,
        })
    }
    async fn repackage(
        &self,
        session: &LoginSession,
        g: &Graph,
        args: NodeId,
    ) -> Result<ServiceReply> {
        let Some(Value::Tuple(args)) = g.nodes.get(args) else {
            bail!("repair arguments")
        };
        ensure!(args.len() == 2, "repair argument count");
        let items = requested_items(g, args[0])?;
        let selected = session
            .selected_character()?
            .context("repackaging requires a selected character")?;
        Ok(match self.packaging.repackage(session, selected, items).await? {
            Some(rejection) => rejection,
            None => none_reply(),
        })
    }
    fn parse(&self, g: &Graph, method: NodeId, args: NodeId) -> Result<RepairAction> {
        let Some(Value::Tuple(args)) = g.nodes.get(args) else {
            bail!("repair arguments")
        };
        let items = |node: NodeId| -> Result<Vec<u64>> {
            let Some(Value::List(items)) = g.nodes.get(node) else {
                bail!("repair items")
            };
            ensure!(items.len() <= MAX_REPAIR_ITEMS, "too many repair items");
            items
                .iter()
                .map(|item| {
                    Ok(u64::try_from(crate::bulk_service::integer(
                        g.nodes.get(*item).context("repair item")?,
                    )?)?)
                })
                .collect()
        };
        let amount = |node: NodeId| -> Result<f64> {
            match g.nodes.get(node) {
                Some(Value::Float(value)) => Ok(*value),
                Some(other) => Ok(crate::bulk_service::integer(other)? as f64),
                None => bail!("repair amount"),
            }
        };
        match crate::bulk_service::ascii(g, method, &self.strings)? {
            b"GetDamageReports" if args.len() == 1 => Ok(RepairAction::Quote(items(args[0])?)),
            b"RepairItems" if args.len() == 2 => Ok(RepairAction::Repair(items(args[0])?, amount(args[1])?)),
            _ => bail!("unsupported repair method"),
        }
    }
    async fn perform(
        &self,
        session: &LoginSession,
        binding: &RepairBinding,
        action: RepairAction,
    ) -> Result<ServiceReply> {
        binding.validate(session, &self.storage)?;
        let (items, paid) = match action {
            RepairAction::Bind => return Ok(none_reply()),
            RepairAction::Quote(items) => (items, None),
            RepairAction::Repair(items, paid) => (items, Some(paid)),
        };
        let expected = binding.context.profile_arc();
        let request = StationServiceRequest {
            account_id: expected.account_id,
            character_id: expected.character_id,
            expected_context_revision: expected.context_revision,
            station_id: expected.docked_station()?,
            now_filetime: filetime_now()?,
        };
        if let Some(paid) = paid {
            let reply = self.repair(session, request, items, paid).await?;
            binding.validate(session, &self.storage)?;
            return Ok(reply);
        }
        let (storage, types, dogma, live, limits) = (
            self.storage.clone(),
            Arc::clone(&self.types),
            Arc::clone(&self.dogma),
            Arc::clone(&self.live),
            self.limits,
        );
        let (graph, guard) = self
            .work
            .submit(move || -> Result<_> {
                let snapshot = storage.repairable_items_snapshot(request, items)?;
                let lines = quote_lines(&snapshot, &live, &dogma)?;
                let graph = damage_reports(&lines, &types, limits)?;
                let (current, guard) = storage
                    .reserve_character_publication(request.account_id, request.character_id)?;
                ensure!(
                    current.data_revision == snapshot.profile.data_revision
                        && current.context_revision == request.expected_context_revision,
                    "repair quote context changed before publication"
                );
                Ok((Arc::new(graph), guard))
            })?
            .await??;
        binding.validate(session, &self.storage)?;
        Ok(ServiceReply::guarded_graph(graph, guard))
    }
    /// `RepairItems(itemIDs, amount)`: the quote again, then one storage commit that
    /// checks it, charges at most `paid` ISK and repairs. The pilot's balance and,
    /// for the active hull, godma's `damage` and `armorDamage` are updated; the
    /// window then asks for a fresh quote itself (00199:262-266).
    async fn repair(
        &self,
        session: &LoginSession,
        request: StationServiceRequest,
        items: Vec<u64>,
        paid: f64,
    ) -> Result<ServiceReply> {
        use crate::dogma_service::{ARMOR_DAMAGE_ATTRIBUTE, DAMAGE_ATTRIBUTE};
        if !paid.is_finite() || paid < 0.0 {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        }
        let paid_minor = (paid * 100.0).round().min(i64::MAX as f64) as i64;
        let identity = session.outbound_identity();
        let selected = SelectedIdentity {
            character_id: request.character_id,
            context_revision: request.expected_context_revision,
        };
        let character = request.character_id;
        let (storage, dogma, live, hub, limits) = (
            self.storage.clone(),
            Arc::clone(&self.dogma),
            Arc::clone(&self.live),
            Arc::clone(&self.hub),
            self.limits,
        );
        let outcome = self
            .work
            .submit(move || -> Result<std::result::Result<Option<Arc<SelectedEvent>>, StorageError>> {
                let snapshot = storage.repairable_items_snapshot(request, items)?;
                let ship = snapshot.profile.ship_item_id;
                let lines = quote_lines(&snapshot, &live, &dogma)?
                    .iter()
                    .filter(|line| line.asked == line.item_id)
                    .map(|line| RepairLine {
                        item_id: line.item_id,
                        hull_damage: line.hull_damage,
                        armor_damage: line.armor_damage,
                        minor_per_unit: line.isk_per_unit * 100.0,
                    })
                    .collect();
                let reserve = Arc::clone(&hub);
                let prepare = move |balance: i64| {
                    let event = crate::wallet_transfer_service::balance_event(character, balance, limits)
                        .map_err(|_| StorageError::Invalid("repair balance event"))?;
                    reserve
                        .try_reserve_characters_selected(&[character], (identity, selected), move |_| Ok(Arc::clone(&event)))
                        .map_err(|_| StorageError::PublicationBusy)
                };
                let commit = match storage.repair_ships(request, lines, paid_minor, prepare) {
                    Ok(commit) => commit,
                    Err(error) => return Ok(Err(error)),
                };
                if let Some(reservation) = commit.reservation {
                    reservation.commit();
                }
                let delta = |item_id, attribute_id, old_value, new_value| crucysian_storage::dogma::DogmaAttributeDelta { item_id, attribute_id, old_value, new_value };
                let mut deltas = Vec::new();
                for repair in &commit.repaired {
                    if repair.item_id == ship {
                        deltas.push(delta(ship, ARMOR_DAMAGE_ATTRIBUTE, repair.before.1, repair.after.1));
                    } else if !repair.fitted_to(ship) {
                        continue;
                    }
                    deltas.push(delta(repair.item_id, DAMAGE_ATTRIBUTE, repair.before.0, repair.after.0));
                }
                Ok(Ok(crate::dogma_service::attribute_changes_event(character, live.sim_time_now()?, &deltas, limits)?))
            })?
            .await??;
        match outcome {
            Ok(changes) => {
                if let Some(event) = changes {
                    self.hub.notify_online(&[character], &event);
                }
                Ok(none_reply())
            }
            Err(StorageError::InsufficientIsk { balance_minor, amount_minor }) => Ok(ServiceReply::user_error(UserError::new(
                UserErrorCode::NotEnoughMoney,
                UserErrorArgs::InsufficientIsk { balance_minor, amount_minor },
            )?)),
            Err(StorageError::Invalid(_) | StorageError::NotFound | StorageError::Conflict(_)) => {
                Ok(ServiceReply::public_error(PublicError::BadRequest))
            }
            Err(error) => Err(error.into()),
        }
    }
    async fn service(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> Result<ServiceReply> {
        let g = request.graph();
        let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
        if method == b"UnasembleItems" {
            return self.repackage(session, g, request.args()).await;
        }
        let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
            bail!("repair binding arguments")
        };
        ensure!(args.len() == 2, "repair binding arity");
        let binding = RepairBinding::from_session(session)?;
        ensure!(
            crate::bulk_service::integer(g.nodes.get(args[0]).context("repair station")?)?
                == i64::try_from(binding.context.profile().docked_station()?)?,
            "repair binding must name the current station"
        );
        match method {
            b"MachoResolveObject" => Ok(ServiceReply::graph(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
            }))),
            b"MachoBindObject" => {
                let action = if matches!(g.nodes.get(args[1]), Some(Value::None)) {
                    RepairAction::Bind
                } else {
                    let call = request.nested_call(args[1], &self.strings)?;
                    self.parse(call.graph(), call.method(), call.args())?
                };
                let reply = self.perform(session, &binding, action).await?;
                let ReplyBody::Graph(base) = &reply.body else {
                    return Ok(reply);
                };
                let pending = session.bound_objects().reserve_cached(
                    binding.cache_key(),
                    Arc::new(SessionBinding::Repair(RepairBinding::from_session(session)?)),
                    session.next_bound_reference_id(filetime_now()?)?,
                )?;
                let batch = PendingBoundBatch::new(vec![pending])?;
                let mut graph = (**base).clone();
                let result = graph.root;
                let (object, id) = batch.references().next().context("repair reference")?;
                let object_node = graph.nodes.len();
                graph
                    .nodes
                    .push(Value::Bytes(object.to_string().into_bytes()));
                let id_node = graph.nodes.len();
                graph.nodes.push(Value::Int(i64::try_from(id)?));
                let overlay = build_reference(
                    &graph,
                    object_node,
                    None,
                    id_node,
                    &self.strings,
                    self.limits,
                    8,
                )?;
                graph.nodes.extend(overlay.nodes);
                graph.root = graph.nodes.len();
                graph.nodes.push(Value::Tuple(vec![overlay.root, result]));
                encode_legacy(&graph, self.limits)?;
                let mut bound = ServiceReply::bound(Arc::new(graph), batch)?;
                bound._hold = reply._hold;
                Ok(bound)
            }
            _ => bail!("unsupported repair service method"),
        }
    }
}
fn none_reply() -> ServiceReply {
    ServiceReply::graph(Arc::new(Graph {
        root: 0,
        nodes: vec![Value::None],
    }))
}
/// `{itemID: KeyVal(quote=[KeyVal(...)])}` as the shop window reads it (00199:176).
fn damage_reports(
    items: &[QuoteLine],
    types: &InventoryTypeCatalog,
    limits: Limits,
) -> Result<Graph> {
    fn keyval(g: &mut Graph, fields: Vec<(&[u8], Value)>) -> NodeId {
        let mut entries = Vec::with_capacity(fields.len());
        for (name, value) in fields {
            let key = g.nodes.len();
            g.nodes.push(Value::Bytes(name.to_vec()));
            let value_node = g.nodes.len();
            g.nodes.push(value);
            entries.push((key, value_node));
        }
        let class = g.nodes.len();
        g.nodes.push(Value::Bytes(b"util.KeyVal".to_vec()));
        let state = g.nodes.len();
        g.nodes.push(Value::Dict(entries));
        let item = g.nodes.len();
        g.nodes.push(Value::Instance { class, state });
        item
    }
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut reports = Vec::with_capacity(items.len());
    let mut quotes_of = std::collections::BTreeMap::<u64, Vec<NodeId>>::new();
    for item in items {
        let facts = types.classify(u64::from(item.type_id))?;
        let quote = keyval(
            &mut graph,
            vec![
                (b"itemID", Value::Int(i64::try_from(item.item_id)?)),
                (b"typeID", Value::Int(i64::from(item.type_id))),
                (b"groupID", Value::Int(i64::from(facts.group_id))),
                (b"categoryID", Value::Int(i64::from(facts.category_id))),
                (b"damage", Value::Float(item.hull_damage + item.armor_damage)),
                (b"maxHealth", Value::Float(item.max_health)),
                (b"costToRepairOneUnitOfDamage", Value::Float(item.isk_per_unit)),
            ],
        );
        quotes_of.entry(item.asked).or_default().push(quote);
    }
    for (asked, rows) in quotes_of {
        let quotes = graph.nodes.len();
        graph.nodes.push(Value::List(rows));
        let report = {
            let key = graph.nodes.len();
            graph.nodes.push(Value::Bytes(b"quote".to_vec()));
            let class = graph.nodes.len();
            graph.nodes.push(Value::Bytes(b"util.KeyVal".to_vec()));
            let state = graph.nodes.len();
            graph.nodes.push(Value::Dict(vec![(key, quotes)]));
            let node = graph.nodes.len();
            graph.nodes.push(Value::Instance { class, state });
            node
        };
        let id = graph.nodes.len();
        graph.nodes.push(Value::Int(i64::try_from(asked)?));
        reports.push((id, report));
    }
    graph.root = graph.nodes.len();
    graph.nodes.push(Value::Dict(reports));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
/// `{stationID: [(itemID, locationID), ...]}` (target 00803:5131-5147).
fn requested_items(g: &Graph, node: NodeId) -> Result<Vec<RepackageItem>> {
    let Some(Value::Dict(stations)) = g.nodes.get(node) else {
        bail!("repackage stations")
    };
    let number = |node: NodeId| -> Result<u64> {
        Ok(u64::try_from(crate::bulk_service::integer(
            g.nodes.get(node).context("repackage number")?,
        )?)?)
    };
    let mut items = Vec::new();
    for &(station, entries) in stations {
        let station_id = number(station)?;
        let Some(Value::List(entries)) = g.nodes.get(entries) else {
            bail!("repackage items")
        };
        for &entry in entries {
            let Some(Value::Tuple(pair)) = g.nodes.get(entry) else {
                bail!("repackage item")
            };
            ensure!(pair.len() == 2, "repackage item shape");
            ensure!(
                number(pair[1])? == station_id,
                "repackage location differs from its station"
            );
            items.push(RepackageItem {
                station_id,
                item_id: number(pair[0])?,
            });
        }
    }
    ensure!(items.len() <= MAX_REQUEST_ITEMS, "too many items to repackage");
    items.sort_unstable();
    items.dedup();
    Ok(items)
}
impl ServiceHandler for RepairService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("repair service requires reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move { self.service(session, request).await })
    }
}
impl BoundService for RepairService {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let SessionBinding::Repair(binding) = binding else {
                return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
            };
            let g = request.graph();
            match crate::bulk_service::ascii(g, request.method(), &self.strings)? {
                b"UnasembleItems" => self.repackage(session, g, request.args()).await,
                b"DamageModules" => Ok(ServiceReply::public_error(PublicError::Unavailable)),
                _ => {
                    let action = self.parse(g, request.method(), request.args())?;
                    self.perform(session, binding, action).await
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_repackage_arguments_keep_only_matching_station_items() -> Result<()> {
        let graph = Graph {
            root: 0,
            nodes: vec![
                Value::Dict(vec![(1, 2)]),
                Value::Int(60_000_361),
                Value::List(vec![3, 4]),
                Value::Tuple(vec![5, 1]),
                Value::Tuple(vec![5, 1]),
                Value::Int(100_006_439),
            ],
        };
        assert_eq!(
            requested_items(&graph, 0)?,
            vec![RepackageItem {
                station_id: 60_000_361,
                item_id: 100_006_439,
            }]
        );
        let mismatch = Graph {
            root: 0,
            nodes: vec![
                Value::Dict(vec![(1, 2)]),
                Value::Int(60_000_361),
                Value::List(vec![3]),
                Value::Tuple(vec![4, 4]),
                Value::Int(100_006_439),
            ],
        };
        assert!(requested_items(&mismatch, 0).is_err());
        Ok(())
    }
}

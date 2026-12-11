//! Moving, merging and splitting a pilot's stacks. Every chunk is one writer turn
//! on a bounded worker with its notification reserved before commit, so one
//! pilot's huge selection yields between chunks and cannot stall anyone else.
use crate::{
    blocking_work::BlockingWork,
    character_details::CurrencyMinor,
    dogma_service::DogmaService,
    inventory_descriptor::InventoryDescriptorService,
    item_packaging_service::{IX_FLAG, IX_LOCATION, IX_OWNER, IX_STACK_SIZE, ItemPackaging, item_event},
    login::LoginSession,
    outbound::{OutboundHub, SelectedEvent, SelectedIdentity},
    service_registry::ServiceReply,
    skills_service::SkillUpdateWake,
    static_catalog::InventoryTypeCatalog,
};
use anyhow::Result;
use crucysian_domain::clock::filetime_now;
use crucysian_protocol::{
    Graph, Limits, Value,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
};
use crucysian_storage::{
    CharacterStateSnapshot, Error as StorageError, Storage,
    aurum_conversion::{AurumReceipt, AurumSource},
    character_services::AUR_MINOR_UNITS_PER_UNIT,
    inventory::InventoryItem,
    item_moves::{
        self, ItemMerge, ItemMove, MOVE_CHUNK_ITEMS, MoveReceipt, MoveRejection, MoveRequest, MoveTarget,
        SPACE_CUSTODY_CHUNK_ITEMS,
    },
    space_cargo::{JettisonInto, JettisonPlan},
};
use crate::space::system::{JettisonSite, Reach, containers::CARGO_TRANSFER_RANGE};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

const MAX_REQUEST_ITEMS: usize = 65_536;
const CHUNK_DEADLINE: Duration = Duration::from_secs(10);
const FENCE_RETRY: Duration = Duration::from_millis(50);

#[derive(Clone)]
enum Chunk {
    Move(Vec<ItemMove>),
    Merge(u64, Vec<ItemMerge>),
    Split { item: u64, quantity: u64 },
    /// A jettison's stacks, into a new can or the one its first chunk made.
    Jettison(JettisonPlan),
}

/// What one committed chunk left: the items where they were asked to go, and a
/// jettison's new can.
struct Placed {
    items: Vec<u64>,
    can: Option<u64>,
}

/// Fixed text for a jettison into a system already holding all the containers it
/// may: the client's table has no key for it.
const SYSTEM_FULL_TEXT: &str = "This solar system cannot hold any more containers.";

/// A move finished with these items standing where they were asked to go.
pub(crate) type MoveOutcome = std::result::Result<Vec<u64>, ServiceReply>;

pub struct ItemMoves {
    storage: Storage,
    work: BlockingWork,
    descriptor: Arc<InventoryDescriptorService>,
    types: Arc<InventoryTypeCatalog>,
    hub: Arc<OutboundHub>,
    updates: Arc<dyn SkillUpdateWake>,
    dogma: Arc<DogmaService>,
    packaging: Arc<ItemPackaging>,
    limits: Limits,
    /// Moves into or out of a fitting slot are fitting changes.
    fitting: Arc<crate::fitting::FittingService>,
}
impl ItemMoves {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        descriptor: Arc<InventoryDescriptorService>,
        types: Arc<InventoryTypeCatalog>,
        hub: Arc<OutboundHub>,
        updates: Arc<dyn SkillUpdateWake>,
        dogma: Arc<DogmaService>,
        packaging: Arc<ItemPackaging>,
        limits: Limits,
    ) -> Self {
        let fitting = Arc::new(crate::fitting::FittingService::new(
            storage.clone(),
            work.clone(),
            Arc::clone(&dogma),
            Arc::clone(&descriptor),
            Arc::clone(&types),
            Arc::clone(&hub),
            Arc::clone(&updates),
            limits,
        ));
        Self {
            storage,
            work,
            descriptor,
            types,
            hub,
            updates,
            dogma,
            packaging,
            limits,
            fitting,
        }
    }
    pub(crate) fn fitting(&self) -> Arc<crate::fitting::FittingService> {
        Arc::clone(&self.fitting)
    }
    /// `DestroyFitting(rigID)` on the active ship (00416:552-556).
    pub(crate) async fn destroy_fitting(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        item: u64,
    ) -> Result<MoveOutcome> {
        self.fitting
            .execute(session, expected, crate::fitting::FitRequest::DestroyRig { item })
            .await
    }

    pub(crate) async fn assemble_container(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        item: u64,
    ) -> Result<Option<ServiceReply>> {
        self.packaging
            .assemble_container(session, Arc::clone(expected), item)
            .await
    }

    /// Names a ship or container, and tells the client's location cache the same
    /// name in the commit, since the stock menu reads it straight back (00803:5782).
    pub(crate) async fn set_label(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        item: u64,
        label: String,
    ) -> Result<Option<ServiceReply>> {
        let identity = session.outbound_identity();
        let selected = SelectedIdentity {
            character_id: expected.character_id,
            context_revision: expected.context_revision,
        };
        let deadline = tokio::time::Instant::now() + CHUNK_DEADLINE;
        loop {
            if !session
                .selected_character()?
                .is_some_and(|current| Arc::ptr_eq(&current, expected))
            {
                return Ok(Some(ServiceReply::public_error(PublicError::Busy)));
            }
            let capacity_revision = self.hub.capacity_revision();
            let request = move_request(expected, &self.dogma.dependencies().clock)?;
            let (storage, hub, label) = (
                self.storage.clone(),
                Arc::clone(&self.hub),
                label.clone(),
            );
            let outcome = self
                .work
                .submit(move || -> crucysian_storage::Result<()> {
                    let name = label.trim().to_owned();
                    let reservation = storage.set_item_label(request, item, label, move |at| {
                        let event = location_event(item, &name, at).map_err(|_| {
                            StorageError::Invalid("item label notification failed")
                        })?;
                        hub.try_reserve_selected_at(identity, selected, &[event])
                            .map_err(|_| StorageError::PublicationBusy)
                    })?;
                    reservation.commit();
                    Ok(())
                })?
                .await?;
            match outcome {
                Ok(()) => return Ok(None),
                Err(StorageError::PublicationBusy) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Ok(Some(ServiceReply::public_error(PublicError::Busy)));
                    }
                    let _ = tokio::time::timeout(
                        FENCE_RETRY,
                        self.hub.wait_capacity_change(capacity_revision),
                    )
                    .await;
                }
                Err(error) => return Ok(Some(storage_reply(error)?)),
            }
        }
    }

    pub(crate) async fn move_items(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        target: MoveTarget,
        moves: Vec<ItemMove>,
    ) -> Result<MoveOutcome> {
        if moves.len() > MAX_REQUEST_ITEMS {
            return Ok(Err(ServiceReply::public_error(PublicError::BadRequest)));
        }
        if moves.len() <= MOVE_CHUNK_ITEMS
            && let Some(fitting) = self.fitting.route(expected, target, &moves).await?
        {
            return match fitting {
                Ok(request) => self.fitting.execute(session, expected, request).await,
                Err(reply) => Ok(Err(reply)),
            };
        }
        let mut placed = Vec::with_capacity(moves.len());
        for chunk in moves.chunks(chunk_items(expected)) {
            match self
                .run_chunk(session, expected, target, Chunk::Move(chunk.to_vec()))
                .await?
            {
                Ok(items) => placed.extend(items),
                Err(reply) => return Ok(Err(reply)),
            }
            tokio::task::yield_now().await;
        }
        Ok(Ok(placed))
    }

    pub(crate) async fn merge_items(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        target: MoveTarget,
        source_container: u64,
        merges: Vec<ItemMerge>,
    ) -> Result<MoveOutcome> {
        if merges.len() > MAX_REQUEST_ITEMS {
            return Ok(Err(ServiceReply::public_error(PublicError::BadRequest)));
        }
        for chunk in merges.chunks(chunk_items(expected)) {
            if let Err(reply) = self
                .run_chunk(
                    session,
                    expected,
                    target,
                    Chunk::Merge(source_container, chunk.to_vec()),
                )
                .await?
            {
                return Ok(Err(reply));
            }
            tokio::task::yield_now().await;
        }
        Ok(Ok(Vec::new()))
    }

    pub(crate) async fn stack_all(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        target: MoveTarget,
    ) -> Result<MoveOutcome> {
        let request = move_request(expected, &self.dogma.dependencies().clock)?;
        let storage = self.storage.clone();
        let planned = self
            .work
            .submit(move || storage.stack_all_plan(request, target))?
            .await?;
        match planned {
            Ok((source, merges)) => {
                self.merge_items(session, expected, target, source, merges)
                    .await
            }
            Err(error) => Ok(Err(storage_reply(error)?)),
        }
    }

    /// `ship.Jettison(itemIDs)` (00803:5220-5230; the reply is not read): the
    /// stacks out of the active ship's cargo into a new can at the ship,
    /// a chunk at a time, the first making the can.
    pub(crate) async fn jettison(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        items: Vec<u64>,
    ) -> Result<std::result::Result<(), ServiceReply>> {
        if items.is_empty() {
            return Ok(Err(ServiceReply::user_error(UserError::new(
                UserErrorCode::Named("NothingToJettison"),
                UserErrorArgs::None,
            )?)));
        }
        if items.len() > MAX_REQUEST_ITEMS {
            return Ok(Err(ServiceReply::public_error(PublicError::BadRequest)));
        }
        let Some(space) = self.dogma.space() else {
            return Ok(Err(ServiceReply::public_error(PublicError::Unavailable)));
        };
        let position = match space.jettison_site(expected).await? {
            Some(JettisonSite::At(position)) => position,
            Some(JettisonSite::Full) => {
                return Ok(Err(ServiceReply::user_error(UserError::new(
                    UserErrorCode::CustomInfo,
                    UserErrorArgs::Info(SYSTEM_FULL_TEXT),
                )?)));
            }
            Some(JettisonSite::Cloaked) => return Ok(Err(cloaked()?)),
            Some(JettisonSite::NotHere) | None => return Ok(Err(ServiceReply::public_error(PublicError::Busy))),
        };
        let mut into = JettisonInto::NewCan { position };
        let mut target = MoveTarget::Item { item_id: expected.ship_item_id, flag: None, capacity: None };
        for chunk in items.chunks(SPACE_CUSTODY_CHUNK_ITEMS) {
            let plan = JettisonPlan { items: chunk.to_vec(), into };
            match self.run_chunk_placed(session, expected, target, Chunk::Jettison(plan)).await? {
                Ok(Placed { can: Some(can), .. }) => {
                    into = JettisonInto::Can(can);
                    target = MoveTarget::Item { item_id: can, flag: None, capacity: None };
                }
                Ok(_) => {}
                Err(reply) => return Ok(Err(reply)),
            }
            tokio::task::yield_now().await;
        }
        Ok(Ok(()))
    }

    pub(crate) async fn split_stack(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        item: u64,
        quantity: u64,
    ) -> Result<MoveOutcome> {
        self.run_chunk(
            session,
            expected,
            MoveTarget::Hangar,
            Chunk::Split { item, quantity },
        )
        .await
    }

    /// PLEX or tokens into AUR, stack chunks at a time. A refusal part way keeps
    /// the units already converted, which the wallet and hangar both show.
    pub(crate) async fn convert_to_aurum(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        source: AurumSource,
        stacks: Vec<u64>,
        quantity: u64,
    ) -> Result<std::result::Result<u64, ServiceReply>> {
        if stacks.len() > MAX_REQUEST_ITEMS || quantity == 0 {
            return Ok(Err(ServiceReply::public_error(PublicError::BadRequest)));
        }
        let identity = session.outbound_identity();
        let selected = SelectedIdentity {
            character_id: expected.character_id,
            context_revision: expected.context_revision,
        };
        let (mut converted, mut remaining) = (0, quantity);
        for chunk in stacks.chunks(MOVE_CHUNK_ITEMS) {
            let deadline = tokio::time::Instant::now() + CHUNK_DEADLINE;
            loop {
                if !session
                    .selected_character()?
                    .is_some_and(|current| Arc::ptr_eq(&current, expected))
                {
                    return Ok(Err(ServiceReply::public_error(PublicError::Busy)));
                }
                let capacity_revision = self.hub.capacity_revision();
                let request = move_request(expected, &self.dogma.dependencies().clock)?;
                let (storage, hub, descriptor, types, limits, stacks) = (
                    self.storage.clone(),
                    Arc::clone(&self.hub),
                    Arc::clone(&self.descriptor),
                    Arc::clone(&self.types),
                    self.limits,
                    chunk.to_vec(),
                );
                let outcome = self
                    .work
                    .submit(move || -> crucysian_storage::Result<u64> {
                        let commit = storage.convert_to_aurum(
                            request,
                            source,
                            stacks,
                            remaining,
                            move |receipt: &AurumReceipt| {
                                let events = aurum_events(
                                    receipt,
                                    selected.character_id,
                                    &descriptor,
                                    &types,
                                    limits,
                                )
                                .map_err(|_| {
                                    StorageError::Invalid("AUR conversion notification failed")
                                })?;
                                hub.try_reserve_selected_at(identity, selected, &events)
                                    .map_err(|_| StorageError::PublicationBusy)
                            },
                        )?;
                        commit.reservation.commit();
                        Ok(commit.receipt.units)
                    })?
                    .await?;
                match outcome {
                    Ok(units) => {
                        converted += units;
                        remaining -= units;
                        break;
                    }
                    Err(StorageError::PublicationBusy) => {
                        if tokio::time::Instant::now() >= deadline {
                            return Ok(Err(ServiceReply::public_error(PublicError::Busy)));
                        }
                        let _ = tokio::time::timeout(
                            FENCE_RETRY,
                            self.hub.wait_capacity_change(capacity_revision),
                        )
                        .await;
                    }
                    Err(error) => return Ok(Err(storage_reply(error)?)),
                }
            }
            if remaining == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok(Ok(converted))
    }

    /// Whether this item opens as a container for the pilot, as a reply if not.
    pub(crate) async fn check_reachable(
        &self,
        expected: &Arc<CharacterStateSnapshot>,
        item: u64,
    ) -> Result<Option<ServiceReply>> {
        // A container standing in space opens only within loot range.
        let target = MoveTarget::Item { item_id: item, flag: None, capacity: None };
        let (reached, _) = match self.space_reach(expected, target, &Chunk::Split { item, quantity: 0 }).await? {
            Ok(reach) => reach,
            Err(reply) => return Ok(Some(reply)),
        };
        let request = MoveRequest { reached, ..move_request(expected, &self.dogma.dependencies().clock)? };
        let storage = self.storage.clone();
        match self
            .work
            .submit(move || storage.reachable_container(request, item))?
            .await?
        {
            Ok(()) => Ok(None),
            Err(error) => Ok(Some(storage_reply(error)?)),
        }
    }

    /// An NPC wreck within the pilot's reach: its type and owner.
    /// None for any other ID, which `check_reachable` then answers.
    pub(crate) async fn transient_wreck(&self, expected: &CharacterStateSnapshot, item: u64) -> Result<Option<(u32, u64)>> {
        let transient = i64::try_from(item).is_ok_and(|item| crucysian_domain::ids::SPACE_TRANSIENT.contains(&item));
        let Some(space) = self.dogma.space().filter(|_| transient && expected.is_in_space()) else {
            return Ok(None);
        };
        Ok(match space.reach(expected, [item, 0]).await? {
            Some([Reach::Transient { type_id, owner }, _]) => Some((type_id, owner)),
            _ => None,
        })
    }

    async fn run_chunk(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        target: MoveTarget,
        chunk: Chunk,
    ) -> Result<MoveOutcome> {
        Ok(self.run_chunk_placed(session, expected, target, chunk).await?.map(|placed| placed.items))
    }

    async fn run_chunk_placed(
        &self,
        session: &LoginSession,
        expected: &Arc<CharacterStateSnapshot>,
        mut target: MoveTarget,
        chunk: Chunk,
    ) -> Result<std::result::Result<Placed, ServiceReply>> {
        let identity = session.outbound_identity();
        let selected = SelectedIdentity {
            character_id: expected.character_id,
            context_revision: expected.context_revision,
        };
        let deadline = tokio::time::Instant::now() + CHUNK_DEADLINE;
        let (reached, cargo_capacity) = match self.space_reach(expected, target, &chunk).await? {
            Ok(reach) => reach,
            Err(reply) => return Ok(Err(reply)),
        };
        let jettison_position = match &chunk {
            Chunk::Jettison(JettisonPlan { into: JettisonInto::NewCan { position }, .. }) => Some(*position),
            _ => None,
        };
        loop {
            let current = session.selected_character()?;
            if !current.is_some_and(|current| Arc::ptr_eq(&current, expected)) {
                return Ok(Err(ServiceReply::public_error(PublicError::Busy)));
            }
            let capacity_revision = self.hub.capacity_revision();
            let request = MoveRequest { reached, cargo_capacity, ..move_request(expected, &self.dogma.dependencies().clock)? };
            let (storage, hub, descriptor, types, limits, attempt) = (
                self.storage.clone(),
                Arc::clone(&self.hub),
                Arc::clone(&self.descriptor),
                Arc::clone(&self.types),
                self.limits,
                chunk.clone(),
            );
            let in_space = if expected.is_in_space() {
                self.dogma.space().map(|space| (space, Arc::clone(expected)))
            } else {
                None
            };
            let outcome = self
                .work
                .submit(move || -> crucysian_storage::Result<Placed> {
                    // The chunk's events are encoded once, for the mover and for colleagues.
                    let built: Arc<std::sync::OnceLock<Vec<Arc<SelectedEvent>>>> = Arc::default();
                    let prepare = {
                        let (hub, descriptor, types, built) = (
                            Arc::clone(&hub),
                            Arc::clone(&descriptor),
                            Arc::clone(&types),
                            Arc::clone(&built),
                        );
                        move |receipt: &MoveReceipt| {
                            let events = move_events(receipt, &descriptor, &types, limits)
                                .map_err(|error| {
                                    eprintln!("item move notification failed: {error:#}");
                                    StorageError::Invalid("item move notification failed")
                                })?;
                            let reservation = hub
                                .try_reserve_selected_at(identity, selected, &events)
                                .map_err(|_| StorageError::PublicationBusy)?;
                            let _ = built.set(events);
                            Ok(reservation)
                        }
                    };
                    let commit = match attempt {
                        Chunk::Move(moves) => storage.move_items(request, target, moves, prepare)?,
                        Chunk::Merge(source, merges) => {
                            storage.merge_items(request, target, source, merges, prepare)?
                        }
                        Chunk::Split { item, quantity } => {
                            storage.split_stack(request, item, quantity, prepare)?
                        }
                        Chunk::Jettison(plan) => storage.commit_jettison(request, plan, prepare)?,
                    };
                    commit.reservation.commit();
                    // The same change, for colleagues with this hangar open.
                    if !commit.receipt.peers.is_empty()
                        && let Some(events) = built.get()
                    {
                        for event in events {
                            hub.notify_online(&commit.receipt.peers, event);
                        }
                    }
                    // Taking something back out of a trade means both must look again.
                    if let Some((container, traders)) = commit.receipt.trade_reset {
                        let reset = crate::wire::Out::Tuple(vec![
                            "StateToggle".into(),
                            container.into(),
                            crate::wire::Out::List(vec![false.into(), false.into()]),
                        ]);
                        if let Ok(graph) = reset.graph(limits) {
                            let event = Arc::new(SelectedEvent { name: "OnTrade", arguments: Arc::new(graph) });
                            hub.notify_online(&traders.map(|who| who as u64), &event);
                        }
                    }
                    let items = placed_items(&commit.receipt);
                    let can = commit.receipt.jettisoned.map(|can| can.item_id);
                    if let Some((space, profile)) = in_space {
                        if let Err(error) = space.custody_blocking(&profile, commit.receipt.space) {
                            eprintln!("space: container custody for {} not told: {error:#}", profile.character_id);
                        }
                        if let Some((can, position)) = commit.receipt.jettisoned.zip(jettison_position)
                            && let Err(error) = space.jettisoned_blocking(&profile, can, position)
                        {
                            eprintln!("space: jettisoned can of {} not shown: {error:#}", profile.character_id);
                        }
                    }
                    Ok(Placed { items, can })
                })?
                .await?;
            match outcome {
                Ok(placed) => return Ok(Ok(placed)),
                Err(StorageError::MoveRejected(rejection @ MoveRejection::NotEnoughSpace {
                    capacity,
                    location,
                    flag: full,
                    ..
                })) => {
                    // Only the hull the pilot sits in carries effects, and a move
                    // that fits its type needs no evaluation at all.
                    let evaluated = match target {
                        MoveTarget::Item {
                            item_id,
                            flag,
                            capacity: None,
                        } if item_id == expected.ship_item_id && location == item_id => {
                            let (dogma, profile) = (Arc::clone(&self.dogma), Arc::clone(expected));
                            let attribute = hold_capacity_attribute(full);
                            let evaluated = self
                                .work
                                .submit(move || dogma.effective_ship_attribute(&profile, attribute))?
                                .await?;
                            match evaluated {
                                Ok(value) if value > capacity => Some((item_id, flag, value)),
                                Ok(_) => None,
                                Err(_) => {
                                    return Ok(Err(ServiceReply::public_error(PublicError::Busy)));
                                }
                            }
                        }
                        _ => None,
                    };
                    if let Some((item_id, flag, value)) = evaluated {
                        target = MoveTarget::Item {
                            item_id,
                            flag,
                            capacity: Some(value),
                        };
                        continue;
                    }
                    return Ok(Err(rejection_reply(rejection)?));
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
                        return Ok(Err(ServiceReply::public_error(PublicError::Busy)));
                    }
                }
                Err(StorageError::PublicationBusy) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Ok(Err(ServiceReply::public_error(PublicError::Busy)));
                    }
                    let _ = tokio::time::timeout(
                        FENCE_RETRY,
                        self.hub.wait_capacity_change(capacity_revision),
                    )
                    .await;
                }
                Err(error) => return Ok(Err(storage_reply(error)?)),
            }
        }
    }
}

impl ItemMoves {
    /// In space, the containers standing in the system that this chunk puts into or
    /// takes from, once its system confirms the ship reaches them;
    /// a take bound anywhere but the cargo passes through it, so
    /// the hull's evaluated cargo capacity comes with it.
    async fn space_reach(
        &self,
        expected: &Arc<CharacterStateSnapshot>,
        target: MoveTarget,
        chunk: &Chunk,
    ) -> Result<std::result::Result<([u64; 2], Option<f64>), ServiceReply>> {
        let ship = expected.ship_item_id;
        let put = match target {
            MoveTarget::Item { item_id, .. } if item_id != ship => item_id,
            _ => 0,
        };
        let take = match chunk {
            Chunk::Move(moves) => moves.first().map_or(0, |m| m.source_id),
            Chunk::Merge(source, _) => *source,
            Chunk::Split { .. } | Chunk::Jettison(_) => 0,
        };
        let take = if take == ship || take == put { 0 } else { take };
        let Some(space) = self.dogma.space().filter(|_| expected.is_in_space() && (put != 0 || take != 0)) else {
            return Ok(Ok(([0; 2], None)));
        };
        let Some(found) = space.reach(expected, [put, take]).await? else {
            return Ok(Ok(([0; 2], None)));
        };
        let mut reached = [0; 2];
        for (slot, (container, reach)) in [put, take].into_iter().zip(found).enumerate() {
            match reach {
                Reach::InRange => reached[slot] = container,
                Reach::NotInSpace => {}
                Reach::TooFar(_) => {
                    // `NotCloseEnoughToLoot {maxdist}`.
                    return Ok(Err(ServiceReply::user_error(UserError::new(
                        UserErrorCode::Named("NotCloseEnoughToLoot"),
                        UserErrorArgs::Count { name: "maxdist", value: CARGO_TRANSFER_RANGE as i64 },
                    )?)));
                }
                Reach::Cloaked => return Ok(Err(cloaked()?)),
                // Expired and being destroyed.
                Reach::Retiring { jetcan: true, .. } => {
                    return Ok(Err(ServiceReply::user_error(UserError::new(
                        UserErrorCode::Named("CargoContainerImploding"),
                        UserErrorArgs::None,
                    )?)));
                }
                Reach::Retiring { jetcan: false, type_id } => {
                    return Ok(Err(rejection_reply(MoveRejection::ContainerGone { type_id })?));
                }
                // An NPC wreck takes nothing; it holds nothing to
                // take either, which storage answers.
                Reach::Transient { .. } if slot == 0 => return Ok(Err(rejection_reply(MoveRejection::IntoWreck)?)),
                Reach::Transient { .. } | Reach::Unopened => {}
            }
        }
        let into_cargo = matches!(target, MoveTarget::Item { item_id, flag: None | Some(crucysian_domain::flags::CARGO), .. } if item_id == ship);
        let cargo_capacity = if reached[1] != 0 && !into_cargo {
            let (dogma, profile) = (Arc::clone(&self.dogma), Arc::clone(expected));
            let evaluated = self
                .work
                .submit(move || dogma.effective_ship_attribute(&profile, item_moves::CARGO_CAPACITY_ATTRIBUTE))?
                .await?;
            match evaluated {
                Ok(capacity) => Some(capacity),
                Err(_) => return Ok(Err(ServiceReply::public_error(PublicError::Busy))),
            }
        } else {
            None
        };
        Ok(Ok((reached, cargo_capacity)))
    }
}

/// The storage request of a pilot's move, at this moment of wall and simulation time.
pub(crate) fn move_request(
    expected: &CharacterStateSnapshot,
    clock: &crucysian_domain::simulation_clock::SimulationClock,
) -> Result<MoveRequest> {
    Ok(MoveRequest {
        account_id: expected.account_id,
        character_id: expected.character_id,
        expected_context_revision: expected.context_revision,
        station_id: expected.station_id,
        now_filetime: filetime_now()?,
        at_sim_time: clock.now()?,
        reached: [0; 2],
        cargo_capacity: None,
    })
}
/// Stacks per writer turn: in space a move may cross a hull or can and write
/// audit rows, so it takes the smaller chunk.
fn chunk_items(expected: &CharacterStateSnapshot) -> usize {
    if expected.is_in_space() { SPACE_CUSTODY_CHUNK_ITEMS } else { MOVE_CHUNK_ITEMS }
}
/// The attribute that sizes a hull's hold: the drone bay's own, or the cargo's.
fn hold_capacity_attribute(flag: u32) -> u32 {
    match flag {
        crucysian_domain::flags::DRONE_BAY => item_moves::DRONE_CAPACITY_ATTRIBUTE,
        crucysian_domain::flags::SPECIALIZED_ORE_HOLD => item_moves::ORE_HOLD_CAPACITY_ATTRIBUTE,
        _ => item_moves::CARGO_CAPACITY_ATTRIBUTE,
    }
}
fn placed_items(receipt: &MoveReceipt) -> Vec<u64> {
    receipt
        .moved
        .iter()
        .map(|moved| moved.item.item.id)
        .chain(receipt.created.iter().map(|item| item.item.id))
        .collect()
}
/// The reply a storage refusal becomes. Anything unexpected stays an error.
pub(crate) fn storage_reply(error: StorageError) -> Result<ServiceReply> {
    Ok(match error {
        StorageError::MoveRejected(rejection) => rejection_reply(rejection)?,
        StorageError::Invalid(_) => ServiceReply::public_error(PublicError::BadRequest),
        StorageError::NotFound => ServiceReply::public_error(PublicError::PermissionDenied),
        StorageError::Conflict(_) => ServiceReply::public_error(PublicError::Busy),
        StorageError::Refused(code) => ServiceReply::user_error(UserError::new(
            UserErrorCode::Named(code),
            UserErrorArgs::Reason("Your roles do not allow that here."),
        )?),
        error => return Err(error.into()),
    })
}
/// Fixed text for putting anything into a wreck: the client's table has no key for
/// it (`CustomInfo`).
const INTO_WRECK_TEXT: &str = "Nothing can be placed in a wreck.";
pub(crate) fn rejection_reply(rejection: MoveRejection) -> Result<ServiceReply> {
    use crucysian_protocol::exceptions::{MessageParam as P, MessageParams};
    let with = |code, params: &[(&'static str, P)]| -> Result<ServiceReply> {
        Ok(ServiceReply::user_error(UserError::new(code, UserErrorArgs::Params(MessageParams::new(params)?))?))
    };
    let code = match rejection {
        MoveRejection::ActiveShip => UserErrorCode::MoveActiveShip,
        MoveRejection::InsideItself => UserErrorCode::MoveInsideItself,
        MoveRejection::AssembledShip => UserErrorCode::MoveAssembledShip,
        MoveRejection::NotAContainer => UserErrorCode::MoveNotAContainer,
        MoveRejection::SingletonMerge => UserErrorCode::MoveSingletonMerge,
        MoveRejection::SplitNotInHangar => UserErrorCode::SplitNotInHangar,
        MoveRejection::SplitQuantity => UserErrorCode::SplitQuantity,
        MoveRejection::NotADrone => UserErrorCode::Named("ItemCannotBeInDroneBay"),
        // `{groupName}` reads a group reference.
        MoveRejection::ContainerUnsuitable { group } => {
            return with(UserErrorCode::MoveContainerUnsuitable, &[("groupName", P::Group(group))]);
        }
        // Both tokens are `{[item]x.name}`: bare type IDs; a type
        // storage could not read leaves the message without them.
        MoveRejection::ItemChanged { item, container } | MoveRejection::MergeeChanged { item, container } => {
            let code = if matches!(rejection, MoveRejection::ItemChanged { .. }) {
                UserErrorCode::MoveItemChanged
            } else {
                UserErrorCode::MoveMergeeChanged
            };
            if item == 0 || container == 0 {
                code
            } else {
                return with(code, &[("item", P::Int(i64::from(item))), ("container", P::Int(i64::from(container)))]);
            }
        }
        MoveRejection::ContainerGone { type_id } => {
            return with(UserErrorCode::Named("CargoContainerNotFound"), &[("item", P::Type(type_id))]);
        }
        // "It will be ready in {eta}.": a duration, which the client writes as an
        // interval (`(UE_TIME, ticks)`, 00808:209, 00889:51-71).
        MoveRejection::JettisonPending { remaining } => {
            return with(UserErrorCode::Named("ShpJettisonPending"), &[("eta", P::Interval(remaining.max(1) as u64))]);
        }
        // "The {[item]typeID.name} cannot be jettisoned.": the bare type ID, as the
        // other `[item]` tokens.
        MoveRejection::CannotJettison { type_id } => {
            return with(UserErrorCode::Named("CannotJettisonItem"), &[("typeID", P::Int(i64::from(type_id)))]);
        }
        MoveRejection::IntoWreck => {
            return Ok(ServiceReply::user_error(UserError::new(
                UserErrorCode::CustomInfo,
                UserErrorArgs::Info(INTO_WRECK_TEXT),
            )?));
        }
        MoveRejection::FittingSlot | MoveRejection::UnknownFlag => {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        }
        MoveRejection::NotOre => {
            return Ok(ServiceReply::user_error(UserError::new(
                UserErrorCode::CustomInfo,
                UserErrorArgs::Info("Only ore and ice can be placed in the ore hold."),
            )?));
        }
        MoveRejection::NotEnoughSpace {
            volume, available, flag, ..
        } => {
            if flag == crucysian_domain::flags::DRONE_BAY {
                // `{[numeric]volume}` and `{[numeric]available}`: plain numbers.
                return with(
                    UserErrorCode::Named("NotEnoughDroneBaySpace"),
                    &[("volume", P::float(volume)), ("available", P::float(available))],
                );
            }
            return Ok(ServiceReply::user_error(UserError::new(
                UserErrorCode::NotEnoughCargoSpace,
                UserErrorArgs::Space {
                    volume_centi: centi(volume),
                    available_centi: centi(available),
                },
            )?));
        }
    };
    Ok(ServiceReply::user_error(UserError::new(
        code,
        UserErrorArgs::None,
    )?))
}
/// `OnCfgDataChanged('evelocations', row)`, in the same column order as the
/// location service's rows (itemID, name, x, y, z, nameID).
fn location_event(item: u64, name: &str, at: [f64; 3]) -> Result<Arc<SelectedEvent>> {
    Ok(Arc::new(SelectedEvent {
        name: "OnCfgDataChanged",
        arguments: Arc::new(Graph {
            root: 8,
            nodes: vec![
                Value::Bytes(b"evelocations".to_vec()),
                Value::Int(i64::try_from(item)?),
                Value::Unicode(name.to_owned()),
                Value::Float(at[0]),
                Value::Float(at[1]),
                Value::Float(at[2]),
                Value::None,
                Value::List(vec![1, 2, 3, 4, 5, 6]),
                Value::Tuple(vec![0, 7]),
            ],
        }),
    }))
}
fn aurum_events(
    receipt: &AurumReceipt,
    character_id: u64,
    descriptor: &InventoryDescriptorService,
    types: &InventoryTypeCatalog,
    limits: Limits,
) -> Result<Vec<Arc<SelectedEvent>>> {
    let mut events = Vec::new();
    for (item, previous) in &receipt.resized {
        events.push(item_event(
            std::slice::from_ref(item),
            &[(IX_STACK_SIZE, Some(i64::try_from(*previous)?))],
            descriptor,
            types,
            limits,
        )?);
    }
    if let Some(first) = receipt.retired.first() {
        let items = receipt
            .retired
            .iter()
            .map(|retired| retired.item.clone())
            .collect::<Vec<_>>();
        events.push(item_event(
            &items,
            &[
                (IX_LOCATION, Some(i64::try_from(first.from_location)?)),
                (IX_FLAG, Some(i64::from(first.from_flag))),
            ],
            descriptor,
            types,
            limits,
        )?);
    }
    let balance = CurrencyMinor {
        minor_units: receipt.balance_after,
        minor_units_per_unit: AUR_MINOR_UNITS_PER_UNIT,
    }
    .display_amount()?;
    events.push(Arc::new(SelectedEvent {
        name: "OnAccountChange",
        arguments: Arc::new(Graph {
            root: 3,
            nodes: vec![
                Value::Bytes(b"AURUM".to_vec()),
                Value::Int(i64::try_from(character_id)?),
                Value::Float(balance),
                Value::Tuple(vec![0, 1, 2]),
            ],
        }),
    }));
    Ok(events)
}
fn centi(volume: f64) -> u64 {
    (volume * 100.0).round() as u64
}
fn cloaked() -> Result<ServiceReply> {
    Ok(ServiceReply::user_error(UserError::new(UserErrorCode::Named("ShipCloaked"), UserErrorArgs::None)?))
}

pub(crate) fn produced_stack_event(
    item: &InventoryItem,
    previous: u64,
    descriptor: &InventoryDescriptorService,
    types: &InventoryTypeCatalog,
    limits: Limits,
) -> Result<Arc<SelectedEvent>> {
    let items = std::slice::from_ref(item);
    if previous == 0 {
        item_event(items, &[(IX_LOCATION, None), (IX_FLAG, None)], descriptor, types, limits)
    } else {
        item_event(items, &[(IX_STACK_SIZE, Some(i64::try_from(previous)?))], descriptor, types, limits)
    }
}

pub(crate) fn move_events(
    receipt: &MoveReceipt,
    descriptor: &InventoryDescriptorService,
    types: &InventoryTypeCatalog,
    limits: Limits,
) -> Result<Vec<Arc<SelectedEvent>>> {
    let mut events = Vec::new();
    // Growth first, so a merged stack is never missing from the client's view.
    for (item, previous) in &receipt.resized {
        events.push(item_event(
            std::slice::from_ref(item),
            &[(IX_STACK_SIZE, Some(i64::try_from(*previous)?))],
            descriptor,
            types,
            limits,
        )?);
    }
    // One notification carries one change dictionary, so group by origin.
    let mut relocated: BTreeMap<(u64, u32, u64, u64), Vec<InventoryItem>> = BTreeMap::new();
    for moved in receipt.moved.iter().chain(&receipt.retired) {
        relocated
            .entry((moved.from_location, moved.from_flag, moved.from_owner, moved.item.item.owner_id))
            .or_default()
            .push(moved.item.clone());
    }
    for ((location, flag, from_owner, owner), mut items) in relocated {
        // A rowset lists its items in rising ID order, and a batch (Stack All in
        // particular) produces them in merge order.
        items.sort_by_key(|item| item.item.id);
        let mut change = vec![
            (IX_LOCATION, Some(i64::try_from(location)?)),
            (IX_FLAG, Some(i64::from(flag))),
        ];
        if from_owner != owner {
            change.push((IX_OWNER, Some(i64::try_from(from_owner)?)));
        }
        events.push(item_event(&items, &change, descriptor, types, limits)?);
    }
    if !receipt.created.is_empty() {
        let mut created = receipt.created.clone();
        created.sort_by_key(|item| item.item.id);
        events.push(item_event(
            &created,
            &[(IX_LOCATION, None), (IX_FLAG, None)],
            descriptor,
            types,
            limits,
        )?);
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_registry::ReplyBody;
    use crucysian_protocol::exceptions::{MessageParam, MessageParams};

    fn refusal(rejection: MoveRejection) -> UserError {
        match rejection_reply(rejection).unwrap().body {
            ReplyBody::UserError(error) => error,
            _ => panic!("not a user error"),
        }
    }
    fn expect(key: &'static str, fields: &[(&'static str, MessageParam)]) -> UserError {
        UserError::new(UserErrorCode::Named(key), UserErrorArgs::Params(MessageParams::new(fields).unwrap())).unwrap()
    }

    /// The jettison refusals carry their decoded tokens; the
    /// cooldown's `eta` is the time left, an interval the client writes out.
    #[test]
    fn jettison_refusals_carry_their_keys_and_parameters() {
        let pending = refusal(MoveRejection::JettisonPending { remaining: 1_250_000_000 });
        assert_eq!(pending, expect("ShpJettisonPending", &[("eta", MessageParam::Interval(1_250_000_000))]));
        let cargo_only = refusal(MoveRejection::CannotJettison { type_id: 3468 });
        assert_eq!(cargo_only, expect("CannotJettisonItem", &[("typeID", MessageParam::Int(3468))]));
        let gone = refusal(MoveRejection::ContainerGone { type_id: 23 });
        assert_eq!(gone, expect("CargoContainerNotFound", &[("item", MessageParam::Type(23))]));
    }
}

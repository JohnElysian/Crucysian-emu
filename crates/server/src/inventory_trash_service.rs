//! Stock station-manager TrashItems; every bounded chunk has real final-write
//! acknowledgement before the next turn. No SQLite transaction spans a wait.
use crate::{
    blocking_work::BlockingWork,
    inventory_descriptor::InventoryDescriptorService,
    login::LoginSession,
    outbound::{OutboundHub, OutboundIdentity, SelectedEvent, SelectedIdentity},
    service_registry::ServiceReply,
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::compatibility::sha256_matches_hex;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, exceptions::PublicError};
use crucysian_storage::{
    CharacterStateSnapshot, Storage,
    inventory_trash::{PreparedTrash, TrashCommand, TrashError, TrashReceipt},
};
use rsa::rand_core::{OsRng, RngCore};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

const PUBLICATION_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) struct InventoryTrashService {
    storage: Storage,
    work: BlockingWork,
    types: Arc<InventoryTypeCatalog>,
    descriptor: Arc<InventoryDescriptorService>,
    hub: Arc<OutboundHub>,
    limits: Limits,
}
impl InventoryTrashService {
    pub(crate) fn new(
        storage: Storage,
        work: BlockingWork,
        types: Arc<InventoryTypeCatalog>,
        descriptor: Arc<InventoryDescriptorService>,
        hub: Arc<OutboundHub>,
        limits: Limits,
    ) -> Self {
        Self {
            storage,
            work,
            types,
            descriptor,
            hub,
            limits,
        }
    }
    pub(crate) async fn trash(
        &self,
        session: &LoginSession,
        expected: Arc<CharacterStateSnapshot>,
        items: Vec<u64>,
    ) -> Result<ServiceReply> {
        let total = items.len() as u32;
        let progress = AtomicU32::new(0);
        match self.execute(session, expected, items, &progress).await {
            Ok(()) => Ok(ServiceReply::graph(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::List(vec![])],
            }))),
            Err(error) => {
                let destroyed = progress.load(Ordering::Acquire);
                if destroyed > 0 {
                    use crucysian_protocol::exceptions::{UserError, UserErrorArgs, UserErrorCode};
                    return Ok(ServiceReply::user_error(UserError::new(
                        UserErrorCode::InventoryTrashPartial,
                        UserErrorArgs::TrashPartial { destroyed, total },
                    )?));
                }
                let public = match error.downcast_ref::<TrashError>() {
                    Some(TrashError::PublicationUnavailable) => Some(PublicError::Busy),
                    Some(TrashError::Storage(crucysian_storage::Error::Invalid(_))) => {
                        Some(PublicError::BadRequest)
                    }
                    Some(TrashError::Storage(crucysian_storage::Error::NotFound)) => {
                        Some(PublicError::PermissionDenied)
                    }
                    Some(TrashError::Storage(crucysian_storage::Error::Conflict(_))) => {
                        Some(PublicError::Busy)
                    }
                    Some(TrashError::Storage(crucysian_storage::Error::PublicationBusy)) => {
                        return Err(crucysian_storage::Error::PublicationBusy.into());
                    }
                    Some(TrashError::Storage(crucysian_storage::Error::PendingDogmaTransition)) => {
                        return Err(crucysian_storage::Error::PendingDogmaTransition.into());
                    }
                    _ => None,
                };
                match public {
                    Some(public) => Ok(ServiceReply::public_error(public)),
                    None => Err(error),
                }
            }
        }
    }
    fn live(&self, session: &LoginSession, expected: &Arc<CharacterStateSnapshot>) -> Result<()> {
        ensure!(
            session.uses_storage(&self.storage),
            "trash session authority mismatch"
        );
        let selected = session
            .selected_character()?
            .context("trash requires selected character")?;
        ensure!(
            Arc::ptr_eq(&selected, expected),
            "trash selected capability ended"
        );
        Ok(())
    }
    async fn execute(
        &self,
        session: &LoginSession,
        expected: Arc<CharacterStateSnapshot>,
        items: Vec<u64>,
        progress: &AtomicU32,
    ) -> Result<()> {
        self.live(session, &expected)?;
        ensure!(
            expected.catalog_generation == self.types.generation()
                && sha256_matches_hex(
                    &expected.catalog_manifest_sha256,
                    self.types.manifest_sha256()
                ),
            "trash catalog does not match selected publication"
        );
        let mut nonce = [0; 16];
        OsRng.try_fill_bytes(&mut nonce)?;
        let command = TrashCommand {
            server_nonce: nonce,
            account_id: session.account().id,
            character_id: expected.character_id,
            expected_context_revision: expected.context_revision,
            station_id: expected.docked_station()?,
            catalog_generation: expected.catalog_generation,
            catalog_manifest_sha256: expected.catalog_manifest_sha256,
            effective_filetime: crate::clock::filetime_now()?,
            item_ids: items,
        };
        let storage = self.storage.clone();
        let plan = self
            .work
            .submit(move || {
                let prepared = PreparedTrash::new(command).map_err(TrashError::from)?;
                storage.validate_inventory_trash(prepared)
            })?
            .await??;
        let identity = OutboundIdentity {
            session_id: session.session_id(),
            client_id: session.client_id(),
            account_id: session.account().id,
        };
        let selected = SelectedIdentity {
            character_id: expected.character_id,
            context_revision: expected.context_revision,
        };
        let mut chunk = 0;
        while chunk < plan.chunk_count() {
            self.live(session, &expected)?;
            let deadline = tokio::time::Instant::now() + PUBLICATION_TIMEOUT;
            loop {
                let capacity = self.hub.capacity_revision();
                let (storage, plan, hub, descriptor, types, limits) = (
                    self.storage.clone(),
                    Arc::clone(&plan),
                    Arc::clone(&self.hub),
                    Arc::clone(&self.descriptor),
                    Arc::clone(&self.types),
                    self.limits,
                );
                let execution = self
                    .work
                    .submit(move || {
                        let mut execution =
                            storage.execute_inventory_trash_chunk(plan, chunk, move |receipt| {
                                let events = trash_events(receipt, &descriptor, &types, limits)
                                    .map_err(|_| TrashError::PublicationUnavailable)?;
                                hub.try_reserve_selected_ack(identity, selected, &events)
                                    .map_err(|_| TrashError::PublicationUnavailable)
                            })?;
                        // Publish the durable transition in the admitted worker,
                        // independent of the awaiting RPC's cancellation.
                        let written = execution.publication.take().map(|(publication, written)| {
                            publication.commit();
                            written
                        });
                        Ok::<_, TrashError>((execution.receipt, written))
                    })?
                    .await?;
                match execution {
                    Err(TrashError::PublicationUnavailable) => {
                        if self.hub.live_selected(identity) != Some(selected) {
                            return Err(TrashError::PublicationUnavailable.into());
                        }
                        tokio::time::timeout_at(deadline, self.hub.wait_capacity_change(capacity))
                            .await
                            .map_err(|_| TrashError::PublicationUnavailable)?;
                    }
                    Err(error) => return Err(error.into()),
                    Ok((receipt, written)) => {
                        // SQL has committed, even if the subsequent socket
                        // write fails. Partial reporting uses only this receipt.
                        progress.store(receipt.completed_items, Ordering::Release);
                        if let Some(written) = written {
                            let written = tokio::time::timeout_at(deadline, written)
                                .await
                                .map_err(|_| TrashError::PublicationUnavailable)?
                                .map_err(|_| TrashError::PublicationUnavailable)?;
                            if !written {
                                return Err(TrashError::PublicationUnavailable.into());
                            }
                        }
                        chunk = receipt.next_chunk;
                        break;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
        self.live(session, &expected)?;
        Ok(())
    }
}

fn trash_events(
    receipt: &TrashReceipt,
    descriptor: &InventoryDescriptorService,
    types: &InventoryTypeCatalog,
    limits: Limits,
) -> Result<Vec<Arc<SelectedEvent>>> {
    ensure!(
        !receipt.replayed && !receipt.trashed_items.is_empty(),
        "trash replay has no new removal notification"
    );
    removal_events(&receipt.trashed_items, receipt.station_id, descriptor, types, limits)
}

/// `OnItemsChanged` for hangar items gone to the junk location: their rows as
/// they now stand, and the station hangar (flag 4) they left.
pub(crate) fn removal_events(
    removed: &[crucysian_storage::inventory::InventoryItem],
    station_id: u64,
    descriptor: &InventoryDescriptorService,
    types: &InventoryTypeCatalog,
    limits: Limits,
) -> Result<Vec<Arc<SelectedEvent>>> {
    ensure!(!removed.is_empty(), "removal notice has no items");
    let mut graph = descriptor.rowset(types, removed, limits)?;
    let items = graph.root;
    let location = graph.nodes.len();
    graph.nodes.push(Value::Int(3));
    let old_location = graph.nodes.len();
    graph.nodes.push(Value::Int(i64::try_from(station_id)?));
    let flag = graph.nodes.len();
    graph.nodes.push(Value::Int(4));
    let old_flag = graph.nodes.len();
    graph.nodes.push(Value::Int(4));
    let change = graph.nodes.len();
    graph.nodes.push(Value::Dict(vec![
        (location, old_location),
        (flag, old_flag),
    ]));
    graph.root = graph.nodes.len();
    graph.nodes.push(Value::Tuple(vec![items, change]));
    encode_legacy(&graph, limits)?;
    Ok(vec![Arc::new(SelectedEvent {
        name: "OnItemsChanged",
        arguments: Arc::new(graph),
    })])
}

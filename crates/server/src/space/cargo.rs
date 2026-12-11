//! Cargo in space: the one place the item services reach a system for its
//! containers. The system confirms range before a move (`reach`) and hears what
//! a committed move did after it (`custody`); storage is the authority between.
use super::{SpaceService, SystemSenders, system::{Command, JettisonSite, Reach}};
use crate::{blocking_work::BlockingWork, service_registry::ServiceReply};
use anyhow::{Result, anyhow};
use crucysian_protocol::exceptions::{PublicError, UserErrorArgs, UserErrorCode};
use crucysian_storage::{
    CharacterStateSnapshot, Error as StorageError, Storage, combat::LossDebris, item_moves::{MOVE_CHUNK_ITEMS, SpaceCustody},
    space_cargo::{MAX_ABANDON_ITEMS, SpaceContainer},
};
use std::sync::{Arc, Mutex};

impl SpaceService {
    /// Whether the pilot's ship reaches these containers now (0 = none asked).
    /// None when the pilot is docked.
    pub(crate) async fn reach(&self, profile: &CharacterStateSnapshot, containers: [u64; 2]) -> Result<Option<[Reach; 2]>> {
        let ship_id = profile.ship_item_id;
        let found = self.pilot_command(profile, move |reply| Command::Reach { ship_id, containers, reply }).await?;
        let Some(mut found) = found else { return Ok(None) };
        let unopened: Vec<_> = containers.into_iter().zip(found).filter(|(_, reach)| *reach == Reach::Unopened).map(|(id, _)| id).collect();
        if !unopened.is_empty() {
            let opened = self.open_wrecks(profile, unopened).await?;
            for (container, reach) in containers.into_iter().zip(&mut found).filter(|(_, reach)| **reach == Reach::Unopened) {
                *reach = if opened.contains(&container) { Reach::InRange } else { Reach::NotInSpace };
            }
        }
        Ok(Some(found))
    }

    /// Store the wrecks among these that only their system has yet; answers which.
    async fn open_wrecks(&self, profile: &CharacterStateSnapshot, containers: Vec<u64>) -> Result<Vec<u64>> {
        let wrecks = self.pilot_command(profile, move |reply| Command::Unopened { containers, reply }).await?.unwrap_or_default();
        if wrecks.is_empty() {
            return Ok(Vec::new());
        }
        let (storage, systems, system) = (self.storage.clone(), Arc::clone(&self.systems), profile.solar_system_id);
        self.work
            .submit(move || {
                let wrecks = storage.stand_looted_wrecks(system, wrecks)?;
                let opened = wrecks.iter().map(|row| row.item_id).collect();
                send_committed_cargo(&systems, system, Command::Opened { wrecks })?;
                Ok(opened)
            })?
            .await?
    }

    /// Where the pilot's ship would jettison a new can now; None when
    /// it is docked.
    pub(crate) async fn jettison_site(&self, profile: &CharacterStateSnapshot) -> Result<Option<JettisonSite>> {
        let ship_id = profile.ship_item_id;
        self.pilot_command(profile, move |reply| Command::JettisonSite { ship_id, reply }).await
    }

    /// Show a committed jettison's new can at `position` (where its row stands).
    pub(crate) fn jettisoned_blocking(&self, profile: &CharacterStateSnapshot, can: SpaceContainer, position: [f64; 3]) -> Result<()> {
        let debris = self.standing_debris(LossDebris { container: can, empty: false }, position)?;
        let command = Command::Jettisoned { ship_id: profile.ship_item_id, debris: Box::new(debris) };
        send_committed_cargo(&self.systems, profile.solar_system_id, command)
    }

    /// `CheckLootRightExceptions(containerID)`: whether taking from the
    /// container in the pilot's system would be no theft. None when docked.
    pub(crate) async fn loot_right(&self, profile: &CharacterStateSnapshot, container: u64) -> Result<Option<bool>> {
        let (character, corporation) = (profile.character_id, profile.corporation_id);
        self.pilot_command(profile, move |reply| Command::LootRight { character, corporation, container, reply }).await
    }

    /// `CmdAbandonLoot`: the pilot's own containers given up in one
    /// commit, then shown so in their bubbles; replies None, or
    /// `AbandonWreckNotOwner` when any of them is not the pilot's to give.
    pub(crate) async fn abandon_loot(&self, profile: &Arc<CharacterStateSnapshot>, containers: Vec<u64>) -> Result<ServiceReply> {
        if !profile.is_in_space() || containers.len() > MAX_ABANDON_ITEMS {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        }
        if containers.is_empty() {
            return Ok(super::none_reply());
        }
        self.open_wrecks(profile, containers.clone()).await?;
        let (storage, at_sim) = (self.storage.clone(), self.clock.now()?);
        let (character, system) = (profile.character_id, profile.solar_system_id);
        let systems = Arc::clone(&self.systems);
        let result = self
            .work
            .submit(move || {
                let abandoned = storage.abandon_space_containers(character, system, containers, at_sim)?;
                if !abandoned.is_empty()
                    && let Err(error) = send_committed_cargo(&systems, system, Command::Abandoned { containers: abandoned })
                {
                    eprintln!("space: abandoned containers of {character} not shown: {error:#}");
                }
                Ok(())
            })?
            .await?;
        match result {
            Ok(()) => Ok(super::none_reply()),
            Err(StorageError::Refused(code)) => super::refusal(UserErrorCode::Named(code), UserErrorArgs::None),
            Err(error) => Err(error.into()),
        }
    }

    /// Tell the pilot's system what a committed move did to its containers: an
    /// emptied wreck, an imploded can, a theft. A system that has gone idle has no
    /// one to tell (it reads storage at its next spawn).
    pub(crate) fn custody_blocking(&self, profile: &CharacterStateSnapshot, changes: Vec<SpaceCustody>) -> Result<()> {
        if changes.is_empty() || !profile.is_in_space() {
            return Ok(());
        }
        let command = Command::Custody { ship_id: profile.ship_item_id, character: profile.character_id, changes };
        send_committed_cargo(&self.systems, profile.solar_system_id, command)
    }
}

/// Unused item IDs at hand, so that a system can name a wreck without waiting on the
/// writer. They are reserved a batch at a time as they run low.
pub(super) struct SpareIds {
    storage: Storage,
    work: BlockingWork,
    ids: Arc<Mutex<Vec<u64>>>,
}
impl SpareIds {
    /// Fewer left than this, and the next batch is reserved.
    const LOW: usize = 4 * MOVE_CHUNK_ITEMS;

    pub(super) fn new(storage: Storage, work: BlockingWork) -> Self {
        let spare = Self { storage, work, ids: Arc::default() };
        for _ in 0..Self::LOW / MOVE_CHUNK_ITEMS { spare.reserve(); }
        spare
    }
    /// None when they have run out faster than the writer reserves them.
    pub(super) fn take(&self) -> Option<u64> {
        let mut ids = self.ids.lock().ok()?;
        let id = ids.pop();
        let low = ids.len() < Self::LOW && ids.len().is_multiple_of(MOVE_CHUNK_ITEMS / 2);
        drop(ids);
        if low { self.reserve(); }
        id
    }
    fn reserve(&self) {
        let (storage, ids) = (self.storage.clone(), Arc::clone(&self.ids));
        let _ = self.work.submit(move || match storage.reserve_item_ids(MOVE_CHUNK_ITEMS) {
            Ok(batch) => if let Ok(mut ids) = ids.lock() { ids.extend(batch); },
            Err(error) => eprintln!("space: reserving item IDs: {error:#}"),
        });
    }
}

/// Called on the worker after SQLite commits. Keep the sender alive and make
/// room in the bounded queue before the worker finishes, even if the RPC ended.
fn send_committed_cargo(systems: &SystemSenders, system: u64, command: Command) -> Result<()> {
    let owner = systems.lock().map_err(|_| anyhow!("space systems unavailable"))?.get(&system).cloned();
    if let Some(owner) = owner {
        owner.blocking_send(command).map_err(|_| anyhow!("solar system {system} closed during a cargo update"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashMap, time::Duration};
    use tokio::{sync::{mpsc, oneshot}, time::timeout};

    #[tokio::test]
    async fn committed_cargo_survives_a_full_queue_and_dropped_caller() -> Result<()> {
        let (send, mut receive) = mpsc::channel(1);
        assert!(send.try_send(Command::CheckpointProgress).is_ok());
        let systems = Mutex::new(HashMap::from([(7, send)]));
        let work = BlockingWork::new(1)?;
        let (started, starting) = oneshot::channel();
        let mut job = work.submit(move || {
            let _ = started.send(());
            send_committed_cargo(&systems, 7, Command::Abandoned { containers: vec![42] })
        })?;

        timeout(Duration::from_secs(5), starting).await??;
        assert!(timeout(Duration::from_millis(50), &mut job).await.is_err());
        drop(job);
        assert!(matches!(receive.try_recv(), Ok(Command::CheckpointProgress)));
        let command = timeout(Duration::from_secs(5), receive.recv()).await?;
        assert!(matches!(command, Some(Command::Abandoned { containers }) if containers == [42]));
        Ok(())
    }
}

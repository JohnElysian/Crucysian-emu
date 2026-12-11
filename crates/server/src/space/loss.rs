//! Ship-loss inputs and the wreck map prepared from the target's type catalog.
use super::{
    ObserveAfterReply, SpaceService,
    system::{self, Command, ContainerState, Debris, LossScene, LossVisual},
    wire::{DebrisSlim, WreckSlim},
};
use crate::{
    broadcast::PreparedBroadcast, chat::ChatContextScopes, docked_relocation_service::LossFrames,
    login::LoginSession, outbound::SelectedEvent, service_registry::ServiceReply,
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::{clock::filetime_now, insurance::InsurancePrice};
use crucysian_protocol::{Graph, Limits, Value, encode_legacy};
use crucysian_simulation::destiny::Vector;
use crucysian_storage::{
    CharacterStateSnapshot, Storage,
    combat::{GROUP_WRECK, LossDebris, LossKind, LossRequest},
    combat_checkpoint::Checkpoint,
    docked_capsule::CAPSULE_TYPE,
    killrights::KillRightChange,
    kills::{Aftermath, LossReport},
};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
use tokio::sync::oneshot;

#[derive(Clone, Copy, Default)]
pub(crate) struct DebrisType {
    pub type_id: u32,
    pub radius: f32,
}

/// One lethal transition ordered by the system owner. Its nonce is retained
/// through admission contention, disconnection and receipt reconciliation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LossJob {
    pub system: u64,
    pub account: u64,
    pub character: u64,
    pub ship: u64,
    pub ship_type: u32,
    pub position: Vector,
    pub at: i64,
    pub operation: [u8; 16],
}

pub(crate) struct LossNotice {
    space: Weak<SpaceService>,
    job: LossJob,
    request: LossRequest,
    report: Arc<LossReport>,
    checkpoint: Checkpoint,
    scopes: Option<ChatContextScopes>,
    done: oneshot::Sender<()>,
}

impl LossNotice {
    pub(crate) fn character(&self) -> u64 {
        self.job.character
    }
    pub(crate) fn account(&self) -> u64 {
        self.job.account
    }

    /// The same socket writer that publishes ordinary context transitions owns
    /// this one. It drains earlier frames while sealing the old generation.
    pub(crate) async fn apply(self, session: &LoginSession) -> Result<Option<ServiceReply>> {
        let Self {
            space,
            job,
            request,
            report,
            checkpoint,
            scopes,
            done,
        } = self;
        let space = space.upgrade().context("space service ended")?;
        let owner = Arc::clone(&space);
        let identity = session.outbound_identity();
        let proxy = session.proxy_node_id();
        let reply = space
            .transitions
            .combat_loss(
                session,
                request,
                scopes,
                report,
                checkpoint,
                Box::new(move |profile, debris, aftermath| {
                    owner.loss_aftermath(job.system, profile.character_id, &aftermath);
                    let outcome = owner.apply_loss_scene(job, debris, Some(profile))?;
                    let first_state_at = outcome.as_ref().map(LossVisual::capsule_state_at);
                    let visual = outcome
                        .map(|visual| {
                            PreparedBroadcast::new(
                                system::DESTINY_EVENT,
                                Arc::new(visual.args),
                                proxy,
                                Arc::clone(&owner.strings),
                                owner.limits,
                            )?
                            .encode(
                                identity.client_id,
                                identity.account_id,
                                owner.limits,
                            )
                        })
                        .transpose()?;
                    let after_change = profile.is_in_space().then(|| {
                        Box::new(ObserveAfterReply {
                            inner: None,
                            space: owner,
                            system_id: profile.solar_system_id,
                            character_id: profile.character_id,
                            ship_id: profile.ship_item_id,
                            first_state_at,
                        }) as Box<dyn crate::service_registry::ReplyCommit>
                    });
                    Ok(LossFrames {
                        visual,
                        after_change,
                    })
                }),
            )
            .await?;
        if reply.session_change.is_some() {
            let _ = done.send(());
            Ok(Some(reply))
        } else {
            Ok(None)
        }
    }
}

impl SpaceService {
    pub(super) fn load_debris(
        &self,
        system: u64,
    ) -> Result<Vec<(crucysian_simulation::destiny::Ball, Debris)>> {
        let standing = self.storage.space_debris(system, self.containers)?;
        if standing.overflow > 0 {
            // History never stops a spawn: the rest wait in storage.
            eprintln!(
                "space: system {system} holds {} more containers than its budget of {}; the soonest to expire are shown",
                standing.overflow, self.containers
            );
        }
        standing
            .debris
            .into_iter()
            .map(|row| self.standing_debris(row.debris, row.position))
            .collect()
    }

    /// The ball and state of what stands in space, from its committed row.
    pub(super) fn standing_debris(&self, debris: LossDebris, position: Vector) -> Result<(crucysian_simulation::destiny::Ball, Debris)> {
        let kind = self.debris_type(debris.container.type_id)?;
        let state = ContainerState::standing(&debris.container);
        Ok(system::debris(kind, Debris { slim: debris_slim(&debris), container: Some(state), unopened: None }, position))
    }

    /// The inventory message for units added to a stack that held `previous`.
    pub(super) fn stowed(&self, item: &crucysian_storage::inventory::InventoryItem, previous: u64) -> Option<Arc<crate::outbound::SelectedEvent>> {
        let dependencies = self.dogma.boarding_dependencies();
        let types = &dependencies.catalogs.types;
        match crate::item_move_service::produced_stack_event(item, previous, &dependencies.descriptor, types, self.limits) {
            Ok(event) => Some(event),
            Err(error) => {
                eprintln!("space: inventory message for {} not built: {error:#}", item.item.id);
                None
            }
        }
    }

    pub(super) fn debris_type(&self, type_id: u32) -> Result<DebrisType> {
        let radius = self
            .dogma
            .boarding_dependencies()
            .catalogs
            .types
            .columns(u64::from(type_id))?
            .radius as f32;
        ensure!(
            radius.is_finite() && radius > 0.0,
            "debris type {type_id} has invalid radius"
        );
        Ok(DebrisType { type_id, radius })
    }

    /// A retry first reconciles the immutable receipt. An in-flight session may
    /// disappear before starting the transition, so the same operation can also
    /// commit with no connected recipient.
    pub(super) fn dispatch_loss(&self, job: LossJob, report: &LossReport, done: oneshot::Sender<()>) -> Result<()> {
        if let Some(debris) =
            self.storage
                .combat_loss_receipt(job.operation, job.character, job.ship, job.system)?
        {
            self.apply_loss_scene(job, debris, None)?;
            let _ = done.send(());
            return Ok(());
        }
        let before = self
            .storage
            .character_state_snapshot(job.account, job.character)?;
        if !before.is_in_space()
            || before.solar_system_id != job.system
            || before.ship_item_id != job.ship
        {
            return self.send_existing(job.system, Command::LossSuperseded { job });
        }
        let (kind, scopes) = if before.ship_type_id == CAPSULE_TYPE {
            let home = self.storage.combat_clone_destination(job.character)?;
            (
                LossKind::Pod {
                    home_station: home.station_id,
                },
                Some(ChatContextScopes {
                    solar_system_id: home.system_id,
                    constellation_id: home.constellation_id,
                    region_id: home.region_id,
                }),
            )
        } else {
            (
                LossKind::Ship {
                    wreck_type: u64::from(self.wrecks.for_hull(job.ship_type)?),
                },
                None,
            )
        };
        let request = LossRequest {
            account_id: job.account,
            character_id: job.character,
            expected_context_revision: before.context_revision,
            ship_id: job.ship,
            position: job.position,
            kind,
            now_filetime: filetime_now()?,
            at_sim_time: self.clock.now()?.max(job.at),
            operation: job.operation,
        };
        let (reply, capture) = oneshot::channel();
        self.running_system(job.system)?
            .blocking_send(Command::CaptureCombat {
                ship_id: job.ship,
                reply,
            })
            .map_err(|_| anyhow::anyhow!("ship loss system ended"))?;
        let checkpoint = capture
            .blocking_recv()?
            .context("dying ship no longer in system")?;
        let report = Arc::new(LossReport { hull_value: self.hull_value(job.ship_type), ..report.clone() });
        let notice = LossNotice {
            space: self.me.clone(),
            job,
            request,
            report,
            checkpoint,
            scopes,
            done,
        };
        if let Some(notice) = self.hub.offer_combat_loss(notice)? {
            let (debris, aftermath) = self
                .transitions
                .offline_combat_loss(request, notice.report, notice.checkpoint)?;
            self.loss_aftermath(job.system, job.character, &aftermath);
            self.apply_loss_scene(job, debris, None)?;
            let _ = notice.done.send(());
        }
        Ok(())
    }

    /// What the insurers hold a hull to be worth, in ISK cents.
    fn hull_value(&self, hull: u32) -> Option<i64> {
        match self.insurance.as_ref()?.price(hull)? {
            InsurancePrice::Positive(value) => Some(value),
            InsurancePrice::ExplicitZero => None,
        }
    }

    /// Tell the pilots concerned what a committed loss changed besides the hull.
    fn loss_aftermath(&self, system: u64, victim: u64, aftermath: &Aftermath) {
        let tell = |characters: &[u64], event: Result<Arc<SelectedEvent>>| match event {
            Ok(event) => self.hub.notify_online(characters, &event),
            Err(error) => eprintln!("space: loss notice for {characters:?} not built: {error:#}"),
        };
        if let Some(balance) = aftermath.balance {
            tell(&[victim], crate::wallet_transfer_service::balance_event(victim, balance, self.limits));
        }
        for &change in &aftermath.kill_rights {
            tell(&[change.holder, change.target], kill_right_event(change, self.limits));
            let _ = self.send_existing(system, Command::KillRightChanged { change });
        }
    }

    fn apply_loss_scene(
        &self,
        job: LossJob,
        debris: LossDebris,
        pilot: Option<&CharacterStateSnapshot>,
    ) -> Result<Option<LossVisual>> {
        // The wreck or corpse as its row was committed with the loss.
        let standing = self.standing_debris(debris, job.position)?;
        let capsule = if let Some(profile) = pilot.filter(|profile| profile.is_in_space()) {
            let mut timer = crate::phase_timer::PhaseTimer::start(format!(
                "capsule entry for {}",
                job.character
            ));
            let entry = self.ship_entry(profile, job.position, None, &mut timer)?;
            timer.finish();
            Some(entry)
        } else {
            None
        };
        let scene = Box::new(LossScene {
            job,
            debris: standing,
            capsule,
        });
        let (reply, done) = oneshot::channel();
        let tx = self.running_system(job.system)?;
        tx.blocking_send(Command::LossCommitted { scene, reply })
            .map_err(|_| anyhow::anyhow!("committed loss system stopped"))?;
        done.blocking_recv()
            .context("committed loss scene did not complete")?
    }
}

/// `OnKillRightChange(set, whenTimestamp, fromID, toID)` (00493:53).
fn kill_right_event(change: KillRightChange, limits: Limits) -> Result<Arc<SelectedEvent>> {
    let graph = Graph {
        root: 4,
        nodes: vec![
            Value::Bool(change.set),
            Value::Int(i64::try_from(change.at)?),
            Value::Int(i64::try_from(change.holder)?),
            Value::Int(i64::try_from(change.target)?),
            Value::Tuple(vec![0, 1, 2, 3]),
        ],
    };
    encode_legacy(&graph, limits)?;
    Ok(Arc::new(SelectedEvent { name: "OnKillRightChange", arguments: Arc::new(graph) }))
}

/// The one slim of what a loss or a jettison leaves in space, from its row. A
/// wreck or can carries its owner's corporation and loot rights; a corpse neither.
pub(crate) fn debris_slim(debris: &LossDebris) -> DebrisSlim {
    let row = &debris.container;
    let container = row.kind.holds_items();
    DebrisSlim {
        item_id: row.item_id,
        type_id: row.type_id,
        owner_id: row.owner,
        corporation_id: container.then_some(row.owner_corporation),
        loot_rights: container.then(|| loot_rights(row.owner, Some(row.owner_corporation), row.abandoned)),
        wreck: debris.wreck().then_some(WreckSlim { launcher_id: row.launcher.map(|ship| ship as i64), empty: debris.empty }),
    }
}

/// A container's `lootRights`: its owner, the owner's corporation only if it is a
/// player one, and `None` once abandoned (00318:1170-1190).
pub(crate) fn loot_rights(owner: u64, corporation: Option<u64>, abandoned: bool) -> Vec<Option<u64>> {
    let player = corporation.filter(|&corp| crucysian_domain::ids::is_player_corporation(corp as i64));
    let mut rights = vec![Some(owner)];
    rights.extend(player.map(Some));
    if abandoned {
        rights.push(None);
    }
    rights
}

pub(crate) struct WreckCatalog {
    by_hull: HashMap<u32, u32>,
}

impl WreckCatalog {
    pub(crate) fn load(storage: &Storage) -> Result<Self> {
        let rows = storage.combat_wreck_types()?;
        let mut types = HashMap::new();
        for row in rows
            .iter()
            .filter(|row| u64::from(row.group_id) == GROUP_WRECK)
        {
            ensure!(
                types.insert(row.name.as_str(), row.type_id).is_none(),
                "duplicate wreck type {}",
                row.name
            );
        }
        let generic = *types.get("Wreck").context("generic wreck type missing")?;
        let mut by_hull = HashMap::new();
        for row in rows
            .iter()
            .filter(|row| u64::from(row.group_id) != GROUP_WRECK)
        {
            // Race identifiers are the target type table's bit values. Civilian
            // hulls without a racial wreck family use the generic wreck.
            let race = match row.race_id {
                1 => Some("Caldari"),
                2 => Some("Minmatar"),
                4 => Some("Amarr"),
                8 => Some("Gallente"),
                _ => None,
            };
            let name = if row.race_id == 32 && row.group_id == 659 {
                Some("Sanshas Supercarrier Wreck".to_string())
            } else {
                race.zip(wreck_class(row.group_id))
                    .map(|(race, class)| format!("{race} {class} Wreck"))
            };
            let wreck = match name {
                Some(name) => *types
                    .get(name.as_str())
                    .with_context(|| format!("missing {name} for hull {}", row.type_id))?,
                None => {
                    ensure!(
                        !row.published || race.is_none(),
                        "published hull {} has no mapped wreck class",
                        row.type_id
                    );
                    generic
                }
            };
            by_hull.insert(row.type_id, wreck);
        }
        Ok(Self { by_hull })
    }

    pub(crate) fn for_hull(&self, hull: u32) -> Result<u32> {
        self.by_hull
            .get(&hull)
            .copied()
            .with_context(|| format!("no wreck catalog entry for hull {hull}"))
    }
}

/// Name-derived reconstruction. These group IDs and names are from the target's
/// cache 600002. Their wreck families are in the target's cache 600004.
fn wreck_class(group: u32) -> Option<&'static str> {
    Some(match group {
        25 => "Frigate",
        26 => "Cruiser",
        27 => "Battleship",
        28 => "Industrial",
        30 => "Titan",
        31 => "Shuttle",
        237 => "Rookie ship",
        419 => "Battlecruiser",
        420 => "Destroyer",
        463 => "Mining Barge",
        485 => "Dreadnought",
        513 => "Freighter",
        547 => "Carrier",
        659 => "Supercarrier",
        324 | 830 | 831 | 834 | 893 => "Elite Frigate",
        358 | 832 | 833 | 894 | 906 => "Elite Cruiser",
        380 => "Elite Industrial",
        540 => "Elite Battlecruiser",
        541 => "Elite Destroyer",
        543 => "Elite Mining Barge",
        898 | 900 => "Elite Battleship",
        902 => "Elite Freighter",
        963 => "Advanced Cruiser",
        1022 => "Frigate",
        _ => return None,
    })
}

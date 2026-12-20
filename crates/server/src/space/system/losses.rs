//! Death stays with the system owner until the matching storage receipt arrives.
use super::{DogmaAttributeDelta, Seat, ShipEntry, SimTime100ns, SystemTask, id};
use crate::space::{
    loss::{DebrisType, LossJob},
    npc::NpcType,
    wire::{self, DebrisSlim, WreckSlim},
};
use super::{containers::Debris, kills::Shot};
use anyhow::Result;
use crucysian_protocol::Graph;
use crucysian_simulation::{
    combat::{Applied, Damage},
    destiny::{Ball, FLAG_INTERACTIVE, Vector},
};
use crucysian_storage::{kills::LossReport, space_cargo::NpcWreck, space_events::SpaceEvent};
use std::{sync::Arc, time::{Duration, Instant}};
use tokio::sync::oneshot;

use super::super::combat::Owner;

/// Target `explosionDelayWreck` (1162), in simulation clock units.
const DUMMY_WRECK_LIFETIME: i64 = 7_200_000 * 10_000;
const LOSS_RETRY_MAX: Duration = Duration::from_secs(8);

/// Keep administrative wreck rights separate from a combat final blow.
#[derive(Clone, Copy)]
pub(super) enum Cause {
    Combat(i64),
    Nuke { character: u64, corporation: u64 },
    Other,
}

impl Cause {
    pub(super) fn shooter(self) -> Option<i64> {
        if let Self::Combat(ball) = self { Some(ball) } else { None }
    }
}

pub(super) struct PendingLoss {
    job: LossJob,
    report: Arc<LossReport>,
    attempt: Option<oneshot::Receiver<()>>,
    retry_at: Instant,
    delay: Duration,
}

pub(crate) struct LossScene {
    pub job: LossJob,
    pub debris: (Ball, Debris),
    pub capsule: Option<ShipEntry>,
}

pub(crate) struct LossVisual {
    pub args: Graph,
    terminal_tick: i32,
}
impl LossVisual {
    pub(crate) fn capsule_state_at(&self) -> i32 {
        // A newer SetState clears queued earlier actions (00318:898-901). Run 8
        // had a frame-992 capsule snapshot discard the unprocessed frame-991
        // explosion. Leave the intervening Destiny frame for terminal playback.
        self.terminal_tick.wrapping_add(2)
    }
}

/// Debris stands still: a rigid ball, which costs nothing per tick.
pub(crate) fn debris(kind: DebrisType, debris: Debris, position: Vector) -> (Ball, Debris) {
    (
        Ball::rigid(id(debris.slim.item_id), kind.radius, position, FLAG_INTERACTIVE),
        debris,
    )
}

impl SystemTask {
    /// Turrets and missiles share the same terminal damage path. `shot.by` is the
    /// ball that fired: its pilot earns the bounty of an entity this kills.
    pub(super) fn apply_combat_damage(&mut self, target: i64, raw: Damage, shot: Shot) -> Result<f64> {
        self.strike(target, shot, |seat, item, now| seat.hit(item, raw, now))
    }
    /// A hit that takes `share` of the target's whole shield, armor and hull (CONCORD's).
    pub(super) fn apply_share_damage(&mut self, target: i64, share: f64, shot: Shot) -> Result<f64> {
        self.strike(target, shot, |seat, item, now| seat.hit_share(item, share, now))
    }
    fn strike(
        &mut self,
        target: i64,
        shot: Shot,
        hit: impl FnOnce(&mut Seat, u64, SimTime100ns) -> Result<(Applied, Vec<DogmaAttributeDelta>)>,
    ) -> Result<f64> {
        if self.departure_in_progress(target) {
            return Ok(0.0);
        }
        let Some(seat) = self.combat.seats.get_mut(&target) else {
            return Ok(0.0);
        };
        let (applied, deltas) = hit(seat, u64::try_from(target)?, self.now)?;
        let killed = seat.destroyed() && !seat.dying;
        let victim = seat.owner;
        if applied.total() > 0.0 && shot.by != target
            && let Some(shooter) = self.combat.seats.get(&shot.by)
        {
            self.performance.hit(shooter.owner, victim, killed);
        }
        self.note_wound(target, shot, applied.total());
        if killed {
            self.award_bounty(target, shot.by);
            self.punish_kill(target, shot.by);
            self.offend_faction(target, shot.by);
            self.begin_loss(target, Cause::Combat(shot.by));
        } else {
            for delta in deltas {
                self.attribute_changes(target, Some(delta));
            }
        }
        Ok(applied.total())
    }

    pub(super) fn begin_loss(&mut self, ball: i64, cause: Cause) {
        let Some(position) = self.park.ball(ball).map(|body| body.position) else {
            return;
        };
        let Some(seat) = self.combat.seats.get_mut(&ball) else {
            return;
        };
        seat.dying = true;
        seat.profile_wanted = false;
        let owner = seat.owner;
        self.damaged.remove(&ball);
        self.stop_all_cycles(ball, matches!(owner, Owner::Entity { .. }));
        self.uncloak(ball);
        self.forget_targeting(ball);
        let _ = self.park.freeze(ball);

        let Owner::Pilot { account, character } = owner else {
            match owner {
                Owner::Entity { .. } => self.remove_entity(ball, Some(cause)),
                _ => self.dummy_loss(ball, position, cause),
            }
            return;
        };
        let report = self.loss_report(ball, character, cause.shooter().is_some());
        self.law_departure(character, ball);
        self.cancel_wave(character);
        let Ok(ship) = u64::try_from(ball) else {
            return;
        };
        let Some(info) = self.ships.get(&ship) else {
            return;
        };
        let mut operation = [0; 16];
        operation[..8].copy_from_slice(&self.combat.rng.next_u64().to_le_bytes());
        operation[8..].copy_from_slice(&self.combat.rng.next_u64().to_le_bytes());
        let mut pending = PendingLoss {
            job: LossJob {
                system: self.statics.system_id(),
                account,
                character,
                ship,
                ship_type: info.slim.type_id,
                position,
                at: self.now.0,
                operation,
            },
            report,
            attempt: None,
            retry_at: Instant::now(),
            delay: Duration::from_secs(1),
        };
        pending.submit(self.profiles.as_ref());
        self.pending_losses.insert(ship, pending);
    }

    pub(super) fn retry_losses(&mut self) {
        for pending in self.pending_losses.values_mut() {
            if let Some(attempt) = &mut pending.attempt {
                if matches!(attempt.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                    continue;
                }
                pending.attempt = None;
            }
            if Instant::now() >= pending.retry_at {
                pending.submit(self.profiles.as_ref());
            }
        }
    }

    pub(super) fn loss_committed(&mut self, scene: LossScene) -> Result<Option<LossVisual>> {
        let LossScene {
            job,
            debris,
            capsule,
        } = scene;
        if !self
            .pending_losses
            .get(&job.ship)
            .is_some_and(|pending| pending.job.operation == job.operation)
        {
            return Ok(None);
        }
        let ship = id(job.ship);
        let bubble = self.park.bubble_of(ship);
        let observed = self
            .observers
            .get(&job.character)
            .filter(|o| o.ship_id == job.ship && o.synced && o.loss_handoff.is_none())
            .map(|o| (self.members(bubble), !o.interrupted.get()));
        self.pending_losses.remove(&job.ship);
        if self.pilot_of.contains_key(&job.ship) {
            self.forget_observer(job.character);
        }
        self.park.remove(ship);
        self.ships.remove(&job.ship);
        self.checkpoints.forget(job.ship);
        self.combat.seats.remove(&ship);
        self.exploding.insert(ship);

        // The stock game UI adopts the replacement ego from AddBalls and the
        // ship-ID change in either order (00924:373–383, 658–666).
        let debris_id = debris.0.id;
        let capsule_id = capsule.as_ref().map(|entry| entry.slim.item_id);
        let mut came = vec![debris.0.id];
        let capsule_result = if let Some(capsule) = capsule {
            came.push(capsule.ball.id);
            self.insert_ship(capsule)
        } else {
            self.remove_aggression(job.character);
            Ok(())
        };
        let debris_result = self.insert_debris(debris);
        let mut handoff = None;
        let visual = if let Some((before, continuous)) = observed {
            let new_bubble = self.park.bubble_of(capsule_id.map_or(debris_id, id));
            let actions = if continuous {
                let after = self.members(new_bubble);
                let gone = before.difference(&after).copied().collect();
                let came = after.difference(&before).copied().collect::<Vec<_>>();
                self.view_changes(gone, &came)
            } else {
                // Only the terminal visual is safe until the complete state
                // replaces the client park if an old update missed admission.
                came.retain(|&ball| self.park.bubble_of(ball) == new_bubble);
                self.view_changes(vec![ship], &came)
            };
            let terminal_tick = self.park.tick();
            wire::destiny_update(terminal_tick, &actions, self.limits).map(|args| {
                let visual = LossVisual { args, terminal_tick };
                if continuous && actions.iter().any(|action| matches!(action, wire::Action::AddBalls { .. })) {
                    handoff = capsule_id.map(|capsule| (capsule, visual.capsule_state_at()));
                }
                Some(visual)
            })
        } else {
            Ok(None)
        };
        self.route_bubbles(Vec::new());
        capsule_result?;
        debris_result?;
        if let Some((capsule, first_state_at)) = handoff {
            self.hold_capsule_updates(job.character, capsule, first_state_at);
        }
        visual
    }

    pub(super) fn loss_superseded(&mut self, job: LossJob) {
        if self
            .pending_losses
            .get(&job.ship)
            .is_some_and(|pending| pending.job.operation == job.operation)
        {
            self.pending_losses.remove(&job.ship);
            self.leave(job.ship, None);
        }
    }

    fn dummy_loss(&mut self, ship: i64, position: Vector, cause: Cause) {
        let Some((_, kind)) = self.dummies.remove(&ship) else {
            return;
        };
        self.park.remove(ship);
        self.combat.seats.remove(&ship);
        if let Cause::Nuke { character, corporation } = cause {
            self.empty_wreck(ship, position, kind, character, Some(corporation));
        } else {
            self.empty_wreck(ship, position, kind, super::OWNER_SYSTEM, None);
        }
    }

    /// The wreck of an NPC, holding its loot for the pilot who killed it.
    pub(super) fn npc_wreck(&mut self, ship: i64, position: Vector, ty: &NpcType, owner: u64, cause: Cause) {
        if let Cause::Nuke { character, corporation } = cause {
            return self.empty_wreck(ship, position, ty.wreck, character, Some(corporation));
        }
        let killer = cause.shooter().and_then(|ball| Some(&self.ships.get(&u64::try_from(ball).ok()?)?.slim));
        let Some((character, corporation)) = killer.map(|slim| (slim.character_id, slim.corporation_id)) else {
            return self.empty_wreck(ship, position, ty.wreck, owner, None);
        };
        let loot = ty.loot.roll(&mut self.combat.rng);
        if loot.is_empty() {
            return self.empty_wreck(ship, position, ty.wreck, character, Some(corporation));
        }
        self.exploding.insert(ship);
        self.record_event(SpaceEvent::Wreck(NpcWreck {
            system: self.statics.system_id(),
            type_id: ty.wreck.type_id,
            owner: character,
            owner_corporation: corporation,
            launcher: u64::try_from(ship).ok(),
            created_sim: self.now.0,
            expires_sim: self.now.0.saturating_add(DUMMY_WRECK_LIFETIME),
            position,
            loot,
        }));
    }

    pub(super) fn stand_transient(&mut self, wreck: (Ball, Debris), expires: i64) {
        let ball = wreck.0.id;
        if self.insert_debris(wreck).is_ok() {
            self.transient_wrecks.insert((expires, ball));
        }
    }

    fn empty_wreck(&mut self, ship: i64, position: Vector, kind: DebrisType, owner_id: u64, corporation_id: Option<u64>) {
        self.exploding.insert(ship);
        if let Some(wreck) = crucysian_domain::ids::next_transient_id() {
            // No loot means no storage container. The pilot who won the wreck
            // still owns it, with the same corporation policy as a filled wreck.
            let rights = corporation_id.map(|_| crate::space::loss::loot_rights(owner_id, corporation_id, false));
            let slim = DebrisSlim {
                item_id: wreck as u64,
                type_id: kind.type_id,
                owner_id,
                corporation_id,
                loot_rights: Some(rights.unwrap_or_default()),
                wreck: Some(WreckSlim { launcher_id: Some(ship), empty: true }),
            };
            let expires = self.now.0.saturating_add(DUMMY_WRECK_LIFETIME);
            self.stand_transient(debris(kind, Debris { slim, container: None }, position), expires);
        }
    }

    pub(super) fn expire_dummy_wrecks(&mut self) {
        while let Some(&(at, _)) = self.transient_wrecks.first() {
            if at > self.now.0 {
                break;
            }
            let Some((_, wreck)) = self.transient_wrecks.pop_first() else {
                break;
            };
            // One storage has since taken in leaves by its own retirement.
            if self.debris.get(&wreck).is_some_and(|debris| debris.container.is_none()) {
                self.remove_debris(wreck);
            }
        }
    }

    pub(super) fn insert_debris(&mut self, (ball, debris): (Ball, Debris)) -> Result<()> {
        let id = ball.id;
        self.park.add(ball)?;
        self.containers.added(&debris);
        self.debris.insert(id, debris);
        self.schedule_expiry(id);
        Ok(())
    }
}

impl PendingLoss {
    fn submit(&mut self, worker: &dyn super::ProfileSink) {
        let (complete, attempt) = oneshot::channel();
        worker.submit_loss(self.job, Arc::clone(&self.report), complete);
        self.attempt = Some(attempt);
        self.retry_at = Instant::now() + self.delay;
        self.delay = (self.delay * 2).min(LOSS_RETRY_MAX);
    }
}

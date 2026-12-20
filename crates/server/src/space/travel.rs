//! The stock GM menu sends `/tr me ITEMID` (00803:1740–1748).
use super::{
    Command, INTERACTION_RANGE, JumpPlan, JumpRefusal, SpaceService, SpaceStep, criminal_refusal,
    refusal,
};
use crate::{chat::ChatContextScopes, login::LoginSession, service_registry::ServiceReply};
use anyhow::Result;
use crucysian_protocol::{
    Graph, Value,
    exceptions::{UserError, UserErrorArgs, UserErrorCode},
};
use crucysian_simulation::destiny::{Ball, Vector};
use crucysian_storage::{
    CharacterStateSnapshot,
    space::{SpaceMove, SpaceTrDestination, SpaceTrTarget},
};
use std::sync::Arc;

impl SpaceService {
    pub(crate) async fn travel_to(
        &self,
        session: &LoginSession,
        pilot: &CharacterStateSnapshot,
        target: u64,
    ) -> Result<ServiceReply> {
        let storage = self.storage.clone();
        let location = self
            .work
            .submit(move || storage.space_tr_target(target))?
            .await??;
        let source = pilot.solar_system_id;
        let ship = pilot.ship_item_id;
        match location {
            Some(SpaceTrTarget::Station(station)) => {
                if pilot.station_id == Some(station.station_id) {
                    return message("You are already docked at that station.");
                }
                let movement = SpaceMove::Tr {
                    actor_roles: session.roles(),
                    destination: SpaceTrDestination::Station(station.station_id),
                };
                let scopes = ChatContextScopes {
                    solar_system_id: station.system_id,
                    constellation_id: station.constellation_id,
                    region_id: station.region_id,
                };
                if pilot.is_in_space() {
                    if let Err(refused) = self.prepare_tr_departure(source, ship).await? {
                        return departure_refused(refused, "CantDockGlobalCriminalFlag");
                    }
                    self.commit_departure(session, (source, ship), movement, scopes, None, None)
                        .await
                } else {
                    self.transitions
                        .transfer(session, movement, scopes, None, None)
                        .await
                }
            }
            Some(SpaceTrTarget::Object { system, ball })
                if !pilot.is_in_space() || system != source =>
            {
                self.travel_to_remote_object(session, pilot, target, system, ball)
                    .await
            }
            location if pilot.is_in_space() => {
                // Live-only scenery, NPCs, asteroids and other transient balls
                // are owned by this system, even when they have no database row.
                let ball = match location {
                    Some(SpaceTrTarget::Object { ball, .. }) => ball,
                    _ => target,
                };
                let action = super::system::NpcOperation::Teleport(i64::try_from(ball)?);
                match self
                    .pilot_command(pilot, move |reply| Command::Npc {
                        ship_id: ship,
                        action,
                        reply,
                    })
                    .await?
                {
                    Some(Ok(text)) => Ok(ServiceReply::graph(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Unicode(text)],
                    }))),
                    Some(Err(reason)) => message(reason),
                    None => message("Your ship must be present and ready to transfer."),
                }
            }
            _ => message("No matching station or space object."),
        }
    }

    async fn travel_to_remote_object(
        &self,
        session: &LoginSession,
        pilot: &CharacterStateSnapshot,
        target: u64,
        system: u64,
        ball: u64,
    ) -> Result<ServiceReply> {
        let space = self.self_arc()?;
        let (statics, goal) = self
            .work
            .submit(move || -> Result<_> {
                let (statics, _) = space.system_blocking(system)?;
                Ok((statics, space.locate_blocking(system, ball)?))
            })?
            .await??;
        let Some(goal) = goal else {
            return message("The selected space object is unavailable.");
        };
        if goal.id == i64::try_from(pilot.ship_item_id)? {
            return message("Choose another target.");
        }

        let movement = |position| SpaceMove::Tr {
            actor_roles: session.roles(),
            destination: SpaceTrDestination::Object {
                target,
                system,
                ball,
                position,
            },
        };
        if pilot.is_in_space() {
            let carried = match self
                .prepare_tr_departure(pilot.solar_system_id, pilot.ship_item_id)
                .await?
            {
                Ok(carried) => carried,
                Err(refused) => return departure_refused(refused, "CantJumpGlobalCriminalFlag"),
            };
            let position = approach_point(&goal, carried.ball.radius);
            let plan = JumpPlan::new(carried, position, &statics);
            return self
                .commit_transfer(
                    session,
                    pilot.solar_system_id,
                    plan,
                    movement(position),
                    None,
                )
                .await;
        }

        let space = self.self_arc()?;
        let prepared = pilot.clone();
        let entry = self
            .work
            .submit(move || -> Result<std::result::Result<_, UserError>> {
                if let Some(refused) = crate::fitting::undock_refusal(&space.dogma, &prepared)? {
                    return Ok(Err(refused));
                }
                let mut timer = crate::phase_timer::PhaseTimer::start(format!(
                    "TR entry for {}",
                    prepared.character_id
                ));
                let entry = space.ship_entry(&prepared, goal.position, None, &mut timer)?;
                let position = approach_point(&goal, entry.ball.radius);
                timer.finish();
                Ok(Ok(entry.arrived_at(position)))
            })?
            .await??;
        let entry = match entry {
            Ok(entry) => entry,
            Err(refused) => return Ok(ServiceReply::user_error(refused)),
        };
        let position = entry.ball.position;
        let scopes = JumpPlan::destination_scopes(&statics);
        let space = self.self_arc()?;
        let enter: SpaceStep = Box::new(move |profile, _| {
            let mut entry = entry;
            entry.context_revision = profile.context_revision;
            space.enter_blocking(system, entry, None)
        });
        self.transitions
            .transfer(session, movement(position), scopes, None, Some(enter))
            .await
    }

    pub(super) async fn prepare_tr_departure(
        &self,
        system: u64,
        ship: u64,
    ) -> Result<std::result::Result<super::ShipEntry, JumpRefusal>> {
        let space = self.self_arc()?;
        let requested_at = self.clock.now()?;
        let prepare = || {
            let space = Arc::clone(&space);
            self.work.submit(move || space.begin_transfer(system, ship, None, requested_at))
        };
        let result = prepare()?.await??;
        if let Err(JumpRefusal::Settling(wait)) = result {
            tokio::time::sleep(wait).await;
            return prepare()?.await?;
        }
        Ok(result)
    }
}

fn approach_point(goal: &Ball, ship_radius: f32) -> Vector {
    let [x, y, z] = goal.position;
    [
        x + f64::from(goal.radius) + f64::from(ship_radius) + INTERACTION_RANGE * 0.8,
        y,
        z,
    ]
}

fn message(reason: &'static str) -> Result<ServiceReply> {
    refusal(UserErrorCode::SlashError, UserErrorArgs::Reason(reason))
}

fn departure_refused(refused: JumpRefusal, criminal: &'static str) -> Result<ServiceReply> {
    match refused {
        JumpRefusal::InWarp | JumpRefusal::Settling(_) => {
            message("Finish the current warp before using TR.")
        }
        JumpRefusal::Criminal(time) => criminal_refusal(criminal, time),
        _ => message("Your ship must be present and ready to transfer."),
    }
}

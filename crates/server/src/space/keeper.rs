//! Agent destinations and acceleration gates use the existing solar-system
//! owner and ordinary warp checks. No client coordinates are trusted.
use super::*;
use crate::missions::catalog::Encounter;
use crucysian_storage::missions::Mission;

#[derive(Clone, Copy)]
pub(super) enum Arrival {
    Warp(f64),
    Approach,
    Reconnect,
}

/// A saved ship can be on grid in a later pocket. Never spawn a locked
/// pocket, a grid half a system away, or a newly offered assignment.
pub(super) fn resume_room(m: Mission, plan: &Encounter, at: [f64; 3]) -> Option<usize> {
    if !m.accepted {
        return None;
    }
    for (index, room) in plan.pockets.iter().enumerate() {
        let center = crate::missions::catalog::landing(m, index);
        if (0..3).map(|i| (center[i] - at[i]).powi(2)).sum::<f64>() <= 1_000_000_f64.powi(2) {
            return Some(index);
        }
        if room.mask() & !m.cleared != 0 {
            break;
        }
    }
    None
}

pub(crate) struct Keeper(pub Arc<SpaceService>);
impl ServiceHandler for Keeper {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("gate activation requires reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let g = request.graph();
            ensure!(
                session.uses_storage(&self.0.storage)
                    && crate::bulk_service::ascii(g, request.method(), &self.0.strings)?
                        == b"ActivateAccelerationGate",
                "invalid gate request"
            );
            let [gate] = tuple(g, request.args())? else {
                return Ok(ServiceReply::public_error(PublicError::BadRequest));
            };
            let gate = integer(g, *gate)?;
            let pilot = session
                .selected_character()?
                .context("gate requires a pilot")?;
            let ship = pilot.ship_item_id;
            let result = self
                .0
                .pilot_command(&pilot, move |reply| Command::Acceleration {
                    ship,
                    gate,
                    reply,
                })
                .await?;
            match result {
                Some(Ok(())) => Ok(none_reply()),
                Some(Err(reason)) => {
                    refusal(UserErrorCode::CustomInfo, UserErrorArgs::Info(reason))
                }
                None => Ok(ServiceReply::public_error(PublicError::BadRequest)),
            }
        })
    }
}

impl SpaceService {
    /// Only on first space entry from a saved position, on the existing
    /// blocking worker. No per-tick journal reads or movement on reconnect.
    pub(super) fn restore_encounter(
        &self,
        profile: &CharacterStateSnapshot,
        position: [f64; 3],
    ) -> Result<()> {
        use crucysian_storage::agent_journal::AgentJournalContents;
        let Some(catalog) = self.mission_catalog.get() else {
            return Ok(());
        };
        let journal = self
            .storage
            .agent_journal_snapshot(crate::missions::request(profile))?;
        let AgentJournalContents::Missions(missions) = journal.contents else {
            return Ok(());
        };
        for m in missions {
            if !m.accepted || m.terms.delivery.is_some() || u64::from(m.agent.system) != profile.solar_system_id {
                continue;
            }
            let plan = catalog.encounter(m)?;
            if resume_room(m, &plan, position).is_none() {
                continue;
            }
            let (reply, done) = oneshot::channel();
            self.send_blocking(
                profile.solar_system_id,
                Command::Mission {
                    ship: profile.ship_item_id,
                    mission: Box::new(m),
                    plan,
                    arrival: Arrival::Reconnect,
                    reply,
                },
            )?;
            done.blocking_recv()
                .context("mission solar system stopped")?
                .map_err(|e| anyhow!(e))?;
            break;
        }
        Ok(())
    }
    pub(crate) fn refresh_agent_factions(
        &self,
        system: u64,
        character: u64,
        changes: &[crucysian_storage::standings::PersonalStanding],
    ) {
        if let Ok(tx) = self.running_system(system) {
            for s in changes
                .iter()
                .filter(|s| (500000..600000).contains(&s.from_id))
            {
                let _ = tx.blocking_send(Command::StandingChanged {
                    character,
                    faction: s.from_id.into(),
                    rating: s.standing,
                });
            }
        }
    }
    pub(crate) async fn visit_port(
        &self,
        pilot: &CharacterStateSnapshot,
        station: u32,
        warp: bool,
        range: f64,
    ) -> Result<Option<&'static str>> {
        let to = Place::Ball(i64::from(station));
        let order = if warp { Order::WarpTo { to, range } } else { Order::GotoPlace { to } };
        let ship_id = pilot.ship_item_id;
        let result = self.pilot_command(pilot, move |reply| Command::Move {
            ship_id,
            order,
            reply,
        }).await?;
        Ok(match result {
            Some(Ok(())) => None,
            Some(Err(_)) => Some("You cannot move to that station right now."),
            None => Some("Undock to travel to this station."),
        })
    }
    pub(crate) async fn visit_encounter(
        &self,
        pilot: &CharacterStateSnapshot,
        mission: Mission,
        plan: Arc<Encounter>,
        warp: bool,
        range: f64,
    ) -> Result<Option<&'static str>> {
        let ship = pilot.ship_item_id;
        let result = self
            .pilot_command(pilot, move |reply| Command::Mission {
                ship,
                mission: Box::new(mission),
                plan,
                arrival: if warp {
                    Arrival::Warp(range)
                } else {
                    Arrival::Approach
                },
                reply,
            })
            .await?;
        Ok(result.unwrap_or(Err("Undock to visit this mission.")).err())
    }
    pub(crate) fn close_encounter(&self, system: u32, ticket: i64) {
        if let Err(error) = self.send_existing(system.into(), Command::CloseMission { ticket }) {
            eprintln!("encounter cleanup {ticket} deferred until departure: {error:#}")
        }
    }
}

//! The one ordered context transition that changes where a pilot is: a docked
//! relocation to another station (`/dsolar`), an undock into the station's solar
//! system, a dock back into a station and a stargate jump to the gate's partner in
//! another system. Every kind settles skills, seals the
//! pilot's selected stream, moves station guest presence and chat membership, and
//! commits in one storage transaction before the session change and its reply are
//! published in order. Only the request, its storage commit, the session-change
//! fields and the space step differ.
use crate::{
    blocking_work::BlockingWork,
    character_control::{PendingCharacterSwitch, StationPresenceGate},
    chat::{ChatAuthority, ChatContextScopes, ChatContextTransition, context_transition_affected},
    dogma_service::DogmaService,
    inventory_service::same_inventory_context,
    login::LoginSession,
    outbound::{OutboundHub, OutboundIdentity, SelectedEvent, SelectedIdentity, SelectedTransition},
    phase_timer::PhaseTimer,
    service_registry::{ReplyCommit, ServiceReply},
    skills_service::SkillUpdateWake,
    space::{Departure, combat::SeatEntry},
    station_presence::{PreparedStationGuests, prepare_relocation_guests},
};
use anyhow::{Result, ensure};
use crucysian_domain::{
    clock::filetime_now, simulation_clock::SimulationClock, skills::SkillRules,
};
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, exceptions::PublicError};
use crucysian_storage::{
    CharacterStateSnapshot, Storage,
    character_publication::CharacterPublicationGuard,
    combat::{CombatLoss, LossDebris, LossKind, LossRequest, LostItem},
    kills::{Aftermath, LossReport},
    combat_checkpoint::Checkpoint,
    docked_relocation::{DockedDestinations, RelocationExecution, RelocationPreview, RelocationRequest},
    docked_ship_transitions::BoardingPublication,
    space::{SpaceMove, SpaceTrDestination, SpaceTransitionRequest},
};
use std::{sync::Arc, time::Duration};

/// Runs on the worker right after the move commits and presence is published:
/// a space transition enters or leaves the system's ballpark here.
pub(crate) type SpaceStep = Box<dyn FnOnce(&Arc<CharacterStateSnapshot>, Option<SeatEntry>) -> Result<()> + Send>;
pub(crate) type SpaceCapture = Box<dyn FnOnce() -> Result<Departure> + Send>;
pub(crate) type LossStep = Box<dyn FnOnce(&Arc<CharacterStateSnapshot>, LossDebris, Aftermath) -> Result<LossFrames> + Send>;

pub(crate) struct LossFrames {
    pub visual: Option<Vec<u8>>,
    pub after_change: Option<Box<dyn ReplyCommit>>,
}

enum Step {
    Space { capture: Option<SpaceCapture>, after: SpaceStep },
    Loss { checkpoint: Checkpoint, report: Arc<LossReport>, after: LossStep },
}

/// Where the pilot goes.
enum Move {
    /// To another system's station (`/dsolar`).
    Relocate { target: String },
    /// Into, out of or between solar systems (undock, dock, jump).
    Space { movement: SpaceMove, scopes: Option<ChatContextScopes> },
    Loss { request: LossRequest, scopes: Option<ChatContextScopes> },
}
#[derive(Clone, Copy)]
enum Request {
    Relocate(RelocationRequest),
    /// `scopes` are the chat scopes after the move when it leaves the pilot's
    /// system (a jump); undock and dock stay in it.
    Space { request: SpaceTransitionRequest, scopes: Option<ChatContextScopes> },
    Loss { request: LossRequest, scopes: Option<ChatContextScopes> },
}
impl Request {
    fn set_data_revision(&mut self, revision: u64) {
        match self {
            Request::Relocate(r) => r.expected_data_revision = revision,
            Request::Space { request, .. } => request.expected_data_revision = revision,
            Request::Loss { .. } => {}
        }
    }
    /// The station the pilot will be in afterwards (None in space).
    fn destination_station(&self) -> Option<u64> {
        match self {
            Request::Relocate(r) => Some(r.destination.station_id),
            Request::Space { request, .. } => match request.movement {
                SpaceMove::Dock { station } => Some(station),
                SpaceMove::Tr { destination: SpaceTrDestination::Station(station), .. } => Some(station),
                SpaceMove::Undock { .. } | SpaceMove::Jump { .. } | SpaceMove::Solar { .. }
                | SpaceMove::Tr { destination: SpaceTrDestination::Object { .. }, .. } => None,
            },
            Request::Loss { request, .. } => match request.kind {
                LossKind::Ship { .. } => None,
                LossKind::Pod { home_station } => Some(home_station),
            },
        }
    }
}

pub struct DockedRelocationService {
    storage: Storage,
    work: BlockingWork,
    rules: Arc<SkillRules>,
    clock: Arc<SimulationClock>,
    hub: Arc<OutboundHub>,
    chat: Arc<ChatAuthority>,
    updates: Arc<dyn SkillUpdateWake>,
    dogma: Arc<DogmaService>,
    limits: Limits,
    /// Every system's destination, read once from the static publication.
    destinations: Arc<DockedDestinations>,
}
impl DockedRelocationService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        rules: Arc<SkillRules>,
        clock: Arc<SimulationClock>,
        hub: Arc<OutboundHub>,
        chat: Arc<ChatAuthority>,
        updates: Arc<dyn SkillUpdateWake>,
        dogma: Arc<DogmaService>,
        limits: Limits,
    ) -> Result<Self> {
        let destinations = Arc::new(storage.docked_destinations()?);
        Ok(Self {
            storage,
            work,
            rules,
            clock,
            hub,
            chat,
            updates,
            dogma,
            limits,
            destinations,
        })
    }

    /// `/dsolar`: dock at another system's station.
    pub async fn relocate(&self, session: &LoginSession, target: String) -> Result<ServiceReply> {
        self.transition(session, Move::Relocate { target }, None).await
    }

    pub(crate) fn resolve_system(&self, target: &str) -> crucysian_storage::Result<u64> {
        self.destinations.resolve_system(target)
    }
    /// Undock from the pilot's station into its solar system; `step` enters the
    /// ship into that system's ballpark once the move has committed.
    pub(crate) async fn undock(
        &self,
        session: &LoginSession,
        station: u64,
        position: [f64; 3],
        step: SpaceStep,
    ) -> Result<ServiceReply> {
        let movement = SpaceMove::Undock { station, position };
        self.transition(session, Move::Space { movement, scopes: None }, Some(Step::Space { capture: None, after: step })).await
    }
    /// Dock at `station` in the pilot's system; `step` removes the ship from the
    /// ballpark once the move has committed.
    pub(crate) async fn dock(
        &self,
        session: &LoginSession,
        station: u64,
        capture: SpaceCapture,
        step: SpaceStep,
    ) -> Result<ServiceReply> {
        let movement = SpaceMove::Dock { station };
        self.transition(session, Move::Space { movement, scopes: None }, Some(Step::Space { capture: Some(capture), after: step })).await
    }
    /// A gate jump or GM relocation. Run the ballpark handoff after commit.
    pub(crate) async fn transfer(
        &self,
        session: &LoginSession,
        movement: SpaceMove,
        destination: ChatContextScopes,
        capture: Option<SpaceCapture>,
        step: Option<SpaceStep>,
    ) -> Result<ServiceReply> {
        self.transition(session, Move::Space { movement, scopes: Some(destination) }, step.map(|after| Step::Space { capture, after })).await
    }

    pub(crate) async fn combat_loss(
        &self, session: &LoginSession, request: LossRequest, scopes: Option<ChatContextScopes>, report: Arc<LossReport>,
        checkpoint: Checkpoint, step: LossStep,
    ) -> Result<ServiceReply> {
        self.transition(session, Move::Loss { request, scopes }, Some(Step::Loss { checkpoint, report, after: step })).await
    }

    pub(crate) fn offline_combat_loss(
        &self, request: LossRequest, report: Arc<LossReport>, checkpoint: Checkpoint,
    ) -> Result<(LossDebris, Aftermath)> {
        let loss = self.storage.commit_combat_loss(request, report, Some(checkpoint), Arc::clone(&self.rules), self.dogma.combat_loss_planner(),
            drops_for(request.operation), |_, _| Ok(OfflineLoss))?;
        Ok((loss_debris(&loss), loss.aftermath))
    }

    async fn transition(
        &self,
        session: &LoginSession,
        movement: Move,
        step: Option<Step>,
    ) -> Result<ServiceReply> {
        ensure!(
            session.uses_storage(&self.storage),
            "relocation authority mismatch"
        );
        let selected = session
            .selected_character()?
            .ok_or_else(|| anyhow::anyhow!("no selected character"))?;
        let mut timer = PhaseTimer::start(format!("context transition for {}", selected.character_id));
        let identity = session.outbound_identity();
        let old_identity = SelectedIdentity {
            character_id: selected.character_id,
            context_revision: selected.context_revision,
        };
        let storage = self.storage.clone();
        let expected = Arc::clone(&selected);
        let clock = Arc::clone(&self.clock);
        let destinations = Arc::clone(&self.destinations);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let initial = self.work.submit(move || -> Result<_> {
            let current =
                storage.character_state_snapshot(expected.account_id, expected.character_id)?;
            ensure!(
                same_inventory_context(&expected, &current),
                "relocation selection changed"
            );
            let (now_filetime, at_sim_time) = (filetime_now()?, clock.now()?);
            Ok(match movement {
                Move::Relocate { target } => Request::Relocate(RelocationRequest {
                    account_id: current.account_id,
                    character_id: current.character_id,
                    expected_context_revision: current.context_revision,
                    expected_data_revision: current.data_revision,
                    destination: destinations.resolve(&target)?,
                    now_filetime,
                    at_sim_time,
                }),
                Move::Space { movement, scopes } => Request::Space {
                    request: SpaceTransitionRequest {
                        account_id: current.account_id,
                        character_id: current.character_id,
                        expected_context_revision: current.context_revision,
                        expected_data_revision: current.data_revision,
                        movement,
                        now_filetime,
                        at_sim_time,
                    },
                    scopes,
                },
                Move::Loss { request, scopes } => {
                    ensure!(request.account_id == current.account_id && request.character_id == current.character_id
                        && request.ship_id == current.ship_item_id && request.expected_context_revision == current.context_revision,
                        "combat loss selection changed");
                    Request::Loss { request, scopes }
                }
            })
        })?;
        let mut request = match tokio::time::timeout_at(deadline, initial).await {
            Ok(result) => result??,
            Err(_) => return Ok(busy(&selected, "the request could not be prepared in time")),
        };
        timer.mark("resolve");
        let before = loop {
            if tokio::time::Instant::now() >= deadline {
                return Ok(busy(&selected, "timed out waiting for settlement"));
            }
            if !session
                .selected_character()?
                .is_some_and(|current| Arc::ptr_eq(&current, &selected))
            {
                return Ok(busy(&selected, "the selected character changed"));
            }
            let storage = self.storage.clone();
            let rules = Arc::clone(&self.rules);
            let updates = Arc::clone(&self.updates);
            let current_request = request;
            let job = self.work.submit(move || -> Result<_> {
                let preview = match current_request {
                    Request::Relocate(r) => storage.preview_docked_relocation(r, rules)?,
                    Request::Space { request, .. } => storage.preview_space_transition(request, rules)?,
                    Request::Loss { request, .. } => storage.preview_combat_loss(request, rules)?,
                };
                if let RelocationPreview::SettlementPending { snapshot, .. } = &preview {
                    updates.wake(identity, old_identity.context_revision, snapshot)?;
                }
                Ok(preview)
            })?;
            let attempted = match tokio::time::timeout_at(deadline, job).await {
                Ok(result) => result?,
                Err(_) => return Ok(busy(&selected, "the settlement preview did not finish in time")),
            };
            let preview = match attempted {
                Ok(value) => value,
                Err(error)
                    if matches!(
                        error.downcast_ref::<crucysian_storage::Error>(),
                        Some(crucysian_storage::Error::Conflict(_))
                    ) =>
                {
                    return Ok(busy(&selected, format!("the preview met a change: {error:#}")));
                }
                Err(error) => return Err(error),
            };
            match preview {
                RelocationPreview::SettlementPending { data_revision, .. } => {
                    request.set_data_revision(data_revision);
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
                        return Ok(busy(&selected, "skill training did not settle in time"));
                    }
                }
                RelocationPreview::Ready { profile, .. } => break profile,
            }
        };
        timer.mark("preview");
        let scopes = match request {
            Request::Relocate(r) => ChatContextScopes {
                solar_system_id: r.destination.system_id,
                constellation_id: r.destination.constellation_id,
                region_id: r.destination.region_id,
            },
            Request::Space { scopes: Some(scopes), .. } | Request::Loss { scopes: Some(scopes), .. } => scopes,
            // Undocking and docking stay in the pilot's own system.
            Request::Space { scopes: None, .. } | Request::Loss { scopes: None, .. } => ChatContextScopes {
                solar_system_id: selected.solar_system_id,
                constellation_id: selected.constellation_id,
                region_id: selected.region_id,
            },
        };
        let affected = context_transition_affected(&selected, scopes);
        let barrier = match self
            .hub
            .begin_selected_relocation(identity, old_identity, affected)
        {
            Ok(v) => v,
            Err(_) => return Ok(busy(&selected, "its selected stream could not start a relocation")),
        };
        match barrier.seal_by(deadline).await {
            Ok(true) => {}
            Ok(false) => return Ok(busy(&selected, "timed out sealing its selected stream")),
            Err(_) => return Ok(busy(&selected, "its selected stream could not be sealed")),
        }
        let destination_station = request.destination_station();
        let ship_only = matches!(request, Request::Loss { request: LossRequest { kind: LossKind::Ship { .. }, .. }, .. });
        let control = session.character_control();
        let handoff = if ship_only {
            control.begin_ship_switch(&selected).map(|control| (control, None))
        } else {
            control.begin_docked_relocation(&selected, destination_station).map(|(control, gate)| (control, Some(gate)))
        };
        let (control, gate) = match handoff {
            Ok(value) => value,
            Err(error)
                if error
                    .downcast_ref::<crate::character_control::StationPresenceUnavailable>()
                    .is_some() =>
            {
                return Err(error);
            }
            Err(error) => return Ok(busy(&selected, format!("its station handoff is unavailable: {error:#}"))),
        };
        let operation = match request {
            Request::Loss { request, .. } => request.operation,
            Request::Space { request, .. } => travel_operation(request.now_filetime)?,
            Request::Relocate(_) => {
                let mut operation = [0; 16];
                getrandom::fill(&mut operation)?;
                operation
            }
        };
        let storage = self.storage.clone();
        let hub = Arc::clone(&self.hub);
        let chat = Arc::clone(&self.chat);
        let updates = Arc::clone(&self.updates);
        let dogma = Arc::clone(&self.dogma);
        let rules_for_loss = Arc::clone(&self.rules);
        let old = Arc::clone(&selected);
        let limits = self.limits;
        let context = ChatContextTransition {
            session_id: session.session_id(),
            client_id: session.client_id(),
            roles: session.roles().bits(),
            selected: Arc::clone(&selected),
        };
        let sid = session.session_id();
        let client = session.client_id();
        let proxy = session.proxy_node_id();
        timer.mark("seal");
        let outcome = self.work.submit(move || -> Result<_> {
            let guests = gate.as_ref().map(|gate| prepare_relocation_guests(&storage, &hub, gate, &before, destination_station, limits)).transpose()?;
            timer.mark("guests");
            let mut step = step;
            let (mut departure, checkpoint, report) = match &mut step {
                Some(Step::Space { capture, .. }) => {
                    let departure = capture.take().map(|capture| capture()).transpose()?;
                    let checkpoint = departure.as_ref().map(|departure| departure.sample.clone());
                    (departure, checkpoint, None)
                }
                Some(Step::Loss { checkpoint, report, .. }) => (None, Some(checkpoint.clone()), Some(Arc::clone(report))),
                None => (None, None, None),
            };
            let moved_from = before.clone();
            // A combat checkpoint writes the hull's condition and charges in this
            // commit, so the state kept from before the undock is stale after it.
            let refreshed = checkpoint.is_some();
            let (mut prepared, (guard, _, loss)) = chat.with_context_transition(context, scopes, &barrier, |admission| {
                let prepare = move |profile: &CharacterStateSnapshot, wake: Option<u64>| admission.prepare(profile, move |shared_profile| {
                    let mut control = control;
                    if let Some(gate) = &gate {
                        gate.claim().map_err(|_| crucysian_storage::Error::Conflict("station handoff invalidated"))?;
                    }
                    let profile = Arc::clone(&shared_profile);
                    let change = match request {
                        Request::Loss { request: LossRequest { kind: LossKind::Pod { .. }, .. }, .. } => control.set_revived_profile(profile),
                        _ if ship_only => control.set_profile(profile),
                        _ => control.set_relocated_profile(profile),
                    };
                    change.map_err(|_| crucysian_storage::Error::Conflict("selected control changed"))?;
                    let (notification, response) = transition_frames(
                        sid, client, proxy, &old, &shared_profile, request, limits)
                        .map_err(|_| crucysian_storage::Error::Invalid("context session-change encoding failed"))?;
                    Ok(RelocationPublication { control, gate, guests, hub, identity, old: old_identity,
                        new: SelectedIdentity { character_id: shared_profile.character_id, context_revision: shared_profile.context_revision },
                        updates, training_ends: wake, response: Arc::new(response), notification: Arc::new(notification),
                        profile: Arc::clone(&shared_profile), dogma_input: None, prime: None,
                        barrier: None, guard: None, visual: None, after_change: None, armed: false, done: false })
                });
                let execution: RelocationExecution<_> = match request {
                    Request::Relocate(r) => storage.commit_docked_relocation(r, before, operation, prepare)?,
                    Request::Space { request, .. } => storage
                        .commit_space_transition(request, before, operation, checkpoint, prepare)
                        .map_err(space_commit_error)?,
                    Request::Loss { request, .. } => {
                        let report = report.unwrap_or_default();
                        let loss = storage.commit_combat_loss(request, report, checkpoint, rules_for_loss, dogma.combat_loss_planner(), drops_for(operation), prepare)?;
                        let lost = (loss_debris(&loss), loss.aftermath);
                        return Ok((loss.prepared, (Some(loss.publication), None, Some(lost))));
                    }
                };
                Ok((execution.prepared, (Some(execution.publication), execution.dogma_input, None)))
            }, |prepared, (guard, dogma_input, _)| {
                let guard = Arc::new(guard.take().ok_or_else(|| anyhow::anyhow!("station publication guard missing"))?);
                if let Some(gate) = &prepared.gate {
                    prepared.control.publish_committed_presence(gate, Arc::clone(&guard))?;
                } else {
                    prepared.control.publish_committed_space_switch(Arc::clone(&guard))?;
                }
                prepared.guard = Some(guard);
                prepared.dogma_input = dogma_input.take();
                Ok(())
            })?;
            ensure!(guard.is_none(), "station guard not installed");
            timer.mark("commit");
            if let (Some(guests), Some(gate)) = (&mut prepared.guests, &prepared.gate) {
                guests.publish_departure()?;
                let arriving = guests.moving_guest();
                prepared.control.publish_guest_presence(gate, Some(arriving))?;
                guests.publish_arrival()?;
            }
            prepared.gate.take();
            timer.mark("publish");
            // The move has committed. A failure here must end this session, not
            // look like contention that the dispatcher would retry.
            if !refreshed {
                dogma.relocated(&moved_from, &prepared.profile);
            }
            // Once a dock commits, retire the old seat even if rendering
            // the station's ship state will fail. Otherwise a reconnect
            // can undock an item that still occupies its old ballpark.
            match step {
                Some(Step::Space { after, .. }) => after(&prepared.profile, departure.as_mut().and_then(|departure| departure.seat.take()))?,
                Some(Step::Loss { after, .. }) => {
                    let (debris, aftermath) = loss.ok_or_else(|| anyhow::anyhow!("committed loss debris missing"))?;
                    let frames = after(&prepared.profile, debris, aftermath)?;
                    prepared.visual = frames.visual;
                    prepared.after_change = frames.after_change;
                }
                None => {}
            }
            if prepared.profile.is_docked() {
                let prime = dogma.ship_prime_event(&prepared.profile, prepared.dogma_input.as_ref())
                    .map_err(|error| anyhow::anyhow!("station ship prime failed: {error}"))?;
                prepared.prime = Some(prime);
            }
            timer.mark("prime");
            Ok((prepared, barrier, timer))
        })?.await?;
        let (mut publication, barrier, timer) = match outcome {
            Ok(ready) => ready,
            Err(error) => return transition_error(&selected, error),
        };
        timer.finish();
        publication.barrier = Some(barrier);
        let response = Arc::clone(&publication.response);
        let notification = Arc::clone(&publication.notification);
        let visual = publication.visual.take();
        let mut reply = ServiceReply::session_transition(
            response,
            notification,
            Box::new(publication),
        );
        reply.pre_response.extend(visual);
        Ok(reply)
    }
}

struct OfflineLoss;
impl BoardingPublication for OfflineLoss {
    fn committed(&mut self) {}
}

/// A travel receipt is indexed three times (move, metadata and transition).
/// Group new entries by the server's wall-clock second so a busy checkpoint
/// touches nearby leaves in each index. Each move has 96 random bits even
/// when a clock repeats or wraps. Execution order still uses the character's
/// revision and all uniqueness checks remain in the committing transaction.
fn travel_operation(now_filetime: u64) -> Result<[u8; 16]> {
    let second = crucysian_domain::clock::unix_seconds(now_filetime) as u32;
    let mut operation = [0; 16];
    operation[..4].copy_from_slice(&second.to_be_bytes());
    getrandom::fill(&mut operation[4..])?;
    Ok(operation)
}

fn loss_debris<P>(loss: &CombatLoss<P>) -> LossDebris {
    LossDebris { container: loss.standing, empty: loss.dropped.is_empty() }
}

fn drops_for(operation: [u8; 16]) -> impl FnMut(&LostItem) -> bool + Send + 'static {
    let (first, second) = operation.split_at(8);
    let seed = u64::from_le_bytes(first.try_into().expect("eight bytes"))
        ^ u64::from_le_bytes(second.try_into().expect("eight bytes"));
    let mut rng = crucysian_simulation::combat::CombatRng::new(seed);
    move |_| rng.next_f64() < 0.5
}

// The writer compares the preview with the current pilot before changing
// anything. Mark only that refusal at the call site. Later publication and
// ballpark steps must never turn a committed move into a retryable reply.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct StaleSpaceSnapshot(crucysian_storage::Error);

fn space_commit_error(error: crucysian_storage::Error) -> anyhow::Error {
    match error {
        crucysian_storage::Error::Conflict("space transition snapshot changed") => {
            StaleSpaceSnapshot(error).into()
        }
        other => other.into(),
    }
}

fn transition_error(
    selected: &CharacterStateSnapshot,
    error: anyhow::Error,
) -> Result<ServiceReply> {
    if let Some(&reason) = error.downcast_ref::<crate::space::system::DepartureRefusal>() {
        return reason.reply();
    }
    if error.is::<StaleSpaceSnapshot>() || error.is::<crate::station_presence::StaleMovingGuest>() {
        Ok(busy(selected, error))
    } else {
        Err(error)
    }
}

/// A transition refused before it changed anything: the client shows "Server busy"
/// and may retry; the reason goes to the server log so no refusal is silent.
fn busy(selected: &CharacterStateSnapshot, why: impl std::fmt::Display) -> ServiceReply {
    eprintln!("context transition for {} refused as busy: {why}", selected.character_id);
    ServiceReply::public_error(PublicError::Busy)
}

/// The session change and the RPC result for one committed move.
fn transition_frames(
    session_id: u64,
    client_id: u64,
    proxy: u64,
    old: &CharacterStateSnapshot,
    new: &CharacterStateSnapshot,
    request: Request,
    limits: Limits,
) -> Result<(Graph, Graph)> {
    Ok(match request {
        Request::Relocate(_) => {
            let notification = crate::character_session_notification::docked_relocation_graph(
                session_id, client_id, new.account_id, proxy, old, new, limits,
            )?;
            let response = Graph {
                root: 0,
                nodes: vec![Value::Unicode(format!(
                    "Docked at station {}.",
                    new.docked_station()?
                ))],
            };
            encode_legacy(&response, limits)?;
            (notification, response)
        }
        Request::Space { request, .. } => {
            let graph = match request.movement {
                SpaceMove::Jump { .. } | SpaceMove::Solar { .. } => crate::character_session_notification::jump_transition_graph,
                SpaceMove::Tr { .. } => crate::character_session_notification::tr_transition_graph,
                SpaceMove::Undock { .. } | SpaceMove::Dock { .. } => {
                    crate::character_session_notification::space_transition_graph
                }
            };
            let notification = graph(session_id, client_id, new.account_id, proxy, old, new, limits)?;
            // ship.Undock, beyonce.CmdDock and beyonce.CmdStargateJump return
            // nothing the client reads (00090:595-707, 00803:4587-4593, 4671).
            let result = match request.movement {
                SpaceMove::Solar { system, .. } => Value::Unicode(format!("Moved your ship to solar system {system}.")),
                SpaceMove::Tr { destination: SpaceTrDestination::Station(station), .. } => {
                    Value::Unicode(format!("Docked at station {station}."))
                }
                SpaceMove::Tr { .. } => Value::Unicode("Moved to the selected object's approach range.".to_owned()),
                _ => Value::None,
            };
            (notification, Graph { root: 0, nodes: vec![result] })
        }
        Request::Loss { request, .. } => {
            let notification = match request.kind {
                LossKind::Ship { .. } => crate::character_session_notification::ship_change_graph(
                    session_id, client_id, new.account_id, proxy, old.ship_item_id, new.ship_item_id, limits,
                )?,
                LossKind::Pod { .. } => crate::character_session_notification::revive_transition_graph(
                    session_id, client_id, new.account_id, proxy, old, new, limits,
                )?,
            };
            (notification, Graph { root: 0, nodes: vec![Value::None] })
        }
    })
}

struct RelocationPublication {
    control: PendingCharacterSwitch,
    gate: Option<StationPresenceGate>,
    guests: Option<PreparedStationGuests>,
    hub: Arc<OutboundHub>,
    identity: OutboundIdentity,
    old: SelectedIdentity,
    new: SelectedIdentity,
    updates: Arc<dyn SkillUpdateWake>,
    training_ends: Option<u64>,
    response: Arc<Graph>,
    notification: Arc<Graph>,
    profile: Arc<CharacterStateSnapshot>,
    /// The pilot's dogma inputs as the move committed them (read in its transaction).
    dogma_input: Option<crucysian_storage::dogma::DogmaInputRevision>,
    prime: Option<Arc<SelectedEvent>>,
    barrier: Option<SelectedTransition>,
    guard: Option<Arc<CharacterPublicationGuard>>,
    visual: Option<Vec<u8>>,
    after_change: Option<Box<dyn ReplyCommit>>,
    armed: bool,
    done: bool,
}
impl BoardingPublication for RelocationPublication {
    fn committed(&mut self) {
        self.armed = true;
        if let Some(guests) = &mut self.guests { guests.committed(); }
    }
}
impl ReplyCommit for RelocationPublication {
    fn commit(mut self: Box<Self>) {
        // Each step is ordered. Log the first failed step only, without the
        // pilot's identity, location or packet contents.
        let delivered = |step: &'static str, ok: bool| {
            if !ok {
                eprintln!("relocation delivery failed at {step}");
            }
            ok
        };
        let control = if self.guests.is_some() { self.control.commit_docked_relocation() } else { self.control.commit_switch() };
        let success = delivered("selection", control.is_ok())
            && delivered("outbound barrier", self
                .barrier
                .take()
                .is_some_and(|barrier| barrier.commit(self.new).is_ok()))
            // A docked arrival primes the station ship view; space has no prime.
            && delivered("station inventory", match self.prime.take() {
                Some(prime) => self
                    .hub
                    .try_reserve_selected_at(self.identity, self.new, &[prime])
                    .map(|publication| publication.commit())
                    .is_ok(),
                None => true,
            })
            && delivered("training", self
                .updates
                .wake_training(
                    self.identity,
                    self.new.context_revision,
                    self.new.character_id,
                    self.training_ends,
                )
                .is_ok())
            && delivered("guest list", self.guests.as_mut().is_none_or(|guests| guests.finish().is_ok()));
        if success {
            self.done = true;
            if let Some(after) = self.after_change.take() { after.commit(); }
        }
    }
}
impl Drop for RelocationPublication {
    fn drop(&mut self) {
        if self.armed && !self.done {
            // A committed move must publish its old-station departure before
            // the station gate field is dropped, even if later preparation or
            // the mover's socket fails.
            if let Some(guests) = &mut self.guests { let _ = guests.publish_departure(); }
            self.hub.close_selected_at(self.identity, self.old);
            self.hub.close_selected_at(self.identity, self.new);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_registry::ReplyBody;
    use crucysian_storage::Error;

    #[test]
    fn simultaneous_moves_have_distinct_keys_with_a_shared_time_prefix() -> Result<()> {
        use crucysian_domain::clock::FILETIME_SECOND;
        let before = (11_644_473_600 + 0x67ff_ffff) * FILETIME_SECOND;
        let next = travel_operation(before + FILETIME_SECOND)?;
        let mut ids = std::collections::HashSet::new();
        for tick in 0..256 {
            let id = travel_operation(before + tick)?;
            assert!(id < next);
            assert_eq!(&id[..4], &0x67ff_ffff_u32.to_be_bytes());
            assert!(ids.insert(id));
        }
        Ok(())
    }

    #[test]
    fn stale_guest_is_retryable_only_at_the_precommit_membership_read() -> Result<()> {
        use crate::station_presence::moving_guest_error;
        let selected = crate::chat::tests::profile(91_000_001);
        let stale = || Error::Conflict("station presence snapshot changed");
        let reply = transition_error(&selected, moving_guest_error(stale()))?;
        assert!(matches!(reply.body, ReplyBody::PublicError(PublicError::Busy)));
        assert!(reply.session_change.is_none() && reply.commit.is_none());
        for error in [
            anyhow::Error::new(stale()),
            moving_guest_error(Error::Conflict("station membership missing")),
            moving_guest_error(Error::Invalid("station presence bounds")),
        ] {
            assert!(transition_error(&selected, error).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_departure_refused_by_the_park_is_not_a_committed_transition() -> Result<()> {
        use crate::space::system::DepartureRefusal;
        let selected = crate::chat::tests::profile(91_000_001);
        for reason in [
            DepartureRefusal::InWarp,
            DepartureRefusal::Jumping,
            DepartureRefusal::TooFar(3500.),
            DepartureRefusal::Criminal(42),
            DepartureRefusal::Cloaked,
        ] {
            let reply = transition_error(&selected, reason.into())?;
            assert!(matches!(reply.body, ReplyBody::UserError(_)));
            assert!(reply.session_change.is_none() && reply.commit.is_none());
        }
        let busy = transition_error(&selected, DepartureRefusal::Busy.into())?;
        assert!(matches!(busy.body, ReplyBody::PublicError(PublicError::Busy)));
        assert!(busy.session_change.is_none() && busy.commit.is_none());
        Ok(())
    }

    #[test]
    fn stale_space_snapshot_is_busy_only_at_the_storage_commit_boundary() -> Result<()> {
        let mut selected = crate::chat::tests::profile(91_000_001);
        selected.station_id = None;
        selected.ship_location_id = selected.solar_system_id;
        let stale = || Error::Conflict("space transition snapshot changed");
        let reply = transition_error(&selected, space_commit_error(stale()))?;
        assert!(matches!(
            reply.body,
            ReplyBody::PublicError(PublicError::Busy)
        ));
        assert!(reply.session_change.is_none() && reply.commit.is_none());
        // A later step is already committed. Even an identical error from it
        // must keep the normal failure path, as must an unrelated conflict.
        for error in [
            anyhow::Error::new(stale()),
            space_commit_error(Error::Conflict("departure combat context changed")),
        ] {
            let Err(error) = transition_error(&selected, error) else {
                panic!("unexpected transition refusal")
            };
            assert!(matches!(
                error.downcast_ref::<Error>(),
                Some(Error::Conflict(_))
            ));
        }
        Ok(())
    }
}

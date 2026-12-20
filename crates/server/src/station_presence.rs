//! Join bounded live selected leases to one fenced canonical membership read.
use crate::{
    blocking_work::BlockingWork,
    character_control::{
        CharacterControlHandle, StationPresenceBusy, StationPresenceChanges, StationPresenceGate,
        StationPresenceLifecycle,
    },
    chat::ChatPublication,
    docked_services::{
        StationGuest, StationGuestRequest, StationGuestSnapshot, StationGuestSource,
    },
    login::LoginRegistry,
    outbound::{OutboundHub, OutboundIdentity, SelectedEvent, SelectedIdentity},
};
use anyhow::{Result, ensure};
use crucysian_protocol::{Graph, Limits, Value, encode_legacy};
use crucysian_storage::Storage;
use std::sync::Arc;
pub struct StationPresence {
    storage: Storage,
    logins: LoginRegistry,
}
#[derive(Debug)]
enum PresenceRetry {
    Station,
    Publication,
}
impl std::fmt::Display for PresenceRetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "station presence admission: {self:?}")
    }
}
impl std::error::Error for PresenceRetry {}

#[derive(Clone)]
pub(crate) struct StationLifecycle {
    storage: Storage,
    hub: Arc<OutboundHub>,
    work: BlockingWork,
    limits: Limits,
    releases: Arc<StationPresenceChanges>,
    runtime: Arc<std::sync::OnceLock<tokio::runtime::Handle>>,
    /// Space, told when a pilot whose ship is in space logs off.
    space: Arc<std::sync::OnceLock<Arc<crate::space::SpaceService>>>,
}
impl StationLifecycle {
    pub(crate) fn install_space(&self, space: Arc<crate::space::SpaceService>) -> Result<()> {
        self.space
            .set(space)
            .map_err(|_| anyhow::anyhow!("space installed twice"))
    }
    pub(crate) fn new(
        storage: Storage,
        hub: Arc<OutboundHub>,
        work: BlockingWork,
        limits: Limits,
    ) -> Result<Self> {
        let receiver = storage.subscribe_publication_releases()?;
        let releases = Arc::new(StationPresenceChanges::new());
        let signal = Arc::clone(&releases);
        std::thread::Builder::new()
            .name("station-publication-wake".into())
            .spawn(move || {
                while receiver.recv().is_ok() {
                    signal.signal();
                }
            })?;
        Ok(Self {
            storage,
            hub,
            work,
            limits,
            releases,
            runtime: Arc::new(std::sync::OnceLock::new()),
            space: Arc::new(std::sync::OnceLock::new()),
        })
    }
    async fn change(
        &self,
        handle: CharacterControlHandle,
        initial: Option<Arc<crucysian_storage::CharacterStateSnapshot>>,
    ) -> Result<()> {
        let entering = initial.is_some();
        let changes = handle.presence_changes();
        let memberships = handle.presence_memberships();
        loop {
            let station_revision = changes.revision();
            let membership_revision = memberships.revision();
            let release_revision = self.releases.revision();
            let subject = if let Some(profile) = &initial {
                (Arc::clone(profile), None)
            } else {
                handle.closing_presence()?
            };
            let character = subject.0.character_id;
            let storage = self.storage.clone();
            let hub = Arc::clone(&self.hub);
            let worker_handle = handle.clone();
            let limits = self.limits;
            let space = self.space.get().cloned();
            let result = self
                .work
                .submit_when_available(move || -> Result<()> {
                    let (profile, shared_guard) = subject;
                    let (fresh, mut guard) = if entering || shared_guard.is_some() {
                        (
                            storage.character_state_snapshot(
                                profile.account_id,
                                profile.character_id,
                            )?,
                            shared_guard,
                        )
                    } else {
                        let (fresh, guard) = storage
                            .reserve_character_publication(profile.account_id, profile.character_id)
                            .map_err(|error| {
                                if matches!(error, crucysian_storage::Error::PublicationBusy
                                    | crucysian_storage::Error::Conflict("too many character publications")) {
                                    anyhow::Error::new(PresenceRetry::Publication)
                                } else {
                                    error.into()
                                }
                            })?;
                        (fresh, Some(Arc::new(guard)))
                    };
                    // A remote acceptance can commit just before disconnect. Release
                    // the exact closing lease under the current publication fence.
                    // An arrival always requires the current selected context.
                    ensure!(
                        crate::inventory_service::same_inventory_context(&profile, &fresh)
                            || (!entering && crate::character_control::membership_successor(&profile, &fresh)),
                        "station subject changed"
                    );
                    let fresh = Arc::new(fresh);
                    let membership = storage
                        .station_presence_memberships(vec![Arc::clone(&fresh)])?
                        .into_iter()
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("station membership unavailable"))?;
                    let (departure, arrival) = station_guest_events(
                        StationGuest {
                            character_id: profile.character_id,
                            corporation_id: membership.corporation_id,
                            alliance_id: membership.affiliation.alliance_id,
                            war_faction_id: membership.affiliation.war_faction_id,
                        },
                        limits,
                    )?;
                    let event = if entering { arrival } else { departure };
                    // All storage reads and the subject's publication fence are
                    // prepared first; the room and its feed then change together.
                    let event = hub.prepare_feed_event(&event)?;
                    let guest = StationGuest {
                        character_id: profile.character_id,
                        corporation_id: membership.corporation_id,
                        alliance_id: membership.affiliation.alliance_id,
                        war_faction_id: membership.affiliation.war_faction_id,
                    };
                    let recipient = entering
                        .then(|| {
                            hub.selected_recipient(
                                worker_handle.session_id(),
                                worker_handle.client_id(),
                                profile.character_id,
                            )
                        })
                        .flatten();
                    if !entering && profile.is_in_space() && let Some(space) = &space {
                        worker_handle.release_space_departure_fence(&profile)?;
                        drop(guard.take());
                        if let Err(error) = space.pilot_left_blocking(&profile, &fresh) {
                            eprintln!("space: {} logoff not settled: {error:#}", profile.character_id);
                        }
                    }
                    worker_handle
                        .publish_station_presence(&profile, entering, guest, &event, recipient)
                        .map_err(|error| {
                            if error.downcast_ref::<StationPresenceBusy>().is_some() {
                                anyhow::Error::new(PresenceRetry::Station)
                            } else {
                                error
                            }
                        })?;
                    drop(guard);
                    Ok(())
                })
                .await?
                .await?;
            match result {
                Ok(()) => {
                    self.record_session_time(character, entering);
                    return Ok(());
                }
                Err(error) if error.downcast_ref::<PresenceRetry>().is_some() => {
                    match error.downcast_ref::<PresenceRetry>().unwrap() {
                        PresenceRetry::Station => changes.wait(station_revision).await,
                        PresenceRetry::Publication => {
                            tokio::select! {
                                _ = self.releases.wait(release_revision) => {},
                                _ = memberships.wait(membership_revision) => {},
                            }
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
}
impl StationLifecycle {
    /// Corporation member tracking's last-online times, recorded off the reply path:
    /// a lost record only makes "last online" less exact.
    fn record_session_time(&self, character: u64, entering: bool) {
        let storage = self.storage.clone();
        let _ = self.work.submit(move || {
            let recorded = crate::clock::filetime_now().map_err(anyhow::Error::from).and_then(|now| {
                if entering {
                    storage.record_logon(character, now)
                } else {
                    storage.record_logoff(character, now)
                }
                .map_err(anyhow::Error::from)
            });
            if let Err(error) = recorded {
                eprintln!("session time for {character} not recorded: {error:#}");
            }
        });
    }
}
impl StationPresenceLifecycle for StationLifecycle {
    fn attach(
        &self,
        handle: CharacterControlHandle,
        profile: Arc<crucysian_storage::CharacterStateSnapshot>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
        let this = self.clone();
        Box::pin(async move {
            let runtime = tokio::runtime::Handle::try_current()?;
            let _ = this.runtime.set(runtime);
            this.change(handle, Some(profile)).await
        })
    }
    fn hub(&self) -> Option<Arc<OutboundHub>> {
        Some(Arc::clone(&self.hub))
    }
    fn detach(&self, handle: CharacterControlHandle) {
        if let Some(runtime) = self.runtime.get().cloned() {
            let this = self.clone();
            runtime.spawn(async move {
                let failed = handle.clone();
                if let Err(error) = this.change(handle, None).await {
                    failed.fail_presence();
                    eprintln!("station departure could not be ordered: {error:#}");
                }
            });
        } else {
            handle.fail_presence();
        }
    }
}

/// Deferred all-or-none reservations for actual old/new station observers.
/// Before commit, Drop cancels them; after commit, it publishes any needed
/// departure even if the mover's stream fails.
pub(crate) struct PreparedStationGuests {
    /// The moving pilot's own guest entry (for the room it enters).
    moving_guest: StationGuest,
    departure: Option<Box<dyn ChatPublication>>,
    arrival: Option<Box<dyn ChatPublication>>,
    _peer_guards: Vec<crucysian_storage::character_publication::CharacterPublicationGuard>,
    committed: bool,
    departed: bool,
    arrived: bool,
}
impl PreparedStationGuests {
    pub(crate) fn moving_guest(&self) -> StationGuest {
        self.moving_guest
    }
    /// Arm failure recovery only after the durable relocation commits.
    pub(crate) fn committed(&mut self) {
        self.committed = true;
    }
    /// Only after the relocation's SQLite transaction commits.
    pub(crate) fn publish_departure(&mut self) -> Result<()> {
        ensure!(
            self.committed && !self.departed,
            "station relocation is not committed"
        );
        if let Some(publication) = self.departure.take() {
            publication.commit();
        }
        self.departed = true;
        Ok(())
    }
    /// Only after the durable relocation commits and departure is published.
    pub(crate) fn publish_arrival(&mut self) -> Result<()> {
        ensure!(
            self.departed && !self.arrived,
            "station departure was not published or arrival already sent"
        );
        if let Some(publication) = self.arrival.take() {
            publication.commit();
        }
        self.arrived = true;
        self._peer_guards.clear();
        Ok(())
    }
    /// Called only once the moving client's ordered context write succeeds.
    pub(crate) fn finish(&mut self) -> Result<()> {
        ensure!(self.arrived, "station arrival was not published");
        Ok(())
    }
}
impl Drop for PreparedStationGuests {
    fn drop(&mut self) {
        if self.committed && !self.departed {
            if let Some(departure) = self.departure.take() {
                departure.commit();
            }
        }
    }
}

/// A pilot changed between the relocation preview and the membership read.
/// This is detected before any reservations or writes for the move.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(crate) struct StaleMovingGuest(crucysian_storage::Error);

pub(crate) fn moving_guest_error(error: crucysian_storage::Error) -> anyhow::Error {
    match error {
        crucysian_storage::Error::Conflict("station presence snapshot changed") => {
            StaleMovingGuest(error).into()
        }
        other => other.into(),
    }
}

/// Prepare bounded station notifications without holding registry, hub, or
/// SQLite locks across waits. The gate must remain live through commit.
pub(crate) fn prepare_relocation_guests(
    storage: &Storage,
    hub: &Arc<OutboundHub>,
    gate: &StationPresenceGate,
    moving: &crucysian_storage::CharacterStateSnapshot,
    destination_station: Option<u64>,
    limits: Limits,
) -> Result<PreparedStationGuests> {
    ensure!(
        gate.is_live()
            && crate::character_control::station_handoff_valid(moving.station_id, destination_station),
        "station relocation gate unavailable"
    );
    let selected = gate
        .recipients
        .iter()
        .filter(|peer| peer.profile.character_id == moving.character_id)
        .collect::<Vec<_>>();
    ensure!(
        selected.len() == 1
            && crate::inventory_service::same_inventory_context(&selected[0].profile, moving),
        "moving station selection changed"
    );
    // The membership query already checks the full snapshot in its read
    // transaction. Compare directly with the preview, with no intervening
    // read that can race a skill update or a market settlement.
    let memberships = storage
        .station_presence_memberships(vec![Arc::new(moving.clone())])
        .map_err(moving_guest_error)?;
    let membership = memberships
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing moving membership"))?;
    ensure!(
        membership.corporation_id == moving.corporation_id
            && membership.affiliation.corporation_id == moving.corporation_id,
        "moving membership changed"
    );
    let moving_guest = StationGuest {
        character_id: moving.character_id,
        corporation_id: membership.corporation_id,
        alliance_id: membership.affiliation.alliance_id,
        war_faction_id: membership.affiliation.war_faction_id,
    };
    let (departure_event, arrival_event) = station_guest_events(moving_guest, limits)?;
    let mut old_peers = Vec::new();
    let mut new_peers = Vec::new();
    let mut guards = Vec::new();
    for peer in &gate.recipients {
        if peer.profile.character_id == moving.character_id {
            continue;
        }
        ensure!(
            peer.profile.station_id.is_some()
                && (peer.profile.station_id == moving.station_id
                    || peer.profile.station_id == destination_station),
            "foreign station in handoff gate"
        );
        let (fresh, guard) = storage
            .reserve_character_publication(peer.profile.account_id, peer.profile.character_id)?;
        if !crate::inventory_service::same_inventory_context(&peer.profile, &fresh) {
            // The observer cannot advance its selected lease while we own
            // this gate. Yield before committing or delivering anything.
            return Err(StaleMovingGuest(crucysian_storage::Error::Conflict(
                "station observer changed",
            )).into());
        }
        let identity = OutboundIdentity {
            session_id: peer.session_id,
            client_id: peer.client_id,
            account_id: fresh.account_id,
        };
        let selected = SelectedIdentity {
            character_id: fresh.character_id,
            context_revision: fresh.context_revision,
        };
        if fresh.station_id.is_some() && fresh.station_id == moving.station_id {
            old_peers.push((identity, selected));
        } else {
            new_peers.push((identity, selected));
        }
        guards.push(guard);
    }
    ensure!(gate.is_live(), "station observer disconnected");
    let departure = reserve_station_event(hub, &old_peers, &departure_event)?;
    let arrival = reserve_station_event(hub, &new_peers, &arrival_event)?;
    ensure!(
        gate.is_live(),
        "station observer disconnected during reservation"
    );
    Ok(PreparedStationGuests {
        moving_guest,
        departure,
        arrival,
        _peer_guards: guards,
        committed: false,
        departed: false,
        arrived: false,
    })
}

fn reserve_station_event(
    hub: &OutboundHub,
    peers: &[(OutboundIdentity, SelectedIdentity)],
    event: &Arc<SelectedEvent>,
) -> std::result::Result<Option<Box<dyn ChatPublication>>, crate::outbound::SelectedReserveError> {
    if peers.is_empty() {
        return Ok(None);
    }
    hub.try_reserve_exact_selected_deferred(peers, |_| Ok(Arc::clone(event)))
        .map(Some)
}
impl StationPresence {
    pub fn new(storage: Storage, logins: LoginRegistry) -> Self {
        Self { storage, logins }
    }
}
impl StationGuestSource for StationPresence {
    fn uses_storage(&self, storage: &Storage) -> Result<bool> {
        Ok(self.storage.same_authority(storage))
    }
    fn guests(&self, requester: StationGuestRequest) -> Result<StationGuestSnapshot> {
        let (guests, guard) = self
            .logins
            .reserve_station_guest_read(&self.storage, &requester)?;
        Ok(StationGuestSnapshot {
            guests,
            hold: Arc::new(guard),
        })
    }
    fn presence_changes(&self) -> Option<Arc<StationPresenceChanges>> {
        Some(self.logins.presence_changes())
    }
}

/// Stock station observers receive one tuple argument, joined from the
/// canonical current membership at the selected transition boundary.
/// Reserving recipients and ordering these events is a separate operation.
pub(crate) fn station_guest_events(
    guest: StationGuest,
    limits: Limits,
) -> Result<(Arc<SelectedEvent>, Arc<SelectedEvent>)> {
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut fields = Vec::with_capacity(4);
    for id in [
        Some(guest.character_id),
        Some(guest.corporation_id),
        guest.alliance_id,
        guest.war_faction_id,
    ] {
        let value = match id {
            Some(id) => {
                ensure!(id > 0, "invalid station guest identity");
                Value::Int(i64::try_from(id)?)
            }
            None => Value::None,
        };
        fields.push(graph.nodes.len());
        graph.nodes.push(value);
    }
    let record = graph.nodes.len();
    graph.nodes.push(Value::Tuple(fields));
    graph.root = graph.nodes.len();
    graph.nodes.push(Value::Tuple(vec![record]));
    encode_legacy(&graph, limits)?;
    let graph = Arc::new(graph);
    Ok((
        Arc::new(SelectedEvent {
            name: "OnCharNoLongerInStation",
            arguments: Arc::clone(&graph),
        }),
        Arc::new(SelectedEvent {
            name: "OnCharNowInStation",
            arguments: graph,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::decode;

    #[tokio::test(flavor = "current_thread")]
    async fn committed_move_then_disconnect_notifies_peer_joining_after_commit() -> Result<()> {
        use crate::{
            character_control::{CharacterControlRegistry, PendingCharacterSwitch},
            character_service::tests::{command, fixture},
            chat::ChatSelectionMarker,
            service_registry::ReplyCommit,
        };
        use crucysian_storage::docked_relocation::{RelocationPreview, RelocationRequest};
        use crucysian_storage::docked_ship_transitions::BoardingPublication;
        struct DelayedDeparture {
            lifecycle: Arc<StationLifecycle>,
            wake: Arc<tokio::sync::Notify>,
            first: std::sync::atomic::AtomicBool,
        }
        impl StationPresenceLifecycle for DelayedDeparture {
            fn attach(
                &self,
                h: CharacterControlHandle,
                p: Arc<crucysian_storage::CharacterStateSnapshot>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
            {
                self.lifecycle.attach(h, p)
            }
            fn hub(&self) -> Option<Arc<OutboundHub>> {
                self.lifecycle.hub()
            }
            fn detach(&self, h: CharacterControlHandle) {
                if !self.first.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    let lifecycle = Arc::clone(&self.lifecycle);
                    let wake = Arc::clone(&self.wake);
                    tokio::spawn(async move {
                        wake.notified().await;
                        lifecycle.detach(h);
                    });
                } else {
                    self.lifecycle.detach(h);
                }
            }
        }
        struct Prepared {
            control: PendingCharacterSwitch,
            gate: Option<StationPresenceGate>,
            guests: PreparedStationGuests,
        }
        impl BoardingPublication for Prepared {
            fn committed(&mut self) {
                self.guests.committed();
            }
        }
        let fixture = fixture()?;
        let conn = rusqlite::Connection::open(&fixture.path)?;
        crucysian_storage::character_publication::register_unfenced(&conn)?;
        conn.execute_batch("CREATE TABLE static_cache_1400011(solarSystemID INTEGER,solarSystemName TEXT,constellationID INTEGER); CREATE TABLE static_cache_1400010(constellationID INTEGER,regionID INTEGER); CREATE TABLE static_npcStations(stationID INTEGER,solarSystemID INTEGER,isConquerable INTEGER); INSERT INTO static_cache_1400011 VALUES(701,'Target System',801); INSERT INTO static_cache_1400010 VALUES(801,901); INSERT INTO static_npcStations VALUES(602,701,0); INSERT INTO static_table_registry VALUES('cache_1400011','static_cache_1400011',1),('cache_1400010','static_cache_1400010',1),('npcStations','static_npcStations',1);")?;
        drop(conn);
        let mut destination_command = command(
            fixture.account,
            "Existing Witness",
            Arc::clone(&fixture.manifest),
        );
        destination_command.station_id = 602;
        destination_command.solar_system_id = 701;
        destination_command.constellation_id = 801;
        destination_command.region_id = 901;
        let witness = fixture
            .storage
            .create_character_transaction(destination_command)?
            .character_id;
        let mut newcomer_command = command(
            fixture.account,
            "New Witness",
            Arc::clone(&fixture.manifest),
        );
        newcomer_command.station_id = 602;
        newcomer_command.solar_system_id = 701;
        newcomer_command.constellation_id = 801;
        newcomer_command.region_id = 901;
        let newcomer = fixture
            .storage
            .create_character_transaction(newcomer_command)?
            .character_id;
        fixture.storage.begin_simulation_clock(100)?;
        let hub = OutboundHub::new(42, 3, Arc::from([]), Limits::default())?;
        let registry = CharacterControlRegistry::new(3)?;
        let lifecycle = Arc::new(StationLifecycle::new(
            fixture.storage.clone(),
            Arc::clone(&hub),
            BlockingWork::new(3)?,
            Limits::default(),
        )?);
        let wake = Arc::new(tokio::sync::Notify::new());
        registry.install_presence_lifecycle(Arc::new(DelayedDeparture {
            lifecycle: Arc::clone(&lifecycle),
            wake: Arc::clone(&wake),
            first: std::sync::atomic::AtomicBool::new(false),
        }))?;
        let mover =
            registry.register(fixture.storage.clone(), fixture.account, 11, 10_000_000_042)?;
        let old_peer =
            registry.register(fixture.storage.clone(), fixture.account, 12, 20_000_000_042)?;
        let later_peer =
            registry.register(fixture.storage.clone(), fixture.account, 13, 30_000_000_042)?;
        Box::new(mover.handle().reserve(fixture.character)?).commit();
        Box::new(old_peer.handle().reserve(witness)?).commit();
        let old = mover.active()?.unwrap();
        let existing = old_peer.active()?.unwrap();
        let mover_out = hub.register(OutboundIdentity {
            session_id: 11,
            client_id: 10_000_000_042,
            account_id: fixture.account,
        })?;
        let old_out = hub.register(OutboundIdentity {
            session_id: 12,
            client_id: 20_000_000_042,
            account_id: fixture.account,
        })?;
        let later_out = hub.register(OutboundIdentity {
            session_id: 13,
            client_id: 30_000_000_042,
            account_id: fixture.account,
        })?;
        let mut old_rx = old_out.take_receiver()?;
        let mut later_rx = later_out.take_receiver()?;
        let ma = ChatSelectionMarker::test_new();
        let mb = ChatSelectionMarker::test_new();
        let mc = ChatSelectionMarker::test_new();
        mover_out.bind_chat(old.character_id, old.context_revision, Arc::downgrade(&ma))?;
        old_out.bind_chat(
            existing.character_id,
            existing.context_revision,
            Arc::downgrade(&mb),
        )?;
        lifecycle.attach(mover.handle(), Arc::clone(&old)).await?;
        mover.handle().finish_selection_attachment(&old)?;
        lifecycle
            .attach(old_peer.handle(), Arc::clone(&existing))
            .await?;
        old_peer.handle().finish_selection_attachment(&existing)?;
        fixture.storage.flush()?;
        let destination = fixture
            .storage
            .docked_destinations()?
            .resolve("target system")?;
        let current = fixture
            .storage
            .character_state_snapshot(fixture.account, old.character_id)?;
        let request = RelocationRequest {
            account_id: fixture.account,
            character_id: old.character_id,
            expected_context_revision: current.context_revision,
            expected_data_revision: current.data_revision,
            destination,
            now_filetime: 1000,
            at_sim_time: 100,
        };
        let before = match fixture
            .storage
            .preview_docked_relocation(request, Arc::clone(&fixture.rules))?
        {
            RelocationPreview::Ready { profile, .. } => profile,
            _ => panic!("unexpected settlement"),
        };
        let (control, gate) = mover
            .handle()
            .begin_docked_relocation(&old, Some(destination.station_id))?;
        let guests = prepare_relocation_guests(
            &fixture.storage,
            &hub,
            &gate,
            &before,
            Some(destination.station_id),
            Limits::default(),
        )?;
        let execution = fixture.storage.commit_docked_relocation(
            request,
            before,
            [7; 16],
            move |profile, _| {
                gate.claim()
                    .map_err(|_| crucysian_storage::Error::Conflict("gate"))?;
                let mut control = control;
                control
                    .set_relocated_profile(Arc::new(profile.clone()))
                    .map_err(|_| crucysian_storage::Error::Conflict("control"))?;
                Ok(Prepared {
                    control,
                    gate: Some(gate),
                    guests,
                })
            },
        )?;
        let mut published = execution.prepared;
        let guard = Arc::new(execution.publication);
        published
            .control
            .publish_committed_presence(published.gate.as_ref().unwrap(), Arc::clone(&guard))?;
        published.guests.publish_departure()?;
        published
            .control
            .publish_guest_presence(published.gate.as_ref().unwrap(), None)?;
        published.guests.publish_arrival()?;
        published.gate.take();
        let initial = tokio::time::timeout(std::time::Duration::from_secs(2), old_rx.recv())
            .await??
            .expect("mover arrival");
        initial.written();
        drop(mover);
        drop(mover_out);
        drop(published);
        drop(guard);
        Box::new(later_peer.handle().reserve(newcomer)?).commit();
        let later = later_peer.active()?.unwrap();
        later_out.bind_chat(
            later.character_id,
            later.context_revision,
            Arc::downgrade(&mc),
        )?;
        lifecycle
            .attach(later_peer.handle(), Arc::clone(&later))
            .await?;
        later_peer.handle().finish_selection_attachment(&later)?;
        let joined = tokio::time::timeout(std::time::Duration::from_secs(2), old_rx.recv())
            .await??
            .expect("new peer arrival");
        joined.written();
        wake.notify_one();
        let leave = tokio::time::timeout(std::time::Duration::from_secs(2), later_rx.recv())
            .await??
            .expect("dynamic mover departure");
        let graph = decode(&leave.encode(Limits::default())?, Limits::default())?;
        let packet = crucysian_protocol::macho::Packet::view(&graph, graph.root, &[])?;
        let crucysian_protocol::macho::Address::Broadcast { broadcast_id, .. } = packet.destination
        else {
            panic!("guest broadcast")
        };
        assert!(
            matches!(&graph.nodes[broadcast_id],Value::Bytes(name) if name==b"OnCharNoLongerInStation")
        );
        let crucysian_protocol::macho::Body::Notification {
            payload: Some(payload),
        } = packet.body
        else {
            panic!("guest notification")
        };
        let Value::Tuple(envelope) = &graph.nodes[payload] else {
            panic!("guest envelope")
        };
        let Value::Stream(bytes) = &graph.nodes[envelope[1]] else {
            panic!("guest stream")
        };
        let inner = decode(bytes, Limits::default())?;
        let Value::Tuple(service) = &inner.nodes[inner.root] else {
            panic!("guest service")
        };
        let Value::Tuple(broadcast) = &inner.nodes[service[1]] else {
            panic!("guest broadcast")
        };
        let Value::Tuple(args) = &inner.nodes[broadcast[1]] else {
            panic!("guest arguments")
        };
        let Value::Tuple(record) = &inner.nodes[args[0]] else {
            panic!("guest identity")
        };
        assert!(matches!(inner.nodes[record[0]],Value::Int(id) if id==old.character_id as i64));
        leave.written();
        drop(old_peer);
        drop(later_peer);
        drop(old_out);
        drop(later_out);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !registry
            .selected_character_ids(&fixture.storage)?
            .is_empty()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "station sessions did not clean up"
            );
            tokio::task::yield_now().await;
        }
        drop(registry);
        drop(lifecycle);
        fixture.storage.flush()?;
        fixture.storage.shutdown()?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ordinary_station_attachment_and_disconnect_publish_real_peer_events() -> Result<()> {
        use crate::{
            character_control::CharacterControlRegistry,
            character_service::tests::{command, fixture},
            chat::ChatSelectionMarker,
            service_registry::ReplyCommit,
        };
        let fixture = fixture()?;
        let other_id = fixture
            .storage
            .create_character_transaction(command(
                fixture.account,
                "Station Neighbor",
                Arc::clone(&fixture.manifest),
            ))?
            .character_id;
        let hub = OutboundHub::new(42, 2, Arc::from([]), Limits::default())?;
        let registry = CharacterControlRegistry::new(2)?;
        let lifecycle = Arc::new(StationLifecycle::new(
            fixture.storage.clone(),
            Arc::clone(&hub),
            BlockingWork::new(2)?,
            Limits::default(),
        )?);
        registry.install_presence_lifecycle(lifecycle.clone())?;
        let first =
            registry.register(fixture.storage.clone(), fixture.account, 11, 10_000_000_042)?;
        let second =
            registry.register(fixture.storage.clone(), fixture.account, 12, 20_000_000_042)?;
        Box::new(first.handle().reserve(fixture.character)?).commit();
        Box::new(second.handle().reserve(other_id)?).commit();
        let a = first.active()?.unwrap();
        let b = second.active()?.unwrap();
        let a_out = hub.register(OutboundIdentity {
            session_id: 11,
            client_id: 10_000_000_042,
            account_id: fixture.account,
        })?;
        let b_out = hub.register(OutboundIdentity {
            session_id: 12,
            client_id: 20_000_000_042,
            account_id: fixture.account,
        })?;
        let mut receiver = a_out.take_receiver()?;
        let a_marker = ChatSelectionMarker::test_new();
        let b_marker = ChatSelectionMarker::test_new();
        a_out.bind_chat(
            a.character_id,
            a.context_revision,
            Arc::downgrade(&a_marker),
        )?;
        b_out.bind_chat(
            b.character_id,
            b.context_revision,
            Arc::downgrade(&b_marker),
        )?;
        lifecycle.attach(first.handle(), Arc::clone(&a)).await?;
        first.handle().finish_selection_attachment(&a)?;
        let request = StationGuestRequest {
            account_id: fixture.account,
            session_id: 11,
            client_id: 10_000_000_042,
            character_id: a.character_id,
            station_id: a.station_id.unwrap(),
            context_revision: a.context_revision,
        };
        let (visible, read) = registry.reserve_station_guest_read(&fixture.storage, &request)?;
        assert_eq!(visible.len(), 1);
        // An arrival does not wait for a guest list being written; its notice to
        // that reader waits behind the list instead.
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            lifecycle.attach(second.handle(), Arc::clone(&b)),
        )
        .await??;
        second.handle().finish_selection_attachment(&b)?;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), receiver.recv())
                .await
                .is_err()
        );
        drop(read);
        let arrival = tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
            .await??
            .expect("real guest arrival");
        let graph = decode(&arrival.encode(Limits::default())?, Limits::default())?;
        let packet = crucysian_protocol::macho::Packet::view(&graph, graph.root, &[])?;
        let crucysian_protocol::macho::Address::Broadcast { broadcast_id, .. } = packet.destination
        else {
            panic!("guest broadcast")
        };
        assert!(
            matches!(&graph.nodes[broadcast_id],Value::Bytes(name) if name==b"OnCharNowInStation")
        );
        arrival.written();
        // A different pilot holds this station's gate while the application is
        // accepted. The observer must be able to retry, or safely disconnect
        // before adopting that durable revision.
        let (moving, gate) = first.handle().begin_docked_relocation(&a, None)?;
        assert!(second.handle().begin_ship_switch(&b).err().unwrap().is::<StationPresenceBusy>());
        drop(gate);
        drop(moving);
        drop(second.handle().begin_ship_switch(&b)?);
        fixture.storage.flush()?;
        assert_eq!(fixture.storage.execute_on_writer(
            "UPDATE character_runtime SET context_revision=context_revision+1, data_revision=data_revision+1 WHERE character_id=?1",
            vec![i64::try_from(b.character_id)?],
        )?, 1);
        let fresh = fixture.storage.character_state_snapshot(fixture.account, b.character_id)?;
        assert!(crate::character_control::membership_successor(&b, &fresh));
        let mut moved = fresh.clone();
        moved.ship_item_id += 1;
        assert!(!crate::character_control::membership_successor(&b, &moved));
        assert!(!crate::character_control::membership_successor(&fresh, &b));
        let (_, held_publication) = fixture
            .storage
            .reserve_character_selection_publication(fixture.account, b.character_id)?;
        drop(second);
        drop(b_out);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), receiver.recv())
                .await
                .is_err()
        );
        drop(held_publication);
        let departure = tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
            .await??
            .expect("real guest departure");
        let graph = decode(&departure.encode(Limits::default())?, Limits::default())?;
        let packet = crucysian_protocol::macho::Packet::view(&graph, graph.root, &[])?;
        let crucysian_protocol::macho::Address::Broadcast { broadcast_id, .. } = packet.destination
        else {
            panic!("guest broadcast")
        };
        assert!(
            matches!(&graph.nodes[broadcast_id],Value::Bytes(name) if name==b"OnCharNoLongerInStation")
        );
        departure.written();
        let (survivors, read) = registry.reserve_station_guest_read(&fixture.storage, &request)?;
        assert_eq!(survivors.len(), 1);
        drop(read);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while registry
            .selected_character_ids(&fixture.storage)?
            .contains(&other_id)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "station logout did not finish"
            );
            tokio::task::yield_now().await;
        }
        drop(first);
        drop(a_out);
        while registry
            .selected_character_ids(&fixture.storage)?
            .contains(&a.character_id)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "last station logout did not finish"
            );
            tokio::task::yield_now().await;
        }
        drop(registry);
        drop(lifecycle);
        fixture.storage.flush()?;
        fixture.storage.shutdown()?;
        Ok(())
    }

    #[test]
    fn committed_guest_handoff_publishes_old_departure_on_failure() -> Result<()> {
        struct Recording(&'static str, Arc<std::sync::Mutex<Vec<&'static str>>>);
        impl ChatPublication for Recording {
            fn commit(self: Box<Self>) {
                self.1.lock().unwrap().push(self.0);
            }
        }
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let make = || PreparedStationGuests {
            moving_guest: StationGuest { character_id: 1, corporation_id: 2, alliance_id: None, war_faction_id: None },
            departure: Some(Box::new(Recording("old leave", Arc::clone(&events)))),
            arrival: Some(Box::new(Recording("new join", Arc::clone(&events)))),
            _peer_guards: Vec::new(),
            committed: false,
            departed: false,
            arrived: false,
        };
        let mut before_write = make();
        before_write.committed();
        drop(before_write);
        assert_eq!(*events.lock().unwrap(), ["old leave"]);
        events.lock().unwrap().clear();
        let mut completed = make();
        completed.committed();
        completed.publish_departure()?;
        completed.publish_arrival()?;
        completed.finish()?;
        drop(completed);
        assert_eq!(*events.lock().unwrap(), ["old leave", "new join"]);
        Ok(())
    }

    #[test]
    fn station_guest_events_preserve_stock_tuple_and_actual_optional_memberships() -> Result<()> {
        let guest = StationGuest {
            character_id: 90_000_001,
            corporation_id: 1_000_001,
            alliance_id: None,
            war_faction_id: Some(500_001),
        };
        let limits = Limits::default();
        let (departure, arrival) = station_guest_events(guest, limits)?;
        assert_eq!(departure.name, "OnCharNoLongerInStation");
        assert_eq!(arrival.name, "OnCharNowInStation");
        let graph = decode(&encode_legacy(&departure.arguments, limits)?, limits)?;
        let Value::Tuple(args) = &graph.nodes[graph.root] else {
            panic!("expected arguments")
        };
        assert_eq!(args.len(), 1);
        let Value::Tuple(record) = &graph.nodes[args[0]] else {
            panic!("expected guest record")
        };
        assert_eq!(record.len(), 4);
        assert!(matches!(graph.nodes[record[0]], Value::Int(90_000_001)));
        assert!(matches!(graph.nodes[record[1]], Value::Int(1_000_001)));
        assert!(matches!(graph.nodes[record[2]], Value::None));
        assert!(matches!(graph.nodes[record[3]], Value::Int(500_001)));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn relocation_guest_reservation_stays_hidden_until_published_and_aborts_cleanly()
    -> Result<()> {
        use crate::{
            character_control::CharacterControlRegistry,
            character_service::tests::{command, fixture},
            chat::ChatSelectionMarker,
            service_registry::ReplyCommit,
        };
        use std::time::Duration;
        let fixture = fixture()?;
        let peer = fixture
            .storage
            .create_character_transaction(command(
                fixture.account,
                "Guest Peer",
                Arc::clone(&fixture.manifest),
            ))?
            .character_id;
        let registry = CharacterControlRegistry::new(2)?;
        let a = registry.register(fixture.storage.clone(), fixture.account, 11, 10_000_000_042)?;
        let b = registry.register(fixture.storage.clone(), fixture.account, 12, 20_000_000_042)?;
        Box::new(a.handle().reserve(fixture.character)?).commit();
        Box::new(b.handle().reserve(peer)?).commit();
        let selected = a.active()?.unwrap();
        let other = b.active()?.unwrap();
        a.handle().finish_selection_attachment(&selected)?;
        b.handle().finish_selection_attachment(&other)?;
        fixture.storage.flush()?;
        let hub = OutboundHub::new(42, 2, Arc::from([]), Limits::default())?;
        let a_identity = OutboundIdentity {
            session_id: 11,
            client_id: 10_000_000_042,
            account_id: fixture.account,
        };
        let b_identity = OutboundIdentity {
            session_id: 12,
            client_id: 20_000_000_042,
            account_id: fixture.account,
        };
        let a_out = hub.register(a_identity)?;
        let b_out = hub.register(b_identity)?;
        let mut receiver = b_out.take_receiver()?;
        let a_marker = ChatSelectionMarker::test_new();
        let b_marker = ChatSelectionMarker::test_new();
        a_out.bind_chat(
            selected.character_id,
            selected.context_revision,
            Arc::downgrade(&a_marker),
        )?;
        b_out.bind_chat(
            other.character_id,
            other.context_revision,
            Arc::downgrade(&b_marker),
        )?;
        let (switch, gate) = a.handle().begin_docked_relocation(&selected, Some(17))?;
        let hidden = prepare_relocation_guests(
            &fixture.storage,
            &hub,
            &gate,
            &selected,
            Some(17),
            Limits::default(),
        )?;
        let (independent, _) = station_guest_events(
            StationGuest {
                character_id: selected.character_id,
                corporation_id: selected.corporation_id,
                alliance_id: None,
                war_faction_id: None,
            },
            Limits::default(),
        )?;
        let other_identity = SelectedIdentity {
            character_id: other.character_id,
            context_revision: other.context_revision,
        };
        hub.try_reserve_exact_selected(&[(b_identity, other_identity)], |_| {
            Ok(Arc::clone(&independent))
        })?
        .commit();
        let unrelated = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await??
            .expect("independent event delivered");
        unrelated.written();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), receiver.recv())
                .await
                .is_err()
        );
        drop(hidden);
        fixture.storage.flush()?;
        assert!(
            tokio::time::timeout(Duration::from_millis(10), receiver.recv())
                .await
                .is_err()
        );
        let mut committed = prepare_relocation_guests(
            &fixture.storage,
            &hub,
            &gate,
            &selected,
            Some(17),
            Limits::default(),
        )?;
        assert!(committed.publish_departure().is_err());
        assert!(committed.publish_arrival().is_err());
        committed.committed();
        committed.publish_departure()?;
        let message = receiver.recv().await?.expect("departure delivered");
        assert!(message.is_live());
        let outer = decode(&message.encode(Limits::default())?, Limits::default())?;
        let packet = crucysian_protocol::macho::Packet::view(&outer, outer.root, &[])?;
        let crucysian_protocol::macho::Body::Notification {
            payload: Some(payload),
        } = packet.body
        else {
            panic!("expected guest notification")
        };
        let Value::Tuple(envelope) = &outer.nodes[payload] else {
            panic!("expected envelope")
        };
        let Value::Stream(bytes) = &outer.nodes[envelope[1]] else {
            panic!("expected payload stream")
        };
        let inner = decode(bytes, Limits::default())?;
        let Value::Tuple(service) = &inner.nodes[inner.root] else {
            panic!("expected service tuple")
        };
        let Value::Tuple(broadcast) = &inner.nodes[service[1]] else {
            panic!("expected broadcast tuple")
        };
        let crucysian_protocol::macho::Address::Broadcast { broadcast_id, .. } = packet.destination
        else {
            panic!("expected broadcast destination")
        };
        assert!(
            matches!(&outer.nodes[broadcast_id], Value::Bytes(name) if name == b"OnCharNoLongerInStation")
        );
        assert!(matches!(&inner.nodes[broadcast[0]], Value::Int(1)));
        message.written();
        committed.publish_arrival()?;
        committed.finish()?;
        drop(committed);
        drop(gate);
        drop(switch);
        drop(a_out);
        drop(b_out);
        drop(a);
        drop(b);
        drop(registry);
        fixture.storage.flush()?;
        fixture.storage.shutdown()?;
        Ok(())
    }
}

//! Loopback composition of real, publication-backed services.
//! This is not a playable-server readiness claim or the normal Start path.
use crate::{
    account_redeem_service::{ACCOUNT_REDEEM_METHODS, AccountRedeemService},
    account_service::{AccountLimits, AccountPolicy, AccountService, SubscriptionPolicy},
    activity_service::{ACTIVITY_METHODS, ActivityService},
    agent_journal_service::{AGENT_JOURNAL_METHODS, AgentJournalService},
    agent_location_catalog::{PeriodAgentLocationPolicy, install_period_agent_locations},
    agent_service::{AGENT_METHODS, AgentCatalog, AgentService},
    aggression_service::{AGGRESSION_METHODS, AggressionService},
    authentication_service::AuthenticationService,
    bindings::{BoundRouter, BoundService, BoundServiceKind},
    blocking_work::BlockingWork,
    bounty_service::{BOUNTY_METHODS, BountyService, OnlineCharacters},
    browser_lockdown_service::{BROWSER_LOCKDOWN_METHODS, BrowserLockdownService},
    bulk_publication::{VerifiedMapSnapshot, verify_map_snapshot, verify_native_bulk},
    bulk_service::{BulkBaseline, BulkService},
    bulk_transfer::{BulkTransfers, TransferLimits},
    cache_objects::CacheIndexLimits,
    career_agent_catalog::{CareerAgentCatalog, PeriodCareerPolicy},
    career_agent_service::{CAREER_AGENT_METHODS, CareerAgentService},
    certificate_service::{
        CERTIFICATE_METHODS, CertificateCatalog, CertificateCatalogPolicy, CertificateService,
    },
    character_creation::CharacterCreationService,
    character_creation_catalog::CharacterCreationCatalog,
    character_creation_policy::{CharacterCreationPolicy, StartingPolicy},
    character_customization::CharacterCustomizationCatalog,
    character_entry::CharacterEntryService,
    character_portrait_service::CharacterPortraitService,
    character_recustomization_service::{
        CharacterRecustomizationService, ForceRecustomizationRequest,
    },
    character_selection::CharacterService,
    character_service::{CHARACTER_DETAIL_METHODS, CharacterDetailService},
    character_sheet_service::{CHARACTER_SHEET_METHODS, CharacterSheetService},
    character_type_catalog::CharacterTypeCatalog,
    chat::{ChatAuthority, ChatLimits, ChatService},
    client_alert_service::{CLIENT_ALERT_METHODS, ClientAlertService},
    client_services::{self, ClientServices},
    client_stats_service::{CLIENT_STATS_METHODS, ClientStatsService},
    combat_history_service::{COMBAT_HISTORY_METHODS, CombatHistoryService},
    contact_bookmark_service::{ContactBookmarkKind, ContactBookmarkService},
    corporation_registry::{
        CORPORATION_REGISTRY_METHODS, CorporationRegistryService, NpcCorporationCatalog,
        WAR_REGISTRY_METHODS, WarRegistryService,
    },
    crypto::NetworkIdentity,
    dev_account_service::{DEV_ACCOUNT_METHODS, DevAccountService},
    dev_tools_service::{DEV_TOOLS_METHODS, DevToolsService},
    dispatch::{DispatchLimits, Dispatcher},
    docked_services::{
        STATION_GUEST_METHODS, StationGuestService, TUTORIAL_METHODS, TutorialService,
    },
    dogma_service::{
        CatalogBundle, DogmaDependencies,
        DogmaService, DogmaWorldCache, OperandService,
    },
    dogma_static::DogmaStaticCatalog,
    dynamic_celestial_service::{DYNAMIC_CELESTIAL_METHODS, DynamicCelestialService},
    epic_arc_catalog::{EpicArcCatalog, PeriodEpicPolicy},
    faction_service::{FACTION_METHODS, FactionService},
    faction_war_catalog::FactionWarCatalog,
    faction_war_service::{FACTION_WAR_METHODS, FactionWarService},
    gps::{GlobalConfig, PasswordMode, Settings, UpdateInfo, VersionProof},
    holoscreen_service::{HOLOSCREEN_METHODS, HoloscreenService},
    initialization_service::{
        InitialPrefetchPolicy, InitializationDependencies, InitializationService,
    },
    inventory_descriptor::InventoryDescriptorService,
    inventory_service::InventoryService,
    killrights_service::{KILL_RIGHTS_METHODS, KillRightsService},
    localization_service::{LOCALIZATION_METHODS, LocalizationService},
    location_service::{LOCATION_METHODS, LocationService},
    login::{LoginHost, LoginRegistry},
    map_service::{MAP_METHODS, MapService},
    npc_division_service::{
        NPC_DIVISION_METHODS, NpcDivisionCatalog, NpcDivisionService, ReviewedDivisionBridge,
    },
    object_cache_service::ObjectCacheService,
    outbound::OutboundHub,
    owner_service::{OWNER_METHODS, OwnerService},
    paperdoll_service::PaperdollService,
    pilot_license_service::{PILOT_LICENSE_METHODS, PilotLicenseService},
    portrait_upload_service::{PORTRAIT_UPLOAD_METHODS, PortraitUploadService},
    public_character_service::{
        PUBLIC_CHARACTER_METHODS, PUBLIC_SECURITY_METHODS, PublicCharacterService,
    },
    reprocessing_catalog::{ReprocessingCatalog, ReprocessingPolicy},
    reprocessing_service::{REPROCESSING_METHODS, ReprocessingService},
    service_registry::{
        MethodRegistration, RegistryLimits, ServiceHandler, ServiceRegistration, ServiceRegistry,
    },
    session::{self, SessionLimits},
    settings_statistics_service::{SETTINGS_STATISTICS_METHODS, SettingsStatisticsService},
    ship_boarding_service::{SHIP_METHODS, ShipBoardingService},
    skill_catalog::SkillCatalog,
    skill_updates::SkillUpdatePump,
    skills_service::SkillService,
    slash_service::{SLASH_METHODS, SlashService, SlashServiceConfig},
    sovereignty_service::{SOVEREIGNTY_METHODS, SovereigntyService},
    standing_service::{
        GlobalNpcDiplomacyCatalog, PeriodObservedPolicy, STANDING_METHODS, StandingService,
    },
    static_catalog::InventoryTypeCatalog,
    station_item_service::{STATION_ITEM_METHODS, StationHangarGraphicPolicy, StationItemService},
    station_map_service::StationMapService,
    station_office_service::{STATION_OFFICE_METHODS, StationOfficeService},
    station_presence::{StationLifecycle, StationPresence},
    telemetry_service::{INFO_GATHERING_METHODS, InfoGatheringPolicy, TelemetryService},
    transport::{self, GpsTransportConfig, TransportLimits, TransportObserver},
    user_service::{USER_METHODS, UserService},
    voice_service::{VOICE_METHODS, VoicePolicy, VoiceService},
    wallet_service::{BILL_TYPE_METHODS, BillTypeService, WALLET_METHODS, WalletService},
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::roles::{ROLE_LOGIN, ROLE_PLAYER, ROLE_QA};
use crucysian_protocol::{Graph, Limits, Value};
use crucysian_storage::{Storage, world_reports::ReportPolicy};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{BufWriter, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{mpsc, watch},
    task::JoinSet,
};

// A node in Tranquility's proxy namespace. It is also the low part of every client ID, and
// of the node named in bound-object IDs, which the client routes on (00112:4132).
const NODE: u64 = 1_000_001_110;
const MIB: usize = 1024 * 1024;

/// The game listener, its accept queue deep enough for a call to arms: every player
/// the server admits may connect in the same moment.
fn bind_game_listener(addr: SocketAddr, backlog: usize) -> Result<TcpListener> {
    // Made through socket2, not tokio::net::TcpSocket: tokio takes the backlog as
    // a u32 and turns a negative SOMAXCONN_HINT into SOMAXCONN, which Windows
    // client editions hold to 200, so a login storm was refused past 200 waiting.
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    socket.listen(listen_backlog(backlog))?;
    socket.set_nonblocking(true)?;
    Ok(TcpListener::from_std(socket.into())?)
}
/// Windows caps a plain backlog at 200 on client editions; SOMAXCONN_HINT(n),
/// passed as -n, asks for n (Windows keeps it within 200..=65535).
#[cfg(windows)]
fn listen_backlog(backlog: usize) -> i32 {
    -i32::try_from(backlog).unwrap_or(i32::MAX)
}
/// Unix keeps the backlog to the system's own maximum (somaxconn).
#[cfg(not(windows))]
fn listen_backlog(backlog: usize) -> i32 {
    i32::try_from(backlog).unwrap_or(i32::MAX)
}

/// Raised once both listeners are bound; the console reports only this.
pub static LISTENING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub struct HostConfig {
    pub client: PathBuf,
    /// The client details this universe was built against, read once at startup.
    pub profile: Arc<crucysian_tools::client_profile::ClientProfile>,
    /// Most players connected at once (`[server] max_sessions`).
    pub max_sessions: usize,
    /// Every capacity limit (`[limits]`).
    pub limits: crucysian_tools::ServerLimits,
    pub npc_portraits: Option<PathBuf>,
    pub keys: PathBuf,
    pub game: SocketAddr,
    pub http: SocketAddr,
    /// Other PCs on this network may play here (`[server] lan`).
    pub lan: bool,
    pub market_client: Option<Arc<market_common::rpc::Client>>,
    pub market_catalog: Option<PathBuf>,
    pub market_auto_replenish: bool,
    /// A fixed lifetime, or None to run until the server is closed.
    pub duration: Option<Duration>,
    /// An explicit private output file, created exclusively by this run.
    pub diagnostics: PathBuf,
    /// The character-creation catalog. With it the full docked game runs:
    /// creation, skills, dogma, maps and every per-character service.
    pub catalog_receipt: Option<PathBuf>,
    /// Explicit reviewed period faction facts; not a complete NPC matrix.
    pub diplomacy_receipt: Option<PathBuf>,
    /// Explicit reviewed association bridge; never a historical-table claim.
    pub division_receipt: Option<PathBuf>,
    /// Explicit period profession associations with one reviewed spelling alias.
    pub career_receipt: Option<PathBuf>,
    /// Reviewed Crucible eligibility and original owners for a new local warzone.
    pub faction_warfare_receipt: Option<PathBuf>,
    /// Reviewed period epic-arc starters and actual agent locations.
    pub epic_arcs_receipt: Option<PathBuf>,
    pub agent_locations_receipt: Option<PathBuf>,
    pub dungeon_pack: Option<PathBuf>,
    pub certificates_receipt: Option<PathBuf>,
    /// Explicit approved economic seed and capture receipt, not historical prices.
    pub insurance_seed: Option<(PathBuf, PathBuf)>,
    /// Reviewed Crucible station undock geometry. Without it nobody can undock.
    pub station_undock: Option<PathBuf>,
    pub report_policy: ReportPolicy,
    pub station_office_npc_capacity: u32,
    pub subscription_policy: SubscriptionPolicy,
    /// Development logins (any password, full GM roles) or password accounts.
    pub account_policy: AccountPolicy,
    /// `[accounts] first_login_game_master`.
    pub first_login_game_master: bool,
    /// The password peppers; required for password accounts.
    pub password_keyring: Option<std::sync::Arc<crucysian_storage::PepperKeyring>>,
    /// Seed the login rush benchmark's pilots during preparation (`--seed-rush`).
    pub rush_seed: Option<crate::rush_seed::RushSeed>,
    pub development_start_station_id: Option<u64>,
    /// Explicit operator-requested full appearance retry before login listeners.
    pub force_recustomization: Option<ForceRecustomizationRequest>,
}

pub struct PreparedHost {
    config: HostConfig,
    storage: Storage,
    table: Arc<Vec<Vec<u8>>>,
    identity: Arc<NetworkIdentity>,
    dispatcher: Arc<Dispatcher>,
    work: BlockingWork,
    report: Json,
    logins: LoginRegistry,
    skill_updates: Option<Arc<SkillUpdatePump>>,
    bounty_payouts: Option<crate::space::bounties::Payouts>,
    space_meter: Option<Arc<crate::space::performance::Meter>>,
    portraits: Arc<PortraitUploadService>,
    media: Arc<crate::client_media::ClientMedia>,
    maintenance_clock: Arc<crate::docked_maintenance::MaintenanceClock>,
}

impl HostConfig {
    fn image_server_url(&self) -> String {
        format!("http://{}/", self.http)
    }
}

fn registration(
    name: &str,
    methods: &[&str],
    handler: Arc<dyn ServiceHandler>,
) -> ServiceRegistration {
    ServiceRegistration {
        name: name.into(),
        // Single-node service routing is explicit project policy.
        route: None,
        methods: methods
            .iter()
            .map(|method| MethodRegistration {
                name: (*method).into(),
                roles: ROLE_LOGIN | ROLE_PLAYER,
                implementation_revision: Sha256::digest(format!(
                    "crucysian-service-v3:{name}:{method}"
                ))
                .into(),
                handler: Arc::clone(&handler),
            })
            .collect(),
    }
}

// Join the scoped preparation worker even if another preflight step fails
// before consuming it. Worker panics become a fixed error on the success path;
// if preparation already failed, its original error remains authoritative.
fn with_joined_worker<T: Send, R>(
    work: impl FnOnce() -> Result<T> + Send,
    prepare: impl FnOnce(&mut dyn FnMut() -> Result<T>) -> Result<R>,
) -> Result<R> {
    std::thread::scope(|scope| {
        let mut worker = Some(
            std::thread::Builder::new()
                .name("verified-map-preparation".into())
                .spawn_scoped(scope, work)?,
        );
        let result = {
            let mut take = || {
                worker
                    .take()
                    .context("map preparation already consumed")?
                    .join()
                    .map_err(|_| anyhow::anyhow!("map preparation worker failed"))?
            };
            prepare(&mut take)
        };
        if let Some(worker) = worker.take() {
            let unused = worker
                .join()
                .map_err(|_| anyhow::anyhow!("map preparation worker failed"))
                .and_then(|result| result);
            if result.is_ok() {
                drop(unused?);
            }
        }
        result
    })
}

impl PreparedHost {
    /// Blocking preflight before an async listener or account workers exist.
    /// Drop this value before shutting down the storage authority.
    pub fn prepare(storage: Storage, mut config: HostConfig) -> Result<Self> {
        // All independent source proofs must bind the same installation even
        // when the user supplied the ordinary relative ../Client setting.
        config.client = config
            .client
            .canonicalize()
            .context("cannot resolve the selected client installation")?;
        ensure!(
            config.game.ip().is_loopback() && config.http.ip().is_loopback(),
            "listeners must be loopback"
        );
        ensure!(
            config.game.port() != 0 && config.http.port() != 0 && config.game != config.http,
            "listeners require distinct nonzero ports"
        );
        ensure!(
            config.duration.is_none_or(|duration| {
                (Duration::from_secs(1)..=Duration::from_secs(7200)).contains(&duration)
            }),
            "a fixed run lifetime must be between 1 and 7200 seconds"
        );
        // Pin one publication before starting either comparison. The map worker
        // obtains its own verified lease and is always joined, including when
        // another preparation step fails before requesting its result.
        let published = storage
            .published_static()?
            .context("static publication unavailable")?;
        let startup_guard =
            storage.lease_static_publication(published.generation, &published.manifest_sha256)?;
        let worker_storage = storage.clone();
        let worker_client = config.client.clone();
        let generation = startup_guard.generation();
        let manifest = startup_guard.manifest_sha256().to_owned();
        let result = with_joined_worker(
            move || verify_map_snapshot(&worker_storage, &worker_client, generation, &manifest),
            |take| Self::prepare_inner(storage, config, take),
        );
        drop(startup_guard);
        result
    }

    fn prepare_inner(
        storage: Storage,
        config: HostConfig,
        map: impl FnOnce() -> Result<VerifiedMapSnapshot>,
    ) -> Result<Self> {
        crate::limits::configure(config.limits.clone(), config.max_sessions);
        let prepare_at = std::time::Instant::now();
        let mark = |phase: &str| {
            eprintln!("startup: {phase} {} ms into services", prepare_at.elapsed().as_millis());
        };
        let identity = Arc::new(NetworkIdentity::load(
            &config.keys.join("server-private-key.pk8.pem"),
        )?);
        let table = Arc::new(config.profile.marshal_table());
        let strings: Arc<[Vec<u8>]> = table.as_ref().clone().into();
        let mut installed_membership = None;
        // A request refused because another call held the pilot's publication
        // retries the moment that publication ends.
        storage.on_publication_release(Box::new(crate::dispatch::publication_released))?;
        // Most of these wait on the writer or a socket deadline rather than a CPU.
        let work = BlockingWork::with_limits(
            config.limits.blocking_jobs,
            config.limits.blocking_waiting_per_job,
            config.limits.heavy_jobs(),
        )?;
        // This host owns exclusive startup: no listener or LoginSession exists.
        // Preserve the forced lifecycle/audit while removing abandoned staging.
        let recovered_portrait_stages =
            storage.recover_abandoned_recustomization_stages_at_startup()?;
        let proof = Arc::new(verify_native_bulk(
            &storage,
            &config.client,
            Arc::clone(&config.profile),
        )?);
        let baseline = Arc::new(BulkBaseline::prepare_owned(Arc::clone(&proof))?);
        // What replies may hold (a full station's guests, a crowded channel's
        // members, tens of thousands of item stacks), and separately what a client
        // may send (`[limits]` reply_* and request_*).
        let limits = Limits {
            bytes: config.limits.reply_bytes,
            nodes: config.limits.reply_nodes,
            depth: config.limits.reply_depth,
            container_items: config.limits.reply_items,
            shared: config.limits.reply_shared,
        };
        let reply_limits = limits;
        let request_limits = Limits {
            bytes: config.limits.session_request_bytes,
            nodes: config.limits.request_nodes,
            depth: config.limits.request_depth,
            container_items: config.limits.request_items,
            shared: config.limits.request_shared,
        };
        // The first start seals a new universe; every later start finds it sealed.
        // Each initializer below is idempotent and only fills what is missing.
        let passes_at = std::time::Instant::now();
        storage.initialize_new_universe(crate::clock::filetime_now()?)?;
        storage.initialize_local_account_redemptions()?;
        storage.initialize_local_station_offices()?;
        storage.initialize_contact_bookmarks()?;
        storage.initialize_corporation_members()?;
        storage.initialize_character_certificates()?;
        storage.initialize_medal_origins()?;
        storage.initialize_character_notes()?;
        storage.initialize_jump_clone_origins()?;
        storage.initialize_mail_list_origins()?;
        // Every chosen name holds its key (the same-name rule in every script).
        storage.initialize_name_keys()?;
        eprintln!(
            "startup passes: {:.0} ms",
            passes_at.elapsed().as_secs_f64() * 1000.0
        );
        mark("startup passes done");
        storage.warm_static_ids()?;
        let outbound = OutboundHub::new_with(
            NODE,
            config.max_sessions,
            Arc::clone(&strings),
            limits,
            crate::outbound::OutboundLimits::from_config(&config.limits),
        )?;
        let chat = ChatAuthority::new(
            storage.clone(),
            work.clone(),
            Arc::clone(&strings),
            outbound.clone(),
            ChatLimits::from_config(&config.limits, config.max_sessions),
            limits,
        )?;
        let logins = LoginRegistry::new(config.max_sessions, NODE)?;
        chat.enable_invites(Arc::clone(&outbound))?;
        logins.install_outbound(Arc::clone(&outbound))?;
        logins.install_chat(Arc::clone(&chat))?;
        let station_lifecycle = Arc::new(StationLifecycle::new(
            storage.clone(),
            Arc::clone(&outbound),
            work.clone(),
            limits,
        )?);
        logins.install_station_lifecycle(Arc::clone(&station_lifecycle) as _)?;
        let transfers = BulkTransfers::prepare(
            Arc::clone(&baseline),
            work.clone(),
            TransferLimits {
                decode_bytes: config.limits.bulk_decode_bytes,
                cached_sources: config.limits.bulk_cached_sources,
                active_sets: config.max_sessions,
                waiters: config.limits.bulk_waiters_for(config.max_sessions),
                expiry: Duration::from_secs(config.limits.bulk_expiry_seconds),
                fragment: Limits {
                    bytes: 512 * 1024,
                    nodes: 32_768,
                    depth: 32,
                    container_items: 8192,
                    shared: 32_768,
                },
            },
        )?;
        let bulk = Arc::new(
            BulkService::new(Arc::clone(&baseline), Arc::clone(&strings), work.clone())?
                .with_transfers(Arc::clone(&transfers))?,
        );
        let cache = Arc::new(ObjectCacheService::new(
            NODE as i64,
            Arc::clone(&strings),
            limits,
            work.clone(),
        )?);
        let startup = Arc::new(InitializationService::new(Arc::clone(&strings))?);
        let station_map = Arc::new(StationMapService::prepare_preverified(
            storage.clone(),
            Arc::clone(&baseline),
            Arc::clone(&strings),
            limits,
            map()?,
        )?);
        let mut map_registration =
            registration("map", &["GetStationExtraInfo"], station_map.clone());
        let inventory_descriptor = Arc::new(InventoryDescriptorService::new(
            Arc::clone(&strings),
            limits,
        )?);
        let inventory_types = Arc::new(InventoryTypeCatalog::prepare(Arc::clone(&baseline))?);
        let insurance_catalog = config
            .insurance_seed
            .as_ref()
            .map(|(prices, receipt)| {
                crate::insurance_catalog::InsuranceCatalog::prepare(
                    Arc::clone(&baseline),
                    Arc::clone(&inventory_types),
                    prices,
                    receipt,
                )
                .map(Arc::new)
            })
            .transpose()?;
        if let Some(catalog) = &insurance_catalog {
            storage.initialize_new_world_insurance(
                catalog.publication(),
                crate::clock::filetime_now()?,
            )?;
        }
        let jump_clones = Arc::new(crate::jump_clone_service::JumpCloneService::new(
            storage.clone(),
            work.clone(),
            Arc::clone(&inventory_types),
            Arc::clone(&outbound),
            Arc::clone(&strings),
            limits,
        )?);
        let character_types = Arc::new(CharacterTypeCatalog::prepare(
            Arc::clone(&baseline),
            Arc::clone(&inventory_types),
        )?);
        // A pilot's items go into memory the first time a reply needs them, so
        // startup reads none of them. Commits keep every held pilot current.
        let item_index = Arc::new(crate::item_index::ItemIndex::new(
            Arc::clone(&inventory_types),
            inventory_descriptor.rowset_template(reply_limits)?,
            config.limits.item_owners_for(config.max_sessions),
        ));
        item_index.attach(&storage, work.clone())?;
        mark("catalogs and item index ready");
        let inventory = Arc::new(
            InventoryService::new(
                storage.clone(),
                work.clone(),
                Arc::clone(&inventory_types),
                Arc::clone(&inventory_descriptor),
                Arc::clone(&strings),
                limits,
                config.limits.container_items,
            )?
            .with_character_types(Arc::clone(&character_types))?
            .with_station_map(Arc::clone(&station_map))?
            .with_outbound(Arc::clone(&outbound))?
            .with_item_index(Arc::clone(&item_index))?,
        );
        let mut bound_services: Vec<(BoundServiceKind, Arc<dyn BoundService>)> =
            vec![(BoundServiceKind::Inventory, inventory.clone())];
        bound_services.push((BoundServiceKind::JumpClone, jump_clones.clone()));
        let corporations = Arc::new(NpcCorporationCatalog::prepare(
            Arc::clone(&baseline),
            Arc::clone(&character_types),
            limits,
            config.limits.corporation_members,
        )?);
        let corporation_registry = Arc::new(CorporationRegistryService::new(
            storage.clone(),
            work.clone(),
            Arc::clone(&strings),
            Arc::clone(&corporations),
            limits,
        )?);
        let war_registry = Arc::new(WarRegistryService::new(
            storage.clone(),
            work.clone(),
            Arc::clone(&strings),
            Arc::clone(&corporations),
            limits,
        )?);
        let wars = Arc::new(crate::wars::WarBook::default());
        wars.refresh(&storage, crucysian_domain::clock::filetime_now()?)?;
        let maintenance_clock = Arc::new(crate::docked_maintenance::MaintenanceClock::new(
            storage.clone(),
            work.clone(),
            Arc::clone(&outbound),
            limits,
            logins.clone(),
            config.market_client.as_ref().map(|_| (Arc::clone(&inventory_descriptor), Arc::clone(&inventory_types))),
            Arc::clone(&wars),
        ));
        // Player corporations and alliances: one domain each, read over the WAL pool.
        let corporation_docked = Arc::new(crate::rpc::Docked::new(
            crate::corporation_domain::CorporationDomain {
                index: Arc::clone(&item_index),
                storage: storage.clone(),
                office_capacity: config.station_office_npc_capacity,
                maintenance_wake: maintenance_clock.wake(),
                logins: logins.clone(),
            },
            storage.clone(),
            work.clone(),
            Arc::clone(&outbound),
            Arc::clone(&strings),
            limits,
        ));
        let alliance_docked = Arc::new(crate::rpc::Docked::new(
            crate::alliance_domain::AllianceDomain {
                storage: storage.clone(),
            },
            storage.clone(),
            work.clone(),
            Arc::clone(&outbound),
            Arc::clone(&strings),
            limits,
        ));
        corporation_registry.install_domain(
            Arc::clone(&corporation_docked),
            Arc::clone(&alliance_docked),
        )?;
        war_registry.install_alliances(Arc::clone(&alliance_docked))?;
        let alliance_registry = Arc::new(crate::alliance_domain::AllianceRegistry(Arc::clone(
            &alliance_docked,
        )));
        bound_services.push((BoundServiceKind::Alliance, alliance_registry.clone()));
        bound_services.push((BoundServiceKind::Offices, corporation_docked.clone()));
        bound_services.push((BoundServiceKind::Corporation, corporation_registry.clone()));
        bound_services.push((BoundServiceKind::War, war_registry.clone()));
        let station_offices = Arc::new(
            StationOfficeService::new(storage.clone(), work.clone(), Arc::clone(&strings), limits)?
                .with_npc_capacity(Arc::clone(&station_map), config.station_office_npc_capacity)?
                .with_outbound(Arc::clone(&outbound))
                .with_domain(Arc::clone(&corporation_docked)),
        );
        bound_services.push((BoundServiceKind::StationOffice, station_offices.clone()));
        let owner_service = Arc::new(OwnerService::prepare(
            storage.clone(),
            work.clone(),
            Arc::clone(&strings),
            Arc::clone(&baseline),
            Arc::clone(&character_types),
            limits,
        )?);
        let portraits = Arc::new(PortraitUploadService::new(
            storage.clone(),
            work.clone(),
            Arc::clone(&strings),
        )?.with_npc_portraits(config.npc_portraits.as_deref(), Arc::clone(&owner_service))?);
        let media = Arc::new(crate::client_media::ClientMedia::prepare(
            &config.client, storage.clone(), work.clone(),
        )?);
        let mut config_registration = registration("config", OWNER_METHODS, owner_service.clone());
        config_registration.methods.extend(
            registration(
                "config",
                &["GetStationSolarSystemsByOwner"],
                station_map.clone(),
            )
            .methods,
        );
        let bookmark_space = Arc::new(std::sync::OnceLock::new());
        let locations = Arc::new(LocationService::prepare(
            storage.clone(),
            work.clone(),
            Arc::clone(&item_index),
            Arc::clone(&strings),
            Arc::clone(&baseline),
            Arc::clone(&inventory_types),
            limits,
        )?);
        config_registration.methods.extend(
            registration("config", LOCATION_METHODS, locations.clone()).methods,
        );
        let mut agents = AgentCatalog::prepare(Arc::clone(&baseline))?;
        if let Some(path) = &config.agent_locations_receipt {
            install_period_agent_locations(
                &baseline,
                &mut agents,
                path,
                PeriodAgentLocationPolicy::ReviewedCrucibleAgentLocationsV1,
            )?;
        }
        let epic_arcs = config
            .epic_arcs_receipt
            .as_ref()
            .map(|path| {
                EpicArcCatalog::prepare(
                    Arc::clone(&baseline),
                    &agents,
                    path,
                    PeriodEpicPolicy::ReviewedCrucibleEpicAgentsV1,
                    limits,
                )
                .map(Arc::new)
            })
            .transpose()?;
        let agents = Arc::new(agents);
        config_registration.methods.extend(
            registration(
                "config",
                DYNAMIC_CELESTIAL_METHODS,
                Arc::new(DynamicCelestialService::prepare(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&baseline),
                    Arc::clone(&strings),
                    limits,
                )?),
            )
            .methods,
        );
        let agent_count = agents.len();
        let missions=config.dungeon_pack.as_deref().map(|path| -> Result<_> {
            ensure!(agents.has_period_locations() && config.station_undock.is_some(),
                "Security missions require agent locations and station undock data");
            let catalog=crate::missions::catalog::Catalog::load(path,&storage)?;
            Ok(Arc::new(crate::missions::Missions::new(
                catalog,storage.clone(),work.clone(),Arc::clone(&outbound),limits,
                Arc::clone(&inventory_descriptor),Arc::clone(&inventory_types))))
        }).transpose()?;
        let agent_service = Arc::new(AgentService::new(
            storage.clone(),
            Arc::clone(&strings),
            Arc::clone(&agents),
            limits,
        )?.with_missions(missions.clone()));
        let (agent_wire_bytes, agent_graph_heap_bytes) =
            agent_service.prepared_reply_sizes(limits)?;
        bound_services.push((BoundServiceKind::Agent, agent_service.clone()));
        let mut agent_registration = registration("agentMgr", AGENT_METHODS, agent_service);
        agent_registration.methods.extend(
            registration(
                "agentMgr",
                AGENT_JOURNAL_METHODS,
                Arc::new(AgentJournalService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    limits,
                )?.with_catalog(missions.as_ref().map(|m|Arc::clone(&m.catalog)))),
            )
            .methods,
        );
        let factions = Arc::new(FactionService::new(
            storage.clone(),
            Arc::clone(&strings),
            Arc::clone(&baseline),
            limits,
        )?);
        let mut corporation_registration =
            registration("corporationSvc", FACTION_METHODS, factions.clone());
        corporation_registration.methods.extend(
            registration(
                "corporationSvc",
                crate::character_history_service::EMPLOYMENT_METHODS,
                Arc::new(
                    crate::character_history_service::EmploymentHistoryService::new(
                        storage.clone(),
                        work.clone(),
                        Arc::clone(&corporations),
                        Arc::clone(&strings),
                        limits,
                    )?,
                ),
            )
            .methods,
        );
        corporation_registration.methods.extend(
            registration(
                "corporationSvc",
                crate::medal_service::MEDAL_METHODS,
                Arc::new(crate::medal_service::MedalService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    Arc::clone(&inventory_types),
                    Arc::clone(&outbound),
                    limits,
                )?),
            )
            .methods,
        );
        corporation_registration.methods.extend(
            registration(
                "corporationSvc",
                crate::corporation_domain::CORPORATION_SVC_METHODS,
                corporation_docked.clone(),
            )
            .methods,
        );
        if let Some(path) = &config.division_receipt {
            let catalog = Arc::new(NpcDivisionCatalog::prepare(
                path,
                ReviewedDivisionBridge::ReviewedV1,
            )?);
            corporation_registration.methods.extend(
                registration(
                    "corporationSvc",
                    NPC_DIVISION_METHODS,
                    Arc::new(NpcDivisionService::new(
                        storage.clone(),
                        work.clone(),
                        catalog,
                        Arc::clone(&strings),
                        limits,
                    )?),
                )
                .methods,
            );
        }
        let mut tutorial_registration = registration(
            "tutorialSvc",
            TUTORIAL_METHODS,
            Arc::new(TutorialService::new(
                storage.clone(),
                work.clone(),
                Arc::clone(&strings),
                limits,
            )?),
        );
        let mut career_agents = None;
        if let Some(path) = &config.career_receipt {
            let catalog = Arc::new(CareerAgentCatalog::prepare(
                Arc::clone(&baseline),
                Arc::clone(&agents),
                path,
                PeriodCareerPolicy::ReviewedConobanZhesarTypoV1,
                limits,
            )?);
            career_agents = Some(Arc::clone(&catalog));
            tutorial_registration.methods.extend(
                registration(
                    "tutorialSvc",
                    CAREER_AGENT_METHODS,
                    Arc::new(CareerAgentService::new(
                        storage.clone(),
                        work.clone(),
                        Arc::clone(&strings),
                        catalog,
                        limits,
                    )?),
                )
                .methods,
            );
        }
        let mut user_registration = registration(
            "userSvc",
            USER_METHODS,
            Arc::new(UserService::new(
                storage.clone(),
                work.clone(),
                Arc::clone(&strings),
                limits,
            )?),
        );
        user_registration.methods.extend(
            registration(
                "userSvc",
                ACCOUNT_REDEEM_METHODS,
                Arc::new(AccountRedeemService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    limits,
                )?),
            )
            .methods,
        );
        let mut faction_war =
            FactionWarService::new(storage.clone(), Arc::clone(&strings), factions, limits)?;
        if let Some(path) = &config.faction_warfare_receipt {
            let catalog = Arc::new(FactionWarCatalog::load(path, &baseline)?);
            storage.initialize_local_faction_warfare(
                catalog.seed(),
                crate::clock::filetime_now()?,
            )?;
            storage.initialize_local_militia(catalog.catalog_sha256(), faction_war.militia_pairs())?;
            mark("faction warfare ready");
            faction_war = faction_war.with_warzones(work.clone(), catalog)?;
        }
        let faction_war = Arc::new(faction_war);
        // A trade does not outlive a server: whatever was on offer goes back to its owner.
        storage.close_trades_of(None)?;
        let trade_registry = Arc::new(crate::contract_domain::TradeRegistry(Arc::new(
            crate::rpc::Docked::new(
                crate::contract_domain::TradeDomain {
                    storage: storage.clone(),
                    descriptor: Arc::clone(&inventory_descriptor),
                    types: Arc::clone(&inventory_types),
                },
                storage.clone(),
                work.clone(),
                Arc::clone(&outbound),
                Arc::clone(&strings),
                limits,
            ),
        )));
        bound_services.push((BoundServiceKind::Trade, trade_registry.clone()));
        let mut docked_registrations = vec![
            registration(
                "jumpCloneSvc",
                crate::jump_clone_service::JUMP_CLONE_METHODS,
                jump_clones,
            ),
            registration(
                "contractProxy",
                crate::contract_domain::CONTRACT_METHODS,
                Arc::new(crate::rpc::Docked::new(
                    crate::contract_domain::ContractDomain {
                        index: Arc::clone(&item_index),
                        storage: storage.clone(),
                        descriptor: Arc::clone(&inventory_descriptor),
                        types: Arc::clone(&inventory_types),
                    },
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&outbound),
                    Arc::clone(&strings),
                    limits,
                )),
            ),
            registration(
                "trademgr",
                crate::contract_domain::TRADE_METHODS,
                trade_registry,
            ),
            registration("facWarMgr", FACTION_WAR_METHODS, faction_war.clone()),
            registration(
                "corpBookmarkMgr",
                crate::misc_domain::CORPORATE_BOOKMARK_METHODS,
                Arc::new(crate::rpc::Docked::new(
                    crate::misc_domain::BookmarkDomain {
                        storage: storage.clone(),
                        corporate: true,
                        space: Arc::clone(&bookmark_space),
                    },
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&outbound),
                    Arc::clone(&strings),
                    limits,
                )),
            ),
            registration(
                "bookmark",
                crate::misc_domain::BOOKMARK_METHODS,
                Arc::new(crate::rpc::Docked::new(
                    crate::misc_domain::BookmarkDomain {
                        storage: storage.clone(),
                        corporate: false,
                        space: Arc::clone(&bookmark_space),
                    },
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&outbound),
                    Arc::clone(&strings),
                    limits,
                )),
            ),
            registration(
                "onlineStatus",
                &["GetInitialState"],
                Arc::new(ContactBookmarkService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    limits,
                    ContactBookmarkKind::OnlineStatus,
                    Arc::clone(&outbound),
                )?),
            ),
            registration(
                "notificationMgr",
                crate::contact_bookmark_service::CONTACT_NOTIFICATION_METHODS,
                Arc::new(ContactBookmarkService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    limits,
                    ContactBookmarkKind::Notifications,
                    Arc::clone(&outbound),
                )?),
            ),
            registration(
                "sovMgr",
                SOVEREIGNTY_METHODS,
                Arc::new(SovereigntyService::new(
                    storage.clone(),
                    Arc::clone(&station_map),
                    Arc::clone(&strings),
                    limits,
                )?),
            ),
            registration(
                "infoGatheringMgr",
                INFO_GATHERING_METHODS,
                Arc::new(TelemetryService::new(
                    storage.clone(),
                    Arc::clone(&strings),
                    limits,
                    InfoGatheringPolicy::Disabled,
                )?),
            ),
            {
                let mut offices =
                    registration("corpStationMgr", STATION_OFFICE_METHODS, station_offices);
                offices.methods.extend(
                    registration(
                        "corpStationMgr",
                        crate::corporation_domain::CORP_STATION_REMOTE_METHODS,
                        corporation_docked.clone(),
                    )
                    .methods,
                );
                offices
            },
            registration(
                "devToolsProvider",
                DEV_TOOLS_METHODS,
                Arc::new(DevToolsService::new(
                    storage.clone(),
                    Arc::clone(&strings),
                    limits,
                    config.game,
                    work.clone(),
                    Arc::clone(&inventory_types),
                )?),
            ),
            registration(
                "voiceMgr",
                VOICE_METHODS,
                Arc::new(VoiceService::new(
                    storage.clone(),
                    Arc::clone(&strings),
                    limits,
                    VoicePolicy::Unavailable,
                )?),
            ),
            registration(
                "corpRegistry",
                CORPORATION_REGISTRY_METHODS,
                corporation_registry.clone(),
            ),
            registration("warRegistry", WAR_REGISTRY_METHODS, war_registry),
            registration(
                "allianceRegistry",
                crate::alliance_domain::ALLIANCE_REGISTRY_METHODS,
                alliance_registry,
            ),
            config_registration,
            agent_registration,
            corporation_registration,
            user_registration,
            tutorial_registration,
            registration(
                "station",
                STATION_GUEST_METHODS,
                Arc::new(StationGuestService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    Arc::new(StationPresence::new(storage.clone(), logins.clone())),
                    limits,
                    config.limits.station_guests_for(config.max_sessions),
                )?),
            ),
        ];
        let mut certificate_mutation_catalog = None;
        if let Some(path) = &config.certificates_receipt {
            let catalog = Arc::new(CertificateCatalog::prepare(
                Arc::clone(&baseline),
                path,
                CertificateCatalogPolicy::ReviewedTargetMatching2010ApiV1,
                limits,
            )?);
            docked_registrations.push(registration(
                "certificateMgr",
                CERTIFICATE_METHODS,
                Arc::new(CertificateService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&catalog),
                    Arc::clone(&strings),
                    limits,
                )?),
            ));
            certificate_mutation_catalog = Some(catalog);
        }
        if let (Some(career), Some(epic)) = (career_agents, epic_arcs) {
            docked_registrations.push(registration(
                "holoscreenMgr",
                HOLOSCREEN_METHODS,
                Arc::new(HoloscreenService::new(
                    storage.clone(),
                    work.clone(),
                    career,
                    epic,
                    Arc::clone(&strings),
                    limits,
                    config.report_policy,
                )?),
            ));
        }
        docked_registrations.push(registration(
            "stationSvc",
            STATION_ITEM_METHODS,
            Arc::new(StationItemService::new(
                storage.clone(),
                work.clone(),
                Arc::clone(&station_map),
                Arc::clone(&strings),
                limits,
                StationHangarGraphicPolicy::UnknownUnusedTargetHangarGraphic,
            )?),
        ));
        let mut standing_registration = registration(
            "standing2",
            KILL_RIGHTS_METHODS,
            Arc::new(KillRightsService::new(
                storage.clone(),
                work.clone(),
                Arc::clone(&strings),
                limits,
            )?),
        );
        standing_registration.methods.extend(
            registration(
                "standing2",
                crate::character_history_service::SECURITY_HISTORY_METHODS,
                Arc::new(
                    crate::character_history_service::SecurityHistoryService::new(
                        storage.clone(),
                        work.clone(),
                        Arc::clone(&strings),
                        limits,
                    )?,
                ),
            )
            .methods,
        );
        let public_characters = Arc::new(PublicCharacterService::new(
            storage.clone(),
            work.clone(),
            Arc::clone(&baseline),
            Arc::clone(&corporations),
            Arc::clone(&strings),
            limits,
        )?);
        standing_registration.methods.extend(
            registration(
                "standing2",
                PUBLIC_SECURITY_METHODS,
                public_characters.clone(),
            )
            .methods,
        );
        let mut corpmgr = registration(
            "corpmgr",
            crate::public_character_service::PUBLIC_CORPORATION_METHODS,
            public_characters.clone(),
        );
        corpmgr.methods.extend(
            registration(
                "corpmgr",
                crate::corporation_domain::CORPMGR_METHODS,
                corporation_docked.clone(),
            )
            .methods,
        );
        docked_registrations.push(corpmgr);
        if let Some(path) = &config.diplomacy_receipt {
            let catalog = Arc::new(GlobalNpcDiplomacyCatalog::prepare(
                path,
                PeriodObservedPolicy::ReviewedV1,
            )?);
            standing_registration.methods.extend(
                registration(
                    "standing2",
                    STANDING_METHODS,
                    Arc::new(StandingService::new(
                        storage.clone(),
                        work.clone(),
                        catalog,
                        Arc::clone(&strings),
                        limits,
                    )?),
                )
                .methods,
            );
        }
        docked_registrations.push(standing_registration);
        // Development mode shortens the biomass wait to a minute so deletion can be
        // exercised; otherwise it is the live eight hours.
        let mut characters =
            CharacterService::new(storage.clone(), work.clone(), Arc::clone(&strings))?;
        if config.development_start_station_id.is_some() {
            characters = characters.with_biomass_delay(
                crate::character_selection::DEVELOPMENT_BIOMASS_DELAY_SECONDS,
            );
        }
        let authentication = Arc::new(AuthenticationService::new(None, Arc::clone(&strings))?);
        let mut character_methods = Vec::new();
        let catalog_enabled = config.catalog_receipt.is_some();
        let mut portrait_registration = None;
        let mut appearance_registration = None;
        if let Some(catalog) = &insurance_catalog {
            let insurance = Arc::new(crate::insurance_service::InsuranceService::new(
                storage.clone(),
                work.clone(),
                Arc::clone(catalog),
                Arc::clone(&outbound),
                Arc::clone(&strings),
                limits,
            )?);
            bound_services.push((BoundServiceKind::Insurance, insurance.clone()));
            docked_registrations.push(registration(
                "insuranceSvc",
                crate::insurance_service::INSURANCE_METHODS,
                insurance,
            ));
        }
        let mut skill_updates = None;
        let mut bounty_payouts = None;
        let mut space_meter = None;
        if let Some(path) = &config.catalog_receipt {
            use std::io::Read;
            let mut receipt = Vec::new();
            File::open(path)?.take(65_537).read_to_end(&mut receipt)?;
            ensure!(
                receipt.len() <= 65_536,
                "creation catalog receipt exceeds limit"
            );
            let catalog = Arc::new(CharacterCreationCatalog::prepare(
                Arc::clone(&baseline),
                &config.client,
                Arc::clone(&strings),
                &receipt,
                limits,
            )?);
            {
                let dogma_static = Arc::new(DogmaStaticCatalog::prepare(
                    Arc::clone(&baseline),
                    Arc::clone(&inventory_types),
                )?);
                let skill_catalog = SkillCatalog::prepare(
                    Arc::clone(&baseline),
                    Arc::clone(&inventory_types),
                    Arc::clone(&dogma_static),
                )?;
                let skill_rules = skill_catalog.training_rules_with_subscription(
                    config.subscription_policy.enforce_crucible_rules,
                )?;
                let history_source = crucysian_storage::map_history::HistorySource {
                    generation: baseline.generation(),
                    manifest: *skill_rules.manifest_sha256(),
                };
                // A sealed universe has never run a jump or combat authority, so its
                // empty histories are known rather than merely missing.
                storage.initialize_reviewed_docked_map_history(history_source)?;
                storage.initialize_reviewed_docked_combat_history(history_source)?;
                storage.initialize_reviewed_docked_aggression(history_source)?;
                storage.initialize_reviewed_docked_character_histories(history_source)?;
                mark("histories ready");
                let clock = Arc::new(crucysian_domain::simulation_clock::SimulationClock::new(
                    storage.begin_simulation_clock(i64::try_from(crate::clock::filetime_now()?)?)?,
                )?);
                characters = characters.with_training(Arc::clone(&skill_rules), Arc::clone(&clock));
                let aggression = Arc::new(AggressionService::new(
                    storage.clone(),
                    work.clone(),
                    history_source,
                    Arc::clone(&clock),
                    Arc::clone(&strings),
                    limits,
                )?);
                bound_services.push((BoundServiceKind::Aggression, aggression.clone()));
                docked_registrations.push(registration(
                    "aggressionMgr",
                    AGGRESSION_METHODS,
                    aggression.clone(),
                ));
                map_registration.methods.extend(
                    registration(
                        "map",
                        MAP_METHODS,
                        Arc::new(MapService::new(
                            storage.clone(),
                            work.clone(),
                            Arc::clone(&baseline),
                            Arc::clone(&station_map),
                            history_source,
                            Arc::clone(&strings),
                            limits,
                        )?),
                    )
                    .methods,
                );
                let reprocessing_catalog = Arc::new(ReprocessingCatalog::prepare(
                    Arc::clone(&baseline),
                    Arc::clone(&inventory_types),
                    Arc::clone(&dogma_static),
                    Arc::clone(&skill_rules),
                    ReprocessingPolicy::ReviewedCrucibleReprocessingV1,
                )?);
                if let Some(catalog) = &certificate_mutation_catalog {
                    docked_registrations.iter_mut()
                        .find(|service| service.name == "certificateMgr")
                        .context("certificate read registration missing")?
                        .methods.extend(registration(
                            "certificateMgr",
                            crate::certificate_mutation_service::CERTIFICATE_MUTATION_METHODS,
                            Arc::new(crate::certificate_mutation_service::CertificateMutationService::new(
                                storage.clone(), work.clone(), Arc::clone(&skill_rules), catalog.mutation_rules(),
                                Arc::clone(&clock), Arc::clone(&strings), limits,
                            )?),
                        ).methods);
                }
                let details = CharacterDetailService::prepare(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    Arc::clone(&baseline),
                    Arc::clone(&skill_rules),
                    Arc::clone(&inventory_types),
                    limits,
                    Arc::clone(&clock),
                )?;
                let dogma = Arc::new(DogmaService::new(
                    storage.clone(),
                    work.clone(),
                    DogmaDependencies {
                        baseline: Arc::clone(&baseline),
                        catalogs: CatalogBundle::prepare(&baseline, Arc::clone(&inventory_types), Arc::clone(&dogma_static))?,
                        character_types: Arc::clone(&character_types),
                        skill_rules: Arc::clone(&skill_rules),
                        clock: Arc::clone(&clock),
                        descriptor: Arc::clone(&inventory_descriptor),
                        strings: Arc::clone(&strings),
                        wire_limits: limits,
                        worlds: DogmaWorldCache::default(),
                        kept: Default::default(),
                    },
                    config.limits.container_items,
                )?);
                dogma.warm_skill_effects(skill_catalog.all_skill_type_ids())?;
                let details = Arc::new(
                    details
                        .with_dogma(Arc::clone(&dogma))
                        .with_items(Arc::clone(&item_index)),
                );
                let (boosters, failed) = dogma.warm_booster_effects();
                eprintln!("booster effects: {boosters} booster types compiled, {} cannot be consumed", failed.len());
                for (type_id, cause) in failed {
                    eprintln!("booster type {type_id} cannot be consumed: {cause}");
                }
                let (fittable, failed) = dogma.warm_fitting_effects()?;
                eprintln!("fitting effects: {fittable} module, charge and subsystem types compiled, {} cannot be fitted", failed.len());
                for (type_id, cause) in failed {
                    eprintln!("type {type_id} cannot be fitted: {cause}");
                }
                let updates = SkillUpdatePump::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&skill_rules),
                    Arc::clone(&clock),
                    Arc::clone(&dogma),
                    Arc::clone(&outbound),
                    limits,
                    config.limits.skill_update_pilots_for(config.max_sessions),
                )?;
                let membership_transitions = Arc::new(
                    crate::corporation_transition_service::CorporationTransitions::new(
                        storage.clone(),
                        work.clone(),
                        Arc::clone(&outbound),
                        updates.clone(),
                        limits,
                        Arc::clone(&inventory_descriptor),
                        Arc::clone(&inventory_types),
                        Arc::clone(&chat),
                    ),
                );
                faction_war.install_transitions(Arc::clone(&membership_transitions))?;
                corporation_registry.install_transitions(Arc::clone(&membership_transitions))?;
                installed_membership = Some(membership_transitions);
                docked_registrations
                    .iter_mut()
                    .find(|service| service.name == "userSvc")
                    .context("userSvc registration missing")?
                    .methods
                    .extend(
                        registration(
                            "userSvc",
                            PILOT_LICENSE_METHODS,
                            Arc::new(PilotLicenseService::new(
                                storage.clone(),
                                work.clone(),
                                Arc::clone(&skill_rules),
                                Arc::clone(&clock),
                                updates.clone(),
                                Arc::clone(&outbound),
                                Arc::clone(&strings),
                            )?),
                        )
                        .methods,
                    );
                let factory = Arc::new(crate::manufacturing::Manufacturing {
                    storage: storage.clone(),
                    work: work.clone(),
                    catalog: storage.prepare_manufacturing()?,
                    skills: Arc::clone(&skill_rules),
                    clock: Arc::clone(&clock),
                    updates: updates.clone(),
                    hub: Arc::clone(&outbound),
                    descriptor: Arc::clone(&inventory_descriptor),
                    types: Arc::clone(&inventory_types),
                    strings: Arc::clone(&strings),
                    limits,
                    quotes: Arc::default(),
                });
                docked_registrations.push(registration("ramProxy", crate::manufacturing::RAM, factory.clone()));
                docked_registrations.push(registration("factory", crate::manufacturing::FACTORY, factory.clone()));
                let reprocessing = Arc::new(ReprocessingService::new(
                    storage.clone(),
                    work.clone(),
                    reprocessing_catalog,
                    Arc::clone(&inventory_descriptor),
                    Arc::clone(&outbound),
                    Arc::clone(&clock),
                    updates.clone(),
                    Arc::clone(&strings),
                    limits,
                )?);
                bound_services.push((BoundServiceKind::Reprocessing, reprocessing.clone()));
                docked_registrations.push(registration(
                    "reprocessingSvc",
                    REPROCESSING_METHODS,
                    reprocessing,
                ));
                let packaging = Arc::new(crate::item_packaging_service::ItemPackaging::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&inventory_descriptor),
                    Arc::clone(&inventory_types),
                    Arc::clone(&outbound),
                    updates.clone(),
                    limits,
                ));
                let repair = Arc::new(crate::item_packaging_service::RepairService::new(
                    Arc::clone(&packaging),
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&inventory_types),
                    Arc::clone(&dogma_static),
                    Arc::clone(&dogma),
                    Arc::clone(&outbound),
                    Arc::clone(&strings),
                    limits,
                )?);
                let moves = Arc::new(crate::item_move_service::ItemMoves::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&inventory_descriptor),
                    Arc::clone(&inventory_types),
                    Arc::clone(&outbound),
                    updates.clone(),
                    Arc::clone(&dogma),
                    Arc::clone(&packaging),
                    limits,
                ));
                dogma.install_fitting(moves.fitting())?;
                inventory.install_moves(Arc::clone(&moves))?;
                bound_services.push((BoundServiceKind::Repair, repair.clone()));
                docked_registrations.push(registration(
                    "repairSvc",
                    crate::item_packaging_service::REPAIR_METHODS,
                    repair,
                ));
                docked_registrations.push(registration(
                    "LPSvc",
                    crate::loyalty_service::LOYALTY_METHODS,
                    Arc::new(crate::loyalty_service::LoyaltyService::new(
                        storage.clone(),
                        work.clone(),
                        Arc::clone(&strings),
                        limits,
                        Arc::clone(&outbound),
                        Arc::clone(&inventory_descriptor),
                        Arc::clone(&inventory_types),
                    )?),
                ));
                docked_registrations.push(registration(
                    "storeServer",
                    crate::loyalty_service::STORE_METHODS,
                    Arc::new(crate::loyalty_service::StoreService::new(Arc::clone(
                        &strings,
                    ))?),
                ));
                // The one context-transition path: /dsolar, undock and dock.
                let relocation = Arc::new(
                    crate::docked_relocation_service::DockedRelocationService::new(
                        storage.clone(),
                        work.clone(),
                        Arc::clone(&skill_rules),
                        Arc::clone(&clock),
                        Arc::clone(&outbound),
                        Arc::clone(&chat),
                        updates.clone(),
                        Arc::clone(&dogma),
                        limits,
                    )?,
                );
                let space = match &config.station_undock {
                    Some(catalog) => {
                        let space = crate::space::SpaceService::new(
                            storage.clone(),
                            work.clone(),
                            Arc::clone(&outbound),
                            Arc::clone(&dogma),
                            Arc::clone(&clock),
                            Arc::clone(&relocation),
                            insurance_catalog.as_ref().map(|catalog| catalog.publication()),
                            Arc::clone(&wars),
                            catalog,
                            Arc::clone(&strings),
                            limits,
                            &config.limits,
                            config.max_sessions,
                        )?;
                        station_lifecycle.install_space(Arc::clone(&space))?;
                        if let Some(membership) = &installed_membership {
                            membership.install_space(&space)?;
                        }
                        if let Some(missions)=&missions{
                            space.mission_catalog.set(Arc::clone(&missions.catalog)).ok().context("mission catalog already installed")?;
                            missions.space.set(Arc::downgrade(&space)).ok().context("mission space already installed")?;
                            docked_registrations.push(registration("keeper",&["ActivateAccelerationGate"],Arc::new(crate::space::Keeper(Arc::clone(&space)))));
                        }
                        space_meter = Some(Arc::clone(&space.performance));
                        let payouts = crate::space::bounties::Payouts::new(
                            storage.clone(), work.clone(), Arc::clone(&outbound),
                        );
                        bounty_payouts = Some(if missions.is_some() { payouts.with_missions(&space) } else { payouts });
                        dogma.install_space(&space)?;
                        aggression.install_space(&space)?;
                        locations.install_space(&space)?;
                        bookmark_space.set(Arc::downgrade(&space)).ok().context("bookmark space already installed")?;
                        bound_services.push((BoundServiceKind::Ballpark, space.clone()));
                        docked_registrations.push(registration(
                            "beyonce",
                            crate::space::BEYONCE_METHODS,
                            space.clone(),
                        ));
                        Some(space)
                    }
                    None => None,
                };
                let mut ship_service = ShipBoardingService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&dogma),
                    skill_catalog.type_requirements(),
                    Arc::clone(&skill_rules),
                    Arc::clone(&clock),
                    Arc::clone(&outbound),
                    updates.clone(),
                    Arc::clone(&strings),
                    limits,
                )?
                .with_packaging(packaging)
                .with_moves(moves);
                if let Some(space) = &space {
                    ship_service = ship_service.with_space(Arc::clone(space));
                }
                let ships = Arc::new(ship_service);
                bound_services.push((BoundServiceKind::Ship, ships.clone()));
                docked_registrations.push(registration("ship", SHIP_METHODS, ships.clone()));
                let skills = Arc::new(
                    SkillService::new(
                        storage.clone(),
                        work.clone(),
                        Arc::clone(&skill_rules),
                        Arc::clone(&clock),
                        Arc::clone(&strings),
                        limits,
                        updates.clone(),
                    )?
                    .with_outbound_hub(Arc::clone(&outbound))?
                    .with_gm_catalog(&skill_catalog)?
                    .with_implant_types(Arc::clone(&dogma_static))?,
                );
                let mut account_controls = registration(
                    "devAccount",
                    DEV_ACCOUNT_METHODS,
                    Arc::new(DevAccountService::new(
                        storage.clone(),
                        work.clone(),
                        Arc::clone(&strings),
                        Arc::clone(&skill_rules),
                        Arc::clone(&clock),
                        Arc::clone(&outbound),
                    )?),
                );
                for method in &mut account_controls.methods {
                    method.roles = crucysian_domain::roles::ROLE_ADMIN;
                }
                docked_registrations.push(account_controls);
                bound_services.push((BoundServiceKind::Skill, skills.clone()));
                docked_registrations.push(registration(
                    "skillMgr",
                    &["MachoResolveObject", "MachoBindObject"],
                    skills.clone(),
                ));
                docked_registrations.push(registration(
                    "slash",
                    SLASH_METHODS,
                    Arc::new(SlashService::prepare(SlashServiceConfig {
                        storage: storage.clone(),
                        work: work.clone(),
                        strings: Arc::clone(&strings),
                        baseline: Arc::clone(&baseline),
                        types: Arc::clone(&inventory_types),
                        descriptor: Arc::clone(&inventory_descriptor),
                        skills,
                        relocation,
                        rules: Arc::clone(&skill_rules),
                        outbound: Arc::clone(&outbound),
                        development_enabled: true,
                        limits,
                        dogma: Arc::clone(&dogma),
                        space: space.clone(),
                        dummy_max: config.limits.space_dummies,
                    })?),
                ));
                logins.install_skill_updates(Arc::clone(&updates))?;
                skill_updates = Some(updates);
                let entry = Arc::new(CharacterEntryService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    Arc::clone(&details),
                    Arc::clone(&dogma),
                    limits,
                )?);
                character_methods.extend(
                    registration("charUnboundMgr", CHARACTER_DETAIL_METHODS, details).methods,
                );
                character_methods
                    .extend(registration("charUnboundMgr", &["SelectCharacterID"], entry).methods);
                bound_services.push((BoundServiceKind::Dogma, dogma.clone()));
                docked_registrations.push(registration(
                    "dogmaIM",
                    &["MachoResolveObject", "MachoBindObject"],
                    dogma,
                ));
                docked_registrations.push(registration(
                    "dogma",
                    &["GetOperandsForChar"],
                    Arc::new(OperandService::new(Arc::clone(&strings), limits)?),
                ));
                let starter_skills = Arc::new(skill_catalog.starter_manifests()?);
                let policy = Arc::new(CharacterCreationPolicy::prepare_with_types(
                    Arc::clone(&baseline),
                    Arc::clone(&catalog),
                    match config.development_start_station_id {
                        Some(station_id) => {
                            StartingPolicy::FixedStationAndBloodlineRookieShip { station_id }
                        }
                        None => StartingPolicy::SchoolHomeAndBloodlineRookieShip,
                    },
                    &inventory_types,
                )?);
                let customization = Arc::new(CharacterCustomizationCatalog::prepare(
                    Arc::clone(&baseline),
                    Arc::clone(&strings),
                )?);
                let recustomization = Arc::new(CharacterRecustomizationService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    Arc::clone(&customization),
                    limits,
                )?);
                if let Some(force) = &config.force_recustomization {
                    recustomization.force_on_startup(
                        force.account_id,
                        force.character_id,
                        force.operation,
                        force.expected_revision,
                    )?;
                }
                let creation = Arc::new(CharacterCreationService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    policy,
                    Arc::clone(&customization),
                    starter_skills,
                )?);
                if let Some(seed) = config.rush_seed.clone() {
                    crate::rush_seed::run(
                        &storage,
                        &creation,
                        config.password_keyring.as_deref(),
                        config.subscription_policy.normal_trial_days,
                        seed,
                    )?;
                }
                let paperdoll = Arc::new(PaperdollService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    Arc::clone(&customization),
                    limits,
                )?);
                let mut portrait = registration(
                    "paperDollServer",
                    &["GetPaperDollPortraitDataFor"],
                    Arc::new(CharacterPortraitService::new(
                        storage.clone(),
                        work.clone(),
                        Arc::clone(&strings),
                        customization,
                        limits,
                    )?),
                );
                portrait.methods.extend(
                    registration(
                        "paperDollServer",
                        &[
                            "UpdateExistingCharacterFull",
                            "UpdateExistingCharacterLimited",
                        ],
                        recustomization,
                    )
                    .methods,
                );
                portrait.methods.extend(
                    registration(
                        "paperDollServer",
                        &["GetMyPaperDollData", "GetPaperDollData"],
                        paperdoll.clone(),
                    )
                    .methods,
                );
                portrait_registration = Some(portrait);
                let mut character_manager = registration(
                    "charMgr",
                    &["GetPublicInfo", "GetPaperdollState"],
                    Arc::new(paperdoll.character_manager()),
                );
                character_manager.methods.extend(
                    registration(
                        "charMgr",
                        PUBLIC_CHARACTER_METHODS,
                        public_characters.clone(),
                    )
                    .methods,
                );
                character_manager.methods.extend(
                    registration(
                        "charMgr",
                        COMBAT_HISTORY_METHODS,
                        Arc::new(CombatHistoryService::new(
                            storage.clone(),
                            work.clone(),
                            history_source,
                            Arc::clone(&strings),
                            limits,
                        )?),
                    )
                    .methods,
                );
                character_manager.methods.extend(
                    registration(
                        "charMgr",
                        ACTIVITY_METHODS,
                        Arc::new(ActivityService::new(storage.clone(), Arc::clone(&strings))?),
                    )
                    .methods,
                );
                character_manager.methods.extend(
                    registration(
                        "charMgr",
                        crate::contact_bookmark_service::CONTACT_METHODS,
                        Arc::new(
                            ContactBookmarkService::new(
                                storage.clone(),
                                work.clone(),
                                Arc::clone(&strings),
                                limits,
                                ContactBookmarkKind::Contacts,
                                Arc::clone(&outbound),
                            )?
                            .with_targets(Arc::clone(&owner_service), Arc::clone(&agents)),
                        ),
                    )
                    .methods,
                );
                character_manager.methods.extend(
                    registration(
                        "charMgr",
                        CHARACTER_SHEET_METHODS,
                        Arc::new(CharacterSheetService::new(
                            storage.clone(),
                            work.clone(),
                            Arc::clone(&strings),
                            Arc::clone(&inventory_types),
                        )?),
                    )
                    .methods,
                );
                character_manager.methods.extend(
                    registration(
                        "charMgr",
                        SETTINGS_STATISTICS_METHODS,
                        Arc::new(SettingsStatisticsService::new(
                            storage.clone(),
                            work.clone(),
                            Arc::clone(&strings),
                            &identity,
                            limits,
                        )?),
                    )
                    .methods,
                );
                let online: Arc<OnlineCharacters> = {
                    let registry = logins.clone();
                    let authority = storage.clone();
                    Arc::new(move || registry.selected_character_ids(&authority))
                };
                character_manager.methods.extend(
                    registration(
                        "charMgr",
                        BOUNTY_METHODS,
                        Arc::new(BountyService::new(
                            storage.clone(),
                            work.clone(),
                            online,
                            Arc::clone(&strings),
                            limits,
                            config.report_policy,
                            Arc::clone(&outbound),
                        )?),
                    )
                    .methods,
                );
                character_manager.methods.extend(
                    registration(
                        "charMgr",
                        crate::notepad_service::NOTEPAD_METHODS,
                        Arc::new(crate::notepad_service::NotepadService::new(
                            storage.clone(),
                            work.clone(),
                            Arc::clone(&strings),
                            limits,
                        )?),
                    )
                    .methods,
                );
                let assets = Arc::new(crate::asset_service::AssetService::new(
                    storage.clone(),
                    Arc::clone(&item_index),
                    Arc::clone(&inventory_descriptor),
                    factory,
                    Arc::clone(&strings),
                    limits,
                )?);
                bound_services.push((BoundServiceKind::Assets, assets.clone()));
                character_manager.methods.extend(
                    registration("charMgr", crate::asset_service::ASSET_METHODS, assets).methods,
                );
                appearance_registration = Some(character_manager);
                character_methods.extend(
                    registration("charUnboundMgr", &["CreateCharacterWithDoll"], creation).methods,
                );
            }
            character_methods.extend(
                registration(
                    "charUnboundMgr",
                    &["GetCharCreationInfo", "GetCharNewExtraCreationInfo"],
                    catalog,
                )
                .methods,
            );
        }
        let mut character_registration = registration(
            "charUnboundMgr",
            crate::character_selection::CHARACTER_SELECTION_METHODS,
            Arc::new(characters),
        );
        character_registration.methods.extend(character_methods);
        let mut localization = registration(
            "localizationServer",
            LOCALIZATION_METHODS,
            Arc::new(LocalizationService::new(
                storage.clone(),
                Arc::clone(&strings),
            )?),
        );
        for method in &mut localization.methods {
            method.roles = ROLE_QA;
        }
        let mail_service = Arc::new(crate::mail_service::MailService::new(
            storage.clone(),
            work.clone(),
            Arc::clone(&strings),
            Arc::clone(&outbound),
            Arc::clone(&owner_service),
            limits,
        ));
        let mut account_registration = registration(
            "account",
            WALLET_METHODS,
            Arc::new(
                WalletService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&baseline),
                    Arc::clone(&strings),
                    limits,
                )?
                .with_corporate(Arc::clone(&corporation_docked)),
            ),
        );
        account_registration.methods.extend(
            registration(
                "account",
                crate::wallet_transfer_service::WALLET_TRANSFER_METHODS,
                Arc::new(
                    crate::wallet_transfer_service::WalletTransferService::new(
                        storage.clone(),
                        work.clone(),
                        Arc::clone(&strings),
                        Arc::clone(&outbound),
                        limits,
                    )
                    .with_corporate(Arc::clone(&corporation_docked)),
                ),
            )
            .methods,
        );
        account_registration.methods.extend(
            registration(
                "account",
                crate::corporation_domain::ACCOUNT_METHODS,
                corporation_docked.clone(),
            )
            .methods,
        );
        account_registration.methods.extend(
            registration(
                "account",
                crate::chat::CHAT_CSPA_METHODS,
                Arc::new(crate::chat::ChatCspaService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                )?),
            )
            .methods,
        );
        let mut registrations = vec![
            account_registration,
            {
                let mut bills = registration(
                    "billMgr",
                    crate::contract_domain::BILL_METHODS,
                    Arc::new(crate::rpc::Docked::new(
                        crate::contract_domain::BillDomain {
                            storage: storage.clone(),
                            maintenance_wake: maintenance_clock.wake(),
                        },
                        storage.clone(),
                        work.clone(),
                        Arc::clone(&outbound),
                        Arc::clone(&strings),
                        limits,
                    )),
                );
                bills.methods.extend(
                    registration(
                        "billMgr",
                        BILL_TYPE_METHODS,
                        Arc::new(BillTypeService::new(
                            storage.clone(),
                            Arc::clone(&baseline),
                            Arc::clone(&strings),
                            limits,
                        )?),
                    )
                    .methods,
                );
                bills
            },
            registration("photoUploadSvc", PORTRAIT_UPLOAD_METHODS, portraits.clone()),
            registration(
                "clientStatsMgr",
                CLIENT_STATS_METHODS,
                Arc::new(ClientStatsService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    limits,
                    &config
                        .diagnostics
                        .parent()
                        .context("diagnostics parent missing")?
                        .join("client-stats"),
                )?),
            ),
            localization,
            registration(
                "alert",
                CLIENT_ALERT_METHODS,
                Arc::new(ClientAlertService::new(
                    storage.clone(),
                    work.clone(),
                    Arc::clone(&strings),
                    limits,
                )?),
            ),
            registration("machoNet", &["GetInitVals", "GetTime"], startup.clone()),
            registration("objectCaching", &["GetCachableObject"], cache.clone()),
            registration(
                "browserLockdownSvc",
                BROWSER_LOCKDOWN_METHODS,
                Arc::new(BrowserLockdownService::new(
                    storage.clone(),
                    Arc::clone(&strings),
                    limits,
                    config.http,
                )?),
            ),
            map_registration,
            registration(
                "mailMgr",
                crate::mail_service::MAIL_METHODS,
                mail_service.clone(),
            ),
            registration(
                "mailingListsMgr",
                crate::mail_service::MAILING_LIST_METHODS,
                mail_service,
            ),
            registration(
                "LSC",
                &[
                    "JoinChannels",
                    "GetChannels",
                    "GetMembers",
                    "SendMessage",
                    "LeaveChannels",
                    "Configure",
                    "SetChannelMOTD",
                    "JoinChannel",
                    "CreateChannel",
                    "LeaveChannel",
                    "DestroyChannel",
                    "ForgetChannel",
                    "RenameChannel",
                    "AccessControl",
                    "Invite",
                ],
                Arc::new(ChatService::new(Arc::clone(&chat))),
            ),
            registration(
                "invbroker",
                &["GetItemDescriptor", "MachoResolveObject", "MachoBindObject"],
                inventory.clone(),
            ),
            character_registration,
            registration(
                "authentication",
                &["GetPostAuthenticationMessage"],
                authentication,
            ),
            bulk.clone().registration(
                None,
                ROLE_LOGIN | ROLE_PLAYER,
                Sha256::digest(b"crucysian-bulk-v2").into(),
            ),
        ];
        registrations.extend(portrait_registration);
        registrations.extend(appearance_registration);
        registrations.extend(docked_registrations);
        // The small methods with no domain of their own join their service here, so a
        // service with nothing else needs no entry above.
        let misc = Arc::new(crate::rpc::Docked::new(
            crate::misc_domain::MiscDomain {
                storage: storage.clone(),
                image_server_url: config.image_server_url(),
            },
            storage.clone(),
            work.clone(),
            Arc::clone(&outbound),
            Arc::clone(&strings),
            limits,
        ));
        for (service, methods) in crate::misc_domain::SERVICES {
            let added = registration(service, methods, misc.clone());
            match registrations
                .iter_mut()
                .find(|entry| entry.name == *service)
            {
                Some(entry) => entry.methods.extend(added.methods),
                None => registrations.push(added),
            }
        }
        let public_names = Arc::new(crate::public_name_catalog::PublicNameCatalog::prepare(
            &storage,
        )?);
        registrations.push(registration(
            "search",
            crate::search_service::SEARCH_METHODS,
            Arc::new(crate::search_service::SearchService::new(
                storage.clone(),
                work.clone(),
                Arc::clone(&owner_service),
                Arc::clone(&agents),
                Arc::clone(&public_names),
                Arc::clone(&strings),
                limits,
            )?),
        ));
        registrations.push(registration(
            "lookupSvc",
            crate::lookup_service::LOOKUP_METHODS,
            Arc::new(crate::lookup_service::LookupService::new(
                Arc::clone(&owner_service),
                public_names,
                work.clone(),
                Arc::clone(&strings),
                limits,
            )?),
        ));
        if let Some(client) = &config.market_client {
            let path = config.market_catalog.as_deref().context("Market catalog path is missing")?;
            let facts = market_common::crucible::MarketFacts::load(path)?;
            let groups = Arc::new(crate::market_service::market_groups(&facts, limits)?);
            registrations.push(registration("marketProxy", crate::market_service::METHODS, Arc::new(
                crate::market_service::MarketService {
                    storage: storage.clone(),
                    client: Arc::clone(client),
                    groups,
                    work: work.clone(),
                    hub: Arc::clone(&outbound),
                    descriptor: Arc::clone(&inventory_descriptor),
                    types: Arc::clone(&inventory_types),
                    strings: Arc::clone(&strings),
                    limits,
                    auto_replenish: config.market_auto_replenish,
                    jumps: Arc::new(crate::market_service::JumpMap::load(&storage)?),
                },
            )));
        }
        let registry = Arc::new(ServiceRegistry::new(
            1,
            registrations,
            RegistryLimits {
                // Docked dependencies now exceed the original foundation's
                // 32-service cap. The immutable map allocates actual entries;
                // this bounded ceiling does not preallocate unused handlers.
                // charMgr alone now passes 32 methods, and the remaining docked
                // systems add many more.
                services: 128,
                methods_per_service: 128,
                total_methods: 2048,
                identifier_bytes: 128,
                route_bytes: 128,
            },
        )?);
        let info = registry.prepare_service_info(
            NODE as i64,
            i64::try_from(crate::clock::filetime_now()?)?,
            limits,
        )?;
        cache.install(
            &info,
            registry.identity(),
            None,
            CacheIndexLimits {
                entries: 1,
                key_bytes: 128,
                stored_bytes: MIB,
                graph_nodes: 32_768,
                decoded_bytes: 4 * MIB,
            },
        )?;
        startup.install(
            InitializationDependencies {
                registry: &registry,
                service_info: &info,
                cache: &cache,
                bulk: &bulk,
                baseline: Arc::clone(&baseline),
                transfers,
            },
            InitialPrefetchPolicy::LazyBulk,
            limits,
        )?;
        let report = json!({
            "mode":"host_prepared", "game_protocol_ready":false,
            "generation":proof.generation(),"manifest_sha256":proof.manifest_sha256(),
            "bulk_sources":baseline.sources().len(),"registry_services":registry.len(),
            "agent_catalog":{"rows":agent_count,"wire_bytes":agent_wire_bytes,"prepared_graph_heap_bytes":agent_graph_heap_bytes},
            "game":config.game,"http":config.http,"lan":config.lan,"duration_seconds":config.duration.map(|duration| duration.as_secs()),
            "network_public_key_sha256":base16ct::lower::encode_string(&Sha256::digest(identity.public_key_blob()?)),
            "prefetch_policy":"lazy_verified_bulk", "initial_client_notification":"source_derived_native_unverified",
            "creation_catalog":if catalog_enabled {"explicit_cross_version_reconstruction"} else {"not_enabled"},
            "character_creation":if catalog_enabled {"membership_policy"} else {"not_enabled"},
            "station_map":"verified_map_and_target_masks",
            "station_item":"verified_station_tuple_nullable_unused_hangar_graphic",
            "universe_initialization":"sealed_new_universe_v1",
            "client_alerts":"bounded_local_process_batched_exception_collection",
            "recovered_abandoned_portrait_stages":recovered_portrait_stages,
            "insurance":insurance_catalog.as_ref().map(|catalog| {
                let stats = catalog.stats();
                json!({
                    "price_policy":"approved_official_2026_local_economy_seed",
                    "source_records":stats.source_records,
                    "target_ships":stats.target_ships,
                    "positive_prices":stats.positive_prices,
                    "explicit_zero_prices":stats.explicit_zero_prices,
                    "unknown_type_ids":stats.unknown_type_ids,
                    "ignored_post_target_records":stats.ignored_source_records,
                    "corporate_and_ship_loss_claims":"not_implemented"
                })
            }),
            "npc_diplomacy":if config.diplomacy_receipt.is_some() {"period_observed_20_faction_catalog"}else{"not_enabled"},
            "npc_divisions":if config.division_receipt.is_some() {"reviewed_cross_version_four_division_bridge"}else{"not_enabled"},
            "career_agents":if config.career_receipt.is_some() {"reviewed_period_60_agents_with_one_spelling_alias"}else{"not_enabled"},
            "inventory_descriptor":"source_shaped_projection",
            "bound_inventory":"owned_docked",
            "character_portrait":if catalog_enabled {"owner_scoped_projection"} else {"not_enabled"}
        });
        let dispatcher = Dispatcher::new_with_output_budget(
            registry,
            Arc::clone(&table),
            work.clone(),
            NODE,
            DispatchLimits {
                max_inflight: config.max_sessions,
                max_frame_bytes: config.limits.reply_bytes,
                handler_deadline: Duration::from_secs(config.limits.call_seconds),
                graph: reply_limits,
                request: request_limits,
            },
            config.limits.output_budget_bytes,
        )?;
        dispatcher.install_bound_services(BoundRouter::new(bound_services)?)?;
        if let Some(membership) = installed_membership {
            dispatcher.install_membership(membership)?;
        }
        dispatcher.enable_client_calls()?;
        Ok(Self {
            config,
            storage,
            table,
            identity,
            dispatcher,
            work,
            report,
            logins,
            skill_updates,
            bounty_payouts,
            space_meter,
            portraits,
            media,
            maintenance_clock,
        })
    }
    pub fn report(&self) -> &Json {
        &self.report
    }

    /// Explicit, time-bounded development listener. Unknown gameplay stays
    /// unsupported; this path does not unlock the normal Play workflow.
    pub async fn run(self) -> Result<Json> {
        let Self {
            config,
            storage,
            table,
            identity,
            dispatcher,
            work,
            report,
            logins,
            skill_updates,
            bounty_payouts,
            space_meter,
            portraits,
            media,
            maintenance_clock,
        } = self;
        let game = bind_game_listener(
            config.game,
            config.limits.listen_backlog_for(config.max_sessions),
        )
            .context("cannot bind game listener")?;
        let http = TcpListener::bind(config.http)
            .await
            .context("cannot bind HTTP listener")?;
        let lan = crate::lan::Lan::open(config.lan, config.game, config.http, &config.keys)?;
        LISTENING.store(true, std::sync::atomic::Ordering::Relaxed);
        let output = create_diagnostics(&config.diagnostics)?;
        let (observer, mut events) = TransportObserver::channel(128)?;
        let observer_summary = observer.clone();
        let registry = logins;
        let services = Arc::new(
            // EVE's login screen names the address it connects to, which is this PC's own
            // on every PC. This says which server it really is.
            ClientServices::new("Welcome to Crucysian<br>Playing on this PC")?
                .with_lan_motd(
                    &format!(
                        "Welcome to Crucysian<br>Playing over LAN on {}",
                        crate::lan::pc_name()
                    ),
                    lan.from_lan(),
                )?
                .with_portraits(portraits)
                .with_media(media)
                .with_local_news(std::path::PathBuf::from("config/patch-notes.json"))
                .with_cq_news(std::path::PathBuf::from("config/cqnews"), config.http),
        );
        let sink = std::thread::Builder::new()
            .name("gps-diagnostics".into())
            .spawn(move || -> Result<()> {
                let mut output = BufWriter::new(output);
                while let Some(event) = events.blocking_recv() {
                    serde_json::to_writer(&mut output, &event.to_json())?;
                    output.write_all(b"\n")?;
                    output.flush()?;
                }
                output.flush()?;
                Ok(())
            })?;
        let accounts = match AccountService::new_with_subscription(
            storage,
            config.account_policy,
            config.game,
            AccountLimits::from_config(&config.limits, config.max_sessions),
            config.subscription_policy,
            config.password_keyring.clone(),
        ) {
            Ok(accounts) => accounts,
            Err(error) => {
                drop(observer);
                drop(observer_summary);
                let _ = tokio::task::spawn_blocking(move || sink.join()).await;
                return Err(error);
            }
        };
        if config.first_login_game_master {
            let handle = accounts.handle();
            let opened = tokio::task::spawn_blocking(move || handle.open_first_game_master())
                .await
                .map_err(anyhow::Error::from)
                .and_then(|opened| opened);
            match opened {
                Ok(true) => eprintln!(
                    "accounts: no game master yet; the first account to log in becomes one"
                ),
                Ok(false) => {}
                Err(error) => {
                    let _ = accounts.shutdown().await;
                    drop(observer);
                    drop(observer_summary);
                    let _ = tokio::task::spawn_blocking(move || sink.join()).await;
                    return Err(error);
                }
            }
        }
        let host = Arc::new(
            LoginHost::new(
                accounts.handle(),
                registry.clone(),
                Arc::clone(&table),
                None,
            )
            .with_account_profiles(work.clone())
            .with_game_port(lan.game_port()),
        );
        let transport = Arc::new(GpsTransportConfig {
            identity,
            table,
            settings: Settings {
                logged_on_users: 0,
                queue_position: 1,
                proxy_node_id: NODE,
                update_info: UpdateInfo::NoConfiguredUpdate,
                password_mode: PasswordMode::LegacyHashV0,
                global_config: GlobalConfig::Provided(Graph {
                    root: 0,
                    nodes: vec![
                        Value::Dict(vec![(1, 2), (3, 2)]),
                        Value::Bytes(b"imageserverurl".to_vec()),
                        Value::Bytes(config.image_server_url().into_bytes()),
                        Value::Bytes(b"marketingImageServer".to_vec()),
                    ],
                }),
                version_proof: VersionProof::ClientPortraitUpload,
            },
            limits: TransportLimits {
                max_connections: config.limits.connections_for(config.max_sessions),
                max_frame_bytes: config.limits.handshake_packet_bytes,
                idle_timeout: Duration::from_secs(config.limits.handshake_idle_seconds),
                handshake_timeout: Duration::from_secs(config.limits.handshake_seconds),
                // A call to arms lines thousands of password checks up at once:
                // each may wait its turn for the whole handshake.
                host_timeout: Duration::from_secs(config.limits.handshake_seconds),
                queue_rounds: config.limits.queue_rounds,
                queue_status: Duration::from_secs(config.limits.queue_status_seconds),
                refusals_in_flight: config.limits.refusals_in_flight,
            },
        });
        let _maintenance_task = maintenance_clock.start();
        // Preparation runs synchronously before main creates the runtime.
        // Only a serving host owns a clock, never a services check.
        let _bounty_task = bounty_payouts.map(crate::space::bounties::Payouts::start);
        let _space_reporter = space_meter.and_then(crate::space::performance::Meter::start);
        if let Some(updates) = &skill_updates
            && let Err(error) = updates.start()
        {
            let _ = accounts.shutdown().await;
            drop(observer);
            drop(observer_summary);
            let _ = tokio::task::spawn_blocking(move || sink.join()).await;
            return Err(error);
        }
        let (stop, shutdown) = watch::channel(false);
        // A client's largest encrypted request (its plaintext plus 3DES padding).
        let session_frame_bytes = config.limits.session_request_bytes + 8;
        let session_idle = Duration::from_secs(config.limits.session_idle_seconds);
        let session_frame = Duration::from_secs(config.limits.session_frame_seconds);
        let session_write = Duration::from_secs(config.limits.session_write_seconds);
        let session_work = Duration::from_secs(config.limits.call_seconds);
        let notice_batch = (config.limits.notice_batch, config.limits.notice_batch_bytes);
        let (handoff, mut sessions) = mpsc::channel(config.max_sessions);
        let mut gps = tokio::spawn(transport::serve_with_observer(
            game,
            transport,
            host,
            handoff,
            shutdown.clone(),
            observer,
        ));
        let mut web = tokio::spawn(client_services::serve(http, services, shutdown.clone()));
        let pilots = registry.clone();
        let mut lan = tokio::spawn(lan.serve(
            move || pilots.active().unwrap_or_default(),
            shutdown.clone(),
        ));
        let mut tasks = JoinSet::new();
        let lifetime = config.duration;
        let deadline = async move {
            match lifetime {
                Some(duration) => tokio::time::sleep(duration).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(deadline);
        let mut gps_done = false;
        let mut web_done = false;
        let mut lan_done = false;
        let mut failure = None;
        let mut authenticated = 0u64;
        let mut session_failures = 0u64;
        loop {
            tokio::select! {
                biased;
                _ = &mut deadline => break,
                signal = tokio::signal::ctrl_c() => { capture_failure(&mut failure, signal.context("interrupt listener")); break; }
                result = &mut gps => {
                    gps_done = true;
                    capture_failure(&mut failure, result.context("GPS task failed").and_then(|v| v));
                    if failure.is_none() { failure = Some(anyhow::anyhow!("GPS listener stopped unexpectedly")); }
                    break;
                }
                result = &mut web => {
                    web_done = true;
                    capture_failure(&mut failure, result.context("HTTP task failed").and_then(|v| v));
                    if failure.is_none() { failure = Some(anyhow::anyhow!("HTTP listener stopped unexpectedly")); }
                    break;
                }
                result = &mut lan => {
                    lan_done = true;
                    capture_failure(&mut failure, result.context("LAN task failed").and_then(|v| v));
                    if failure.is_none() { failure = Some(anyhow::anyhow!("LAN door stopped unexpectedly")); }
                    break;
                }
                established = sessions.recv() => {
                    let Some(established) = established else { break; };
                    authenticated += 1;
                    let dispatcher = Arc::clone(&dispatcher);
                    let work = work.clone();
                    let shutdown = shutdown.clone();
                    tasks.spawn(async move {
                        session::run_with_initial_notification(established, dispatcher, work, SessionLimits {
                            // The bounded run lifetime owns quiet waiting.
                            // Outgoing source keepalive initiation is still pending.
                            first_byte_timeout: None,
                            max_encrypted_frame_bytes: session_frame_bytes,
                            notice_batch: notice_batch.0, notice_batch_bytes: notice_batch.1,
                            read_idle_timeout: session_idle, frame_timeout: session_frame,
                            write_timeout: session_write, work_timeout: session_work,
                        }, shutdown, NODE).await
                    });
                }
                joined = tasks.join_next(), if !tasks.is_empty() => {
                    if let Some(result) = joined {
                        record_session_result(result, &mut session_failures);
                    }
                }
            }
        }
        let _ = stop.send(true);
        drop(sessions);
        // Cleanup is exhaustive: one failed join must not detach the other
        // workers or allow storage shutdown to race their outstanding leases.
        if !gps_done {
            capture_failure(
                &mut failure,
                gps.await.context("join GPS").and_then(|v| v),
            );
        }
        if !web_done {
            capture_failure(
                &mut failure,
                web.await.context("join HTTP").and_then(|v| v),
            );
        }
        if !lan_done {
            capture_failure(
                &mut failure,
                lan.await.context("join LAN").and_then(|v| v),
            );
        }
        while let Some(result) = tasks.join_next().await {
            record_session_result(result, &mut session_failures);
        }
        capture_failure(
            &mut failure,
            dispatcher
                .shutdown(Duration::from_secs(30))
                .await
                .map_err(Into::into),
        );
        if let Some(updates) = &skill_updates {
            capture_failure(&mut failure, updates.shutdown().await);
        }
        drop(dispatcher);
        capture_failure(&mut failure, accounts.shutdown().await);
        let observer_dropped = observer_summary.dropped();
        drop(observer_summary);
        capture_failure(
            &mut failure,
            tokio::task::spawn_blocking(move || {
                sink.join()
                    .map_err(|_| anyhow::anyhow!("diagnostic writer panicked"))?
            })
            .await
            .context("join diagnostic worker")
            .and_then(|v| v),
        );
        if let Some(error) = failure {
            return Err(error);
        }
        ensure!(
            registry.active()? == 0,
            "login leases did not drain"
        );
        Ok(
            json!({"prepared":report,"authenticated_connections":authenticated,"session_failures":session_failures,
            "transport_events_dropped":observer_dropped,"game_protocol_ready":false}),
        )
    }
}

fn record_session_result(
    result: std::result::Result<Result<()>, tokio::task::JoinError>,
    failures: &mut u64,
) {
    let reason = match result {
        Ok(Ok(())) => return,
        Ok(Err(error)) => format!(
            "{} (cause: {})",
            session::session_failure_summary(&error),
            session::session_failure_cause(&error)
        ),
        Err(error) if error.is_cancelled() => "session task cancelled".into(),
        Err(_) => "session task panicked".into(),
    };
    *failures = failures.saturating_add(1);
    eprintln!("session failure {}: {}", failures, reason);
}

fn capture_failure(failure: &mut Option<anyhow::Error>, result: Result<()>) {
    if let Err(error) = result
        && failure.is_none()
    {
        *failure = Some(error);
    }
}

/// Transport records hold private session data, so they stay in the untracked
/// local folders: `runtime` (the server's own) or `_local`.
fn create_diagnostics(path: &Path) -> Result<File> {
    let here = std::env::current_dir()?;
    let parent = path
        .parent()
        .context("private diagnostic directory required")?
        .canonicalize()?;
    ensure!(
        ["runtime", "_local"]
            .iter()
            .filter_map(|folder| here.join(folder).canonicalize().ok())
            .any(|root| parent.starts_with(root)),
        "diagnostics must stay beneath runtime or _local"
    );
    let leaf = path.file_name().context("diagnostic file name required")?;
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(parent.join(leaf))?)
}

#[cfg(test)]
mod preparation_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn scoped_worker_is_joined_after_early_error_and_panic_is_an_error() {
        let finished = AtomicBool::new(false);
        let result: Result<()> = with_joined_worker(
            || {
                finished.store(true, Ordering::SeqCst);
                Ok(())
            },
            |_| anyhow::bail!("early preflight failure"),
        );
        assert!(result.is_err());
        assert!(finished.load(Ordering::SeqCst));
        let result: Result<()> = with_joined_worker(
            || -> Result<()> { panic!("synthetic worker failure") },
            |take| take(),
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "map preparation worker failed"
        );
        let result: Result<()> = with_joined_worker(
            || -> Result<()> { panic!("synthetic worker failure") },
            |_| anyhow::bail!("early preflight failure"),
        );
        assert_eq!(result.unwrap_err().to_string(), "early preflight failure");
    }
}

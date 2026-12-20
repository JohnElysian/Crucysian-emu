mod console_ui;

/// Aggregate the existing cost counters without copying SQL or pilot data.
#[cfg(feature = "day-test")]
fn day_costs(runtime: &tokio::runtime::Runtime, storage: Storage) {
    storage.start_ledger();
    runtime.spawn(async move {
        let mut last = Instant::now();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            let costs = storage.take_ledger();
            crucysian_server::space::exercise::report();
            crucysian_server::session::packing::report();
            let elapsed = last.elapsed().as_millis();
            last = Instant::now();
            for writer in [true, false] {
                let costs = costs.iter().filter(|c| c.writer == writer);
                let calls: u64 = costs.clone().map(|c| c.jobs).sum();
                let busy: u128 = costs.clone().map(|c| c.run.as_micros()).sum();
                let wait: u128 = costs.clone().map(|c| c.waited.as_micros()).sum();
                let top = costs.take(10).map(|c| format!("{}={}/{}/{}",
                    c.site.rsplit(['/', '\\']).next().unwrap_or(&c.site),
                    c.jobs, c.run.as_micros(), c.waited.as_micros()
                )).collect::<Vec<_>>().join(" ");
                let side = if writer { "write" } else { "read" };
                eprintln!("storage {side} ms={elapsed} jobs={calls} us={busy} waited={wait} {top}");
            }
        }
    });
}

use anyhow::{Context, Result, ensure};
use clap::Parser;
use console_ui::{Console, Field};
use crucysian_server::bulk_publication::{
    UNIVERSE_NOT_BUILT, load_client_profile, verify_native_bulk,
};
use crucysian_storage::Storage;
use crucysian_tools::Config;
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

#[derive(Parser)]
#[command(about = "EVE.rust Crucysian by Elysian")]
struct Args {
    #[arg(long, default_value = "config/default.toml")]
    config: PathBuf,
    /// Check the configuration, the universe database and its client details without
    /// opening a game listener.
    #[arg(long)]
    check: bool,
    /// Emit check results in a machine-readable format.
    #[arg(long, requires = "check")]
    json: bool,
    /// With --json, also print one progress line per completed check stage before the
    /// result (Setup shows them as measured progress).
    #[arg(long, requires = "json")]
    progress: bool,
    /// Compare every native bulk row with the active SQLite publication, without a listener.
    #[arg(long, requires = "check")]
    verify_native_bulk: bool,
    /// Also read every page of the database and check its integrity and foreign
    /// keys. Its time grows with the database, so startup never does this itself.
    #[arg(long, requires = "check")]
    verify_database: bool,
    #[arg(long)]
    no_animation: bool,
    /// Prepare the full service composition and print its report without listeners.
    #[arg(long, conflicts_with = "check")]
    services_check: bool,
    #[arg(long, conflicts_with = "check")]
    keys: Option<PathBuf>,
    /// Stop after this many seconds; otherwise run until closed.
    #[arg(long, conflicts_with = "check", value_parser = clap::value_parser!(u64).range(1..=7200))]
    run_seconds: Option<u64>,
    #[arg(long, conflicts_with = "check")]
    diagnostics: Option<PathBuf>,
    /// Before opening listeners, force one owned, proven character to recustomize.
    /// Keep the operation receipt for idempotent retries after the old session closes.
    #[arg(long, conflicts_with_all = ["check", "services_check"], value_name = "ACCOUNT:CHARACTER:REVISION:OPERATION_HEX")]
    force_recustomization:
        Option<crucysian_server::character_recustomization_service::ForceRecustomizationRequest>,
    /// Create this many login rush benchmark pilots (accounts, Avatars at Jita IV-4,
    /// all skills V), then exit without opening listeners.
    #[arg(long, conflicts_with_all = ["check", "services_check"], requires = "seed_template")]
    seed_rush: Option<usize>,
    /// The created pilot whose choices and appearance every seeded pilot copies.
    #[arg(long, requires = "seed_rush")]
    seed_template: Option<u64>,
    /// The first seeded pilot's number (default 1).
    #[arg(long, requires = "seed_rush", default_value_t = 1)]
    seed_first: usize,
    /// Stations to dock the seeded pilots in, taken in turn (default Jita IV-4).
    #[arg(long, requires = "seed_rush", value_delimiter = ',')]
    seed_stations: Vec<u64>,
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}
/// The password peppers live beside the database, never inside it.
const PEPPER_FILE: &str = "auth-peppers.json";
/// How long an idle blocking worker thread is kept for the next request.
const BLOCKING_WORKER_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(30 * 60);
/// Each start's transport record goes here; only the newest few are kept.
const TRANSPORT_LOGS: &str = "runtime/logs";
const KEPT_TRANSPORT_LOGS: usize = 10;
/// Stages `--check --progress` reports: database, client details, done.
const CHECK_STAGES: u64 = 3;

/// A configured catalog file, which must exist.
fn catalog(path: &Option<String>) -> Result<Option<PathBuf>> {
    let Some(path) = path else { return Ok(None) };
    let path = PathBuf::from(path);
    ensure!(
        path.is_file(),
        "The catalog {} named in the configuration is missing.",
        path.display()
    );
    Ok(Some(path))
}

/// This start's transport record, after removing all but the newest older ones.
fn transport_log(services_check: bool) -> Result<PathBuf> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = Path::new(TRANSPORT_LOGS).join(format!("transport-{stamp}.ndjson"));
    // Prepared services keep their journals beside this record (client-stats),
    // so the folder must exist for a check of a brand-new universe too.
    fs::create_dir_all(TRANSPORT_LOGS)?;
    if services_check {
        return Ok(path);
    }
    let mut old: Vec<PathBuf> = fs::read_dir(TRANSPORT_LOGS)?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("transport-") && n.ends_with(".ndjson"))
        })
        .collect();
    // The stamp is fixed-width nanoseconds, so names sort by age.
    old.sort();
    let excess = (old.len() + 1).saturating_sub(KEPT_TRANSPORT_LOGS);
    for stale in old.into_iter().take(excess) {
        // A record still open elsewhere is simply kept until a later start.
        let _ = fs::remove_file(stale);
    }
    Ok(path)
}

/// A fresh install creates its peppers. Without them every stored password is
/// unusable, so if passwords exist the operator decides whether to wipe them.
fn load_peppers(
    database: &Path,
    storage: &Storage,
    console: Option<&Console>,
) -> Result<crucysian_storage::PepperKeyring> {
    let path = database.with_file_name(PEPPER_FILE);
    if path.exists() {
        let text = zeroize::Zeroizing::new(
            fs::read_to_string(&path)
                .with_context(|| format!("Cannot read the password peppers {}", path.display()))?,
        );
        return Ok(crucysian_storage::PepperKeyring::from_json(&text)?);
    }
    let stored = storage.password_accounts()?;
    if stored > 0 {
        let question = format!(
            "The server is waiting for your answer. The password peppers file ({}) is missing, so \
             the {stored} stored password(s) cannot be checked. If you restore that file, nothing \
             is lost: type n and press Enter, put the file back and start again. Type y and press \
             Enter only to wipe the passwords; each account then sets a new one at its next login.",
            path.display()
        );
        ensure!(
            confirm(console, &question)?,
            "Restore {} and start the server again; no password was changed.",
            path.display()
        );
        storage.reset_passwords()?;
    }
    let keyring = crucysian_storage::PepperKeyring::generate()?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .with_context(|| format!("Cannot create the password peppers {}", path.display()))?;
    std::io::Write::write_all(&mut file, keyring.to_json().as_bytes())?;
    file.sync_all()?;
    Ok(keyring)
}

/// A yes/no answer from the operator at this server's own console.
fn confirm(console: Option<&Console>, question: &str) -> Result<bool> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("{question} There is no console to answer at, so the answer is no.");
    }
    match console {
        Some(c) => c.ask(question),
        None => println!("{question}"),
    }
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}

fn run() -> Result<()> {
    let args = Args::parse();
    let launched = Instant::now();
    // Where startup time goes, in the server log: none of it may grow with players.
    let mark = |phase: &str| {
        eprintln!("startup: {phase} at {} ms", launched.elapsed().as_millis());
    };
    let machine = args.json || args.services_check;
    let console = if machine {
        None
    } else {
        Some(Console::new(!args.no_animation, args.check))
    };
    if let Some(c) = &console {
        c.stage("Checking your universe");
    }
    // Completed check stages for Setup (--check --json --progress): each line is a
    // stage that has finished, out of CHECK_STAGES, never an estimate.
    let check_progress = |completed: u64, label: &str| {
        if args.progress {
            println!(
                "{}",
                json!({"type": "progress", "stage": "check", "label": label, "completed": completed, "total": CHECK_STAGES})
            );
        }
    };
    let config = Config::load(&args.config)?;
    #[cfg(feature = "day-test")]
    let _day = {
        ensure!(cfg!(developer_copy) && args.config == Path::new("config/default.toml")
            && args.keys.is_none() && !config.development.dev_mode, "Use a disposable day-test install");
        crucysian_domain::clock::exercise::start(
            &config.server.listen, &config.tools.listen, config.server.lan, &config.runtime.database,
        )?
    };
    // The universe builder makes the database; the server never starts an empty one.
    let database = Path::new(&config.runtime.database);
    ensure!(database.is_file(), UNIVERSE_NOT_BUILT);
    if let Some(c) = &console {
        c.stage("Opening your universe database");
    }
    let storage = Storage::open_with(
        database,
        crucysian_storage::StorageLimits::from_config(&config.limits, config.server.max_sessions),
    )
        .context("Cannot open the universe database")?;
    check_progress(1, "Universe database open");
    let status = storage.status()?;
    let published = storage.published_static()?.context(UNIVERSE_NOT_BUILT)?;
    ensure!(
        published.generation == status.static_generation,
        "Static publication generation disagrees with authority"
    );
    let rows: u64 = published.tables.iter().map(|t| t.rows).sum();
    let profile = load_client_profile(&published, &config.client_profile_path())?;
    check_progress(2, "Client details verified");
    if let Some(c) = &console {
        c.complete("Crucible client verified");
        c.field(Field::Build, format!("Crucible {}", profile.build));
    }
    mark("database ready");
    if let Some(c) = &console {
        c.field(Field::Data, format!("{rows} rows"));
    }
    if args.verify_database {
        if let Some(c) = &console {
            c.stage("Checking every page of the database");
        }
        let started = std::time::Instant::now();
        storage.verify().context("The universe database failed its integrity check")?;
        if let Some(c) = &console {
            c.complete(&format!(
                "Database intact ({:.1} s)",
                started.elapsed().as_secs_f64()
            ));
        }
    }
    if !args.check {
        let outcome = (|| -> Result<serde_json::Value> {
            let (account_policy, password_keyring) = if config.development.dev_mode {
                (crucysian_server::account_service::AccountPolicy::Development, None)
            } else {
                if let Some(c) = &console {
                    c.stage("Checking password peppers");
                }
                let keyring = load_peppers(database, &storage, console.as_ref())?;
                if let Some(c) = &console {
                    c.complete("Password peppers ready");
                }
                (
                    crucysian_server::account_service::AccountPolicy::Password,
                    Some(std::sync::Arc::new(keyring)),
                )
            };
            mark("password peppers ready");
            let diagnostics = match args.diagnostics {
                Some(path) => path,
                None => transport_log(args.services_check)?,
            };
            if let Some(c) = &console {
                c.stage("Preparing services");
            }
            // Compile every statement and load the schema on every reader now, so no
            // pilot's first call of a kind waits for it.
            let started = std::time::Instant::now();
            let pages = crucysian_server::prefault::prefault_image();
            eprintln!(
                "executable paged in: {pages} pages in {} ms",
                started.elapsed().as_millis()
            );
            #[cfg(windows)]
            if !args.services_check && args.seed_rush.is_none() {
                storage.prepare_write_log(config.server.max_sessions)?;
            }
            let started = std::time::Instant::now();
            let (writer, reader) = storage.warm_statements()?;
            eprintln!(
                "statements compiled: {writer} on the writer, {reader} on each warm reader, in {} ms",
                started.elapsed().as_millis()
            );
            mark("statements compiled");
            // Runs until it is closed, unless a test asks for a fixed lifetime.
            let window = args.run_seconds.map(std::time::Duration::from_secs);
            let managed_market = if args.services_check {
                None
            } else {
                if let Some(c) = &console {
                    c.stage("Starting your market");
                }
                let market = crucysian_server::market_process::MarketProcess::start(&args.config)?;
                storage.prepare_market(config.market.auto_replenish)?;
                Some(market)
            };
            let prepared = crucysian_server::native_host::PreparedHost::prepare(
                storage.clone(),
                crucysian_server::native_host::HostConfig {
                    client: PathBuf::from(&config.client.path),
                    profile: Arc::clone(&profile),
                    max_sessions: config.server.max_sessions,
                    limits: config.limits.clone(),
                    npc_portraits: config.client.npc_portraits.as_ref().map(PathBuf::from),
                    keys: args.keys.unwrap_or_else(|| args.config.with_file_name("crypto")),
                    game: config.server.listen.parse()?,
                    http: config.tools.listen.parse()?,
                    lan: config.server.lan,
                    market_client: managed_market.as_ref().map(|(_, client)| Arc::clone(client)),
                    market_catalog: config.catalogs.market.as_ref().map(PathBuf::from),
                    market_auto_replenish: config.market.auto_replenish,
                    duration: window,
                    diagnostics,
                    catalog_receipt: catalog(&config.catalogs.character_creation)?,
                    diplomacy_receipt: catalog(&config.catalogs.faction_standings)?,
                    division_receipt: catalog(&config.catalogs.npc_divisions)?,
                    career_receipt: catalog(&config.catalogs.career_agents)?,
                    faction_warfare_receipt: catalog(&config.catalogs.faction_warfare)?,
                    epic_arcs_receipt: catalog(&config.catalogs.epic_arcs)?,
                    agent_locations_receipt: catalog(&config.catalogs.agent_locations)?,
                    dungeon_pack: catalog(&config.catalogs.dungeons)?,
                    certificates_receipt: catalog(&config.catalogs.certificates)?,
                    insurance_seed: catalog(&config.catalogs.insurance_prices)?
                        .zip(catalog(&config.catalogs.insurance_receipt)?),
                    station_undock: catalog(&config.catalogs.station_undock)?,
                    report_policy: crucysian_storage::world_reports::ReportPolicy::new(
                        u64::from(config.station_reports.recent_days) * crucysian_domain::clock::FILETIME_DAY,
                        config.station_reports.max_items,
                    )?,
                    station_office_npc_capacity: config.station_offices.npc_capacity,
                    subscription_policy: crucysian_server::account_service::SubscriptionPolicy {
                        enforce_crucible_rules: config.enforces_subscriptions(),
                        development_paid_days: config.development.paid_days,
                        normal_trial_days: config.subscriptions.normal_trial_days,
                    },
                    account_policy,
                    first_login_game_master: config.accounts.first_login_game_master,
                    password_keyring,
                    rush_seed: args.seed_rush.zip(args.seed_template).map(|(pilots, template)| {
                        crucysian_server::rush_seed::RushSeed {
                            pilots,
                            template,
                            first: args.seed_first,
                            stations: args.seed_stations.clone(),
                        }
                    }),
                    force_recustomization: args.force_recustomization,
                    development_start_station_id: config
                        .development
                        .dev_mode
                        .then_some(config.development.starting_station_id),
                },
            )?;
            mark("services prepared");
            if args.services_check || args.seed_rush.is_some() {
                let report = prepared.report().clone();
                drop(prepared);
                Ok(report)
            } else {
                if let Some(c) = &console {
                    c.complete("Listeners prepared");
                    c.watch_listeners(console_ui::Listeners {
                        flag: &crucysian_server::native_host::LISTENING,
                        game: config.server.listen.clone(),
                        web: config.tools.listen.clone(),
                        lan: config.server.lan,
                        limit: window,
                    });
                }
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(
                        std::thread::available_parallelism()
                            .map_or(4, |cores| cores.get())
                            .max(4),
                    )
                    .max_blocking_threads(config.limits.blocking_threads)
                    // Blocking workers stay parked between bursts: creating an OS
                    // thread on Windows costs a request a millisecond or more, and
                    // the default lets an idle worker exit after ten seconds.
                    .thread_keep_alive(BLOCKING_WORKER_KEEP_ALIVE)
                    .enable_all()
                    .build()?;
                if std::env::var_os("CRUCYSIAN_PROFILE_STORAGE").as_deref() == Some(std::ffi::OsStr::new("1")) {
                    storage.profile_storage_calls();
                }
                #[cfg(feature = "day-test")]
                if std::env::var_os("CRUCYSIAN_WAL_TRAFFIC").is_some() {
                    day_costs(&runtime, storage.clone());
                }
                #[cfg(feature = "day-test")]
                let owners = crucysian_server::space::exercise::start_owners()?;
                let result = runtime.block_on(prepared.run());
                if let Some(c) = &console {
                    c.stopping("Closing your universe safely");
                }
                // Closing the console window leaves Windows about five seconds before it
                // ends the process: stop the runtime, then let in-flight work release.
                runtime.shutdown_timeout(std::time::Duration::from_secs(2));
                #[cfg(feature = "day-test")]
                owners.shutdown_timeout(std::time::Duration::from_secs(1));
                result
            }
        })();
        let shutdown = storage.shutdown_when_released(std::time::Duration::from_secs(2));
        if let Some(c) = &console {
            match &shutdown {
                Ok(_) => c.complete("Universe closed safely"),
                Err(_) => c.error("The universe database did not close cleanly"),
            }
        }
        let report = outcome?;
        shutdown?;
        // The console writer owns stdout's lock until it receives Stop.
        // Join it before writing the report directly to stdout.
        drop(console);
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let native_bulk = if args.verify_native_bulk {
        if let Some(c) = &console {
            c.stage("Verifying native universe data");
        }
        Some(
            verify_native_bulk(
                &storage,
                Path::new(&config.client.path),
                Arc::clone(&profile),
            )?
            .report(),
        )
    } else {
        None
    };
    storage.shutdown()?;
    check_progress(CHECK_STAGES, "Universe ready");
    if let Some(c) = &console {
        c.complete("Universe database ready");
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "client": { "build": profile.build, "version": profile.version, "codename": profile.codename, "region": profile.region, "crypto_pack": profile.crypto_pack },
                "database": { "path": database, "schema_version": status.schema_version, "static_generation": published.generation, "tables": published.tables.len(), "rows": rows },
                "elapsed_ms": launched.elapsed().as_millis(),
                "native_bulk": native_bulk
            }))?
        );
    } else if let Some(c) = &console {
        c.detail("Installation and universe data checks passed.");
    }
    Ok(())
}

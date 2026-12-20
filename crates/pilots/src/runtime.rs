//! A single companion process owns all clients. A bounded admission queue keeps
//! login hashing and character creation off the simulation's critical path.
mod admission;
use crate::{
    capacity::{Governor, Sample},
    catalog::{self, Catalog},
    identity::{self, mix},
    ipc,
    overview::{Desk, Record},
    pilot::{self, Career},
    provision::{self, Roster},
    settings::{self, Installed, Settings, now},
    windows::Host,
    wire::{Client, Latencies, link::Endpoint},
};
use admission::Admissions;
use anyhow::{Context, Result, bail, ensure};
use std::{
    sync::{Arc, atomic::Ordering::Relaxed},
    time::{Duration, Instant},
};
use tokio::{
    task::JoinSet,
    time::{sleep, timeout},
};
use zeroize::Zeroizing;

pub struct World {
    pub settings: Settings,
    pub chart: Catalog,
    pub desk: Arc<Desk>,
    pub fleet: pilot::Fleet,
    pub advisor: crate::advisor::Advisor,
    endpoint: Endpoint,
    roster: Roster,
    seed: Arc<Zeroizing<Vec<u8>>>,
    admissions: Admissions,
    pub(crate) latency: Arc<Latencies>,
}
impl World {
    // A smaller target takes effect immediately for new station work.
    // Existing trips still head home in batches to avoid a docking surge.
    pub(crate) fn taking_jobs(&self, slot: usize) -> bool {
        self.admissions.wanted(slot) && !self.desk.shutdown.load(Relaxed)
    }
}
/// Static upper bound on the async task's inline state. Does not include
/// the socket, server session, Tokio allocation or any heap-backed buffers.
pub(crate) fn slot_bytes() -> usize {
    fn size<F: std::future::Future>(
        _: impl Fn(Arc<World>, Arc<Record>, usize, Career) -> F,
    ) -> usize {
        std::mem::size_of::<F>()
    }
    size(serve_slot)
}
fn on_shift(slot: usize, time: u64) -> bool {
    // Fixed offsets keep a predictable 16-hour shift across reconnects.
    (time + mix(slot as u64) % 86400) % 86400 < 16 * 3600
}
fn next_attempt(previous: u32, uptime: Option<Duration>) -> u32 {
    if uptime.is_some_and(|time| time > Duration::from_secs(180)) {
        1
    } else {
        previous.saturating_add(1)
    }
}
async fn serve_slot(w: Arc<World>, record: Arc<Record>, slot: usize, career: Career) {
    let mut attempts = 0u32;
    let mut memory = pilot::Memory::default();
    while !w.desk.shutdown.load(Relaxed) {
        if record.holding() {
            record.idle("Paused by owner");
            sleep(Duration::from_secs(2)).await;
            continue;
        }
        // A connection lost on the way home must be retried until a
        // station confirms arrival, even when the slot is no longer due.
        let due =
            || w.admissions.wanted(slot) && (w.settings.always_online || on_shift(slot, now()));
        if !due() && !record.needs_dock() {
            record.idle(if w.admissions.wanted(slot) {
                "Off shift"
            } else {
                "Standing by"
            });
            sleep(Duration::from_secs(30)).await;
            continue;
        }
        if w.admissions.held() {
            record.idle("Waiting for host capacity");
            sleep(Duration::from_secs(4)).await;
            continue;
        }
        let Some(seat) = w
            .admissions
            .acquire(|| {
                !w.desk.shutdown.load(Relaxed)
                    && !record.holding()
                    && (due() || record.needs_dock())
            })
            .await
        else {
            continue;
        };
        let mut online_since = None;
        let session = async {
            record.idle("Signing in");
            let mut c = timeout(
                Duration::from_secs(65),
                Client::open(&w.endpoint, &w.seed, &w.roster, slot, w.latency.clone()),
            )
            .await??;
            let (name, station_turn, queue_end) = identity::enter(
                &mut c,
                slot,
                w.settings.clustered,
                identity::signature(&w.endpoint.id),
                &w.fleet.stations,
                |elapsed| w.admissions.observe(elapsed),
            )
            .await?;
            {
                let mut row = record.row();
                row.name = name;
                row.observe(&c.session, &w.chart);
            }
            w.fleet.signed_in(slot, &c.session);
            record.event(format!(
                "Signed in at {}",
                w.chart.system_name(c.session.system)
            ));
            identity::join(&mut c).await?;
            // The server attaches station presence after the selection reply.
            drop(station_turn);
            memory.social.arrived(&c.session, slot);
            let fit = crate::inventory::Fit::inspect(&mut c, &w.chart).await?;
            record.row().ship = w.chart.name(fit.ty).to_string();
            crate::inventory::wallet(&mut c, &record).await?;
            memory.signed_in(slot, now(), fit.training, queue_end);
            memory.factory.reconnect(&w.settings, &fit);
            memory.helm.reset();
            memory.work.reconnect();
            memory.trade.reconnect();
            drop(seat);
            online_since = Some(Instant::now());
            let mut pilot = pilot::Pilot {
                w: &w,
                record: &record,
                c: &mut c,
                career,
                slot,
                memory: &mut memory,
                fit,
            };
            while !w.desk.shutdown.load(Relaxed) {
                let returning = w.admissions.returning(slot);
                let off_shift = !w.settings.always_online && !on_shift(slot, now());
                pilot.memory.end_shift = (returning || off_shift) && !record.interrupted();
                if pilot.memory.end_shift && c_docked(&pilot) {
                    pilot.observe();
                    // A recall may have arrived with the docking reply.
                    if record.interrupted() {
                        continue;
                    }
                    record.event(if returning {
                        "Docked · standing by"
                    } else {
                        "Finished shift"
                    });
                    break;
                }
                pilot.step().await?;
            }
            pilot.c.leave().await;
            Ok(())
        }
        .await;
        {
            let mut row = record.row();
            row.online = false;
            row.pvp_recheck_at = 0;
            row.checking_pvp = false;
        }
        memory.end_shift = false;
        w.fleet.signed_out(slot);
        if w.desk.shutdown.load(Relaxed) {
            break;
        }
        if let Err(e) = session as Result<()> {
            w.desk.errors.fetch_add(1, Relaxed);
            attempts = next_attempt(attempts, online_since.map(|at| at.elapsed()));
            let detail = format!("{e:#}").chars().take(180).collect::<String>();
            record.event(format!("Disconnected · {detail}"));
            record.idle(format!("Reconnect pending · {detail}"));
            if attempts <= 3 && slot <= 5 {
                eprintln!("Pilot {slot}: {detail}");
            }
            let delay = (2u64 << attempts.min(7)).min(180) + mix(slot as u64 + now()) % 4;
            sleep(Duration::from_secs(delay)).await;
        }
    }
}
fn c_docked(pilot: &pilot::Pilot<'_>) -> bool {
    pilot.c.session.station > 0
}

async fn bootstrap(config: &crucysian_tools::Config, desk: &Desk) -> Result<Endpoint> {
    let start = Instant::now();
    let mut last_error = None;
    while start.elapsed() < Duration::from_secs(240) {
        match Endpoint::local(config).await {
            Ok(ep) => return Ok(ep),
            Err(e) => {
                desk.message(format!("Starting · {e}"));
                last_error = Some(e);
                sleep(Duration::from_secs(2)).await;
            }
        }
    }
    Err(last_error.context("Server did not start")?)
        .context("Could not connect to the local universe")
}
fn enabled(s: &Installed) -> bool {
    settings::Installed::load().is_ok_and(|curr| curr.settings.enabled && curr == *s)
}
pub async fn run() -> Result<()> {
    let installed = Installed::load()?;
    if !installed.settings.enabled {
        return Ok(());
    }
    provision::approved(&installed)?;
    let _lock = settings::lock("run.lock")?;
    let config = crucysian_tools::Config::load(settings::DEFAULTS)?;
    #[cfg(feature = "day-test")]
    let _day = {
        ensure!(!installed.settings.ai, "The day test does not run external advisors");
        crucysian_domain::clock::exercise::start(
            &config.server.listen, &config.tools.listen, config.server.lan, &config.runtime.database,
        )?
    };
    ensure!(
        !config.development.dev_mode,
        "Development mode grants privileges. Player Bots cannot run."
    );
    let seed = Arc::new(settings::owner(false)?);
    let mut roster = Roster::load(&seed)?;
    let mut host = Host::now()?;
    let s = &installed.settings;
    let mut governor = Governor::new(
        &host,
        s,
        config.server.max_sessions.min(roster.accounts.len() + 1),
        &installed.program_sha256,
    );
    let desk = Arc::new(Desk::new(s));
    if s.count != 0 && s.always_online {
        desk.enable_stages(governor.target);
    }
    {
        let mut header = desk.header.lock().unwrap();
        header.target = governor.target;
        header.launch_free_mib = host.available_mib;
    }
    let pipe = ipc::Server::open(seed.clone())?;
    let _manager = tokio::spawn(pipe.serve(desk.clone()));
    let db = config.runtime.database.clone();
    let load = tokio::task::spawn_blocking(move || Catalog::load(&db));
    let endpoint = bootstrap(&config, &desk).await?;
    let chart = load.await??;
    if config.accounts.first_login_game_master {
        while !catalog::owner_claimed(&config.runtime.database)? {
            desk.message("Waiting for the owner to claim the first GM login through Play.bat");
            if !endpoint.alive() || !enabled(&installed) || desk.shutdown.load(Relaxed) {
                return Ok(());
            }
            sleep(Duration::from_secs(3)).await;
        }
    }
    let disk_limited = host.seek_penalty == Some(true);
    let concurrency = if disk_limited {
        1
    } else {
        (host.threads / 3).clamp(1, 8)
    };
    let w = Arc::new(World {
        settings: s.clone(),
        chart,
        desk: desk.clone(),
        fleet: roster.starting_fleet(),
        advisor: crate::advisor::Advisor::start(&installed, &desk),
        endpoint,
        roster,
        seed,
        admissions: Admissions::new(concurrency, disk_limited),
        latency: Arc::new(Latencies::new(host.threads)),
    });
    let mut disk =
        crate::windows::VolumeActivity::new(std::path::Path::new(&config.runtime.database));
    desk.header.lock().unwrap().disk_volume = disk.as_ref().map(|v| v.name.clone());
    let mut workers = JoinSet::new();
    let mut last_log = Instant::now();
    let mut next_sample = last_log + Duration::from_secs(5);
    let mut minute = crate::wire::Histogram::default();
    let mut waiting = crate::wire::Histogram::default();
    let mut trips = crate::wire::travel::Travel::default();
    let mut recent = crate::wire::recent::Window::default();
    let mut ticks = crate::capacity::ticks::Reader::default();
    let (mut total_errors, mut interval_errors, mut peak_cpu, mut minimum_free) =
        (0_u64, 0_u64, 0u8, u64::MAX);
    let mut misses = 0;
    let mut slot = 0;
    desk.event("Player Bots connected");
    println!(
        "Started. {} · {} prepared · {} initial · {} simultaneous logins",
        host.label(),
        w.roster.accounts.len(),
        governor.target,
        concurrency
    );
    loop {
        let now = Instant::now();
        if desk.shutdown.load(Relaxed) {
            break;
        }
        if let Some(done) = workers.try_join_next() {
            done.context("Pilot task stopped")?;
            if !desk.shutdown.load(Relaxed) {
                bail!("Pilot stopped unexpectedly")
            }
            break;
        }
        if _manager.is_finished() {
            bail!("Owner controls stopped")
        }
        if now >= next_sample {
            if !w.endpoint.alive() {
                misses += 1;
            } else {
                misses = 0;
            }
            if misses >= 2 || !enabled(&installed) {
                break;
            }
            let new = Host::now()?;
            let busy = new.busy_since(host).unwrap_or(0);
            let disk_busy = disk.as_mut().and_then(|v| v.sample());
            let resident = if misses == 0 {
                crate::windows::live_memory_mib(w.endpoint.pid)
            } else {
                None
            };
            let flight = if misses == 0 {
                ticks.poll(w.endpoint.pid).await
            } else {
                None
            };
            host = new;
            let stats = desk.report(false);
            let (calls, p99_ms) = w.latency.take(&mut minute);
            let (queued, queue_ms) = w.latency.queued(&mut waiting);
            let travel = w.latency.take_travel();
            trips.merge(travel);
            let errors = desk.errors.swap(0, Relaxed);
            total_errors += errors;
            interval_errors += errors;
            peak_cpu = peak_cpu.max(busy);
            minimum_free = minimum_free.min(host.available_mib);
            let sample = Sample {
                paused: stats.paused,
                online: stats.online,
                active: stats.active,
                systems: stats.systems,
                busy,
                available_mib: host.available_mib,
                p99_ms,
                queued,
                queue_ms,
                calls,
                errors,
                travel,
                flight,
            };
            if let Some(requested) = desk.requested()
                && requested != governor.target
            {
                governor.stage(requested);
                recent = crate::wire::recent::Window::default();
            }
            let service = recent.observe(now, governor.target, sample, &mut minute, &mut waiting);
            governor.traffic_hold = w.fleet.traffic.observe(now, sample);
            governor.update(&host, s, sample, slot, w.fleet.visited(), service.as_ref());
            w.admissions
                .population(governor.target, slot, sample.paused);
            let spare = !sample.paused
                && governor.traffic_hold.is_none()
                && sample.busy < 52
                && disk_busy.is_some_and(|d| d < 65)
                && sample.calls >= 20
                && sample.errors == 0
                && sample.travel.all().busy == 0
                && p99_ms <= 50
                && queue_ms <= 50
                && sample.flight.is_some_and(|f| f.smooth() && f.p99_ms <= 50);
            w.admissions.adjust(governor.login_gap(), spare);
            desk.pressure.store(governor.critical(), Relaxed);
            desk.slow.store(governor.slow(), Relaxed);
            #[cfg(feature = "day-test")]
            crate::wire::volume::report();
            {
                let mut f = desk.header.lock().unwrap_or_else(|e| e.into_inner());
                f.target = governor.target;
                f.capacity = Some(governor.reading.clone());
                f.recent = service;
                f.simulation = flight.and_then(|_| ticks.report());
                f.tick_history = ticks.history();
                f.disk_busy = disk_busy;
                f.resident = resident;
                f.observe_load(stats.time, sample);
                f.message = if stats.paused {
                    "Paused by owner".into()
                } else if let Some(reason) = governor.traffic_hold {
                    reason.into()
                } else if !s.always_online && slot == governor.target {
                    "Working in shifts".into()
                } else {
                    governor.reason.into()
                };
                f.cpu = busy;
                f.p99_ms = p99_ms;
                f.available_mib = host.available_mib;
                f.calls = calls;
                f.errors = total_errors;
                f.travel.merge(travel);
            }
            if last_log.elapsed() >= Duration::from_secs(60) {
                let (calls, p99_ms) = minute.percentile();
                let (queued, queue_ms) = waiting.percentile();
                let movement = trips.all();
                println!(
                    "{} online={} active={} in_space={} systems={} visited={} cpu={} free_mib={} p99_ms={} calls={} errors={} trades={} ore={} target={} earned={:.2} spent={:.2} peak_cpu={} min_free_mib={} reconnects={} clustered={} jumps={} dockings={} ship_losses={} capsules={} bounty_payments={} bounty_isk={:.2} external_buys={} open_orders={} station_requests={queued} station_wait_ms={queue_ms} trips={} travel_busy={} jump_busy={} dock_busy={} undock_busy={} travel_over_5s={} travel_max_ms={}",
                    settings::now(),
                    stats.online,
                    stats.active,
                    stats.in_space,
                    stats.systems,
                    w.fleet.visited(),
                    busy,
                    host.available_mib,
                    p99_ms,
                    calls,
                    interval_errors,
                    stats.trades,
                    stats.ore,
                    governor.target,
                    stats.earned,
                    stats.spent,
                    peak_cpu,
                    minimum_free,
                    total_errors,
                    u8::from(s.clustered),
                    stats.jumps,
                    stats.dockings,
                    stats.ship_losses,
                    stats.capsules,
                    stats.bounty_payments,
                    stats.bounty_isk,
                    stats.external_buys,
                    stats.open_orders,
                    movement.attempts,
                    movement.busy,
                    trips.jump.busy,
                    trips.dock.busy,
                    trips.undock.busy,
                    movement.over_5s,
                    movement.worst_ms,
                );
                if let Some(detail) = w.latency.take_slow() {
                    println!("{detail}");
                }
                if let Some(report) = ticks.report() {
                    let f = report.totals;
                    println!(
                        "space end_ms={} measured_ms={} gaps={} ticks={} pilot_ticks={} over_50={} slow_pilot_ticks={} over_100={} missed={} worst_ms={} peak_p99_ms={} cycles={} ore={} hits_on_npcs={} hits_by_npcs={} pvp_hits={} npc_kills={}",
                        report.latest.end_ms,
                        f.duration_ms,
                        report.lost_intervals,
                        f.ticks,
                        f.pilot_ticks,
                        f.over_50,
                        f.slow_pilot_ticks,
                        f.over_100,
                        f.missed,
                        f.worst_ms,
                        f.p99_ms,
                        f.cycles,
                        f.ore,
                        f.hits_on_npcs,
                        f.hits_by_npcs,
                        f.pvp_hits,
                        f.npc_kills
                    );
                }
                minute = crate::wire::Histogram::default();
                trips = Default::default();
                waiting = crate::wire::Histogram::default();
                interval_errors = 0;
                peak_cpu = 0;
                minimum_free = u64::MAX;
                last_log = now;
            }
            next_sample = now + Duration::from_secs(5);
        }
        let starting = slot < governor.target && !w.admissions.held();
        if starting && w.admissions.available(now) {
            let career = Career::choose(s, slot + 1);
            if let Some(record) = desk.try_add(career.label()) {
                slot += 1;
                workers.spawn(serve_slot(w.clone(), record, slot, career));
            }
        }
        sleep(if starting {
            w.admissions.poll_after(Instant::now())
        } else {
            Duration::from_millis(900)
        }).await;
    }
    desk.shutdown.store(true, Relaxed);
    desk.message("Disconnecting");
    // Give live sessions a chance to drain pending writes in parallel. A
    // sleeping reconnect or stalled call must not hold the install lock.
    let drained = timeout(Duration::from_secs(12), async {
        while workers.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        workers.shutdown().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_sustained_session_resets_the_reconnect_delay() {
        assert_eq!(next_attempt(5, None), 6);
        assert_eq!(next_attempt(5, Some(Duration::from_secs(180))), 6);
        assert_eq!(next_attempt(5, Some(Duration::from_secs(181))), 1);
    }
}

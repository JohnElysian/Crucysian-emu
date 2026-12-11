//! Timing, run by hand: many pilots logging in at the same moment.
//!
//! `cargo test --release -p crucysian-storage login_storm -- --ignored --nocapture`
//!
//! Each pilot makes the storage calls one real login made, in order, as captured
//! from the stock client on 10 Nov 2026 (NATIVE_REPORT "Login timeline capture on
//! DE0CBDE5", server.log 1309-1417): 35 trips to the one writer (22 of them
//! publication fences) and the reads around them. Pilots log in on many threads at
//! once, as sessions do, on a scratch universe that is thrown away afterwards.
//!
//! What it measures is the storage path: the one writer's queue, the reader pool
//! and the fences. It does not measure sockets, encryption, reply encoding or the
//! dogma world build, which run on other threads in the server.
//!
//! `CRUCYSIAN_LOGIN_STORM` names the storm sizes (default `100,1000,10000`) and
//! `CRUCYSIAN_LOGIN_STORM_THREADS` how many logins run at once (default 256).
use crate::{
    Result, SiteCost, Storage,
    characters::tests::{command, fixture, skill_manifest},
    contact_bookmarks::ContactBookmarksRequest,
    settings_statistics::SettingsStatistic,
    skills::SkillRequest,
};
use crucysian_domain::skills::SkillRules;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

/// The server's writer queue (`config/default.toml` queue_capacity).
const QUEUE_CAPACITY: usize = 1024;
/// A wall-clock time for the logins, as a Windows filetime.
const NOW: u64 = 134_388_000_000_000_000;
const DEFAULT_SIZES: &str = "100,1000,10000";
const DEFAULT_THREADS: usize = 256;

#[derive(Clone, Copy)]
struct Pilot {
    account: u64,
    character: u64,
    context: u64,
}
type Call = fn(&Storage, Pilot, &Arc<SkillRules>) -> Result<()>;
/// One storage call of the captured login and how many times the login made it.
struct Step {
    name: &'static str,
    times: usize,
    call: Call,
}

fn request(pilot: Pilot, context: bool) -> SkillRequest {
    SkillRequest {
        account_id: pilot.account,
        character_id: pilot.character,
        now_filetime: NOW,
        at_sim_time: 1,
        expected_context_revision: context.then_some(pilot.context),
    }
}
/// The captured login, in order. Counts are the capture's.
fn login_steps() -> Vec<Step> {
    vec![
        Step { name: "selection details", times: 1, call: |db, p, rules| {
            db.character_detail_snapshot(p.account, p.character, NOW, 1, Arc::clone(rules)).map(drop)
        } },
        Step { name: "close abandoned trades", times: 1, call: |db, p, _| {
            db.close_trades_of(Some(p.character as i64))
        } },
        Step { name: "pilot state", times: 1, call: |db, p, _| {
            db.character_state_snapshot(p.account, p.character).map(drop)
        } },
        Step { name: "tutorial state", times: 1, call: |db, p, _| {
            db.character_tutorial_state(p.account, p.character).map(drop)
        } },
        Step { name: "selection dogma snapshot", times: 1, call: |db, p, rules| {
            db.selection_dogma_snapshot(request(p, true), Arc::clone(rules), 4096).map(drop)
        } },
        Step { name: "selection fence (exclusive)", times: 1, call: |db, p, _| {
            db.reserve_character_selection_publication(p.account, p.character).map(drop)
        } },
        Step { name: "corporation session facts", times: 1, call: |db, p, _| {
            db.corporation_session_facts(p.character).map(drop)
        } },
        Step { name: "chat catalog (nothing to change)", times: 4, call: |db, p, _| {
            db.chat_snapshot_docked(p.account, p.character, p.context, Vec::new()).map(drop)
        } },
        Step { name: "chat contact cost default", times: 1, call: |db, p, _| {
            db.initialize_chat_contact_cost(p.account).map(drop)
        } },
        Step { name: "record logon", times: 1, call: |db, p, _| {
            db.record_logon(p.character, NOW)
        } },
        Step { name: "settled skills", times: 3, call: |db, p, rules| {
            db.skills_snapshot(request(p, false), Arc::clone(rules)).map(drop)
        } },
        Step { name: "reply fence + pilot state", times: 21, call: |db, p, _| {
            let (_profile, fence) = db.reserve_character_publication(p.account, p.character)?;
            db.character_state_snapshot(p.account, p.character)?;
            drop(fence);
            Ok(())
        } },
        Step { name: "account profile", times: 1, call: |db, p, _| {
            db.account_profile(p.account).map(drop)
        } },
        Step { name: "settings statistic", times: 1, call: |db, p, _| {
            db.record_settings_statistic(SettingsStatistic {
                account_id: p.account,
                character_id: p.character,
                expected_context_revision: p.context,
                dock_ships_and_items: true,
                observed_filetime: NOW,
            })
        } },
        Step { name: "tutorial state (docked)", times: 1, call: |db, p, _| {
            db.character_tutorial_state_docked(p.account, p.character, p.context).map(drop)
        } },
        Step { name: "contacts and bookmarks", times: 2, call: |db, p, _| {
            db.contact_bookmarks_snapshot(ContactBookmarksRequest {
                account_id: p.account,
                character_id: p.character,
                expected_context_revision: p.context,
            })
            .map(drop)
        } },
    ]
}
fn login(db: &Storage, pilot: Pilot, rules: &Arc<SkillRules>, steps: &[Step]) -> Result<()> {
    for step in steps {
        for _ in 0..step.times {
            (step.call)(db, pilot, rules)?;
        }
    }
    Ok(())
}

/// A scratch universe with `count` accounts, each with one pilot.
fn universe(path: &std::path::Path, count: usize) -> Result<(Storage, Vec<Pilot>)> {
    drop(fixture(path)?.shutdown());
    let db = Storage::open(path, QUEUE_CAPACITY)?;
    let started = Instant::now();
    let mut pilots = Vec::with_capacity(count);
    // Accounts 1 and 2 are the fixture's; each batch is one writer transaction.
    let first_account = 3u64;
    for batch in (0..count).collect::<Vec<_>>().chunks(500) {
        let ids: Vec<u64> = batch.iter().map(|i| first_account + *i as u64).collect();
        db.call(move |conn| {
            let tx = conn.transaction()?;
            for account in ids {
                tx.prepare_cached("INSERT INTO accounts VALUES(?1,?2,'test')")?
                    .execute(rusqlite::params![account as i64, format!("storm{account}")])?;
                crate::account_profile::initialize_new(&tx, account as i64)?;
            }
            tx.commit()?;
            Ok(())
        })?;
    }
    for index in 0..count {
        let account = first_account + index as u64;
        let mut input = command(account, &format!("Storm Pilot {index}"), 0);
        input.request_sha256[..8].copy_from_slice(&(index as u64 + 1).to_le_bytes());
        input.request_sha256[8] = 0x5a;
        input.appearance_v1 = b"CCA1owned".to_vec();
        input.portrait_v1 = b"CCP1owned".to_vec();
        input.created_filetime = 100;
        let created = db.create_character_transaction(input)?;
        let context = db
            .character_state_snapshot(account, created.character_id)?
            .context_revision;
        pilots.push(Pilot {
            account,
            character: created.character_id,
            context,
        });
        if (index + 1) % 2000 == 0 {
            println!("  created {} pilots ({:.1} s)", index + 1, started.elapsed().as_secs_f64());
        }
    }
    // What the host does once at startup for every pilot it finds.
    if let Err(error) = db.initialize_contact_bookmarks() {
        println!("contact and bookmark origins not initialized: {error}");
    }
    db.warm_statements()?;
    // A running server's WAL is checkpointed every few seconds: start from one.
    db.flush()?;
    println!("universe: {count} pilots in {:.1} s", started.elapsed().as_secs_f64());
    Ok((db, pilots))
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}
/// The `fraction` quantile of sorted times, in ms.
fn quantile(sorted: &[Duration], fraction: f64) -> f64 {
    let last = sorted.len().saturating_sub(1);
    millis(sorted[((last as f64) * fraction).round() as usize])
}
struct Totals {
    jobs: u64,
    unchanged: u64,
    run: Duration,
    waited: Duration,
}
fn totals(ledger: &[SiteCost], writer: bool) -> Totals {
    let mut sum = Totals { jobs: 0, unchanged: 0, run: Duration::ZERO, waited: Duration::ZERO };
    for cost in ledger.iter().filter(|cost| cost.writer == writer) {
        sum.jobs += cost.jobs;
        sum.unchanged += cost.unchanged;
        sum.run += cost.run;
        sum.waited += cost.waited;
    }
    sum
}

/// `pilots` log in at once on `threads` threads; prints what it cost.
fn storm(db: &Storage, pilots: &[Pilot], threads: usize, rules: &Arc<SkillRules>, steps: &[Step]) -> Result<()> {
    let next = AtomicUsize::new(0);
    let times = Mutex::new(Vec::with_capacity(pilots.len()));
    let failure = Mutex::new(None);
    db.start_ledger();
    let started = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..threads.min(pilots.len()) {
            scope.spawn(|| {
                let mut mine = Vec::new();
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(pilot) = pilots.get(index) else { break };
                    let began = Instant::now();
                    if let Err(error) = login(db, *pilot, rules, steps) {
                        *failure.lock().unwrap() = Some(error);
                        break;
                    }
                    mine.push(began.elapsed());
                }
                times.lock().unwrap().extend(mine);
            });
        }
    });
    let wall = started.elapsed();
    let ledger = db.take_ledger();
    if let Some(error) = failure.into_inner().unwrap() {
        return Err(error);
    }
    let mut times = times.into_inner().unwrap();
    times.sort_unstable();
    let count = times.len() as f64;
    let (writer, reader) = (totals(&ledger, true), totals(&ledger, false));
    println!(
        "\n=== {} pilots log in at once ({} at a time) ===",
        pilots.len(),
        threads.min(pilots.len())
    );
    println!(
        "all in after {:.2} s ({:.0} logins/s); one login took median {:.1} ms, 99th {:.1} ms, worst {:.1} ms",
        wall.as_secs_f64(),
        count / wall.as_secs_f64(),
        quantile(&times, 0.5),
        quantile(&times, 0.99),
        quantile(&times, 1.0)
    );
    println!(
        "writer, per login: {:.1} jobs ({:.1} changed nothing), {:.2} ms running, {:.1} ms queued; writer busy {:.0}% of the storm",
        writer.jobs as f64 / count,
        writer.unchanged as f64 / count,
        millis(writer.run) / count,
        millis(writer.waited) / count,
        100.0 * writer.run.as_secs_f64() / wall.as_secs_f64()
    );
    println!(
        "readers, per login: {:.1} reads, {:.2} ms running, {:.2} ms waiting for a reader",
        reader.jobs as f64 / count,
        millis(reader.run) / count,
        millis(reader.waited) / count
    );
    for cost in ledger.iter().filter(|cost| cost.writer).take(12) {
        println!(
            "  writer {:<44} {:>5.1}/login {:>6.3} ms each  unchanged {:>3.0}%",
            cost.site.rsplit(['\\', '/']).next().unwrap_or(&cost.site),
            cost.jobs as f64 / count,
            millis(cost.run) / cost.jobs as f64,
            100.0 * cost.unchanged as f64 / cost.jobs as f64
        );
    }
    // The ledger lists writer sites first, each side costliest first.
    for cost in ledger.iter().filter(|cost| !cost.writer).take(12) {
        println!(
            "  reader {:<44} {:>5.1}/login {:>6.3} ms each {:>7.1} ms per login",
            cost.site.rsplit(['\\', '/']).next().unwrap_or(&cost.site),
            cost.jobs as f64 / count,
            millis(cost.run) / cost.jobs as f64,
            millis(cost.run) / count
        );
    }
    Ok(())
}

#[test]
#[ignore = "timing; run by hand (see the module)"]
fn login_storm() -> Result<()> {
    let sizes: Vec<usize> = std::env::var("CRUCYSIAN_LOGIN_STORM")
        .unwrap_or_else(|_| DEFAULT_SIZES.into())
        .split(',')
        .filter_map(|size| size.trim().parse().ok())
        .collect();
    let threads = std::env::var("CRUCYSIAN_LOGIN_STORM_THREADS")
        .ok()
        .and_then(|threads| threads.parse().ok())
        .unwrap_or(DEFAULT_THREADS);
    let largest = sizes.iter().copied().max().unwrap_or(0);
    let dir = tempfile::tempdir()?;
    // `CRUCYSIAN_LOGIN_STORM_DB` names a file to build the universe in and leave
    // behind, for looking at afterwards; otherwise it is thrown away.
    let path = std::env::var_os("CRUCYSIAN_LOGIN_STORM_DB")
        .map_or_else(|| dir.path().join("storm.sqlite"), std::path::PathBuf::from);
    let (db, pilots) = universe(&path, largest)?;
    let rules = Arc::clone(skill_manifest().rules());
    // A step this scratch universe cannot answer is left out, and said so.
    let mut steps = login_steps();
    steps.retain(|step| match (step.call)(&db, pilots[0], &rules) {
        Ok(()) => true,
        Err(error) => {
            println!("left out (the scratch universe cannot answer it): {} x{}: {error}", step.name, step.times);
            false
        }
    });
    println!(
        "one login here: {} storage steps of the captured {}",
        steps.iter().map(|step| step.times).sum::<usize>(),
        login_steps().iter().map(|step| step.times).sum::<usize>()
    );
    // Once through unmeasured, so every thread-independent cache has seen a login.
    login(&db, pilots[0], &rules, &steps)?;
    // `CRUCYSIAN_LOGIN_STORM_PROFILE=1`: print one login's slow storage lines, with
    // their statements (set CRUCYSIAN_PROFILE_STORAGE_MICROS for the threshold).
    if std::env::var_os("CRUCYSIAN_LOGIN_STORM_PROFILE").is_some() {
        db.profile_storage_calls();
        login(&db, pilots[pilots.len() / 2], &rules, &steps)?;
        return db.shutdown();
    }
    for size in sizes {
        storm(&db, &pilots[..size.min(pilots.len())], threads, &rules, &steps)?;
    }
    db.shutdown()?;
    Ok(())
}

//! Owner-only account enrolment before Start.bat hands the universe to the server.
//! The existing Storage writer takes the exclusive authority lock. No sessions,
//! characters, inventory or roles are created here. Optional opening capital
//! is a one-time, journalled treasury payment. A running pilot
//! does not hold this writer or the server's credential keyring.
mod ownership;
use crate::{
    capacity,
    settings::{self, DEFAULTS, Installed},
    windows::Host,
    wire::link::account,
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_storage::{
    PepperKeyring, Storage, account_profile::NewAccountPolicy, accounts::PasswordLogin,
};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{path::Path, sync::Arc};
use zeroize::Zeroizing;

const ROSTER: &str = "runtime/pilots/roster.dat";
// Up to 9,999 accounts with 305 personal orders each at maximum trade
// skills. This is a read ceiling. Small populations only store actual IDs.
const MAX_ROSTER_BYTES: usize = 64 * 1024 * 1024;
const DAYS: u32 = 3650;

const MIB: u64 = 1 << 20;

// After a Windows restart the first logins can each fault in different
// account, inventory and market pages. Only warm a local seek-bound disk
// when the whole file fits comfortably in the reclaimable system cache.
fn cache_budget(seeks: Option<bool>, free_mib: u64, playing: usize) -> u64 {
    if seeks != Some(true) || free_mib < 2048 || playing < 64 {
        return 0;
    }
    (free_mib / 4).min(1024) * MIB
}

fn read_ahead(
    mut source: impl std::io::Read,
    bytes: u64,
    budget: u64,
    expired: impl Fn() -> bool,
) -> std::io::Result<u64> {
    if bytes == 0 || bytes > budget {
        return Ok(0);
    }
    let mut block = Zeroizing::new(vec![0_u8; MIB as usize]);
    let mut done = 0;
    while done < bytes && !expired() {
        let count = (bytes - done).min(MIB) as usize;
        source.read_exact(&mut block[..count])?;
        done += count as u64;
    }
    Ok(done)
}

fn warm_universe(database: &Path, host: &Host, playing: usize) {
    // Opening and closing another handle can release SQLite's process
    // locks on POSIX. This optimisation is specific to the Windows host.
    let budget = cache_budget(host.seek_penalty, host.available_mib, playing);
    if !cfg!(windows) || budget == 0 {
        return;
    }
    let started = std::time::Instant::now();
    let attempt = || -> std::io::Result<()> {
        let meta = std::fs::symlink_metadata(database)?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > budget {
            return Ok(());
        }
        // Storage already holds the installation's authority lock. Read
        // only the configured main file with normal OS caching. Never
        // interpret its pages or retain a second copy of the universe.
        let file = std::fs::File::open(database)?;
        let bytes = file.metadata()?.len();
        println!("Preparing the universe for {playing} pilots...");
        let done = read_ahead(file, bytes, budget, || {
            // Leave time for 700 MiB at 25 MiB/s on a cold mechanical
            // drive. Bound the delay when other disk traffic competes.
            started.elapsed() >= std::time::Duration::from_secs(35)
        })?;
        eprintln!(
            "Pilot startup cache: {done} of {bytes} bytes in {} ms",
            started.elapsed().as_millis()
        );
        Ok(())
    };
    // This is an optional read hint. All real lookups, transactions and
    // their errors still go through the normal storage API below.
    if let Err(error) = attempt() {
        eprintln!("Pilot startup cache unavailable: {:?}", error.kind());
    }
}

#[derive(Serialize, Deserialize)]
pub struct Roster {
    pub namespace: [u8; 32],
    pub accounts: Vec<i64>,
    owned: Vec<ownership::Owner>,
}
impl Roster {
    fn signed(key: &[u8], message: &[u8]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("any key length");
        mac.update(b"Crucysian enrolled account and order IDs v2");
        mac.update(message);
        mac
    }
    fn encode(&self, key: &[u8]) -> Result<Vec<u8>> {
        // Authenticate the whole projection and the login roster together.
        let mut bytes = serde_json::to_vec(&self)?;
        bytes.extend_from_slice(&Self::signed(key, &bytes).finalize().into_bytes());
        ensure!(bytes.len() <= MAX_ROSTER_BYTES, "Pilot roster too large");
        Ok(bytes)
    }
    pub fn load(key: &[u8]) -> Result<Self> {
        Self::decode(key, &settings::bounded(ROSTER, MAX_ROSTER_BYTES)?)
    }
    fn decode(key: &[u8], bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() > 32, "Incomplete enrolment");
        let (data, tag) = bytes.split_at(bytes.len() - 32);
        Self::signed(key, data)
            .verify_slice(tag)
            .map_err(|_| anyhow::anyhow!("Open Start.bat to refresh the roster"))?;
        let roster: Self = serde_json::from_slice(data)?;
        ensure!(
            (1..=9999).contains(&roster.accounts.len()) && roster.accounts.iter().all(|&id| id > 0),
            "Open Start.bat to prepare player accounts"
        );
        Ok(roster)
    }
}

pub fn approved(installed: &Installed) -> Result<()> {
    ensure!(installed.settings.enabled, "Player Bots are disabled");
    ensure!(
        settings::digest()? == installed.program_sha256,
        "Player Bots changed. Open Setup to approve the new version"
    );
    Ok(())
}

fn pool(manual: usize, base: usize, cap: usize) -> usize {
    // Allow the governor to learn under sustained load. Only a logged-in slot
    // gets a character. Reserve accounts are empty until actually called up.
    let n = if manual == 0 {
        base.saturating_add((base * 2).clamp(8, 256))
    } else {
        manual
    };
    n.min(capacity::roster_limit(cap))
}

fn builders(population: usize, expanded: bool) -> usize {
    if population == 0 {
        0
    } else {
        // A first hull takes about 91 game minutes. With supply runs,
        // roughly 12 completions per working yard per day and four yards
        // per component shop could supply about ten hulls per ten-pilot
        // group in a day. This budgets startup places, never output.
        let group = if expanded { 10 } else { 32 };
        ((population + group / 2) / group).max(1)
    }
}

/// Rank only the signed pool that is meant to play, never reserve
/// accounts or unrelated characters. Prefer pilots who can start a job
/// today, then apprentices, miners and haulers. Break ties stably so new
/// builders are spread across schools rather than assigned in login order.
fn capital_candidates(
    db: &rusqlite::Connection,
    accounts: &[i64],
    settings: &settings::Settings,
) -> Result<Vec<i64>> {
    use crate::pilot::Career;
    let tx = db.unchecked_transaction()?;
    let mut read = tx.prepare(
        "SELECT coalesce(max(s.sp),-1) FROM characters c
        LEFT JOIN skill_progress s ON s.character_id=c.id AND s.type_id=3380
        WHERE c.account_id=?1",
    )?;
    let mut ranked = Vec::with_capacity(accounts.len());
    for (offset, &account) in accounts.iter().enumerate() {
        let slot = offset + 1;
        // The skill ledger stores fractional SP as REAL, including exact
        // level boundaries. An untrained account has no row at all.
        let points: f64 = read.query_row([account], |r| r.get(0))?;
        let career = Career::choose(settings, slot);
        let tier = if points >= 250.0 {
            0
        } else if points >= 0.0 {
            1
        } else if matches!(career, Career::Miner | Career::Hauler) {
            2
        } else {
            3
        };
        ranked.push((tier, crate::identity::mix(slot as u64), account));
    }
    ranked.sort_unstable();
    Ok(ranked.into_iter().map(|(_, _, a)| a).collect())
}
pub fn prepare() -> Result<()> {
    let installed = Installed::load()?;
    if !installed.settings.enabled {
        return Ok(());
    }
    approved(&installed)?;
    let _lock = settings::lock("run.lock")?;
    let cfg = crucysian_tools::Config::load(DEFAULTS)?;
    ensure!(
        !cfg.development.dev_mode,
        "Use normal accounts for Player Bots"
    );
    let host = Host::now()?;
    let base = if installed.settings.count == 0 {
        capacity::recommend(&host, &installed.settings).0
    } else {
        0
    };
    let n = pool(installed.settings.count, base, cfg.server.max_sessions);
    ensure!(
        n > 0,
        "Reserve at least two connections in the server settings"
    );
    let seed = Arc::new(settings::owner(false)?);
    // This installation's random, owner-protected master is stable across
    // certificate renewals and across effective changes to the pilot count.
    let namespace: [u8; 32] = Sha256::new()
        .chain_update(b"Crucysian account pool v1")
        .chain_update(&**seed)
        .finalize()
        .into();
    let database = Path::new(&cfg.runtime.database);
    ensure!(
        database.is_file(),
        "Finish Setup before preparing any pilot accounts"
    );
    let db = Storage::open(database, 16).context("Close the server before preparing pilots")?;
    let s = &installed.settings;
    let playing = if s.count == 0 { base.min(n) } else { n };
    warm_universe(database, &host, playing);
    // The first enrolment of a large population can take several minutes.
    // Report genuine progress over the existing owner channel without writing
    // status files or opening another database. Its lifetime ends with prepare.
    let desk = Arc::new(crate::overview::Desk::new(&installed.settings));
    desk.preparing(0, n);
    let monitor = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let pipe = {
        let _entered = monitor.enter();
        crate::ipc::Server::open(seed.clone())?
    };
    let _progress = monitor.spawn(pipe.serve(desk.clone()));
    let mut keyring = None;
    let mut accounts = Vec::with_capacity(n);
    let mut added = 0;
    for slot in 1..=n {
        let (username, password) = account(&seed, &namespace, slot);
        let record = if let Some(a) = db.lookup_account(username.clone())? {
            ensure!(
                a.username == username,
                "Unexpected account name conflict. Slot held"
            );
            a
        } else {
            if keyring.is_none() {
                // Only the existing account creation API uses this key. Never
                // initialise, replace, print or pass the file on to the clients.
                let bytes = Zeroizing::new(
                    settings::bounded(database.with_file_name("auth-peppers.json"), 64 * 1024)
                        .context(
                            "Complete normal Setup first. Server account keys are unavailable",
                        )?,
                );
                keyring = Some(PepperKeyring::from_json(std::str::from_utf8(&bytes)?)?);
                println!("Preparing new player accounts for up to {n} pilots. This happens once.");
            }
            let PasswordLogin::Registered(a) = db.password_login(
                username,
                &password,
                keyring.as_ref().unwrap(),
                NewAccountPolicy::PaidDays(DAYS),
            )?
            else {
                bail!("Account registration conflicted. Slot held")
            };
            added += 1;
            if added % 25 == 0 {
                println!("Prepared {slot} of {n} accounts.");
            }
            a
        };
        accounts.push(i64::try_from(record.id)?);
        if slot * 100 / n != (slot - 1) * 100 / n {
            desk.preparing(slot, n);
        }
    }
    if added > 0 {
        println!("Created {added} regular accounts with {DAYS} days of game time each.");
    }
    // The authority lock still excludes all sessions. A market order can
    // outlive its owner's shift or a reduction in the selected population.
    let owned = ownership::snapshot(
        &crate::catalog::reader(&cfg.runtime.database)?,
        &accounts,
        &seed,
        &namespace,
    )?;
    let roster = Roster {
        namespace,
        accounts,
        owned,
    };
    settings::atomic(ROSTER, &roster.encode(&seed)?)?;
    let limit = if s.fund_builders && s.manufacturing && s.buys() && s.sells() {
        builders(playing, s.expand_industry)
    } else {
        0
    };
    let candidates = if limit > 0 {
        capital_candidates(
            &crate::catalog::reader(&cfg.runtime.database)?,
            &roster.accounts[..playing],
            s,
        )?
    } else {
        Vec::new()
    };
    let assigned = db.allocate_opening_capital(
        candidates,
        limit,
        50_000_000,
        i64::try_from(crucysian_domain::clock::filetime_now()?)?,
    )?;
    if limit > 0 {
        println!(
            "Industry capital for up to {limit} of {playing} pilots. {assigned} allocations prepared."
        );
    }
    db.shutdown()?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_large_rosters_on_spinning_disks_can_warm_a_bounded_file() {
        for seek in [None, Some(false)] {
            assert_eq!(cache_budget(seek, 6500, 1628), 0);
        }
        assert_eq!(cache_budget(Some(true), 2047, 1628), 0);
        assert_eq!(cache_budget(Some(true), 6500, 63), 0);
        assert_eq!(cache_budget(Some(true), 2048, 64), 512 * MIB);
        assert_eq!(cache_budget(Some(true), 3200, 1628), 800 * MIB);
        assert_eq!(cache_budget(Some(true), u64::MAX, 9999), 1024 * MIB);
    }

    #[test]
    fn cache_read_checks_its_bound_and_deadline_and_handles_a_short_file() -> Result<()> {
        use std::io::{Cursor, ErrorKind};
        let bytes = MIB + 37;
        let mut input = Cursor::new(vec![1u8; bytes as usize]);
        assert_eq!(read_ahead(&mut input, bytes, bytes - 1, || false)?, 0);
        assert_eq!(input.position(), 0);
        let checks = std::cell::Cell::new(0);
        let done = read_ahead(&mut input, bytes, bytes, || {
            checks.set(checks.get() + 1);
            checks.get() > 1
        })?;
        assert_eq!(done, MIB);
        assert_eq!(input.position(), MIB);
        input.set_position(0);
        assert_eq!(read_ahead(&mut input, bytes, bytes, || false)?, bytes);
        assert_eq!(input.position(), bytes);
        assert_eq!(
            read_ahead(&mut input, 1, bytes, || false)
                .unwrap_err()
                .kind(),
            ErrorKind::UnexpectedEof
        );
        Ok(())
    }

    #[test]
    fn ready_builders_then_apprentices_then_new_funding_never_uses_the_reserve_pool() -> Result<()>
    {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE characters(account_id INTEGER,id INTEGER);
            CREATE TABLE skill_progress(character_id INTEGER,type_id INTEGER,sp REAL NOT NULL CHECK(typeof(sp)='real'));
            INSERT INTO characters VALUES(30,3),(10,1),(40,4),(20,2);
            INSERT INTO skill_progress VALUES(2,3380,249.75),(3,3380,250.0),(4,3380,50000.5),(1,3328,5000);")?;
        let s = settings::Settings::default();
        assert_eq!(capital_candidates(&db, &[10, 20, 30], &s)?, [30, 20, 10]);
        assert_eq!(capital_candidates(&db, &[50], &s)?, [50]);
        Ok(())
    }
    #[test]
    fn no_invisible_manual_surplus_or_owner_lockout() {
        assert_eq!(
            [0, 1, 16, 32, 47, 48, 100, 512, 1000, 1600, 1628, 9999].map(|n| builders(n, false)),
            [0, 1, 1, 1, 1, 2, 3, 16, 31, 50, 51, 312]
        );
        assert_eq!(
            [0, 1, 14, 15, 100, 512, 1000, 1600, 1628, 2000, 9999].map(|n| builders(n, true)),
            [0, 1, 1, 2, 10, 51, 100, 160, 163, 200, 1000]
        );
        assert_eq!(pool(3, 12, 10000), 3);
        assert_eq!(pool(0, 12, 10000), 36);
        assert_eq!(pool(0, 9999, 10000), 9999);
        assert_eq!(pool(0, 9, 8), 7);
    }
}

//! The login rush benchmark's pilots: `crucysian-server --seed-rush <count>
//! --seed-template <character ID>` creates them in the universe, once, and exits.
//!
//! Each is a real account (registered by the same function a first login uses, so
//! its password is a peppered Argon2id hash like any player's) with one real pilot
//! (the same creation transaction the character creator uses), docked at Jita IV -
//! Moon 4 - Caldari Navy Assembly Plant in an Avatar, every skill at V, wearing the
//! template pilot's appearance. Seeding again creates only what is missing.
//! `login_rush` (src/bin) logs them in.
use crate::character_creation::CharacterCreationService;
use anyhow::{Context, Result, bail};
use crucysian_storage::{Storage, accounts::PasswordLogin, passwords::PepperKeyring};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Jita IV - Moon 4 - Caldari Navy Assembly Plant.
pub const JITA_4_4: u64 = 60_003_760;
/// The Avatar, an Amarr titan.
pub const AVATAR: u64 = 11_567;

/// What `--seed-rush` asked for.
#[derive(Clone, Debug)]
pub struct RushSeed {
    pub pilots: usize,
    /// A created pilot whose choices and appearance every seeded pilot copies.
    pub template: u64,
    /// The first pilot's number (rushNNNNN); later ones follow it.
    pub first: usize,
    /// Stations the pilots are docked in, taken in turn (Jita IV-4 if none).
    pub stations: Vec<u64>,
}
/// Seeded pilot `index` (from 1): its username, password and character name. The
/// benchmark's bots log in with the same three.
pub fn username(index: usize) -> String {
    format!("rush{index:05}")
}
pub fn password(index: usize) -> String {
    format!("rush{index:05}-call-to-arms")
}
pub fn character_name(index: usize) -> String {
    format!("Rush Pilot {index:05}")
}

/// Seed `seed.pilots` pilots on every core; prints progress. Returns how many pilots
/// it created (the rest existed).
pub fn run(
    storage: &Storage,
    creation: &CharacterCreationService,
    keyring: Option<&PepperKeyring>,
    trial_days: u32,
    seed: RushSeed,
) -> Result<usize> {
    let keyring = keyring.context("seeding needs the password peppers (normal mode)")?;
    let template = storage
        .creation_template(seed.template)
        .context("seed template pilot not found")?;
    let stations = if seed.stations.is_empty() { vec![JITA_4_4] } else { seed.stations.clone() };
    let places = stations
        .iter()
        .map(|&station| {
            let (system, constellation, region) = storage.npc_station_place(station)?;
            Ok((station, system, constellation, region))
        })
        .collect::<Result<Vec<_>>>()?;
    let skills = creation.all_skills_manifest()?;
    let started = std::time::Instant::now();
    let next = AtomicUsize::new(seed.first.max(1));
    let last = seed.first.max(1) + seed.pilots - 1;
    let created = AtomicUsize::new(0);
    let failure = std::sync::Mutex::new(None);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index > last {
                        break;
                    }
                    let place = places[(index - seed.first.max(1)) % places.len()];
                    let one = || -> Result<bool> {
                        let account = match storage.password_login(
                            username(index),
                            &password(index),
                            keyring,
                            crucysian_storage::account_profile::NewAccountPolicy::TrialDays(trial_days),
                        )? {
                            PasswordLogin::Valid(account)
                            | PasswordLogin::Registered(account)
                            | PasswordLogin::Enrolled(account) => account,
                            PasswordLogin::Refused => bail!("{} exists with another password", username(index)),
                        };
                        match creation.seed_pilot(
                            account.id,
                            &character_name(index),
                            &template,
                            place,
                            AVATAR,
                            &skills,
                        ) {
                            Ok(_) => Ok(true),
                            // Seeded before: the name is taken.
                            Err(error)
                                if matches!(
                                    error.downcast_ref::<crucysian_storage::Error>(),
                                    Some(crucysian_storage::Error::Conflict(_))
                                ) =>
                            {
                                Ok(false)
                            }
                            Err(error) => Err(error),
                        }
                    };
                    match one() {
                        Ok(made) => {
                            if made {
                                created.fetch_add(1, Ordering::Relaxed);
                            }
                            let done = index + 1 - seed.first.max(1);
                            if done % 500 == 0 {
                                eprintln!(
                                    "rush seed: {done} of {} pilots ({:.1} s)",
                                    seed.pilots,
                                    started.elapsed().as_secs_f64()
                                );
                            }
                        }
                        Err(error) => {
                            *failure.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                                Some(error.context(format!("seeding pilot {index}")));
                            break;
                        }
                    }
                }
            });
        }
    });
    if let Some(error) = failure.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner) {
        return Err(error);
    }
    let created = created.into_inner();
    eprintln!(
        "rush seed: {} pilots ready ({created} created) in {:.1} s",
        seed.pilots,
        started.elapsed().as_secs_f64()
    );
    Ok(created)
}

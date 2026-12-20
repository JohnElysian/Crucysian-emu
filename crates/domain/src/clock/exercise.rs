//! Accelerated integration runs only. A shared calendar published by the
//! test driver maps monotonic instants to game time. A change always starts
//! in the future. It can change the slope, never an existing timestamp.
use std::{
    fs, io,
    path::Path,
    sync::{OnceLock, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const PLAN: &str = "runtime/day-rates.txt";
const SECOND: Duration = Duration::from_secs(1);
static RUN: OnceLock<Run> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Segment {
    wall: Duration,
    game: Duration,
    rate: u32,
}
struct Run {
    epoch: Duration,
    began: Instant,
    segments: RwLock<Vec<Segment>>,
}

fn invalid() -> io::Error {
    io::Error::other("Invalid day test schedule or installation")
}

fn parse(text: &str) -> Option<Vec<Segment>> {
    let mut list: Vec<Segment> = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let mut fields = line.split_ascii_whitespace();
        let wall = Duration::from_millis(fields.next()?.parse().ok()?);
        let rate: u32 = fields.next()?.parse().ok()?;
        if list.len() >= 256 || !(1..=256).contains(&rate) || wall.as_secs() > 4_000_000_000 {
            return None;
        }
        let game = if let Some(last) = list.last() {
            let span = wall.checked_sub(last.wall)?;
            if span < SECOND {
                return None;
            }
            last.game.checked_add(span.checked_mul(last.rate)?)?
        } else {
            Duration::from_millis(fields.next()?.parse().ok()?)
        };
        if game.as_secs() > 4_000_000_000 || game < wall || fields.next().is_some() {
            return None;
        }
        list.push(Segment { wall, game, rate });
    }
    (!list.is_empty()).then_some(list)
}

fn game_at(plan: &[Segment], wall: Duration) -> Duration {
    let i = plan.partition_point(|s| s.wall <= wall);
    if i == 0 {
        return wall + (plan[0].game - plan[0].wall);
    }
    let s = plan[i - 1];
    s.game + (wall - s.wall) * s.rate
}

fn wall_at(plan: &[Segment], game: Duration) -> Duration {
    let i = plan.partition_point(|s| s.game <= game);
    if i == 0 {
        return game.saturating_sub(plan[0].game - plan[0].wall);
    }
    let s = plan[i - 1];
    let span = game - s.game;
    let part = span / s.rate;
    // Waking one nanosecond early can re-arm a cycle without advancing it.
    s.wall + part + Duration::from_nanos(u64::from(part * s.rate < span))
}

impl Run {
    fn wall(&self, at: Instant) -> Duration {
        if at >= self.began {
            self.epoch + (at - self.began)
        } else {
            self.epoch.saturating_sub(self.began - at)
        }
    }

    fn update(&self, extra: &str) -> io::Result<()> {
        let next = parse(extra).ok_or_else(invalid)?;
        let mut list = self.segments.write().unwrap();
        if !next.starts_with(&list)
            || next[list.len()..]
                .first()
                .is_some_and(|s| s.wall <= self.wall(Instant::now()))
        {
            return Err(invalid());
        }
        *list = next;
        Ok(())
    }
}

/// Both test binaries check their *own* installation before opening a game
/// session. No ordinary install, LAN listener, or alternate database path.
pub fn start(game: &str, web: &str, lan: bool, database: &str) -> io::Result<RunGuard> {
    let root = std::env::current_dir()?.canonicalize()?;
    let bin = std::env::current_exe()?.canonicalize()?;
    let db = Path::new(database);
    if !root.ends_with("_local/pilots/daylab")
        || bin.parent() != Some(root.join("bin").as_path())
        || !root.join("../../../crates/builder/Cargo.toml").is_file()
        || db != Path::new("runtime/crucysian.sqlite")
        || db.canonicalize()? != root.join(db)
        || game != "127.0.0.1:26770"
        || web != "127.0.0.1:26771"
        || lan
        || !root.join("runtime/disposable.day-test").is_file()
    {
        return Err(invalid());
    }
    let mut text = fs::read_to_string(PLAN)?;
    let plan = parse(&text).ok_or_else(invalid)?;
    let began = Instant::now();
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid())?;
    if plan[0].wall > epoch {
        return Err(invalid());
    }
    let guard = RunGuard::begin()?;
    RUN.set(Run {
        began,
        epoch,
        segments: RwLock::new(plan),
    })
    .map_err(|_| invalid())?;
    std::thread::Builder::new()
        .name("day-test".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(400));
                let Ok(new) = fs::read_to_string(PLAN) else {
                    continue;
                };
                if new != text {
                    if RUN.get().unwrap().update(&new).is_err() {
                        eprintln!("Day test stopped due to a late or inconsistent schedule");
                        std::process::exit(74);
                    }
                    text = new;
                }
            }
        })?;
    Ok(guard)
}

/// Restore this process's timer request when its simulation exits. A
/// 15.6 ms scheduler quantum would consume 156 ms at tenfold speed.
#[must_use]
pub struct RunGuard(());

#[cfg(windows)]
#[allow(unsafe_code)]
mod precision {
    use super::{RunGuard, io};
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(period: u32) -> u32;
        fn timeEndPeriod(period: u32) -> u32;
    }
    impl RunGuard {
        pub(super) fn begin() -> io::Result<Self> {
            // SAFETY: both functions take an integer period, own no pointers,
            // and use the same value once per successful guard.
            if unsafe { timeBeginPeriod(1) } != 0 {
                return Err(io::Error::other("Day test requires a 1 ms timer"));
            }
            Ok(Self(()))
        }
    }
    impl Drop for RunGuard {
        fn drop(&mut self) {
            // SAFETY: construction required a successful matching request.
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}
#[cfg(not(windows))]
impl RunGuard {
    fn begin() -> io::Result<Self> {
        Ok(Self(()))
    }
}

pub(super) fn calendar() -> Option<SystemTime> {
    let run = RUN.get()?;
    let plan = run.segments.read().unwrap();
    Some(UNIX_EPOCH + game_at(&plan, run.wall(Instant::now())))
}

pub fn after(start: Instant, span: Duration) -> Option<Instant> {
    let run = RUN.get()?;
    let plan = run.segments.read().unwrap();
    let from = run.wall(start);
    let due = game_at(&plan, from).checked_add(span)?;
    start.checked_add(wall_at(&plan, due).checked_sub(from)?)
}

pub(super) fn elapsed(start: Instant, end: Instant) -> Option<Duration> {
    let run = RUN.get()?;
    let plan = run.segments.read().unwrap();
    game_at(&plan, run.wall(end)).checked_sub(game_at(&plan, run.wall(start)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_changes_preserve_time_and_one_second_physics() {
        let p = parse("1000 1 1000\n3000 10\n5000 80\n7000 1").unwrap();
        for (wall, game) in [(1, 1), (3, 3), (5, 23), (7, 183), (8, 184)] {
            assert_eq!(game_at(&p, SECOND * wall), SECOND * game);
            assert_eq!(wall_at(&p, SECOND * game), SECOND * wall);
        }
        for frame in 0..=86_400 {
            let target = SECOND * frame + Duration::from_nanos(100);
            let wake = wall_at(&p, target);
            assert!(game_at(&p, wake) >= target);
            assert!(game_at(&p, wake - Duration::from_nanos(1)) < target);
        }
    }
    #[test]
    fn no_freezes_jumps_or_rewritten_history() {
        for plan in [
            "",
            "1000 0 1000",
            "1000 2 1000\n1000 1",
            "1000 1 2000\n2000 8 9999",
            "1000 257 1000",
        ] {
            assert!(parse(plan).is_none());
        }
        let run = Run {
            epoch: SECOND * 4,
            began: Instant::now(),
            segments: RwLock::new(parse("1000 1 1000").unwrap()),
        };
        assert!(run.update("1000 1 1000\n3000 4").is_err());
        assert!(run.update("1000 2 1000").is_err());
        run.update("1000 1 1000\n9000 4").unwrap();
    }
}

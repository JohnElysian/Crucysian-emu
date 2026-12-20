//! Optional attribution of WAL traffic. A frame contains one page image,
//! and the same page can appear many times before checkpointing. File size
//! and the number of rows affected are both poor proxies for this work.
use std::{
    cell::Cell,
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};

type Site = (&'static str, u32);
const OUTSIDE: Site = ("between-jobs", 0);
thread_local! {
    static CALLER: Cell<Site> = const { Cell::new(OUTSIDE) };
}

#[derive(Default)]
struct Activity {
    commits: u64,
    frames: u64,
}
#[derive(Default)]
struct Batch {
    started: Option<Instant>,
    // Keys come exclusively from static Rust call sites.
    sites: BTreeMap<Site, Activity>,
}
impl Batch {
    fn note(&mut self, site: Site, previous: u64, current: u64) {
        // The first observation can include schema setup. Omit it. A smaller
        // or equal high-water mark means SQLite reused the file. If a reset
        // and a larger commit coincide, the delta is only a lower bound.
        if previous == 0 || current == 0 {
            return;
        }
        self.started.get_or_insert_with(Instant::now);
        let site = self.sites.entry(site).or_default();
        site.commits += 1;
        site.frames += if current > previous {
            current - previous
        } else {
            current
        };
    }
    fn describe(self) -> String {
        let mut rows: Vec<_> = self.sites.into_iter().collect();
        rows.sort_by_key(|(_, site)| std::cmp::Reverse(site.frames));
        let frames: u64 = rows.iter().map(|(_, value)| value.frames).sum();
        let commits: u64 = rows.iter().map(|(_, value)| value.commits).sum();
        let mut line = format!("wal activity: commits {commits} estimated frames {frames}");
        for ((path, number), cost) in rows.into_iter().take(12) {
            use std::fmt::Write;
            let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
            let _ = write!(line, "; {file}:{number} {}/{}", cost.commits, cost.frames);
        }
        line
    }
}

#[derive(Default)]
pub(crate) struct Traffic(Mutex<Batch>);

impl Traffic {
    pub(crate) fn site(file: &'static str, line: u32) {
        CALLER.set((file, line));
    }
    pub(crate) fn between_jobs() {
        CALLER.set(OUTSIDE);
    }
    pub(crate) fn commit(&self, previous: u64, current: u64) {
        if let Ok(mut batch) = self.0.lock() {
            batch.note(CALLER.get(), previous, current);
        }
    }
    /// The durability worker takes the counters in constant time. Sorting
    /// and even a stalled log output can never hold this lock on the writer.
    pub(crate) fn report_if_due(&self) {
        let batch = {
            let Ok(mut counters) = self.0.lock() else {
                return;
            };
            if !counters
                .started
                .is_some_and(|at| at.elapsed() >= Duration::from_secs(60))
            {
                return;
            }
            std::mem::take(&mut *counters)
        };
        eprintln!("{}", batch.describe());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_jobs_and_resets_without_counting_preexisting_pages() {
        let traffic = Traffic::default();
        traffic.commit(0, 40_000);
        Traffic::site(r"private\path\ship.rs", 42);
        traffic.commit(40_000, 40_030);
        traffic.commit(40_030, 12);
        Traffic::between_jobs();
        traffic.commit(12, 12);
        Traffic::site("/path/wallet.rs", 1);
        traffic.commit(12, 14);
        Traffic::between_jobs();
        assert_eq!(
            traffic.0.into_inner().unwrap().describe(),
            "wal activity: commits 4 estimated frames 56; ship.rs:42 2/42; between-jobs:0 1/12; wallet.rs:1 1/2"
        );
    }
}

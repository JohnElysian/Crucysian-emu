//! Consume each interval from the paired local game process once, including
//! any intervals between two polls. Missing data never counts as healthy play.
use crucysian_server::space::performance::{self, Frame};
use serde::Serialize;
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Default, Serialize, serde::Deserialize)]
pub(crate) struct Flight {
    pub duration_ms: u64,
    pub ticks: u64,
    pub pilot_ticks: u64,
    pub over_50: u64,
    pub over_100: u64,
    pub slow_pilot_ticks: u64,
    pub missed: u64,
    pub p99_ms: u64,
    pub worst_ms: u64,
    pub work_p99_ms: u64,
    pub cycles: u64,
    pub ore: u64,
    pub hits_on_npcs: u64,
    pub hits_by_npcs: u64,
    pub pvp_hits: u64,
    pub npc_kills: u64,
}
impl Flight {
    fn from_frame(f: &Frame) -> Self {
        Self {
            duration_ms: f.duration_ms,
            ticks: f.ticks,
            pilot_ticks: f.pilot_ticks,
            over_50: f.over_50,
            over_100: f.over_100,
            slow_pilot_ticks: f.slow_pilot_ticks,
            missed: f.missed,
            p99_ms: f.p99_ms,
            worst_ms: f.worst_ms,
            work_p99_ms: f.work_p99_ms,
            cycles: f.cycles,
            ore: f.ore,
            hits_on_npcs: f.hits_on_npcs,
            hits_by_npcs: f.hits_by_npcs,
            pvp_hits: f.pvp_hits,
            npc_kills: f.npc_kills,
        }
    }
    pub(super) fn add(&mut self, other: Self) {
        macro_rules! sum {
            ($($field:ident),+) => { $(self.$field = self.$field.saturating_add(other.$field);)+ };
        }
        sum!(
            duration_ms,
            ticks,
            pilot_ticks,
            over_50,
            over_100,
            slow_pilot_ticks,
            missed,
            cycles,
            ore,
            hits_on_npcs,
            hits_by_npcs,
            pvp_hits,
            npc_kills
        );
        self.p99_ms = self.p99_ms.max(other.p99_ms);
        self.worst_ms = self.worst_ms.max(other.worst_ms);
        self.work_p99_ms = self.work_p99_ms.max(other.work_p99_ms);
    }
    // The busiest systems matter. A small number of delayed evolutions in
    // one crowded system can affect most players on an otherwise quiet host.
    pub(crate) fn smooth(self) -> bool {
        self.ticks > 0
            && self.pilot_ticks > 0
            && self.missed == 0
            && self.over_50.saturating_mul(100) <= self.ticks
            && self.slow_pilot_ticks.saturating_mul(100) <= self.pilot_ticks
            && self.p99_ms <= 100
            && self.worst_ms <= 250
    }
}

#[derive(Default)]
pub(crate) struct Reader {
    sequence: Option<u64>,
    history: VecDeque<Frame>,
    totals: Flight,
    lost: u64,
}

#[derive(Serialize, Clone)]
pub(crate) struct Report {
    pub latest: Frame,
    pub totals: Flight,
    pub lost_intervals: u64,
}

impl Reader {
    pub async fn poll(&mut self, pid: u32) -> Option<Flight> {
        let records = tokio::task::spawn_blocking(move || performance::recent(pid))
            .await
            .ok()??;
        self.accept(records)
    }
    fn accept(&mut self, records: VecDeque<Frame>) -> Option<Flight> {
        let last = records.back()?.sequence;
        let previous = self.sequence.unwrap_or(0);
        if last < previous {
            return None;
        }
        let gap = records
            .front()?
            .sequence
            .saturating_sub(previous.saturating_add(1));
        if gap > 0 {
            self.history.clear();
            self.lost = self.lost.saturating_add(gap);
        }
        let mut sample = Flight::default();
        let mut valid = gap == 0;
        for f in records.into_iter().filter(|r| r.sequence > previous) {
            let interval = Flight::from_frame(&f);
            self.totals.add(interval);
            sample.add(interval);
            if !(4000..=7500).contains(&f.duration_ms) {
                valid = false;
            }
            self.history.push_back(f);
            if self.history.len() > 60 {
                self.history.pop_front();
            }
        }
        self.sequence = Some(last);
        // Adjacent polls can straddle the publication edge. A duplicate
        // contributes zero time and work, never a second vote for capacity.
        valid.then_some(sample)
    }
    pub fn history(&self) -> Option<VecDeque<Frame>> {
        (!self.history.is_empty()).then(|| self.history.clone())
    }
    pub fn report(&self) -> Option<Report> {
        Some(Report {
            latest: *self.history.back()?,
            totals: self.totals,
            lost_intervals: self.lost,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frames(first: u64, last: u64) -> VecDeque<Frame> {
        (first..=last)
            .map(|sequence| Frame {
                sequence,
                duration_ms: 5000,
                ticks: 500,
                pilot_ticks: 7500,
                ore: 2,
                hits_on_npcs: 1,
                ..Frame::default()
            })
            .collect()
    }
    #[test]
    fn duplicates_gaps_and_multiple_periods_never_double_count() {
        let mut records = Reader::default();
        assert_eq!(records.accept(frames(1, 1)).unwrap().duration_ms, 5000);
        assert_eq!(records.accept(frames(1, 1)).unwrap().duration_ms, 0);
        assert_eq!(records.accept(frames(1, 3)).unwrap().ticks, 1000);
        assert_eq!(records.report().unwrap().totals.ore, 6);
        assert!(records.accept(frames(5, 6)).is_none());
        assert_eq!(records.report().unwrap().lost_intervals, 1);
        assert_eq!(records.history().unwrap().len(), 2);
        assert_eq!(records.accept(frames(6, 7)).unwrap().hits_on_npcs, 1);
        let mut delayed = frames(7, 8);
        delayed.back_mut().unwrap().duration_ms = 9000;
        assert!(records.accept(delayed).is_none());
        assert_eq!(records.report().unwrap().totals.hits_on_npcs, 7);
    }
    #[test]
    fn crowded_systems_cannot_hide_in_a_good_global_percentile() {
        let good = Flight {
            ticks: 10_000,
            pilot_ticks: 100_000,
            over_50: 100,
            slow_pilot_ticks: 1000,
            p99_ms: 50,
            worst_ms: 227,
            ..Default::default()
        };
        assert!(good.smooth());
        assert!(
            !Flight {
                slow_pilot_ticks: 1001,
                ..good
            }
            .smooth()
        );
        assert!(
            !Flight {
                over_50: 101,
                ..good
            }
            .smooth()
        );
        assert!(!Flight { missed: 1, ..good }.smooth());
        assert!(
            !Flight {
                worst_ms: 251,
                ..good
            }
            .smooth()
        );
        assert!(
            !Flight {
                p99_ms: 101,
                ..good
            }
            .smooth()
        );
        assert!(!Flight::default().smooth());
    }
}

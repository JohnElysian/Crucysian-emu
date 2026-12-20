//! Long views are computed from existing governor readings, even when no
//! dashboard is connected. The two series together cost at most 120 points.
use serde::Serialize;
use std::collections::VecDeque;

#[derive(Default, Clone, Serialize)]
pub(super) struct History {
    hour: Series,
    night: Series,
}

impl History {
    pub(super) fn observe(&mut self, sample: [u64; 11], ram: Option<[u64; 2]>) {
        let mut row = [0; 15];
        row[..11].copy_from_slice(&sample);
        if let Some(pair) = ram {
            row[11..13].copy_from_slice(&pair);
        }
        // The final two columns record the start and actual sample count.
        row[13] = row[0];
        row[14] = 1;
        self.hour.observe(row, 60);
        self.night.observe(row, 720);
    }
}

type Point = [u64; 15];

#[derive(Default, Clone, Serialize)]
#[serde(transparent)]
struct Series {
    points: VecDeque<Point>,
    // Restore this partial interval on a replacement at the same timestamp.
    #[serde(skip)]
    previous: Option<Point>,
}

impl Series {
    fn observe(&mut self, mut row: Point, seconds: u64) {
        let at = row[0];
        if let Some(last) = self.points.back() {
            if at < last[0] {
                self.points.clear();
            } else if at == last[0] {
                self.points.pop_back();
                if let Some(before) = self.previous.take() {
                    self.points.push_back(before);
                }
            }
        }
        self.previous = None;
        if let Some(last) = self.points.back()
            && at - last[0] <= 10
            && at - last[13] < seconds
        {
            // Keep end-of-period population and memory. Use the highest
            // measured CPU, disk and short-interval p99 values, never a
            // percentile of percentiles. Do not hide a pause in a bucket.
            for i in [4, 5, 6, 9] {
                row[i] = row[i].max(last[i]);
            }
            row[8] = row[8].saturating_add(last[8]);
            if last[10] <= 100 && (row[10] > 100 || row[10] < last[10]) {
                row[10] = last[10];
            }
            row[13] = last[13];
            row[14] += last[14];
            self.previous = self.points.pop_back();
        }
        while self.points.len() >= 60
            || self
                .points
                .front()
                .is_some_and(|r| at - r[0] >= seconds * 60)
        {
            self.points.pop_front();
        }
        self.points.push_back(row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(at: u64) -> [u64; 11] {
        [at, 1234, 1111, 101, 15, 16, 1, 4213, 175, 0, 101]
    }

    #[test]
    fn overnight_keeps_peaks_and_last_population_without_inventing_missing_counters() {
        let mut h = History::default();
        h.observe(
            [100, 12, 11, 8, 91, 1851, 49, 3512, 300, 1, 77],
            Some([53, 652]),
        );
        h.observe(sample(105), None);
        assert_eq!(
            h.hour.points[0],
            [
                105, 1234, 1111, 101, 91, 1851, 49, 4213, 475, 1, 77, 0, 0, 100, 2
            ]
        );
        h.observe(sample(110), Some([132, 900]));
        let v = serde_json::to_value(&h).unwrap();
        assert_eq!(v["night"][0][11], 132);
        assert_eq!(v["night"][0][12], 900);
        assert_eq!(v["hour"], v["night"]);
        assert_eq!(v["night"][0][14], 3);
    }

    #[test]
    fn replacements_and_gaps_do_not_fabricate_peaks_traffic_or_continuity() {
        let mut h = History::default();
        h.observe(sample(100), None);
        h.observe([105, 0, 0, 0, 99, 951, 951, 0, 500, 1, 88], None);
        h.observe(sample(105), None);
        h.observe(sample(105), None);
        assert_eq!(
            h.hour.points[0],
            [
                105, 1234, 1111, 101, 15, 16, 1, 4213, 350, 0, 101, 0, 0, 100, 2
            ]
        );
        h.observe(sample(124), None);
        h.observe(sample(124), None);
        assert_eq!(h.night.points.len(), 2);
        assert_eq!(h.night.points[1][14], 1);
        h.observe(sample(51), None);
        assert_eq!(h.hour.points.len(), 1);
        assert_eq!(h.night.points[0][13], 51);
        h.observe(sample(3700), None);
        assert_eq!(h.hour.points.len(), 1);
        assert_eq!(h.night.points.len(), 2);
        h.observe(sample(50000), None);
        assert_eq!(h.night.points.len(), 1);
    }

    #[test]
    fn twenty_four_hours_are_bounded_with_an_in_progress_last_interval() {
        let mut h = History::default();
        for at in (1..86401).step_by(5) {
            h.observe(sample(at), None);
        }
        assert_eq!(h.hour.points.len(), 60);
        assert_eq!(h.night.points.len(), 60);
        assert_eq!(h.hour.points[0][13], 82801);
        assert_eq!(h.night.points[0][13], 43201);
        assert_eq!(h.hour.points[59][14], 12);
        assert_eq!(h.night.points[59][14], 144);
        h.observe(sample(86401), None);
        assert_eq!(h.night.points[59][14], 1);
        assert_eq!(h.night.points[59][13], 86401);
        assert_eq!(h.hour.points[59][8], 175);
    }
}

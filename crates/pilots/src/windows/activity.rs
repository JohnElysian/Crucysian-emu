//! Windows disk activity for the database volume only. This is one counter
//! on the host's periodic load sampler, regardless of population or viewers.
use super::volume;
use std::{
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE, PDH_FMT_DOUBLE,
    PDH_HCOUNTER, PDH_HQUERY, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
    PdhGetFormattedCounterValue, PdhOpenQueryW,
};

pub(crate) struct VolumeActivity {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    pub name: String,
}

impl Drop for VolumeActivity {
    fn drop(&mut self) {
        // SAFETY: new takes sole ownership of a live query. Closing also
        // releases its counters, including on early return during setup.
        unsafe {
            PdhCloseQuery(self.query);
        }
    }
}

impl VolumeActivity {
    pub fn new(database: &Path) -> Option<Self> {
        let name = format!("{}:", volume::drive(database)?);
        let path: Vec<_> = format!(r"\LogicalDisk({name})\% Idle Time")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut query = null_mut();
        // SAFETY: a null data source selects local live counters. PDH gets
        // an exclusive output handle and the input string is NUL terminated.
        unsafe {
            if PdhOpenQueryW(null(), 0, &mut query) != 0 {
                return None;
            }
            let mut meter = Self {
                query,
                counter: null_mut(),
                name,
            };
            if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut meter.counter) != 0
                || PdhCollectQueryData(query) != 0
            {
                return None;
            }
            Some(meter)
        }
    }
    pub fn sample(&mut self) -> Option<u8> {
        let mut value = PDH_FMT_COUNTERVALUE::default();
        // SAFETY: this thread owns the query and its counter. Read the
        // requested double only after both the call and its data succeeded.
        unsafe {
            if PdhCollectQueryData(self.query) != 0
                || PdhGetFormattedCounterValue(self.counter, PDH_FMT_DOUBLE, null_mut(), &mut value)
                    != 0
                || !matches!(value.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA)
            {
                return None;
            }
            busy(value.Anonymous.doubleValue)
        }
    }
}

fn busy(idle: f64) -> Option<u8> {
    (0.0..=100.0)
        .contains(&idle)
        .then(|| (100.0 - idle).round() as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_is_distinct_from_an_idle_or_saturated_drive() {
        assert_eq!(busy(100.0), Some(0));
        assert_eq!(busy(0.0), Some(100));
        assert_eq!(busy(13.72), Some(86));
        for v in [f64::NAN, f64::INFINITY, -1.0, 100.01] {
            assert_eq!(busy(v), None);
        }
    }

    #[test]
    #[ignore = "uses this PC's live Windows performance counters"]
    fn samples_the_working_volume_without_writing_test_files() {
        let mut meter = VolumeActivity::new(Path::new(".")).expect("local logical disk");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let value = meter.sample().expect("volume idle counter");
        eprintln!("{} {value}% busy", meter.name);
        assert!(value <= 100);
    }
}

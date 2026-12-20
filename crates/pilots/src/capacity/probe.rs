//! A short, offline CPU sample using Crucysian's actual simulation. No sockets,
//! accounts, install files or game state. It measures motion, not game clients.
use anyhow::{Result, ensure};
use crucysian_simulation::destiny::{Ball, Ballpark, FLAG_GLOBAL, FLAG_INTERACTIVE, FLAG_MASSIVE};
use serde::Serialize;
use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub(crate) struct Speeds {
    pub dense_512_us: u64,
    pub systems_32_us: u64,
    pub systems_128_us: u64,
    pub updates_32_systems_us: Option<u64>,
    pub updates_128_systems_us: Option<u64>,
    pub pilot_future_bytes: usize,
}
static SPEED: OnceLock<Option<Speeds>> = OnceLock::new();
pub(crate) fn speed() -> Option<Speeds> {
    *SPEED.get_or_init(|| measure().ok())
}
fn scenario(systems: usize, ships: usize, frames: usize, deadline: Instant) -> Result<u64> {
    let mut parks = Vec::with_capacity(systems);
    for _ in 0..systems {
        ensure!(Instant::now() < deadline, "Simulation sample timed out");
        let mut park = Ballpark::new(0, ships + 40);
        for n in 1..=40 {
            park.add(Ball::rigid(
                1_000_000 + n,
                6_000_000.,
                [1e9 * n as f64, 0., 0.],
                FLAG_GLOBAL | FLAG_MASSIVE,
            ))?;
        }
        let side = (ships as f64).cbrt().ceil() as usize;
        for index in 0..ships {
            let id = index as i64 + 1;
            let pos =
                [index % side, index / side % side, index / side / side].map(|n| n as f64 * 400.);
            park.add(Ball::free(
                id,
                40.,
                1_200_000.,
                330.,
                3.2,
                pos,
                [0.; 3],
                FLAG_MASSIVE | FLAG_INTERACTIVE,
            ))?;
            park.goto_point(id, [480.; 3])?;
            park.set_speed_fraction(id, 1.)?;
        }
        parks.push(park);
    }
    let mut times = Vec::with_capacity(frames);
    for _ in 0..frames {
        let start = Instant::now();
        ensure!(start < deadline, "Simulation sample timed out");
        for park in &mut parks {
            park.evolve();
            std::hint::black_box(park.take_bubble_transitions());
        }
        times.push(start.elapsed().as_micros().max(1) as u64);
    }
    times.sort_unstable();
    Ok(times[frames / 2])
}
fn measure() -> Result<Speeds> {
    let deadline = Instant::now() + Duration::from_millis(2600);
    Ok(Speeds {
        dense_512_us: scenario(1, 512, 40, deadline)?,
        systems_32_us: scenario(32, 32, 24, deadline)?,
        systems_128_us: scenario(128, 8, 24, deadline)?,
        updates_32_systems_us: super::observers::sample(32, 32, 5, deadline).ok(),
        updates_128_systems_us: super::observers::sample(128, 8, 5, deadline).ok(),
        pilot_future_bytes: crate::runtime::slot_bytes(),
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_sample_can_time_out_without_opening_the_universe() {
        assert!(scenario(1, 16, 3, Instant::now()).is_err());
        assert!(scenario(2, 8, 5, Instant::now() + Duration::from_secs(5)).unwrap() > 0);
    }
}

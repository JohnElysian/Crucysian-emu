//! Synthetic recharge CPU benchmark; not an engine or tick benchmark.
use crucysian_simulation::recharge::{ChargedSample, RechargeParameters, SimTime100ns};
use std::{hint::black_box, time::Instant};

const SAMPLES: usize = 10_000;
const BATCHES: usize = 200;

fn batch(samples: &[(ChargedSample, SimTime100ns)]) -> f64 {
    let mut checksum = 0.0;
    for &(sample, now) in samples {
        let value = black_box(sample)
            .value_at(black_box(now))
            .expect("prevalidated benchmark sample");
        checksum += black_box(value);
    }
    black_box(checksum)
}

fn percentile(sorted: &[u128], numerator: usize) -> u128 {
    sorted[(sorted.len() * numerator).div_ceil(100) - 1]
}

fn main() {
    // Construct mixed depleted, partially charged, full and above-capacity
    // states before timing; times and parameters are deterministic and varied.
    let samples = (0..SAMPLES)
        .map(|i| {
            let capacity = 300.0 + (i % 1_900) as f64;
            let fraction = [0.0, 0.2, 0.75, 1.0, 1.8][i % 5];
            let recharge_ms = 2_000.0 + (i % 4_000) as f64;
            let at = SimTime100ns((i as i64) * 10_000);
            let now = SimTime100ns(at.0 + (1 + (i % 2_000) as i64) * 10_000);
            let params =
                RechargeParameters::new(capacity, recharge_ms).expect("benchmark parameters");
            (
                ChargedSample::new(capacity * fraction, at, params).expect("benchmark value"),
                now,
            )
        })
        .collect::<Vec<_>>();
    for _ in 0..3 {
        black_box(batch(&samples));
    }

    let mut timings = Vec::with_capacity(BATCHES);
    let mut checksum = 0.0;
    for _ in 0..BATCHES {
        let start = Instant::now();
        checksum += batch(&samples);
        timings.push(start.elapsed().as_nanos());
    }
    black_box(checksum);
    let total_ns: u128 = timings.iter().sum();
    timings.sort_unstable();
    let evaluations = SAMPLES * BATCHES;
    println!(
        "{{\"workload\":\"synthetic_recharge_cpu\",\"samples\":{SAMPLES},\"batches\":{BATCHES},\"evaluations\":{evaluations},\"batch_p50_ns\":{},\"batch_p95_ns\":{},\"batch_p99_ns\":{},\"batch_max_ns\":{},\"total_batch_ns\":{total_ns},\"ns_per_evaluation\":{:.3},\"checksum\":{checksum:.6}}}",
        percentile(&timings, 50),
        percentile(&timings, 95),
        percentile(&timings, 99),
        timings[BATCHES - 1],
        total_ns as f64 / evaluations as f64,
    );
}

//! Aggregate writer time only when storage profiling is enabled. Optional
//! diagnostics do not read a clock or allocate on normal travel.
use std::{cell::Cell, time::Instant};

thread_local! {
    static MOVES: Cell<(u32, [u64; 10])> = const { Cell::new((0, [0; 10])) };
    static FRAME: Cell<Option<(Instant,Instant)>> = const { Cell::new(None) };
    static WINDOWS: Cell<[u64; 3]> = const { Cell::new([0; 3]) };
}

#[cfg(windows)]
pub(crate) fn frame(at: Instant) {
    FRAME.set(Some((FRAME.get().map_or(at, |v| v.0),at)));
}

pub(super) struct Move(Option<Instant>);

impl Move {
    pub(super) fn new(enabled: bool) -> Self {
        Self(enabled.then(Instant::now))
    }

    pub(super) fn mark(&mut self, phase: usize) {
        let Some(start) = self.0.as_mut() else { return };
        let end = Instant::now();
        if phase == 8 { FRAME.set(None); }
        if phase == 9 && let Some((a,b))=FRAME.take() {
            let mut spans=WINDOWS.get();
            for (u,d) in spans.iter_mut().zip([a-*start,b-a,end-b]) { *u+=d.as_nanos() as u64; }
            WINDOWS.set(spans);
        }
        MOVES.with(|interval| {
            let (mut n, mut costs) = interval.get();
            costs[phase] += (end - *start).as_nanos() as u64;
            if phase == 9 {
                n += 1;
            }
            if n == 2048 {
                eprintln!("travel commit before write after {:?}",WINDOWS.replace([0;3]).map(|v|v/2_048_000));
                eprintln!("travel writer us: snapshot checks state items history revision profile dogma publish commit {:?}", costs.map(|t| t / 2_048_000));
                interval.set((0, [0; 10]));
            } else {
                interval.set((n, costs));
            }
        });
        *start = end;
    }
}

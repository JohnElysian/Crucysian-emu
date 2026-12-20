//! Normal jump playback and approach waits belong to game time. Keep the
//! complete round trips and actual busy refusals separate from RPC latency.
use super::{Refused, elapsed_ms};
use serde::Serialize;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Trips {
    pub attempts: u64,
    pub busy: u64,
    pub faults: u64,
    pub over_5s: u64,
    pub worst_ms: u64,
}

impl Trips {
    fn record(&mut self, elapsed: Duration, refused: Option<&Refused>) {
        self.attempts += 1;
        self.busy += u64::from(refused.is_some_and(Refused::busy));
        self.faults += u64::from(refused.is_some_and(Refused::travel_fault));
        self.over_5s += u64::from(elapsed > Duration::from_secs(5));
        self.worst_ms = self.worst_ms.max(elapsed_ms(elapsed) as u64);
    }
    fn merge(&mut self, next: Self) {
        self.attempts += next.attempts;
        self.busy += next.busy;
        self.faults += next.faults;
        self.over_5s += next.over_5s;
        self.worst_ms = self.worst_ms.max(next.worst_ms);
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Travel {
    pub jump: Trips,
    pub dock: Trips,
    pub undock: Trips,
}
impl Travel {
    pub(super) fn record(
        &mut self,
        method: &str,
        elapsed: Duration,
        error: Option<&anyhow::Error>,
    ) {
        let trips = match method {
            "CmdStargateJump" => &mut self.jump,
            "CmdDock" => &mut self.dock,
            "Undock" => &mut self.undock,
            _ => return,
        };
        trips.record(elapsed, error.and_then(|e| e.downcast_ref::<Refused>()));
    }
    pub fn merge(&mut self, next: Self) {
        self.jump.merge(next.jump);
        self.dock.merge(next.dock);
        self.undock.merge(next.undock);
    }
    pub fn all(&self) -> Trips {
        let mut all = self.jump;
        all.merge(self.dock);
        all.merge(self.undock);
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::exceptions::PublicError;

    #[test]
    fn only_the_matching_server_error_is_a_busy_trip() {
        let mut data = Travel::default();
        let refusal = |error| {
            anyhow::Error::new(Refused {
                method: "CmdStargateJump",
                error,
                reason: "Server busy".into(),
            })
            .context("calling a gate")
        };
        let normal = Duration::from_millis(880);
        data.record("GetOrders", normal, Some(&refusal(Some(PublicError::Busy))));
        data.record("CmdStargateJump", normal, Some(&refusal(None)));
        data.record(
            "CmdStargateJump",
            normal,
            Some(&refusal(Some(PublicError::Busy))),
        );
        data.record("Undock", Duration::from_secs(5), None);
        let mut second = Travel::default();
        second.record("CmdDock", Duration::from_micros(5_000_001), None);
        second.record(
            "CmdStargateJump",
            normal,
            Some(&refusal(Some(PublicError::InternalError))),
        );
        data.merge(second);
        assert_eq!(data.jump.attempts, 3);
        assert_eq!(data.all().faults, 1);
        assert_eq!(data.jump.busy, 1);
        assert_eq!(data.jump.worst_ms, 880);
        assert_eq!(data.undock.over_5s, 0);
        let all = data.all();
        assert_eq!(
            (all.attempts, all.busy, all.over_5s, all.worst_ms),
            (5, 1, 1, 5001)
        );
    }
}

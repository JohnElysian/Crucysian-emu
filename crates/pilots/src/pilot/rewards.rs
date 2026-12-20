//! Report the pilot's own bounty prizes only after the wallet journal
//! confirms a payout. Disappearing targets and changes of balance alone
//! cannot establish a kill. A payout may cover more than one kill.
use super::*;
use crate::overview::Frame;

const BOUNTY_PRIZES: i64 = 85;
#[derive(Default)]
pub(super) struct Rewards {
    checked: Option<f64>,
    next: u64,
    latest: i64,
}
impl Rewards {
    fn due(&mut self, at: u64, earned: f64, wallet: f64) -> bool {
        if at < self.next || self.checked == Some(earned) || earned <= 0. && wallet <= 0. {
            return false;
        }
        self.next = at + 90;
        true
    }
    fn accept(&mut self, at: u64, id: i64, paid: u64, amount: f64) -> bool {
        if id <= self.latest || !amount.is_finite() || amount <= 0. || paid > at + 5 {
            return false;
        }
        self.latest = id;
        at.saturating_sub(paid) < 3600
    }
    /// Count the pilot's own journal credits once, even when the feed
    /// truncates old entries or a reconnect repeats the latest page.
    fn record(&mut self, frame: &mut Frame, at: u64, id: i64, paid: u64, amount: f64) -> bool {
        let previous = self.latest;
        let recent = self.accept(at, id, paid, amount);
        if self.latest != previous && frame.started != 0 && paid >= frame.started {
            frame.bounty_payments += 1;
            frame.bounty_isk += amount;
        }
        recent
    }
}

impl Pilot<'_> {
    /// Journal entries and filled sales survive a relog. A wallet increase
    /// alone could just be escrow coming back after an order cancellation.
    pub(crate) fn earned_income(&self) -> bool {
        self.memory.rewards.latest > 0 || self.memory.trade.made_sale()
    }
    pub(super) async fn check_rewards(&mut self) -> Result<()> {
        let earned = {
            let row = self.record.row();
            if !self.memory.rewards.due(now(), row.earned, row.wallet) {
                return Ok(());
            }
            row.earned
        };
        let reply = self.c.recent_isk(BOUNTY_PRIZES).await?;
        // A failed read still starts the cooldown. Only a reply confirms
        // the income seen before the request, even if the ship reconnects.
        self.memory.rewards.checked = Some(earned);
        let at = now();
        let mut prizes = reply
            .rows()
            .filter_map(|r| {
                if r.int("entryTypeID")? != BOUNTY_PRIZES || r.int("currency")? != 0 {
                    return None;
                }
                let id = r.int("transactionID")?;
                let paid = (u64::try_from(r.int("transactionDate")?).ok()? / 10_000_000)
                    .saturating_sub(11_644_473_600);
                Some((id, paid, r.int("referenceID")?, r.num("amount")?))
            })
            .collect::<Vec<_>>();
        prizes.sort_unstable_by_key(|p| p.0);
        let first = self.memory.rewards.latest == 0;
        let mut entries = Vec::new();
        if !prizes.is_empty() {
            let mut frame = self.w.desk.header.lock().unwrap_or_else(|p| p.into_inner());
            for (id, paid, system, amount) in prizes {
                if self.memory.rewards.record(&mut frame, at, id, paid, amount) {
                    entries.push((paid, system, amount));
                }
            }
        }
        let keep = if first { 1 } else { 4 };
        for &(paid, system, amount) in entries.iter().skip(entries.len().saturating_sub(keep)) {
            let title = if at.saturating_sub(paid) < 150 {
                "Bounty paid"
            } else {
                "Recent bounty"
            };
            self.record.event(format!(
                "{title} · {amount:.2} ISK · {}",
                self.w.chart.system_name(system)
            ));
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_fleet_counts_only_observed_payments_since_startup_once() {
        let mut frame = Frame::offline(&Settings::default(), "Waiting");
        frame.started = 500;
        let mut rewards = Rewards::default();
        assert!(rewards.record(&mut frame, 510, 1, 499, 200.));
        assert!(rewards.record(&mut frame, 510, 2, 500, 400.25));
        assert!(!rewards.record(&mut frame, 510, 2, 500, 400.25));
        assert!(!rewards.record(&mut frame, 510, 3, 530, 10.));
        assert!(!rewards.record(&mut frame, 510, 4, 504, f64::NAN));
        assert!(!rewards.record(&mut frame, 6_000, 5, 510, 300.));
        assert_eq!(frame.bounty_payments, 2);
        assert_eq!(frame.bounty_isk, 700.25);
    }

    #[test]
    fn a_failed_journal_read_retries_after_the_cooldown_without_more_income() {
        let mut rewards = Rewards::default();
        assert!(rewards.due(9000, 4000., 4000.));
        assert!(!rewards.due(9089, 4000., 4000.));
        assert!(rewards.due(9090, 4000., 4000.));
        rewards.checked = Some(4000.);
        assert!(!rewards.due(9180, 4000., 4000.));
    }

    #[test]
    fn income_triggers_one_bounded_check_and_only_new_recent_receipts_count() {
        let mut rewards = Rewards::default();
        assert!(!rewards.due(9010, 0., 0.));
        assert!(rewards.due(9011, 4000., 4000.));
        assert!(!rewards.due(9030, 4500., 4500.));
        assert!(rewards.due(9102, 4500., 4500.));
        rewards.checked = Some(4500.);
        assert!(!rewards.due(9411, 4500., 3700.));
        assert!(!rewards.accept(9000, 15, 1000, 4000.));
        assert!(rewards.accept(9000, 17, 8990, 4000.));
        assert!(!rewards.accept(9000, 17, 8990, 4000.));
        assert!(!rewards.accept(9000, 18, 8999, -300.));
        assert!(!rewards.accept(9000, 18, 9100, 300.));
    }
}

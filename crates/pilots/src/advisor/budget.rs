//! A single daily allowance covers every client. Persist the full reservation
//! before transmission so an uncertain result or a restart cannot free money.
use crate::settings::{self, Settings};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const INPUT_BOUND: u64 = 2048;
const CENT: u64 = 10_000_000;

#[derive(Clone, Copy)]
pub(super) struct Tariff {
    input: u64,
    cached_input: u64,
    output: u64,
    pub max_output: u64,
    pub ceiling: u64,
    pub allowance: u64,
}
impl Tariff {
    pub(super) fn for_model(s: &Settings) -> Result<Self> {
        let (input, output) = s.rates()?;
        let max_output = if matches!(s.model.as_str(), "gpt-6-luna" | "gpt-6.1-terra") {
            128
        } else {
            1024
        };
        // A cache write at the default 30-minute lifetime costs 1.25 times
        // ordinary input. Reserve that rate even though the usual prompt
        // is well below the 1,024-token cache threshold.
        let ceiling = input * INPUT_BOUND * 5 / 4 + output * max_output;
        Ok(Self {
            input,
            cached_input: if s.model == "gpt-6-luna" {
                input / 10
            } else {
                input / 20
            },
            output,
            max_output,
            ceiling,
            allowance: u64::from(s.daily_cents) * CENT,
        })
    }
    pub(super) fn cost(self, input: u64, output: u64) -> Option<u64> {
        if input == 0 || input > INPUT_BOUND || output > self.max_output {
            return None;
        }
        Some(input * self.input + output * self.output)
    }
    pub(super) fn charge(self, usage: &serde_json::Value) -> Option<u64> {
        let input = usage.get("input_tokens")?.as_u64()?;
        let output = usage.get("output_tokens")?.as_u64()?;
        let ordinary = self.cost(input, output)?;
        // Cache reads and writes are disjoint subsets of total input.
        // If the service omits write details, budget eligible uncached
        // input at the write rate. Contradictory totals keep the reservation.
        let details = &usage["input_tokens_details"];
        let read = match details.get("cached_tokens") {
            Some(n) => n.as_u64()?,
            None => 0,
        };
        let rest = input.checked_sub(read)?;
        let written = match details.get("cache_write_tokens") {
            Some(n) => n.as_u64()?,
            None if input >= 1024 => rest,
            None => 0,
        };
        if written > rest {
            return None;
        }
        // Luna cache hits cost 10%, the other supported models charge 5%.
        Some(ordinary - read * (self.input - self.cached_input) + written * self.input / 4)
    }
}
pub(crate) fn minimum_cents(s: &Settings) -> Result<u64> {
    Ok(Tariff::for_model(s)?.ceiling.div_ceil(CENT))
}
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default)]
#[serde(deny_unknown_fields)]
struct Daily {
    day: u64,
    nanodollars: u64,
}
pub(super) struct Ledger {
    path: PathBuf,
    total: Daily,
}
pub(super) struct Receipt {
    day: u64,
    reserved: u64,
}
impl Ledger {
    pub fn open(path: impl AsRef<Path>, now: u64) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let total: Daily = if path.try_exists()? {
            serde_json::from_slice(&settings::bounded(&path, 512)?)?
        } else {
            Daily::default()
        };
        let mut me = Self { path, total };
        me.advance(now)?;
        Ok(me)
    }
    pub fn publish(&self, desk: &crate::overview::Desk, tariff: Tariff) {
        desk.budget(
            self.total.day,
            self.charged(),
            tariff.ceiling > tariff.allowance.saturating_sub(self.charged()),
        );
    }
    pub fn charged(&self) -> u64 {
        self.total.nanodollars
    }
    fn write(&mut self, new: Daily) -> Result<()> {
        settings::atomic(&self.path, &serde_json::to_vec(&new)?)?;
        self.total = new;
        Ok(())
    }
    fn advance(&mut self, now: u64) -> Result<()> {
        let day = now / 86400;
        ensure!(
            day >= self.total.day,
            "Check the host clock before using paid decisions"
        );
        if day != self.total.day {
            self.write(Daily {
                day,
                nanodollars: 0,
            })?;
        }
        Ok(())
    }
    pub fn reserve(&mut self, now: u64, t: Tariff) -> Result<Option<Receipt>> {
        self.advance(now)?;
        if t.ceiling > t.allowance.saturating_sub(self.charged()) {
            return Ok(None);
        }
        let day = self.total.day;
        self.write(Daily {
            day,
            nanodollars: self.charged() + t.ceiling,
        })?;
        Ok(Some(Receipt {
            day,
            reserved: t.ceiling,
        }))
    }
    pub fn settle(&mut self, r: Receipt, actual: u64) -> Result<()> {
        ensure!(actual <= r.reserved, "Unrecognised API usage");
        if r.day == self.total.day {
            let spent = self
                .charged()
                .checked_sub(r.reserved - actual)
                .ok_or_else(|| anyhow::anyhow!("Invalid cost journal"))?;
            self.write(Daily {
                day: r.day,
                nanodollars: spent,
            })?;
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cap_survives_uncertainty_restart_and_day_boundaries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("limit.json");
        let mut t = Tariff::for_model(&Settings::default())?;
        t.allowance = t.ceiling * 2;
        let mut ledger = Ledger::open(&path, 90_000)?;
        let first = ledger.reserve(90_100, t)?.unwrap();
        let _unknown = ledger.reserve(90_101, t)?.unwrap();
        assert!(ledger.reserve(90_102, t)?.is_none());
        ledger.settle(first, t.cost(500, 100).unwrap())?;
        assert_eq!(ledger.charged(), t.ceiling + 100_000);
        drop(ledger);
        let mut next = Ledger::open(&path, 91_000)?;
        assert!(next.reserve(91_000, t)?.is_none());
        assert!(next.reserve(1600, t).is_err());
        let late = next.reserve(172_801, t)?.unwrap();
        assert_eq!(next.charged(), t.ceiling);
        let _fresh = next.reserve(259_201, t)?.unwrap();
        next.settle(late, 1)?;
        assert_eq!(next.charged(), t.ceiling);
        std::fs::write(&path, b"not JSON")?;
        assert!(Ledger::open(&path, 310_000).is_err());
        Ok(())
    }
    #[test]
    fn owner_budget_reflects_pending_calls_and_resets_at_midnight() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let settings = Settings {
            ai: true,
            daily_cents: 1,
            ..Default::default()
        };
        let desk = crate::overview::Desk::new(&settings);
        let mut t = Tariff::for_model(&settings)?;
        t.allowance = t.ceiling;
        let at = crate::settings::now();
        let mut ledger = Ledger::open(dir.path().join("budget.json"), at)?;
        let receipt = ledger.reserve(at, t)?.unwrap();
        ledger.publish(&desk, t);
        assert!(desk.report(false).ai_limited);
        ledger.settle(receipt, 0)?;
        ledger.publish(&desk, t);
        assert!(!desk.report(false).ai_limited);
        desk.budget(at / 86400 - 1, t.ceiling, true);
        let current = desk.report(false);
        assert!(!current.ai_limited && current.ai_spent == 0.);
        Ok(())
    }
    #[test]
    fn cache_breakdown_cannot_overspend_the_reservation() -> Result<()> {
        use serde_json::json;
        let t = Tariff::for_model(&Settings::default())?;
        assert_eq!(
            t.charge(&json!({"input_tokens":500,"output_tokens":100})),
            Some(100_000)
        );
        let mut usage = json!({"input_tokens":2048,"output_tokens":128});
        assert_eq!(t.charge(&usage), Some(t.ceiling));
        usage["input_tokens_details"] = json!({"cached_tokens":1024,"cache_write_tokens":512});
        assert_eq!(
            t.charge(&usage),
            Some(1024 * 10 + 512 * 125 + 512 * 100 + 128 * 500)
        );
        let astra = Tariff::for_model(&Settings {
            model: "gpt-6.3-astra".into(),
            ..Settings::default()
        })?;
        assert_eq!(
            astra.charge(&usage),
            Some(1024 * 400 + 512 * 10000 + 512 * 8000 + 128 * 40000)
        );
        usage["input_tokens_details"]["cache_write_tokens"] = json!(1025);
        assert_eq!(astra.charge(&usage), None);
        usage["input_tokens_details"]["cache_write_tokens"] = json!(-1);
        assert_eq!(t.charge(&usage), None);
        Ok(())
    }
    #[test]
    fn standard_text_prices_match_the_setup_calculator() -> Result<()> {
        for (model, cost, min) in [
            ("gpt-6-luna", 100_000, 1),
            ("gpt-6.1-terra", 1_000_000, 1),
            ("gpt-6.2-sol", 4_500_000, 2),
            ("gpt-6.3-astra", 18_000_000, 7),
        ] {
            let s = Settings {
                model: model.into(),
                ..Settings::default()
            };
            let t = Tariff::for_model(&s)?;
            assert_eq!(
                t.cost(500, if t.max_output == 128 { 100 } else { 350 }),
                Some(cost)
            );
            assert_eq!(minimum_cents(&s)?, min);
            assert!(t.cost(500, t.max_output + 1).is_none());
            assert!(t.cost(3000, 1).is_none());
        }
        Ok(())
    }
}

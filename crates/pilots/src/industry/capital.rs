//! A business plan only. It cannot transfer ISK, grant skills, create
//! blueprints or take minerals from a different pilot.
use super::{Pilot, Workshop};
use crate::identity::mix;

const LOOK_FOR_LINE: u64 = 2 * 60 * 60;
const STARTUP_WALLET: f64 = 375_000.;
const FIRST_YARD: f64 = 410_000.;
const FIRST_SHOP: f64 = 155_000.;
const NEXT_BATCH: f64 = 70_000.;

pub(super) struct Startup {
    ships: bool,
    until: u64,
}

impl Workshop {
    pub(super) fn first_product(&self, at: u64) -> Option<bool> {
        self.capital
            .as_ref()
            .filter(|plan| plan.until > at && !self.earning())
            .map(|plan| plan.ships)
    }

    pub(crate) fn setting_up(&self, at: u64) -> bool {
        self.first_product(at).is_some()
    }

    // Keep the first print and a batch ahead of unrelated purchases.
    // Once operating, leave room for the next load of inputs. A pilot
    // without a viable local recipe can change plans after two hours.
    pub(crate) fn discretionary(&self, cash: f64, at: u64) -> f64 {
        let reserve = self.yard_reserve(at).max(match self.first_product(at) {
            Some(true) => FIRST_YARD,
            Some(false) => FIRST_SHOP,
            None if self.capital.is_some() && self.earning() => NEXT_BATCH,
            None => 0.,
        });
        (cash - reserve).max(0.)
    }
}

impl Pilot<'_> {
    pub(crate) fn consider_industry(&mut self, at: u64) {
        let s = &self.w.settings;
        if self.memory.factory.capital.is_some()
            || !s.manufacturing
            || !s.buys()
            || !s.sells()
            || (!s.training && !self.fit.skills.contains_key(&3380))
            || self.memory.factory.earning()
            || !self.industrialist()
        {
            return;
        }
        // Use only this character's confirmed wallet. Established pilots
        // can save up and start a yard without an opening allocation.
        let funds = self.cash();
        if !funds.is_finite() || funds.min(self.c.sight.wallet.unwrap_or(funds)) < STARTUP_WALLET {
            return;
        }
        // About four shipyards per component shop. Choose independently
        // of roster order, so growth does not change existing careers.
        let ships = !mix(self.slot as u64 ^ 0x5941_5244).is_multiple_of(5);
        self.memory.factory.capital = Some(Startup {
            ships,
            until: at.saturating_add(LOOK_FOR_LINE),
        });
        self.record.event(if ships {
            "Saving for a frigate blueprint and its first batch"
        } else {
            "Saving for a workshop to supply modules and ammunition"
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn optional_spending_cannot_consume_the_first_print_or_hold_a_failed_project_forever() {
        let mut shop = Workshop::default();
        assert_eq!(shop.discretionary(500_000., 0), 500_000.);
        shop.capital = Some(Startup {
            ships: true,
            until: 1200,
        });
        assert_eq!(shop.discretionary(478_500., 1199), 68_500.);
        assert_eq!(shop.discretionary(120_000., 1199), 0.);
        assert_eq!(shop.discretionary(120_000., 1200), 120_000.);
        shop.last_delivery = 10;
        assert_eq!(shop.discretionary(120_000., 1200), 50_000.);
        assert!(!shop.setting_up(1199));
    }
}

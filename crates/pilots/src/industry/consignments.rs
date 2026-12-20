//! Follow up on a ship for which the factory visit found no free market
//! slot. Travel never grants a sale. Only the exact packaged output in
//! the local hangar can go through the normal market order path.
use super::{Catalog, Order, Pilot, Result, Workshop};

fn ship(chart: &Catalog, job: &Order) -> bool {
    job.units == 1
        && chart
            .types
            .get(&job.product)
            .is_some_and(|k| k.category == 6 && k.market)
}

impl Workshop {
    pub(crate) fn has_ship_for_market(&self, chart: &Catalog) -> bool {
        self.job
            .iter()
            .chain(&self.consignments)
            .any(|j| ship(chart, j))
    }

    fn can_revisit(&self, at: u64) -> bool {
        self.next_consign <= at
            && self.job.is_none()
            && self.pickup.is_none()
            && self.recovery.is_none()
            && self.run_at(at).is_none()
    }
}

impl Pilot<'_> {
    pub(super) async fn return_for_hull(&mut self, at: u64) -> Result<bool> {
        let here = self.c.session.station;
        if !self.w.settings.sells()
            || !self.memory.factory.can_revisit(at)
            || self.memory.trade.outfitter.is_some()
            || !self.memory.trade.free_to_refit(here)
            || self.changing_ship()
            || self.record.interrupted()
            || self.memory.end_shift
        {
            return Ok(false);
        }
        // On a cold start an old completion is a lead, never proof of
        // ownership. Reuse the pilot's ordinary personal asset inspection.
        // Check at most one station per pass, once per history entry.
        if self.memory.factory.next_history <= at
            && let Some(station) = self
                .memory
                .factory
                .history
                .iter()
                .flatten()
                .find(|j| j.station != here && j.output.is_some() && ship(&self.w.chart, j))
                .map(|j| j.station)
        {
            self.memory.factory.next_history = at + 90 + (self.slot % 37) as u64;
            let items = self.stored(station).await?;
            self.memory.factory.reconcile_outputs(station, &items);
            self.recover_outputs(station, &items);
        }
        let Some((_, station, product)) = self
            .memory
            .factory
            .consignments
            .iter()
            .filter(|j| j.station != here && ship(&self.w.chart, j))
            .filter_map(|j| {
                let fair = self.w.chart.types.get(&j.product)?.fair;
                if !self
                    .memory
                    .trade
                    .can_offer_hull(j.station, j.product, fair, self.cash(), at)
                {
                    return None;
                }
                let dest = self.station(j.station)?;
                Some((self.reachable(dest.system, 28)?, j.station, j.product))
            })
            .min()
        else {
            return Ok(false);
        };
        // A competing sale can still take the slot or the quote en route.
        // Do not turn a failed visit into a tight loop of empty trips.
        self.memory.factory.next_consign = at + 1200 + (self.slot % 181) as u64;
        if self.visit_workshop(station, true).await? {
            self.record.event(format!(
                "Returning to offer a finished {}",
                self.w.chart.name(product)
            ));
            return Ok(true);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unsuccessful_trip_backs_off_until_the_next_review() {
        let shop = Workshop {
            next_consign: 1200,
            ..Workshop::default()
        };
        assert!(!shop.can_revisit(1199));
        assert!(shop.can_revisit(1200));
    }
}

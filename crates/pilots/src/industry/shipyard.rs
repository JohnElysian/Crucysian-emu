//! Capital for one destroyer original. A proposal names a real seller,
//! current regional customers, and the cost of a complete first batch.
//! The order then follows exactly the same acquisition, freight and
//! manufacturing paths as a self-financed order.
use super::*;
use crate::social::yards::{self, Charter, DESTROYERS};
use crucysian_domain::ids::is_player_corporation;

pub(super) struct Project {
    pub plan: Charter,
    pub(super) purchased: bool,
    delivered: bool,
    until: u64,
}
impl Workshop {
    pub(crate) fn funded_project(&self) -> bool {
        self.yard.is_some()
    }
    pub(super) fn yard_reserve(&self, at: u64) -> f64 {
        match &self.yard {
            Some(p) if p.until > at && !p.purchased => p.plan.target as f64,
            Some(p) if p.purchased => 1_900_000.,
            _ => 0.,
        }
    }
    pub(super) fn yard_print(&self, at: u64) -> Option<i64> {
        self.yard
            .as_ref()
            .filter(|p| p.purchased || p.until > at)
            .map(|p| p.plan.blueprint)
    }
    pub(super) fn commissioned_output(&mut self, chart: &Catalog, product: i64) -> bool {
        if let Some(p) = self.yard.as_mut()
            && chart
                .industry
                .recipes
                .get(&p.plan.blueprint)
                .is_some_and(|r| r.product == product)
        {
            p.purchased = true;
            p.delivered = true;
            return true;
        }
        false
    }
}

fn target(price: f64, bill: f64) -> Option<i64> {
    if !price.is_finite() || !bill.is_finite() || price <= 0. || bill <= 0. {
        return None;
    }
    // Keep a margin for actual regional mineral asks, imperfect refining,
    // transport and a second trip. Cap the entire project at 15M ISK.
    let goal = ((price * 1.02 + bill * 1.95 + 100_000.) / 1000.).ceil() * 1000.;
    (7_000_000.0..=15_000_000.)
        .contains(&goal)
        .then_some(goal as i64)
}

impl Pilot<'_> {
    pub(super) async fn sync_yard(&mut self, at: u64) -> Result<()> {
        let me = &self.c.session;
        let grant = if yards::enabled(&self.w.settings) && is_player_corporation(me.corp) {
            self.w.fleet.network.funded(me.corp, me.character)
        } else {
            None
        };
        let shop = &mut self.memory.factory;
        if shop.yard.as_ref().map(|p| p.plan) == grant {
            return Ok(());
        }
        shop.yard = None;
        let Some(plan) = grant else { return Ok(()) };
        inventory::wallet(self.c, self.record).await?;
        let product = self
            .w
            .chart
            .industry
            .recipes
            .get(&plan.blueprint)
            .map(|r| r.product);
        let delivered = shop
            .history
            .as_ref()
            .is_some_and(|list| list.iter().any(|j| Some(j.product) == product));
        shop.yard = Some(Project {
            plan,
            purchased: delivered,
            delivered,
            until: at + 86_400,
        });
        shop.catalogued = false;
        shop.next_search = 0;
        shop.scout = None;
        if shop.pickup.is_none() && shop.recovery.is_none() {
            shop.plan = None;
            shop.run = None;
        }
        self.record.event(format!(
            "Corporation commissioned {} for the regional market",
            self.w.chart.name(product.unwrap_or(0))
        ));
        Ok(())
    }

    pub(super) async fn propose_yard(
        &mut self,
        demand: &[demand::Customers; planning::MODELS],
        owned: &[(i64, i64)],
        at: u64,
    ) -> Result<()> {
        let me = &self.c.session;
        if self.memory.factory.next_bid > at
            || self.memory.factory.funded_project()
            || !yards::enabled(&self.w.settings)
            || !is_player_corporation(me.corp)
            || !self.w.fleet.network.accepting(me.corp)
            || self.fit.capacity < 100.
            || self.fit.ty == 670
            || owned.iter().any(|(bp, _)| DESTROYERS.contains(bp))
        {
            return Ok(());
        }
        self.memory.factory.next_bid = at + 520 + (self.slot % 149) as u64;
        let here = me.station;
        let region = me.region;
        let mut options = planning::models()
            .zip(demand)
            .filter(|(bp, c)| DESTROYERS.contains(bp) && c.funded())
            .map(|(bp, c)| (c.buyers(), bp))
            .collect::<Vec<_>>();
        options.sort_unstable_by(|a, b| b.cmp(a));
        for (buyers, bp) in options {
            let chart = &self.w.chart;
            let Ok(q) = chart.industry.plan(
                Blueprint::original(bp),
                1,
                &self.industry_levels(),
                &Counts::new(),
                0,
            ) else {
                continue;
            };
            if q.units != 1 || q.missing.keys().any(|ty| !(34..=40).contains(ty)) {
                continue;
            }
            let Some(value) = planning::input_value(chart, &q.consume) else {
                continue;
            };
            let Some(offer) = self
                .factory_offer(bp, 1, chart.types[&bp].fair * 1.25, here, true)
                .await?
            else {
                continue;
            };
            let Some(goal) = target(offer.price(), value + q.cost_minor as f64 / 100.) else {
                continue;
            };
            if self.factory_near(offer.station).is_none() {
                continue;
            }
            let book = self.w.fleet.exchange.book(self.c, q.product).await?;
            let depth = book
                .asks
                .iter()
                .filter(|o| o.active(at) && o.usable())
                .map(|o| o.quantity)
                .fold(0i64, i64::saturating_add);
            if depth >= buyers as i64 || self.record.interrupted() || self.c.session.station != here
            {
                continue;
            }
            let plan = Charter {
                builder: self.c.session.character,
                blueprint: bp,
                source: offer.station,
                target: goal,
            };
            let score = 30 * (buyers as i64 - depth).min(12)
                + self.fit.capacity.min(500.) as i64 / 10
                + 50 * i64::from(self.memory.factory.earning())
                + 20 * i64::from(!self.rookie());
            self.w
                .fleet
                .network
                .nominate(plan, region, buyers, score, at);
            break;
        }
        Ok(())
    }

    // Keep the member's own blueprint at a factory. The explicit grant
    // covers one first run. Repeats still need demand or profitable bids.
    pub(super) fn charter_order(
        &mut self,
        owned: &[(i64, i64)],
        stock: &[Item],
        at: u64,
    ) -> Option<Plan> {
        let project = self.memory.factory.yard.as_ref()?;
        let charter = project.plan;
        let bp = self.memory.factory.yard_print(at)?;
        let origin = owned.iter().find(|p| p.0 == bp).map(|p| p.1);
        let chart = &self.w.chart;
        let q = chart
            .industry
            .plan(
                Blueprint::original(bp),
                1,
                &self.industry_levels(),
                &Counts::new(),
                0,
            )
            .ok()?;
        if origin.is_some() {
            self.memory.factory.yard.as_mut()?.purchased = true
        }
        let p = self.memory.factory.yard.as_ref()?;
        if p.delivered
            || p.purchased && origin.is_none()
            || self.memory.trade.awaiting(bp)
            || self.memory.trade.pickups.iter().any(|p| p.ty == bp)
            || stock.iter().any(|i| i.ty == q.product && i.packaged)
            || self.memory.trade.outstanding_product(q.product)
        {
            return None;
        }
        let source = origin.unwrap_or(charter.source);
        let station = self.factory_near(source)?;
        let budget = (self.production_cash() - RESERVE - 1000.).min(chart.types[&bp].fair * 1.25);
        if origin.is_none() && budget < chart.types[&bp].fair * 0.9 {
            return None;
        }
        Some(Plan {
            station,
            origin: source,
            blueprint: bp,
            product: q.product,
            runs: 1,
            inputs: q.consume,
            budget,
            locate_only: origin.is_some(),
            expires: at + 7200,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_budget_covers_the_print_materials_and_a_bounded_premium() {
        assert_eq!(target(8_500_000., 1_200_000.), Some(11_110_000));
        assert_eq!(target(14_000_000., 2_000_000.), None);
        assert_eq!(target(f64::NAN, 1.), None);
    }
}

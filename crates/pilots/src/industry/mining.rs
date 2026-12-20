//! Choose a refinery before mining for a specific bill. Only a mineral
//! actually returned to the hangar counts towards the bill. The published
//! ore portions below are for prioritising rocks and planning trips only.
use super::*;
use crate::{catalog::System, navigation::Destination};
use std::collections::BTreeMap;

#[derive(Clone)]
pub(super) struct Requirement {
    pub station: i64,
    pub product: i64,
    pub units: i64,
    pub inputs: Counts,
    pub missing: Counts,
}

/// A short-lived assignment, never a credit against the price of a print.
pub(super) struct Run {
    until: u64,
    isogen: bool,
    station: i64,
    system: i64,
    inputs: Counts,
    ores: BTreeMap<i64, Rock>,
}
#[derive(Clone, Copy)]
struct Rock {
    portion: i64,
    stored: i64,
    score: f64,
}

fn market_need(bid: Listing, fair: f64, at: u64) -> Option<i64> {
    if bid.ty != 37
        || !bid.bid
        || !bid.usable()
        || !bid.active(at)
        || !fair.is_finite()
        || fair <= 0.
        || bid.price() < fair * 0.70
    {
        return None;
    }
    let units = bid.count(100);
    (units > 0 && units as f64 * bid.price().min(fair * 1.5) >= 600.).then_some(units)
}
impl Rock {
    fn ready(self, cargo: i64) -> bool {
        cargo > 0
            && self.portion > 0
            && self.stored.rem_euclid(self.portion).saturating_add(cargo) >= self.portion
    }
}

/// Prefer portions containing several scarce inputs. A rock containing
/// the rarest missing mineral outranks one containing only common ore.
/// A large slow portion should not displace a smaller equally useful one.
fn priority(missing: &Counts, materials: &[(i64, i64)], volume: f64) -> f64 {
    if !volume.is_finite() || volume <= 0. {
        return 0.;
    }
    let mut value = 0.;
    for &(ty, qty) in materials {
        if !(34..=37).contains(&ty) || qty <= 0 {
            continue;
        }
        let need = missing.get(&ty).copied().unwrap_or(0);
        if need <= 0 {
            continue;
        }
        let coverage = (qty as f64 / need as f64).min(1.);
        value += (3f64.powi((ty - 34) as i32)) * (0.85 + 0.15 * coverage);
    }
    value * (100. / volume.max(100.)).sqrt()
}

fn mine_site(system: &System, mex: bool, isogen: bool) -> bool {
    // Omber and Kernite need a different belt. Use only the highest
    // displayed security band that can have them. Earlier danger reports
    // and retreat rules still apply even for a high-value job.
    !system.belts.is_empty()
        && if isogen {
            system.security == 7
        } else if mex {
            system.security == 9
        } else {
            system.security >= 9
        }
}

impl Workshop {
    fn active_run(&self) -> Option<&Run> {
        self.run.as_ref()?;
        self.run_at(now())
    }
    pub(super) fn run_at(&self, at: u64) -> Option<&Run> {
        self.run
            .as_ref()
            .filter(|r| r.until > at && self.job.is_none_or(|j| j.ends > at.saturating_add(300)))
    }
    pub(crate) fn mining_system(&self) -> Option<i64> {
        self.active_run().map(|r| r.system)
    }
    pub(crate) fn needs_isogen(&self, system: i64) -> bool {
        self.active_run()
            .is_some_and(|r| r.system == system && r.isogen)
    }
    pub(crate) fn refinery(&self, ore: i64) -> Option<i64> {
        self.active_run()
            .filter(|r| r.ores.contains_key(&ore))
            .map(|r| r.station)
    }
    pub(crate) fn mining_priority(&self, system: i64, ore: i64) -> Option<f64> {
        let run = self.active_run().filter(|r| r.system == system)?;
        Some(run.ores.get(&ore).map_or(0., |o| o.score))
    }
    pub(crate) fn has_portion(&self, ore: i64, cargo: i64) -> bool {
        self.active_run()
            .and_then(|r| r.ores.get(&ore))
            .is_some_and(|r| r.ready(cargo))
    }
    pub(super) fn warehouse(&self, ty: i64) -> bool {
        self.active_run()
            .is_some_and(|r| r.inputs.contains_key(&ty) || r.ores.contains_key(&ty))
    }
    pub(super) fn delivered_ore(&mut self, station: i64, stock: &[Item]) -> bool {
        let Some(run) = self
            .run
            .as_mut()
            .filter(|r| r.station == station && r.until > now())
        else {
            return false;
        };
        let mut have = false;
        for (&ty, rock) in &mut run.ores {
            rock.stored = units(stock, ty);
            have |= rock.stored > 0;
        }
        have
    }
    pub(crate) fn recheck_minerals(&mut self, station: i64) -> bool {
        if !self.active_run().is_some_and(|r| r.station == station) {
            return false;
        }
        self.next = 0;
        self.next_search = 0;
        self.catalogued = false;
        if self.job.is_some() || self.active_run().is_some_and(|r| r.inputs.is_empty()) {
            self.run = None;
        }
        true
    }
}

impl Pilot<'_> {
    pub(super) fn can_supply(&self) -> bool {
        let s = &self.w.settings;
        s.manufacturing
            && s.mining
            && s.reprocessing
            && s.high_sec
            && self.fit.miner.is_some()
            && self.fit.capacity > 0.
            && !self.memory.end_shift
    }
    pub(super) fn plan_mining(&mut self, req: Requirement, stock: &[Item]) -> bool {
        self.begin_mining(req, stock, None)
    }
    /// A public mineral bid can pay a miner who owns no print. A trip
    /// reserves only the ore needed to refine a portion. After refining,
    /// sales still need a live order, real hangar stock and a fair price.
    pub(crate) fn supply_mineral_bid(&mut self, stock: &[Item]) {
        let settings = &self.w.settings;
        let shop = &self.memory.factory;
        let region = self.c.session.region;
        if !settings.sells()
            || !settings.cooperation
            || !settings.hauling
            || !self.can_supply()
            || !self.can_prospect()
            || self.record.interrupted()
            || shop.job.is_some()
            || shop.plan.is_some()
            || shop.pickup.is_some()
            || shop.recovery.is_some()
            || shop.scout.is_some()
            || shop.active_run().is_some()
            || self.memory.trade.supplying(37)
            || self.memory.trade.awaiting(37)
            || !self.memory.trade.free_to_refit(self.c.session.station)
            || units(stock, 37) > 0
        {
            return;
        }
        let Some(kind) = self.w.chart.types.get(&37) else {
            return;
        };
        let at = now();
        let bid = self
            .exchange()
            .materials(region)
            .into_iter()
            .filter_map(|b| {
                let need = market_need(b, kind.fair, at)?;
                if self.memory.trade.has_order(b.id) || self.exchange().unavailable(b.id) {
                    return None;
                }
                let hops = self.reachable(b.system, 8)?;
                Some((hops, std::cmp::Reverse(need), b.id, b.station))
            })
            .min();
        if let Some((_, std::cmp::Reverse(units), id, station)) = bid {
            self.begin_mining(
                Requirement {
                    station,
                    product: 37,
                    units,
                    inputs: Counts::new(),
                    missing: Counts::from([(37, units)]),
                },
                stock,
                Some(id),
            );
        }
    }
    fn begin_mining(&mut self, req: Requirement, stock: &[Item], bid: Option<i64>) -> bool {
        if !self.can_supply()
            || req.missing.is_empty()
            || req.missing.keys().any(|ty| !(34..=37).contains(ty))
        {
            return false;
        }
        let s = &self.w.settings;
        let chart = &self.w.chart;
        let here = self.c.session.station;
        let Some(&factory) = chart.station_system.get(&req.station) else {
            return false;
        };
        let mex = req.missing.contains_key(&36);
        let isogen = req.missing.contains_key(&37);
        if isogen && !self.can_prospect() {
            return false;
        }
        let Some((system, _, _)) = chart.route(factory, s, 8, |_, sys| {
            sys.region == self.c.session.region
                && mine_site(sys, mex, isogen)
                && sys
                    .belts
                    .iter()
                    .any(|&belt| self.memory.work.can_visit_belt(belt, false, now()))
                && sys
                    .stations
                    .iter()
                    .any(|id| chart.refineries.contains(id) && (s.hauling || *id == req.station))
        }) else {
            return false;
        };
        let Some(&station) = chart.systems[&system]
            .stations
            .iter()
            .filter(|id| chart.refineries.contains(id) && (s.hauling || **id == req.station))
            .min_by_key(|&&id| (id != req.station, id != here, id))
        else {
            return false;
        };
        if self.reachable(system, 16).is_none() {
            return false;
        }
        let mut ores = BTreeMap::new();
        let mut best_score = 0f64;
        for (&ty, materials) in &chart.recovery_yield {
            let Some(k) = chart.types.get(&ty) else {
                continue;
            };
            if k.portion <= 0
                || !k.ore()
                || k.volume > self.fit.capacity
                || isogen && !materials.iter().any(|&(id, n)| id == 37 && n > 0)
            {
                continue;
            }
            let score = priority(&req.missing, materials, k.volume * k.portion as f64);
            if score <= 0. {
                continue;
            }
            let stored = if here == station {
                units(stock, ty).max(0)
            } else {
                0
            };
            let score = if stored > 0 { score * 1.05 } else { score };
            best_score = best_score.max(score);
            ores.insert(
                ty,
                Rock {
                    portion: k.portion,
                    stored,
                    score,
                },
            );
        }
        if best_score <= 0. {
            return false;
        }
        for rock in ores.values_mut() {
            rock.score /= best_score;
        }
        if let Some(id) = bid {
            if !self.exchange().prospect(self.c.session.region, id, now()) {
                return false;
            }
            self.record.event(format!(
                "Prospecting for Isogen buyers in {}",
                chart.system_name(system)
            ));
        }
        let needs = req
            .missing
            .iter()
            .rev()
            .map(|(&ty, n)| format!("{n} × {}", chart.name(ty)))
            .collect::<Vec<_>>()
            .join(", ");
        let detail = format!(
            "Mining in {} for {needs}. Checking the refinery before spending.",
            chart.system_name(system)
        );
        let mut report = self.factory_report(req.station, req.product, req.units, "Sourcing", detail);
        report.supply_run = true;
        let desk = &mut self.memory.factory;
        let until = desk
            .run
            .as_ref()
            .filter(|r| r.until > now() && r.inputs == req.inputs && r.system == system)
            .map_or_else(|| now() + if isogen { 3600 } else { 1800 }, |r| r.until);
        desk.run = Some(Run {
            until,
            isogen,
            station,
            system,
            inputs: req.inputs,
            ores,
        });
        self.record.row().factory = Some(report);
        true
    }

    pub(crate) fn industrial_refinery(&self, ty: i64) -> Option<Destination> {
        let depot = self.memory.factory.refinery(ty)?;
        self.station(depot)
            .filter(|d| self.reachable(d.system, 16).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn completed_or_expired_prospecting_does_not_leave_a_phantom_factory_job() {
        let mut workshop = Workshop {
            run: Some(Run {
                until: 3600,
                isogen: true,
                station: 1000,
                system: 500,
                inputs: Default::default(),
                ores: Default::default(),
            }),
            ..Default::default()
        };
        let mining = Factory { phase: "Sourcing", supply_run: true, ..Default::default() };
        let mut row = crate::overview::Row::default();
        row.factory = Some(mining.clone());
        workshop.update(&mut row, 3599);
        assert!(row.factory.is_some());
        workshop.update(&mut row, 3600);
        assert!(row.factory.is_none());
        row.factory = Some(mining);
        workshop.run = None;
        workshop.update(&mut row, 1730);
        assert!(row.factory.is_none());
        for phase in ["Sourcing", "Delivered", "Blocked"] {
            row.factory = Some(Factory { phase, ..Default::default() });
            workshop.update(&mut row, 5000);
            assert_eq!(row.factory.as_ref().unwrap().phase, phase);
        }
    }

    #[test]
    fn tiny_expired_or_unrelated_bids_cannot_send_a_miner_into_a_pirate_belt() {
        let order = Listing {
            ty: 37,
            bid: true,
            station: 1000,
            cents: 12_000,
            quantity: 10,
            days: 7,
            date: 116444736000000000,
            ..Default::default()
        };
        assert_eq!(market_need(order, 120., 100), Some(10));
        assert_eq!(market_need(order, 120., 604801), None);
        assert_eq!(market_need(Listing { ty: 34, ..order }, 1., 100), None);
        assert_eq!(
            market_need(
                Listing {
                    quantity: 1,
                    cents: 1000000,
                    ..order
                },
                120.,
                100
            ),
            None
        );
        assert_eq!(
            market_need(
                Listing {
                    cents: 4000,
                    ..order
                },
                120.,
                100
            ),
            None
        );
        assert_eq!(
            market_need(
                Listing {
                    bid: false,
                    ..order
                },
                120.,
                100
            ),
            None
        );
    }
    #[test]
    fn a_scanner_job_prefers_mexallon_then_the_cheapest_remaining_portion() {
        let scordite = &[(34, 833), (35, 416)];
        let plagio = &[(34, 256), (35, 512), (36, 256)];
        let mut needs = Counts::from([(34, 716), (35, 4), (36, 18)]);
        assert!(priority(&needs, plagio, 116.55) > priority(&needs, scordite, 49.95));
        needs.remove(&36);
        assert!(priority(&needs, plagio, 116.55) < priority(&needs, scordite, 49.95));
        assert_eq!(priority(&needs, &[(37, 800)], 60.), 0.);
        assert_eq!(priority(&needs, plagio, 0.), 0.);
    }
    #[test]
    fn a_partial_load_counts_only_at_the_selected_refinery() {
        let rock = Rock {
            portion: 333,
            stored: 490,
            score: 1.,
        };
        assert!(!rock.ready(175));
        assert!(rock.ready(176));
        assert!(!rock.ready(0));
        assert!(!mine_site(
            &System {
                security: 8,
                belts: vec![1],
                ..Default::default()
            },
            true,
            false
        ));
        assert!(!mine_site(
            &System {
                security: 10,
                belts: vec![1],
                ..Default::default()
            },
            true,
            false
        ));
        assert!(mine_site(
            &System {
                security: 9,
                belts: vec![1],
                ..Default::default()
            },
            true,
            false
        ));
        for security in 4..=10 {
            assert_eq!(
                mine_site(
                    &System {
                        security,
                        belts: vec![1],
                        ..Default::default()
                    },
                    false,
                    true
                ),
                security == 7
            );
        }
    }
}

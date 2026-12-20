//! Routes contain real gates and real dockable stations. A transit finishes
//! only when the session moves. Small course corrections use FollowBall.
use crate::{
    catalog::{Catalog, Gate, System},
    pilot::{
        Career, Pilot,
        station::{Priority, Turn},
    },
    settings::{Settings, now},
    sight::Contact,
    wire::{Arg::*, tag},
};
use anyhow::{Context, Result, ensure};
use std::{
    sync::atomic::Ordering::Relaxed,
    time::{Duration, Instant},
};

fn protected_route(settings: &Settings, cautious: bool, start: i32) -> Option<Settings> {
    // Avoid shortcuts through low or null security when starting from a
    // high-security station. Explicit low/null-only play remains possible.
    (cautious && settings.high_sec && start >= 5 && (settings.low_sec || settings.null_sec)).then(
        || Settings {
            low_sec: false,
            null_sec: false,
            ..settings.clone()
        },
    )
}
fn next_gate(
    chart: &Catalog,
    settings: &Settings,
    cautious: bool,
    from: i64,
    to: i64,
) -> Option<Gate> {
    let route = |rules: &Settings| chart.route(from, rules, 96, |id, _| id == to);
    let safer = protected_route(
        settings,
        cautious && chart.systems.get(&to)?.security >= 5,
        chart.systems.get(&from)?.security,
    );
    safer
        .as_ref()
        .and_then(route)
        .or_else(|| route(settings))?
        .1
}
fn belt_region(sys: &System, hunt: bool, cautious: bool) -> bool {
    !sys.belts.is_empty()
        && (!sys.stations.is_empty() || hunt && !cautious)
        && (!hunt || !cautious || sys.security < 9)
}
// Only use a settled, close landing at the object we actually warped to.
// If the client estimate is missing, stale or near the edge of interaction
// range, ask for the authoritative grid. Jump/dock still checks distance
// on both sides, and an explicit refusal initiates a fresh sync.
fn landed_in_range(order: Option<(i64, u64, bool)>, distance: Option<f64>) -> bool {
    matches!(order, Some((_, _, true)))
        && distance.is_some_and(|metres| metres.is_finite() && (0.0..=1500.).contains(&metres))
}
fn arrival_range(hunting: bool, cautious: bool, security: i32, scout: bool) -> f64 {
    // A watch is looking for other pilots. The belt centre can be
    // defended by a cruiser group in low security, even on a first visit.
    // Stay within observation distance and outside the cluster of rats.
    if scout && security < 5 {
        return 70_000.;
    }
    // A high-sec patrol needs to see both guards before approaching.
    // The smaller standoff still leaves room outside their common
    // acquisition ranges while cutting a minute off each slow approach.
    if hunting && (5..9).contains(&security) {
        40_000.
    } else if hunting && cautious {
        60_000.
    } else if hunting {
        50_000.
    } else if cautious && security < 9 {
        45_000.
    } else {
        0.
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Place {
    Mission(i64),
    Station(i64),
    Belt(i64),
    Gate(i64),
    Perimeter(i64),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Destination {
    pub system: i64,
    pub place: Place,
}
#[derive(Default)]
pub struct Helm {
    pub course: Option<Destination>,
    // The map and security settings are immutable for this session. A
    // ship can spend dozens of steps approaching the same first gate.
    leg: Option<((i64, i64, bool), Gate)>,
    waiting_at: Option<i64>,
    /// Last observed departure. Pilots warping from the same side of a
    /// belt are much more likely to arrive within support range.
    pub(crate) origin: i64,
    // Previous system and arrival. Only used to rank optional patrols.
    arrived_from: Option<(i64, i64, u64)>,
    /// When following an object, keep reading space notifications without
    /// repeating the movement request each second.
    ordered: Option<(i64, u64, bool)>,
    last_resync: u64,
    pub settle_until: u64,
    confirm_landing: bool,
    landing: Option<Instant>,
    warp_observed: Option<Instant>,
}
impl Helm {
    // Motion between server updates is predicted locally. If that view
    // remains in warp for a long time ask for a fresh grid. A timer must
    // never tell the pilot it has arrived or issue a second warp.
    fn check_long_warp(&mut self, at: Instant) -> bool {
        let start = self.warp_observed.get_or_insert(at);
        if crucysian_domain::clock::game_elapsed(*start, at).unwrap_or_default() < Duration::from_secs(90) {
            return false;
        }
        *start = at;
        true
    }
    /// Count from the first settled observation, never from a rounded
    /// wall-clock second while the ship was still in warp.
    fn landed(&mut self, at: Instant) -> bool {
        let start = self.landing.get_or_insert(at);
        crucysian_domain::clock::game_elapsed(*start, at).unwrap_or_default() >= Duration::from_secs(2)
    }
    fn in_warp(&mut self) {
        self.confirm_landing = true;
        self.landing = None;
    }
    fn reached(&mut self, target: i64, hunting: bool) {
        // Hunters check the belt before every pursuit step. Its arrival
        // must not reset the follow timer for a moving contact on that grid.
        if hunting
            && self.course.is_some_and(|d| d.place == Place::Belt(target))
            && self
                .ordered
                .is_some_and(|(id, _, warp)| !warp && id != target)
        {
            return;
        }
        self.ordered = None;
    }
    pub fn reset(&mut self) {
        self.leg = None;
        self.waiting_at = None;
        self.ordered = None;
        self.warp_observed = None;
        self.last_resync = 0;
        self.confirm_landing = false;
        self.landing = None;
        self.settle_until = now() + 3;
    }
}
impl Pilot<'_> {
    pub fn system(&self) -> Option<&System> {
        self.w.chart.systems.get(&self.c.session.system)
    }
    pub fn station(&self, id: i64) -> Option<Destination> {
        self.w
            .chart
            .station_system
            .get(&id)
            .copied()
            .map(|system| Destination {
                system,
                place: Place::Station(id),
            })
    }
    pub fn haven(&self) -> Option<Destination> {
        if let Some(sys) = self.system()
            && !sys.stations.is_empty()
        {
            let id = self
                .c
                .sight
                .nearest(|c| self.w.chart.station_system.get(&c.id) == Some(&self.c.session.system))
                .map(|c| c.id)
                .unwrap_or(sys.stations[0]);
            return self.station(id);
        }
        let (id, _, _) =
            self.w
                .chart
                .route(self.c.session.system, &self.w.settings, 64, |_, s| {
                    !s.stations.is_empty()
                })?;
        self.station(*self.w.chart.systems.get(&id)?.stations.first()?)
    }
    pub fn choose_belt(&self, hunt: bool, turn: usize) -> Option<Destination> {
        let start = self.c.session.system;
        let cautious = self.cautious_rookie();
        let safe = protected_route(&self.w.settings, cautious, self.system()?.security);
        let s = safe.as_ref().unwrap_or(&self.w.settings);
        let secured = |sys: &System| {
            if hunt {
                (5..9).contains(&sys.security)
                    || !s.high_sec && sys.security < 5 && (!cautious || !sys.stations.is_empty())
            } else {
                sys.security >= 9
            }
        };
        // Do not hold the shared report lock through a route search.
        let at = now();
        let reports = s
            .cooperation
            .then(|| self.w.fleet.danger.lock().unwrap().clone());
        let clear = |belt: i64| {
            self.memory.work.can_visit_belt(belt, hunt, at)
                && reports
                    .as_ref()
                    .and_then(|map| map.get(&belt))
                    .is_none_or(|&until| until <= at)
        };
        // A station is preferred even in low/null-only configurations,
        // but some of those regions have no station at any hunting ground.
        let usable = |sys: &System| {
            belt_region(sys, hunt, cautious && s.high_sec) && sys.belts.iter().copied().any(clear)
        };
        if !hunt
            && let Some(id) = self.memory.factory.mining_system()
            && let Some(sys) = self.w.chart.systems.get(&id)
            && sys.allowed(s)
            && (secured(sys)
                || sys.security == 7 && self.memory.factory.needs_isogen(id) && self.can_prospect())
            && usable(sys)
            && self.w.chart.jumps(start, id, s, 16).is_some()
        {
            let index = self.slot.wrapping_add(turn) % sys.belts.len();
            let belt = (0..sys.belts.len())
                .map(|n| sys.belts[(index + n) % sys.belts.len()])
                .find(|&id| clear(id))?;
            return Some(Destination {
                system: id,
                place: Place::Belt(belt),
            });
        }
        let together = hunt && s.cooperation && s.clustered && self.group_hunt();
        let traffic = together.then(|| self.w.fleet.wings.traffic(at));
        let backtrack = |id| {
            self.memory.helm.arrived_from.is_some_and(|(from, here, when)| {
                id == from && start == here && at.saturating_sub(when) < 240
            })
        };
        // Give a departing patrol the same next warp before splitting it
        // across calls from other belts. A shared approach keeps real ships
        // close enough to help each other once they arrive.
        if together
            && self.c.session.station == 0
            && self.memory.work.group_ready
            && self.system().is_some_and(|sys| sys.allowed(s) && usable(sys))
            && let Some(dest) = self.w.fleet.wings.local_route(
                start, self.slot, at, self.memory.helm.course, |belt| {
                    !matches!(self.memory.helm.course, Some(Destination { place: Place::Belt(id), .. }) if id == belt)
                        && clear(belt)
                },
            )
        {
            return Some(dest);
        }
        if together && self.system().is_some_and(|sys| sys.allowed(s) && secured(sys))
            && let Some(site) = self.w.fleet.wings.requests.join(start, self.slot, at, |belt| {
                clear(belt) && !matches!(self.memory.helm.course, Some(Destination { place: Place::Belt(b), .. }) if b == belt)
            }) {
            self.w.fleet.wings.share_leg(self.memory.helm.course, site, self.slot, at);
            return Some(site);
        }
        let searched = (together && self.rookie()).then(|| self.w.fleet.wings.searched(at));
        // A report that two guns were missing is useful when two other
        // ships are already heading there. Never override a pilot's own
        // avoidance, a shared danger report or an area restriction.
        let reinforces = |id| {
            searched.as_ref().zip(traffic.as_ref())
                .is_some_and(|(seen, t)| seen.reinforce(id, t.team(id)))
        };
        let fresh = |id| clear(id) && (searched.as_ref().is_none_or(|seen| !seen.contains(&id)) || reinforces(id));
        // The cohort can split up over a long shift. A remote invitation
        // is useful while looking for a hunting ground, but can otherwise
        // send two wings back through the same gate on every new lead.
        let local_patrol = together
            && self.system().is_some_and(|sys| {
                sys.allowed(s)
                    && secured(sys)
                    && usable(sys)
                    && sys.belts.iter().copied().any(fresh)
            });
        if together
            && let Some((lead, range)) = self.w.fleet.wings.invitation(
                self.belt_group(),
                self.slot,
                at,
                self.memory.helm.course,
            )
            && (lead.system == start || !local_patrol)
            && let Place::Belt(belt) = lead.place
            && fresh(belt)
            && !backtrack(lead.system)
            && traffic.as_ref().is_none_or(|t| t.team(belt) < 8)
            && self
                .w
                .chart
                .systems
                .get(&lead.system)
                .is_some_and(|sys| sys.allowed(s) && usable(sys) && sys.belts.contains(&belt))
            && self.w.chart.jumps(start, lead.system, s, range).is_some()
        {
            return Some(lead);
        }
        let preferred = |_: i64, sys: &System| usable(sys) && secured(sys);
        // Try a nearby unsearched belt before repeating an unsuccessful
        // circuit. Older searches never remove an otherwise legal route.
        let (mut choice, _, distance) = searched
            .as_ref()
            .filter(|seen| !seen.is_empty())
            .and_then(|_| {
                self.w.chart.route(start, s, 4, |id, sys| {
                    preferred(id, sys) && sys.belts.iter().copied().any(fresh)
                })
            })
            .or_else(|| self.w.chart.route(start, s, 18, preferred))
            .or_else(|| self.w.chart.route(start, s, 32, |_, sys| usable(sys)))?;
        // Don't turn around and cross the same gate just because two
        // search parties traded places. Only replace the normal route by
        // a nearby, legal one. A pilot already hunting in this system
        // should stay with its group while they have a belt to search.
        if choice != start && let Some(traffic) = &traffic {
            let room = |id, sys: &System| {
                let sites = sys.belts.iter().copied().filter(|&b| fresh(b)).count();
                sites > 0 && traffic.room(id, sites)
            };
            if (backtrack(choice) || !room(choice, &self.w.chart.systems[&choice]))
                && let Some((other, _, _)) =
                    self.w.chart.route(start, s, distance.saturating_add(1).min(4), |id, sys| {
                        !backtrack(id) && preferred(id, sys) && room(id, sys)
                    })
            {
                choice = other;
            }
        }
        // In spread mode pick a nearby valid alternative, not arbitrary far-off
        // systems. In clustered mode wings share a route and a hunting ground.
        if !s.clustered {
            let here = &self.w.chart.systems[&choice];
            let choices = here
                .exits
                .iter()
                .filter(|g| {
                    self.w
                        .chart
                        .systems
                        .get(&g.system)
                        .is_some_and(|sys| sys.allowed(s) && usable(sys) && secured(sys))
                })
                .map(|g| g.system)
                .collect::<Vec<_>>();
            if let Some(&other) = choices.get(self.slot % (choices.len() + 1)) {
                choice = other;
            }
        }
        let sys = &self.w.chart.systems[&choice];
        let band = if hunt && s.clustered && s.cooperation {
            self.belt_group()
        } else {
            self.slot - 1
        };
        let first = band.wrapping_add(turn) % sys.belts.len();
        let mut choices = (0..sys.belts.len())
            .map(|off| sys.belts[(first + off) % sys.belts.len()])
            .filter(|&id| clear(id));
        if together {
            let mut belts: Vec<_> = choices.collect();
            if belts.iter().copied().any(fresh) {
                belts.retain(|&id| fresh(id));
            }
            if belts.len() > 1
                && let Some(Destination {
                    system,
                    place: Place::Belt(last),
                }) = self.memory.helm.course
                && system == choice
            {
                belts.retain(|&id| id != last);
            }
            if let Some(traffic) = &traffic {
                // Reinforce a nearby partial team before opening another
                // front. Never require a claim in order to choose a belt.
                let partial = |id| choice == start && (1..6).contains(&traffic.team(id));
                let lead = |id| searched.as_ref().is_some_and(|seen| {
                    seen.opportunity(id, traffic.nearby(choice)) && traffic.team(id) < 6
                });
                if belts.iter().copied().any(reinforces) {
                    belts.retain(|&id| reinforces(id));
                } else if belts.iter().copied().any(partial) {
                    belts.retain(|&id| partial(id));
                } else if belts.iter().copied().any(lead) {
                    belts.retain(|&id| lead(id));
                } else if belts.iter().any(|&id| traffic.team(id) < 8) {
                    belts.retain(|&id| traffic.team(id) < 8);
                }
            }
            let course =
                self.w
                    .fleet
                    .wings
                    .propose(self.belt_group(), self.slot, choice, &belts, at)?;
            if choice == start && self.c.session.station == 0 && self.memory.work.group_ready {
                self.w
                    .fleet
                    .wings
                    .share_leg(self.memory.helm.course, course, self.slot, at);
            }
            return Some(course);
        }
        Some(Destination {
            system: choice,
            place: Place::Belt(choices.next()?),
        })
    }
    pub fn patrol(&self) -> Option<Destination> {
        let s = &self.w.settings;
        let group = if s.cooperation {
            self.wing()
        } else {
            self.slot
        };
        let prefer_port =
            s.station_camps && (!s.gate_camps || (group + self.memory.work.turn) % 2 == 1);
        let short = self.short_watch();
        // Scouts with no scanner can skirmish away from empire sentries.
        // Gate and undock raids need an actual cargo valuation.
        let belts = short
            || !s.gate_camps && !s.station_camps
            || !s.null_sec && !(s.ambushes && s.piracy && self.fit.scanner.is_some());
        let lower =
            short || crate::work::patrol::prefer_lower_security(s, self.fit.scanner.is_some());
        let at = now();
        let available = |&id: &i64| self.memory.work.can_visit_belt(id, true, at);
        let allowed = |sys: &System| {
            crate::work::patrol::watch_space(s, sys.security, short, lower)
                && (if belts {
                    sys.belts.iter().any(available)
                } else if prefer_port {
                    !sys.stations.is_empty()
                } else {
                    !sys.exits.is_empty()
                })
        };
        let (id, _, _) = self
            .w
            .chart
            .route(self.c.session.system, s, 16, |_, sys| {
                allowed(sys) && sys.stations.len() >= 3 && sys.exits.len() >= 3
            })
            .or_else(|| {
                self.w
                    .chart
                    .route(self.c.session.system, s, 50, |_, sys| allowed(sys))
            })?;
        let sys = &self.w.chart.systems[&id];
        if belts {
            let index = group.wrapping_add(self.memory.work.turn) % sys.belts.len();
            let belt = sys.belts[index..].iter().chain(&sys.belts[..index]).copied().find(available)?;
            return Some(Destination {
                system: id,
                place: Place::Belt(belt),
            });
        }
        if prefer_port {
            let index = group % sys.stations.len();
            return Some(Destination {
                system: id,
                place: Place::Perimeter(sys.stations[index]),
            });
        }
        let gate = sys
            .exits
            .iter()
            .find(|g| {
                self.w
                    .chart
                    .systems
                    .get(&g.system)
                    .is_some_and(|other| other.security >= 5)
            })
            .or_else(|| sys.exits.first())?;
        Some(Destination {
            system: id,
            place: Place::Gate(gate.id),
        })
    }
    fn delay_trip(&self) -> bool {
        self.w.fleet.traffic.held(self.slot) && !self.urgent_trip(now())
    }
    pub(crate) async fn departure_turn(&mut self) -> Result<Option<Turn>> {
        ensure!(self.c.session.station > 0, "Already in space");
        let station = self.c.session.station;
        let ship = self.fit.id;
        let record = self.record;
        let ending = self.memory.end_shift;
        let world = self.w;
        let slot = self.slot;
        let priority = self.fit.ty == 670 || self.fit.damaged;
        let valid = |c: &crate::wire::Client| {
            c.session.station == station
                && c.session.ship == ship
                && !ending
                && !record.interrupted()
                && world.taking_jobs(slot)
        };
        let held = || !priority && world.fleet.traffic.held(slot);
        while valid(self.c) {
            if held() {
                // Keep the caller's planned trip, including cargo already
                // loaded. Release the station lane and keep reading notices.
                self.record.idle("Waiting to resume departures");
                self.c.wait(Duration::from_millis(650)).await?;
                continue;
            }
            if !self.cleared_to_depart().await? {
                return Ok(None);
            }
            if let Some(turn) = world
                .fleet
                .stations
                .wait(station, self.c, |c| {
                    (valid(c) && !held()).then_some(Priority::Routine)
                })
                .await?
            {
                return Ok(Some(turn));
            }
        }
        Ok(None)
    }
    pub async fn launch(&mut self, dest: Destination) -> Result<()> {
        let Some(turn) = self.departure_turn().await? else {
            return Ok(());
        };
        self.launch_with_turn(dest, turn).await
    }
    pub(crate) async fn launch_with_turn(
        &mut self,
        dest: Destination,
        mut turn: Turn,
    ) -> Result<()> {
        let from = self.c.session.station;
        ensure!(
            turn.station() == from && from > 0,
            "Departure station changed"
        );
        loop {
            if !self.w.taking_jobs(self.slot) || self.memory.end_shift || self.record.interrupted()
            {
                return Ok(());
            }
            if !self.delay_trip() {
                if !self.cleared_to_depart().await?
                    || self.record.interrupted()
                    || !self.w.taking_jobs(self.slot)
                {
                    return Ok(());
                }
                if !self.delay_trip() {
                    break;
                }
            }
            // Pressure can start while freight is loaded under this turn.
            drop(turn);
            let Some(next) = self.departure_turn().await? else {
                return Ok(());
            };
            turn = next;
        }
        self.memory.helm.course = Some(dest);
        self.record.activity(format!(
            "Undocking for {}",
            self.w.chart.system_name(dest.system)
        ));
        if !self.c.undock(from, self.fit.id).await? {
            self.memory.helm.course = None;
            return Ok(());
        }
        if self.c.session.station == from {
            self.c.wait(Duration::from_millis(900)).await?;
        }
        drop(turn);
        if self.c.session.station == 0 {
            self.memory.helm.reset();
            self.memory.helm.origin = from;
            self.observe();
            self.record.event(format!(
                "Undocked in {}",
                self.w.chart.system_name(self.c.session.system)
            ));
            self.c.space().await?;
        } else {
            self.memory.helm.settle_until = now() + 12;
        }
        Ok(())
    }
    pub async fn resync(&mut self) -> Result<()> {
        if self.memory.helm.last_resync + 10 > now() {
            return Ok(());
        }
        self.memory.helm.last_resync = now();
        let old = self.c.sight.revision;
        self.c
            .bound("beyonce", "UpdateStateRequest", vec![])
            .await?;
        let start = Instant::now();
        while self.c.sight.revision == old
            && self.c.session.station == 0
            && crucysian_domain::clock::game_elapsed(start, Instant::now()).unwrap_or_default() < Duration::from_secs(3)
        {
            self.c.wait(Duration::from_millis(250)).await?;
        }
        Ok(())
    }
    pub fn range(&self, object: i64) -> Option<f64> {
        let me = self.c.sight.me()?;
        Some(me.distance(self.c.sight.contacts.get(&object)?))
    }
    pub async fn approach(&mut self, target: i64, want: f64, warp: bool) -> Result<bool> {
        let Some(d) = self.range(target) else {
            self.resync().await?;
            return Ok(false);
        };
        if self.c.sight.me().is_none_or(|me| me.warping) {
            return Ok(false);
        }
        if d <= want {
            self.memory.helm.reached(target, self.group_hunt());
            return Ok(true);
        }
        let at = now();
        if let Some((last, t, warped)) = self.memory.helm.ordered
            && last == target
        {
            let elapsed = at.saturating_sub(t);
            if elapsed < 3 {
                return Ok(false);
            }
            if !warped && elapsed < 25 {
                if elapsed >= 15
                    && self
                        .c
                        .sight
                        .contacts
                        .get(&target)
                        .is_some_and(|x| x.max_speed > 0.)
                {
                    self.resync().await?;
                }
                return Ok(false);
            }
            if warped && d > 100000. {
                if elapsed < 12 {
                    return Ok(false);
                }
                self.resync().await?;
                if self.c.sight.me().is_none_or(|me| me.warping) {
                    return Ok(false);
                }
                if self
                    .range(target)
                    .is_some_and(|distance| distance < 100000.)
                {
                    return Ok(false);
                }
            }
        }
        let use_warp = warp && d > 101000.;
        if use_warp {
            self.c
                .bound_kw(
                    "beyonce",
                    "CmdWarpToStuff",
                    vec![tag("item"), I(target)],
                    vec![(
                        "minRange",
                        F(
                            if matches!(self.memory.helm.course,
                                Some(Destination{place:Place::Belt(belt),..}) if belt==target)
                            {
                                arrival_range(
                                    self.group_hunt(),
                                    self.cautious_rookie(),
                                    self.system().map_or(0, |sys| sys.security),
                                    self.duty() == Career::Scout,
                                )
                            } else {
                                0.
                            },
                        ),
                    )],
                )
                .await?;
        } else {
            self.c
                .bound(
                    "beyonce",
                    "CmdFollowBall",
                    vec![I(target), F((want * 0.45).clamp(100., 3000.))],
                )
                .await?;
        }
        if use_warp {
            self.memory.helm.in_warp();
        }
        self.memory.helm.ordered = Some((target, at, use_warp));
        Ok(false)
    }
    async fn jump(&mut self, gate: Gate) -> Result<()> {
        let recalled = self.record.recall();
        self.record.activity(format!(
            "Travelling to {}",
            self.w.chart.system_name(gate.system)
        ));
        if !self.approach(gate.id, 2050., true).await? {
            return Ok(());
        }
        if self.record.holding()
            || self.record.recall() != recalled
            || self.w.desk.shutdown.load(Relaxed)
            || self.delay_trip()
            || !self.w.fleet.departure(gate.id)
        {
            return Ok(());
        }
        let link = self
            .c
            .sight
            .contacts
            .get(&gate.id)
            .and_then(|c| c.jump)
            .context("No visible gate link")?;
        ensure!(
            (gate.other, gate.system) == link,
            "Gate destination changed"
        );
        let previous = self.c.session.system;
        self.c
            .bound(
                "beyonce",
                "CmdStargateJump",
                vec![I(gate.id), I(gate.other), I(self.c.session.ship)],
            )
            .await?;
        self.memory.helm.reset();
        self.memory.helm.origin = gate.other;
        self.memory.helm.arrived_from = Some((previous, gate.system, now()));
        if self.c.session.system == gate.system {
            self.observe();
            self.record.event(format!(
                "Jumped to {}",
                self.w.chart.system_name(gate.system)
            ));
        }
        Ok(())
    }
    // Keep the original course. The waiting point is just a visible planet
    // in this system. No assumed immunity, no manufacture of safe locations.
    async fn wait_before_return(&mut self, dest: Destination) -> Result<bool> {
        let system = self.c.session.system;
        if !homeward(dest, system) || !self.c.sight.clearance.port_hold(self.fit.ty == 670) {
            self.memory.helm.waiting_at = None;
            return Ok(false);
        }
        self.check_aggression().await?;
        if self.c.session.system != system
            || self.c.session.station != 0
            || self.fit.id != self.c.session.ship
        {
            return Ok(true);
        }
        if !self.c.sight.clearance.port_hold(false) {
            if self.memory.helm.waiting_at.take().is_some() {
                self.record
                    .event("Global PvP timer cleared · continuing the return trip");
            }
            return Ok(false);
        }
        let mut planet = self
            .memory
            .helm
            .waiting_at
            .filter(|&id| self.visible(id).is_some());
        if planet.is_none() {
            // Use the same published group as the system map. Older slim
            // items carry the type but omit the convenience group column.
            planet = self
                .c
                .sight
                .contacts
                .values()
                .filter(|p| {
                    !p.hidden
                        && (p.group == 7
                            || self.w.chart.types.get(&p.ty).is_some_and(|k| k.group == 7))
                })
                .filter(|p| self.range(p.id).is_some_and(|r| r > 2_000_000.))
                .min_by_key(|p| crate::identity::mix((self.slot as i64 ^ p.id) as u64))
                .map(|p| p.id);
            if planet.is_some() {
                self.record
                    .event("Global PvP timer · waiting away from the station and gates");
            }
            self.memory.helm.waiting_at = planet;
        }
        if let Some(id) = planet {
            if !self.approach(id, 2_000_000., true).await? {
                self.record
                    .activity("Heading to a planet to wait out the PvP timer");
                return Ok(true);
            }
        } else if self.taking_fire() {
            self.resync().await?;
        }
        self.record.idle("Global PvP timer · waiting in space");
        Ok(true)
    }
    pub async fn navigate(&mut self, dest: Destination) -> Result<bool> {
        self.c.space().await?;
        self.c.sight.advance(None);
        if self.c.sight.me().is_none() {
            if self.memory.helm.settle_until < now() {
                self.resync().await?;
            }
            return Ok(false);
        }
        if self.c.sight.me().is_some_and(|c| c.warping) {
            self.memory.helm.in_warp();
            if self.memory.helm.check_long_warp(Instant::now()) {
                let before = self.c.sight.revision;
                self.resync().await?;
                if self.c.sight.revision != before && self.c.sight.me().is_some_and(|c| !c.warping)
                {
                    self.record.event("Refreshed position after a long warp");
                }
            }
            return Ok(false);
        }
        self.memory.helm.warp_observed = None;
        if self.c.session.system != dest.system && self.delay_trip() {
            self.record.idle("Waiting to resume gate travel");
            return Ok(false);
        }
        if self.wait_before_return(dest).await? {
            return Ok(false);
        }
        let withdrawing = matches!(dest.place, Place::Station(_))
            && self.memory.work.stay_safe_until > now()
            && !self.c.sight.incoming.is_empty();
        if self.memory.helm.confirm_landing && !withdrawing && !self.taking_fire() {
            if !self.memory.helm.landed(Instant::now()) {
                return Ok(false);
            }
            // A multi-system trip next needs a gate even if the final
            // destination is a belt or station perimeter.
            let order = self.memory.helm.ordered;
            let landed_at = order.and_then(|(id, _, _)| {
                let expected = if self.c.session.system != dest.system {
                    self.memory.helm.leg.is_some_and(|((from, to, _), gate)| {
                        from == self.c.session.system && to == dest.system && gate.id == id
                    })
                } else {
                    matches!(dest.place, Place::Station(port) | Place::Gate(port) if port == id)
                };
                expected.then(|| self.range(id)).flatten()
            });
            if (self.c.session.system != dest.system
                || matches!(dest.place, Place::Station(_) | Place::Gate(_)))
                && !landed_in_range(order, landed_at)
            {
                let before = self.c.sight.revision;
                self.resync().await?;
                if before == self.c.sight.revision {
                    return Ok(false);
                }
            }
            if self.c.sight.me().is_none_or(|c| c.warping) {
                self.memory.helm.in_warp();
                return Ok(false);
            }
            self.memory.helm.confirm_landing = false;
            self.memory.helm.landing = None;
        }
        if self.c.session.system != dest.system {
            let key = (self.c.session.system, dest.system, self.cautious_rookie());
            let next = self.memory.helm.leg
                .filter(|(route, _)| *route == key)
                .map(|(_, gate)| gate)
                .or_else(|| next_gate(&self.w.chart, &self.w.settings, key.2, key.0, key.1));
            let Some(gate) = next else {
                self.record.idle("No route in permitted space");
                self.memory.helm.course = self.haven();
                return Ok(false);
            };
            self.memory.helm.leg = Some((key, gate));
            self.jump(gate).await?;
            return Ok(false);
        }
        // The watch has arrived and is currently following an authorized
        // contact nearby. Do not reset its follow timer at the post on
        // every turn. Expiry, loss of sight or leaving the post ends this.
        if self.pursue_from_post(dest) {
            return Ok(true);
        }
        match dest.place {
            Place::Station(id) => {
                self.record.activity(if self.record.recall() {
                    "Returning on recall"
                } else {
                    "Returning to station"
                });
                if self.approach(id, 2000., true).await? {
                    let ship = self.c.session.ship;
                    let record = self.record;
                    let desk = &self.w.desk;
                    let returning = self.memory.end_shift
                        || self.fit.ty == 670
                        || self.memory.work.stay_safe_until > now();
                    let Some(turn) = self
                        .w
                        .fleet
                        .stations
                        .wait(id, self.c, |c| {
                            if c.session.station != 0
                                || c.session.system != dest.system
                                || c.session.ship != ship
                                || record.holding()
                                || desk.shutdown.load(Relaxed)
                            {
                                return None;
                            }
                            let urgent = returning
                                || record.recall()
                                || !c.sight.incoming.is_empty()
                                || c.sight
                                    .aggressor
                                    .is_some_and(|(_, hit)| now().saturating_sub(hit) < 8);
                            Some(if urgent {
                                Priority::Urgent
                            } else {
                                Priority::Dock
                            })
                        })
                        .await?
                    else {
                        return Ok(false);
                    };
                    // A queue can outlast a course correction. Use the fresh
                    // position before trying to dock the original ship.
                    self.c.sight.advance(None);
                    if self.c.sight.me().is_none_or(|me| me.warping)
                        || self.range(id).is_none_or(|d| d > 2500.)
                    {
                        return Ok(false);
                    }
                    self.c
                        .bound("beyonce", "CmdDock", vec![I(id), I(ship)])
                        .await?;
                    drop(turn);
                    self.memory.helm.reset();
                    if self.c.session.station == id {
                        self.memory.helm.course = None;
                        self.observe();
                        self.record.event(format!(
                            "Docked in {}",
                            self.w.chart.system_name(dest.system)
                        ));
                    }
                }
                Ok(false)
            }
            Place::Mission(_) => Ok(true),
            Place::Belt(id) => {
                if self.range(id).is_some_and(|d| d > 90000.) {
                    self.record.activity("Travelling to an asteroid belt");
                }
                self.approach(id, 75000., true).await
            }
            Place::Gate(id) => {
                self.record.activity("Watching a stargate");
                self.approach(id, 12000., true).await
            }
            Place::Perimeter(id) => {
                self.record.activity("Patrolling the station perimeter");
                self.approach(id, 8500., true).await
            }
        }
    }
    pub fn visible(&self, object: i64) -> Option<Contact> {
        self.c
            .sight
            .contacts
            .get(&object)
            .copied()
            .filter(|c| !c.hidden)
    }
}

fn homeward(dest: Destination, system: i64) -> bool {
    system != dest.system || matches!(dest.place, Place::Station(_))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ports_and_departing_gates_are_checked_without_abandoning_an_ongoing_watch() {
        let mut d = Destination {
            system: 3,
            place: Place::Station(9),
        };
        assert!(homeward(d, 3));
        for place in [Place::Belt(8), Place::Gate(7), Place::Perimeter(6)] {
            d.place = place;
            assert!(!homeward(d, 3));
            assert!(homeward(d, 2));
        }
    }
    #[test]
    fn an_extended_warp_checks_position_without_faking_a_landing_or_repeating_orders() {
        let mut helm = Helm {
            ordered: Some((987, 100, true)),
            ..Default::default()
        };
        let start = Instant::now();
        for seconds in 0..=190 {
            helm.in_warp();
            assert_eq!(
                helm.check_long_warp(start + Duration::from_secs(seconds)),
                matches!(seconds, 90 | 180)
            );
        }
        assert_eq!(helm.ordered, Some((987, 100, true)));
        assert!(helm.confirm_landing);
        assert!(helm.landing.is_none());
        helm.reset();
        assert!(!helm.check_long_warp(start + Duration::from_secs(600)));
    }

    #[test]
    fn landing_uses_two_actual_seconds_after_warp_and_resets_on_correction() {
        let mut helm = Helm::default();
        let now = Instant::now();
        helm.in_warp();
        assert!(!helm.landed(now));
        assert!(!helm.landed(now + Duration::from_millis(1999)));
        assert!(helm.landed(now + Duration::from_secs(2)));
        helm.in_warp();
        assert!(!helm.landed(now + Duration::from_secs(20)));
        helm.reset();
        assert!(!helm.confirm_landing && helm.landing.is_none());
    }
    #[test]
    fn a_landing_estimate_requires_a_warp_and_room_for_position_error() {
        let warp = Some((4, 30, true));
        assert!(landed_in_range(warp, Some(1340.)));
        assert!(!landed_in_range(Some((4, 30, false)), Some(250.)));
        for distance in [None, Some(1900.), Some(f64::NAN), Some(f64::INFINITY)] {
            assert!(!landed_in_range(warp, distance));
        }
    }

    #[test]
    fn checking_belt_arrival_preserves_the_follow_order_for_a_moving_pirate() {
        let mut helm = Helm {
            course: Some(Destination {
                system: 9,
                place: Place::Belt(42),
            }),
            ordered: Some((42, 80, true)),
            ..Default::default()
        };
        helm.reached(42, true);
        assert_eq!(helm.ordered, None);
        helm.ordered = Some((77, 100, false));
        for _ in 0..15 {
            helm.reached(42, true);
        }
        assert_eq!(helm.ordered, Some((77, 100, false)));
        helm.reached(77, true);
        assert_eq!(helm.ordered, None);
        helm.ordered = Some((77, 200, false));
        helm.reached(42, false);
        assert_eq!(helm.ordered, None);
    }
    #[test]
    fn starter_takes_the_longer_safe_route_but_respects_permitted_destinations() {
        let mut chart = Catalog::default();
        for (id, security, exits) in [
            (1, 8, vec![2, 3]),
            (2, 3, vec![5]),
            (3, 7, vec![4]),
            (4, 8, vec![5]),
            (5, 9, vec![]),
        ] {
            chart.systems.insert(
                id,
                System {
                    security,
                    exits: exits
                        .into_iter()
                        .map(|system| Gate {
                            id: id * 10 + system,
                            other: system * 10 + id,
                            system,
                        })
                        .collect(),
                    ..Default::default()
                },
            );
        }
        let mut rules = Settings {
            high_sec: true,
            low_sec: true,
            ..Default::default()
        };
        assert_eq!(next_gate(&chart, &rules, true, 1, 5).unwrap().system, 3);
        assert_eq!(next_gate(&chart, &rules, false, 1, 5).unwrap().system, 2);
        chart.systems.remove(&4);
        assert_eq!(next_gate(&chart, &rules, true, 1, 5).unwrap().system, 2);
        rules.low_sec = false;
        assert!(next_gate(&chart, &rules, true, 1, 5).is_none());
        assert!(next_gate(&chart, &rules, true, 1, 2).is_none());
    }
    #[test]
    fn rookies_prefer_a_route_with_a_station_and_an_actual_bounty_zone() {
        let mut sys = System {
            belts: vec![5],
            stations: vec![6],
            security: 8,
            ..Default::default()
        };
        assert!(belt_region(&sys, true, true));
        sys.security = 9;
        assert!(!belt_region(&sys, true, true));
        assert!(belt_region(&sys, false, true));
        sys.security = 4;
        assert!(belt_region(&sys, true, true));
        sys.stations.clear();
        assert!(!belt_region(&sys, true, true));
        assert!(belt_region(&sys, true, false));
        assert!(!belt_region(&sys, false, true));
    }
    #[test]
    fn starter_route_preferences_never_enable_disabled_space() {
        let mut settings = Settings {
            high_sec: true,
            low_sec: true,
            null_sec: true,
            ..Default::default()
        };
        let safe = protected_route(&settings, true, 7).unwrap();
        assert!(safe.high_sec && !safe.low_sec && !safe.null_sec);
        assert!(protected_route(&settings, false, 7).is_none());
        assert!(protected_route(&settings, true, 4).is_none());
        settings.high_sec = false;
        assert!(protected_route(&settings, true, 8).is_none());
        assert_eq!(arrival_range(false, true, 10, false), 0.);
        assert_eq!(arrival_range(false, true, 6, false), 45_000.);
        assert_eq!(arrival_range(true, true, 6, false), 40_000.);
        assert_eq!(arrival_range(true, false, 6, false), 40_000.);
        assert_eq!(arrival_range(true, true, 4, false), 60_000.);
        assert_eq!(arrival_range(true, false, 4, false), 50_000.);
        for novice in [true, false] {
            let distance = arrival_range(false, novice, 4, true);
            assert!((60_000.0..=72_000.0).contains(&distance));
        }
    }
}

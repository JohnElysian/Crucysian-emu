//! All actions here are ordinary in-game requests for the pilot's current grid.
mod hunt;
mod recovery;
use super::*;
pub(super) use recovery::Recovery;

// Check a pilot target again for each cycle. The contact, the recovery
// partner, or the watch can all disappear while a module is running.
fn attack_repeats(npc: bool) -> i64 {
    if npc { 1000 } else { 0 }
}

/// A little regenerated shield should not obscure the outcome on the owner's map.
fn integrity([shield, armor, hull]: [f64; 3]) -> (&'static str, f64) {
    if hull < 1. {
        ("hull", hull)
    } else if armor < 1. {
        ("armor", armor)
    } else {
        ("shield", shield)
    }
}

fn safe_to_recover([_, armor, hull]: [f64; 3], age: u64, hostiles: bool) -> bool {
    !hostiles && age <= 18 && armor >= 0.55 && hull >= 0.98
}

/// Travelling to a target and damaging it have separate deadlines.
/// A first hostile lock after a long flight starts the exposure window.
/// The ship's live damage and retreat rules still apply on every tick.
#[derive(Default)]
pub(super) struct Closing {
    started: u64,
    exposed: Option<u64>,
}
impl Closing {
    fn stalled(&mut self, at: u64, risk: bool, firing: bool, progress: u64) -> bool {
        if firing {
            return at.saturating_sub(progress) > if risk { 25 } else { 115 };
        }
        if risk {
            self.exposed.get_or_insert(at);
        }
        at.saturating_sub(self.started) > 420
            || risk && self.exposed.is_some_and(|t| at.saturating_sub(t) > 45)
    }
}

/// An empty or someone else's wreck is not a reason for a whole patrol
/// to dock. Allow up to two more local belts, without extending the timer
/// on a successful leg. The normal station visit still ends the trip.
#[derive(Clone, Copy, Default)]
pub(super) struct Circuit {
    ship: i64,
    inventory: u64,
    system: i64,
    until: u64,
    extra: u8,
}

impl Circuit {
    pub(super) fn departure(ship: i64, inventory: u64) -> Self {
        Self {
            ship,
            inventory,
            ..Self::default()
        }
    }
    fn current(&self, ship: i64, inventory: u64, system: i64, at: u64) -> bool {
        ship > 0
            && self.ship == ship
            && self.inventory == inventory
            && system > 0
            && (self.extra == 0 || self.system == system && at < self.until)
    }
    fn extend(self, ship: i64, inventory: u64, system: i64, at: u64) -> Option<Self> {
        if self.extra >= 2 || !self.current(ship, inventory, system, at) {
            return None;
        }
        Some(Self {
            system,
            until: if self.extra == 0 {
                at + 600
            } else {
                self.until
            },
            extra: self.extra + 1,
            ..self
        })
    }
}

fn rested(fit: &Fit, state: Option<[f64; 3]>) -> bool {
    !fit.damaged
        && state
            .is_some_and(|[shield, armor, hull]| shield >= 0.88 && armor >= 0.999 && hull >= 0.999)
}

fn local_leg(destination: Destination, system: i64, previous: i64) -> bool {
    destination.system == system && matches!(destination.place, Place::Belt(id) if id != previous)
}

impl Pilot<'_> {
    fn needs_port(&self) -> bool {
        let work = &self.memory.work;
        self.memory.end_shift
            || self.record.interrupted()
            || self.fit.id != self.c.session.ship
            || !self.group_hunt()
            || work.earning_trip
            || self.duty() != self.career
            || work.equipment.checking_delivery()
            || self.changing_ship()
            || self.memory.trade.outfitter.is_some()
            || !self.memory.trade.free_to_refit(0)
            || work.stay_safe_until > now()
            || work.found_wreck
            || !work.loot.is_empty()
    }
    pub(super) fn finish_circuit(&self) -> bool {
        let w = &self.memory.work;
        w.circuit.extra != 0
            && w.firing == 0
            && !w.found_wreck
            && self
                .memory
                .helm
                .course
                .is_some_and(|d| matches!(d.place, Place::Belt(_)))
            && (self.needs_port()
                || !w.circuit.current(
                    self.fit.id,
                    self.c.sight.inventory_change,
                    self.c.session.system,
                    now(),
                ))
    }
    fn after_patrol_wreck(&mut self) {
        if !self.continue_patrol() {
            self.return_to_station();
        }
    }
    fn continue_patrol(&mut self) -> bool {
        let at = now();
        let system = self.c.session.system;
        let Some(Destination {
            system: origin,
            place: Place::Belt(belt),
        }) = self.memory.helm.course
        else {
            return false;
        };
        let Some(next) =
            self.memory
                .work
                .circuit
                .extend(self.fit.id, self.c.sight.inventory_change, system, at)
        else {
            return false;
        };
        // Only a permanent patrol with known supplies should stay out.
        // A charge count observed before the fight can no longer be trusted.
        if self.needs_port()
            || origin != system
            || self.c.session.station != 0
            || self
                .fit
                .ready_turret()
                .is_none_or(|m| !m.online || equipment::ammo(m.ty).is_some())
            || !rested(&self.fit, self.c.sight.damage)
            || self.c.sight.me().is_none_or(|me| me.warping)
            || self.taking_fire()
            || !self.c.sight.incoming.is_empty()
            || self.system().is_none_or(|s| s.stations.is_empty())
        {
            return false;
        }
        self.stand_down();
        // An intact escort with no cargo can stay on the same grid. A pilot
        // who owns the first wreck keeps the exclusive recovery path above.
        // Reset the previous commitment before the independent risk check.
        if !self.reported_danger()
            && self
                .fit
                .ready_turret()
                .is_some_and(|m| self.next_contact_here(m))
        {
            self.memory.work.leg();
            self.memory.work.since = at;
            self.memory.work.circuit = next;
            self.record.event("Checking the next pirate in this belt");
            return true;
        }
        if self.unsafe_worksite(None) {
            return false;
        }
        let w = &mut self.memory.work;
        // Personal rotation only. A searched belt is not a danger report.
        w.avoid.retain(|_, expiry| *expiry > at);
        w.avoid
            .entry(belt)
            .and_modify(|t| *t = (*t).max(next.until))
            .or_insert(next.until);
        w.turn = w.turn.wrapping_add(1);
        // Keep normal invitations, rendezvous and shared danger checks.
        // Rejoin a remote leader after a normal stop for supplies.
        let Some(dest) = self.goal().filter(|d| local_leg(*d, system, belt)) else {
            return false;
        };
        self.memory.work.leg();
        self.memory.work.circuit = next;
        self.memory.helm.course = Some(dest);
        self.record.activity("Continuing the local belt patrol");
        true
    }
    /// A target's disappearance clears its lock before the wreck is published.
    /// Finish a short, uncontested pickup only. Never extend the engagement
    /// while there is another threat or serious damage to the ship.
    pub(super) fn can_check_wreck(&self) -> bool {
        let work = &self.memory.work;
        if !self.group_hunt()
            || !self.w.settings.looting
            || work.firing == 0
            || work.target == 0
            || self.visible(work.target).is_some()
            || self.record.interrupted()
        {
            return false;
        }
        let Some(hp) = self.c.sight.damage else {
            return false;
        };
        let Some(me) = self.c.sight.me() else {
            return false;
        };
        let hostiles =
            me.warping || !self.c.sight.incoming.is_empty() || self.unsafe_worksite(None);
        safe_to_recover(hp, now().saturating_sub(work.last_progress), hostiles)
    }
    pub(super) fn rat(&self, c: &Contact) -> bool {
        (self.w.chart.types.get(&c.ty).is_some_and(|k| k.rat) && c.character == 0)
            || self.mission_enemy(c)
    }
    fn is_wreck(&self, c: &Contact) -> bool {
        c.group == 186
            || self
                .w
                .chart
                .types
                .get(&c.ty)
                .is_some_and(|k| k.group == 186)
    }
    fn legal_wreck(&self, c: &Contact) -> bool {
        self.is_wreck(c)
            && (c.owner == self.c.session.character
                || c.abandoned
                || c.corp == self.c.session.corp
                    && crucysian_domain::ids::is_player_corporation(c.corp))
    }
    async fn lock_on(&mut self, id: i64) -> Result<bool> {
        if self.c.sight.targets.contains(&id) {
            return Ok(true);
        }
        if !self.c.sight.targets.is_empty() {
            self.c.bound("dogmaIM", "ClearTargets", vec![]).await?;
            self.c.sight.targets.clear();
        }
        let response = self.c.bound("dogmaIM", "AddTarget", vec![I(id)]).await;
        // A declined lock usually calls for a grid refresh. If damage
        // arrived during the request, get clear before settling the grid.
        if let Err(err) = &response
            && err.is::<crate::wire::Refused>()
            && self.seek_safety().await?
        {
            self.record.event(format!("Target lock declined · {err}"));
            return Ok(false);
        }
        let response = response?;
        if let Some(ids) = response.root().index(1) {
            self.c
                .sight
                .targets
                .extend(ids.items().filter_map(Node::integer));
        }
        Ok(self.c.sight.targets.contains(&id) && self.visible(id).is_some())
    }
    pub(super) async fn operate(
        &mut self,
        m: Module,
        effect: &str,
        id: i64,
        repeat: i64,
    ) -> Result<bool> {
        if self.c.sight.active.contains(&m.id) || self.record.interrupted() {
            return Ok(false);
        }
        if !m.online {
            self.c
                .bound(
                    "dogmaIM",
                    "Activate",
                    vec![I(m.id), tag("online"), Nil, I(0)],
                )
                .await?;
            self.fit = Fit::inspect(self.c, &self.w.chart).await?;
            return Ok(false);
        }
        let locked = self.lock_on(id).await?;
        // AddTarget may wait several seconds. Recheck what happened to
        // this ship and the target before committing another module cycle.
        if self.seek_safety().await? || !locked || self.record.interrupted() {
            return Ok(false);
        }
        // A lock can finish after either ship has moved out of reach.
        // Re-evaluate from the latest grid before starting the cycle.
        self.c.sight.advance(None);
        let reach = m.range + m.falloff;
        if self.c.sight.me().is_none_or(|me| me.warping)
            || self.range(id).is_none_or(|d| reach > 0. && d > reach)
        {
            return Ok(false);
        }
        if matches!(effect, "targetAttack" | "projectileFired")
            && (!self.clearing_permitted(id) || !self.still_authorized(id))
        {
            return Ok(false);
        }
        if matches!(effect, "targetAttack" | "projectileFired")
            && self
                .visible(id)
                .is_some_and(|other| other.character > 0 && !self.rat(&other))
        {
            self.c.sight.clearance.check_after_combat();
        }
        self.c.sight.last_problem = None;
        self.c
            .bound(
                "dogmaIM",
                "Activate",
                vec![I(m.id), tag(effect), I(id), I(repeat)],
            )
            .await?;
        Ok(true)
    }
    fn next_belt(&mut self) {
        self.stand_down();
        let w = &mut self.memory.work;
        w.leg();
        w.turn = w.turn.wrapping_add(1);
        self.memory.helm.course = self.goal().or_else(|| self.haven());
    }
    pub(super) fn mark_bad_belt(&mut self, seconds: u64) {
        self.avoid_belt(seconds, true);
    }
    fn avoid_belt(&mut self, seconds: u64, share: bool) {
        if let Some(Destination {
            place: Place::Belt(id),
            ..
        }) = self.memory.helm.course
        {
            self.stand_down();
            let at = now();
            let until = at + seconds;
            let avoid = &mut self.memory.work.avoid;
            avoid.retain(|_, end| *end > at);
            avoid
                .entry(id)
                .and_modify(|old| *old = (*old).max(until))
                .or_insert(until);
            // A harmless pirate for an armed pilot can drive off a miner.
            // Share failed hunts, keep ordinary worksite detours personal.
            if share && self.w.settings.cooperation && self.group_hunt() {
                let mut reports = self.w.fleet.danger.lock().unwrap();
                let sightings = std::sync::Arc::make_mut(&mut reports);
                if sightings.len() > 1024 {
                    sightings.retain(|_, until| *until > at);
                }
                sightings
                    .entry(id)
                    .and_modify(|old| *old = (*old).max(until))
                    .or_insert(until);
            }
            self.memory.work.turn = self.memory.work.turn.wrapping_add(1);
        }
    }
    fn avoid_worksite(&mut self) {
        self.mark_bad_belt(600);
        self.record.event("Avoiding pirates near the worksite");
        self.memory.work.leg();
        self.memory.helm.course = self.goal().or_else(|| self.haven());
    }
    async fn mine(&mut self, m: Module) -> Result<u64> {
        let at = now();
        if let Some(last) = self.memory.work.mine {
            self.record
                .activity(format!("Mining {}", self.w.chart.name(last.ty)));
            if at < last.after
                && self.c.sight.inventory_change == last.revision
                && self.c.sight.last_problem.is_none()
                && self.visible(last.target).is_some()
            {
                return Ok(2200);
            }
            let hold = Container::Ship.list(self.c).await?;
            let quantity = units(&hold, last.ty);
            let more = quantity - last.before;
            if more <= 0 && self.c.sight.active.contains(&m.id) && at < last.after + 8 {
                return Ok(1500);
            }
            self.memory.work.mine = None;
            if more > 0 {
                self.record.row().ore += more as u64;
                self.record
                    .event(format!("Mined {more} × {}", self.w.chart.name(last.ty)));
            } else if let Some(message) = self.c.sight.last_problem.take() {
                self.record.event(format!("Mining stopped · {message}"));
                self.resync().await?;
            }
            let space = used(&hold, &self.w.chart);
            let full = space >= self.fit.capacity * 0.73 || self.fit.capacity - space < 1.;
            let refinery = self.industrial_refinery(last.ty);
            let customer = if more > 0 && !full && refinery.is_none() {
                self.early_ore_sale(last.ty, quantity, space).await?
            } else {
                None
            };
            if full
                || customer.is_some()
                || more > 0
                    && (self.memory.factory.has_portion(last.ty, quantity)
                        || refinery.is_none() && self.volunteer())
            {
                self.return_to_station();
                if let Some(destination) = refinery.or(customer).or_else(|| self.ore_buyer(last.ty))
                {
                    self.memory.helm.course = Some(destination);
                }
                return Ok(1000);
            }
            if self.c.sight.active.contains(&m.id) {
                return Ok(1300);
            }
        }
        let range = if m.range > 0. { m.range * 0.88 } else { 8000. };
        let target = self
            .visible(self.memory.work.rock)
            .filter(|c| self.w.chart.types.get(&c.ty).is_some_and(|k| k.ore()))
            .or_else(|| self.choose_rock(range));
        let Some(mut rock) = target else {
            if at > self.memory.work.since + 18 {
                // Rotating the belt number alone returns to the very same
                // field in a one-belt system. Give the grid a final refresh
                // before looking for ore elsewhere.
                self.resync().await?;
                if self.c.session.station != 0
                    || self.c.sight.me().is_none_or(|me| me.warping)
                    || self.choose_rock(range).is_some()
                {
                    return Ok(600);
                }
                if let Some(Destination {
                    system,
                    place: Place::Belt(id),
                }) = self.memory.helm.course
                    && system == self.c.session.system
                {
                    self.memory.work.no_ore(id, at);
                    self.record.event("No ore within reach · leaving this belt");
                }
                self.next_belt();
            } else {
                self.record.activity("Surveying the asteroid belt");
            }
            return Ok(1600);
        };
        if self.unsafe_worksite(Some(&rock)) {
            // A guard can cut off the closest asteroid while another seam
            // is reachable from this side. Only do a second survey after
            // the first route fails. Keep the job's ore requirements.
            if let Some(clear) =
                self.choose_accessible_rock(range, |c| !self.unsafe_worksite(Some(c)))
            {
                rock = clear;
            } else if self.wait_for_escort(&rock, at) {
                self.record
                    .activity("Waiting for a patrol to clear the mining route");
                return Ok(1200);
            } else {
                self.avoid_worksite();
                return Ok(350);
            }
        }
        self.record
            .activity(format!("Approaching {}", self.w.chart.name(rock.ty)));
        self.memory.work.rock = rock.id;
        if !self.approach(rock.id, range, false).await? {
            return Ok(1550);
        }
        if self.c.sight.active.contains(&m.id) {
            return Ok(2400);
        }
        let hold = Container::Ship.list(self.c).await?;
        if self.fit.capacity - used(&hold, &self.w.chart) < 1. {
            self.return_to_station();
            return Ok(1000);
        }
        let revision = self.c.sight.inventory_change;
        if self.operate(m, "miningLaser", rock.id, 0).await? {
            let period = self
                .c
                .sight
                .last_cycle_ms
                .unwrap_or(m.period)
                .clamp(1000., 180_000.);
            self.memory.work.mine = Some(Cycle {
                target: rock.id,
                ty: rock.ty,
                before: units(&hold, rock.ty),
                after: now() + (period / 1000.).ceil() as u64 + 2,
                revision,
            });
            self.record
                .activity(format!("Mining {}", self.w.chart.name(rock.ty)));
        }
        Ok(2000)
    }
    pub(super) async fn pursue(&mut self, m: Module, target: Contact) -> Result<u64> {
        let at = now();
        let name = self.w.chart.name(target.ty);
        let distance = self.range(target.id).unwrap_or_default();
        self.record
            .activity(format!("Closing on {name} · {:.1} km", distance / 1000.));
        if self.memory.work.target != target.id {
            self.memory.work.target = target.id;
            self.memory.work.firing = 0;
            self.memory.work.missing_since = 0;
            self.memory.work.closing = Closing {
                started: at,
                exposed: None,
            };
            self.memory.work.last_progress = at;
            self.memory.work.best_health = 3.;
            self.memory.work.found_wreck = false;
            self.c.sight.opponent = None;
        }
        let firing = self.memory.work.firing > 0;
        let mut detail = format!("Engaging {name}");
        if let Some((id, hp)) = self.c.sight.opponent
            && id == target.id
        {
            let total = hp.iter().sum::<f64>();
            if total + 0.001 < self.memory.work.best_health {
                self.memory.work.best_health = total;
                self.memory.work.last_progress = at;
            }
            let (layer, left) = integrity(hp);
            detail = format!("{name} · {layer} {:.0}%", left * 100.);
        }
        let threatened =
            self.cautious_rookie() && (self.taking_fire() || !self.c.sight.incoming.is_empty());
        let progress = self.memory.work.last_progress;
        if self.group_hunt()
            && !self.on_mission_grid()
            && self
                .memory
                .work
                .closing
                .stalled(at, threatened, firing, progress)
        {
            self.record
                .event(format!("Breaking off · no progress against {name}"));
            // One ship failing to close or break a repair cycle says
            // nothing about a larger crew's prospects at the same belt.
            self.avoid_belt(360, false);
            self.return_to_station();
            return Ok(450);
        }
        if self.c.sight.active.contains(&m.id) || self.memory.work.firing > at {
            self.record.activity(detail);
            return Ok(1250);
        }
        let mission = self.on_mission_grid();
        let range = (m.range * 0.9).clamp(500., 12000.);
        let effective = if mission {
            (m.range + m.falloff) * 0.94
        } else {
            (range + (m.falloff * 0.60).min(9000.)).min((m.range + m.falloff) * 0.85)
        };
        if !self.approach(target.id, range, false).await?
            && self.range(target.id).is_none_or(|d| d > effective)
        {
            // Lock time elapses while closing. For pilots we must first
            // re-evaluate the watch's separate engagement rules.
            if (self.group_hunt() || self.on_mission_grid())
                && self.rat(&target)
                && distance
                    < if mission {
                        self.fit.lock_range * 0.92
                    } else {
                        self.fit.lock_range.min(13_000.) * 0.83
                    }
                && !self.c.sight.targets.contains(&target.id)
                && !self.record.interrupted()
            {
                self.record
                    .activity(format!("Locking {name} · {:.1} km", distance / 1000.));
                self.lock_on(target.id).await?;
                self.seek_safety().await?;
                return Ok(200);
            }
            return Ok(1100);
        }
        let Some(effect) = m.effect else {
            self.return_to_station();
            return Ok(500);
        };
        let repeats = attack_repeats(self.rat(&target));
        if self.operate(m, effect, target.id, repeats).await? {
            self.record.activity(format!("Engaging {name}"));
            if !firing {
                if self.w.settings.cooperation
                    && self.group_hunt()
                    && self.rat(&target)
                    && let Some(Destination {
                        place: Place::Belt(id),
                        ..
                    }) = self.memory.helm.course
                {
                    self.w.fleet.wings.engaged(id);
                }
                self.record.event(format!("Engaging {name}"));
                self.memory.work.last_progress = now();
            }
            self.memory.work.firing = now() + 3;
        }
        Ok(1200)
    }
    fn pickup_clear(&mut self, approach: Option<&Contact>) -> bool {
        if self.record.interrupted() || self.memory.end_shift {
            return false;
        }
        let reason = if self.taking_fire() {
            "under fire"
        } else if !self.c.sight.incoming.is_empty() {
            "being targeted"
        } else if self.unsafe_worksite(approach) {
            "pirates near the pickup route"
        } else {
            return true;
        };
        self.avoid_belt(600, reason != "pirates near the pickup route");
        self.leave_wreck(reason);
        false
    }
    pub(super) async fn collect(&mut self, wreck: Contact) -> Result<u64> {
        if !self.pickup_clear(Some(&wreck)) {
            return Ok(350);
        }
        self.record.activity("Approaching wreck");
        if !self.approach(wreck.id, 1800., false).await? {
            return Ok(1500);
        }
        if self.w.settings.looting && !wreck.empty {
            let ship = self.c.session.ship;
            let before = Container::Ship.list(self.c).await?;
            if self.c.session.ship != ship || !self.pickup_clear(None) {
                return Ok(350);
            }
            if !self.may_take(&wreck) {
                return Ok(self.leave_wreck("wreck or loot rights changed"));
            }
            let mut items = Container::Wreck(wreck.id).list(self.c).await?;
            items.sort_by_cached_key(|i| {
                std::cmp::Reverse(self.w.chart.types.get(&i.ty).map_or(0, |k| {
                    if k.civilian() {
                        0
                    } else {
                        (k.fair / k.volume.max(0.01)) as i64
                    }
                }))
            });
            let mut free = self.fit.capacity - used(&before, &self.w.chart);
            let mut pickup = recovery::Pickup::default();
            let mut changed = false;
            for item in items.iter().take(12) {
                // A hunter can still have enough shields to fight, but
                // should never spend a dozen moves under fire.
                if self.record.interrupted()
                    || self.seek_safety().await?
                    || !self.pickup_clear(None)
                {
                    return Ok(300);
                }
                let Some(k) = self.w.chart.types.get(&item.ty) else {
                    continue;
                };
                let n = if k.volume > 0. {
                    item.quantity.min((free / k.volume).floor() as i64)
                } else {
                    item.quantity
                };
                if !self.may_take(&wreck) {
                    changed = true;
                    break;
                }
                if n > 0 && (item.packaged || n == item.quantity) {
                    Container::Ship
                        .add(self.c, item.id, wreck.id, item.packaged.then_some(n))
                        .await?;
                    pickup.moved(item.ty, n);
                    free -= n as f64 * k.volume;
                }
            }
            let after = Container::Ship.list(self.c).await?;
            if self.c.session.ship != ship {
                return Ok(350);
            }
            let recovered = pickup.confirmed(&before, &after);
            if recovered > 0 {
                let npc = wreck
                    .launcher
                    .is_some_and(|id| crucysian_domain::ids::SPACE_TRANSIENT.contains(&id))
                    && self.legal_wreck(&wreck);
                if npc && self.w.settings.sells() {
                    for &item in &after {
                        if !before.iter().any(|old| old.id == item.id)
                            && items.iter().take(12).any(|original| {
                                original.id == item.id
                                    && original.ty == item.ty
                                    && original.quantity == item.quantity
                            })
                        {
                            self.memory.trade.tracked_drop(item);
                        }
                    }
                }
                {
                    let mut row = self.record.row();
                    row.loot_units = row.loot_units.saturating_add(recovered as u64);
                    if npc {
                        row.npc_loot = row.npc_loot.saturating_add(recovered as u64);
                    }
                }
                let unit = if recovered == 1 { "unit" } else { "units" };
                let source = if npc { "NPC loot" } else { "loot" };
                self.record
                    .event(format!("Recovered {recovered} {unit} of {source}"));
            } else if changed {
                return Ok(self.leave_wreck("wreck or loot rights changed"));
            } else if !items.is_empty() {
                return Ok(self.leave_wreck(if pickup.is_empty() {
                    "no available cargo that fits"
                } else {
                    "cargo transfer not confirmed"
                }));
            } else if !self.w.settings.salvage || self.fit.salvager.is_none() {
                return Ok(self.leave_wreck("nothing left to collect"));
            }
            if free < self.fit.capacity * 0.18 {
                self.return_to_station();
                return Ok(900);
            }
        }
        if self.w.settings.salvage
            && let Some(m) = self.fit.salvager
            && self.visible(wreck.id).is_some()
        {
            self.record.activity("Salvaging a wreck");
            if self.c.sight.active.contains(&m.id)
                || self.operate(m, "salvaging", wreck.id, 1000).await?
            {
                return Ok(2100);
            }
        }
        self.memory.work.loot.insert(wreck.id);
        if self.group_hunt() && !self.on_mission_grid() {
            self.return_to_station();
        }
        Ok(1100)
    }
    pub(super) async fn field(&mut self) -> Result<u64> {
        let at = now();
        let settings = &self.w.settings;
        let elapsed = at.saturating_sub(self.memory.work.since);
        if self.duty() == Career::Miner
            && settings.mining
            && let Some(m) = self.fit.miner
        {
            if self.unsafe_worksite(None) {
                self.avoid_worksite();
                return Ok(700);
            }
            return self.mine(m).await;
        }
        if self.duty() == Career::Scout && settings.pvp {
            return self.on_patrol().await;
        }
        if let Some(lead) = self.memory.work.recovery {
            return self.retry_recovery(lead).await;
        }
        // After a fight wait for the actual wreck notification. Inventory
        // materializes after the ship leaves the grid. Do not assume a kill,
        // a reward or permission to loot from that disappearance alone.
        if self.group_hunt() && self.memory.work.firing != 0 {
            let pursued = self.memory.work.target;
            if self.visible(pursued).is_some() {
                self.memory.work.missing_since = 0;
            } else if self.c.sight.incoming.is_empty() {
                let since = self.memory.work.missing_since;
                if since == 0 {
                    self.memory.work.missing_since = at;
                }
                if let Some(wreck) = self
                    .c
                    .sight
                    .nearest(|c| c.launcher == Some(pursued) && self.is_wreck(c))
                {
                    if !self.legal_wreck(&wreck) {
                        self.record.event(if wreck.empty {
                            "Patrol target left an empty wreck"
                        } else {
                            "Patrol target's wreck belongs to another pilot"
                        });
                        self.after_patrol_wreck();
                        return Ok(400);
                    }
                    if (settings.looting && !wreck.empty
                        || settings.salvage && self.fit.salvager.is_some())
                        && !self.memory.work.loot.contains(&wreck.id)
                    {
                        if !self.memory.work.found_wreck {
                            self.record.event("Located the wreck of the patrol target");
                            self.memory.work.found_wreck = true;
                            if self.unsafe_worksite(Some(&wreck))
                                && let Some(lead) = self.recovery_plan(wreck)
                            {
                                self.defer_recovery(lead);
                                return self.retry_recovery(lead).await;
                            }
                        }
                        return self.collect(wreck).await;
                    }
                    self.after_patrol_wreck();
                    return Ok(400);
                }
                if since == 0 || at.saturating_sub(since) < 6 {
                    self.record.activity("Checking for wreckage");
                    return Ok(750);
                }
                if self.memory.work.found_wreck || self.memory.work.circuit.extra != 0 {
                    self.return_to_station();
                    return Ok(400);
                }
                self.memory.work.firing = 0;
                self.memory.work.target = 0;
                self.memory.work.missing_since = 0;
            }
        }
        if let Some(turret) = self.fit.ready_turret() {
            let hunting =
                settings.ratting && matches!(self.duty(), Career::Hunter | Career::Salvager);
            let pick = self
                .visible(self.memory.work.target)
                .filter(|c| hunting && self.rat(c))
                .or_else(|| if hunting { self.quarry(turret) } else { None });
            if let Some(target) = pick.filter(|c| self.range(c.id).is_some_and(|d| d < 82_000.)) {
                if let Some(reason) = self.risk(&target) {
                    let waiting_for_help =
                        matches!(reason, "no cover" | "route guarded" | "too much opposition")
                            && self.w.settings.clustered
                            && self.c.sight.incoming.is_empty()
                            && !self.taking_fire()
                            && !self.unsafe_worksite(None);
                    if settings.cooperation
                        && elapsed < wing::requests::WINDOW
                        && waiting_for_help
                        && let Some(coming) = self.call_for_help(&target, at)
                        && (coming || elapsed < wing::requests::OFFERS)
                    {
                        self.record.activity(if coming {
                            "Waiting for a nearby patrol"
                        } else {
                            "Checking the belt for cover"
                        });
                        return Ok(900);
                    }
                    // Strong groups remain at the belt. Rechecking them every
                    // few minutes can leave a patrol circling one system forever.
                    if matches!(reason, "no cover" | "route guarded" | "too much opposition") {
                        self.share_search(&target, at);
                    }
                    if reason == "patrol moving on" {
                        self.stand_down();
                        self.memory.work.turn = self.memory.work.turn.wrapping_add(1);
                    } else {
                        // A lone pilot lacking escort does not invalidate a
                        // different, better-supported patrol's current fight.
                        let (seconds, shared) = match reason {
                            "no cover" => (240, false),
                            "route guarded" | "too much opposition" => (480, false),
                            _ => (2100, true),
                        };
                        self.avoid_belt(seconds, shared);
                    }
                    self.memory.work.skipped = self.memory.work.skipped.saturating_add(1);
                    if reason != "patrol moving on" {
                        self.record.event(format!(
                            "Avoiding {} · {reason}",
                            self.w.chart.name(target.ty)
                        ));
                    } else if self.memory.work.skipped % 8 == 4 && !self.memory.work.earning_trip {
                        self.record
                            .event("Moving on after the patrol reported an unsafe belt");
                    }
                    if self.taking_fire() || !self.c.sight.incoming.is_empty() {
                        // Losing cover under fire ends the trip. A fresh
                        // belt is only an option while we can leave safely.
                        self.withdraw_to_station(reason).await?;
                        return Ok(300);
                    }
                    if self.memory.work.due_back_at_market(at) {
                        self.record
                            .event("Leaving the patrol to check market orders");
                        self.return_to_station();
                        return Ok(500);
                    }
                    if self.memory.work.circuit.extra != 0 {
                        self.return_to_station();
                        return Ok(500);
                    }
                    self.memory.work.leg();
                    let next = self
                        .goal()
                        .filter(|next| Some(*next) != self.memory.helm.course);
                    self.memory.helm.course = if self.memory.work.skipped >= 24 {
                        self.memory.work.skipped = 0;
                        self.memory.work.stay_safe_until = now() + 150;
                        self.haven()
                    } else {
                        if next.is_some_and(|d| d.system != self.c.session.system) {
                            self.memory.work.group_ready = false;
                        }
                        next.or_else(|| self.haven())
                    };
                    return Ok(500);
                }
                if self.memory.work.target != target.id {
                    self.memory.work.skipped = 0;
                    self.record
                        .event(format!("Pursuing {}", self.w.chart.name(target.ty)));
                }
                return self.pursue(turret, target).await;
            }
        }
        if (settings.salvage || settings.looting)
            && let Some(c) = self.c.sight.nearest(|c| {
                self.legal_wreck(c)
                    && (settings.looting && !c.empty
                        || settings.salvage && self.fit.salvager.is_some())
                    && !self.memory.work.loot.contains(&c.id)
            })
            && self.range(c.id).is_some_and(|d| d < 80_000.)
        {
            return self.collect(c).await;
        }
        if elapsed
            > if self.duty() == Career::Scout && settings.gate_camps {
                600
            } else {
                35
            }
        {
            if self.memory.work.circuit.extra != 0
                || self.memory.work.turn % 5 == 4
                || self.duty() == Career::Scout && settings.gate_camps
            {
                self.memory.work.turn = self.memory.work.turn.wrapping_add(1);
                self.return_to_station();
            } else {
                self.next_belt();
            }
        } else {
            self.record.activity(if self.duty() == Career::Scout {
                "On watch"
            } else {
                "Searching the belt"
            });
        }
        Ok(2000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn long_flight_does_not_expire_a_rookies_first_lock_or_extend_a_losing_fight() {
        let mut flight = Closing {
            started: 100,
            exposed: None,
        };
        assert!(!flight.stalled(251, false, false, 100));
        assert!(!flight.stalled(252, true, false, 100));
        assert!(!flight.stalled(297, true, false, 100));
        assert!(flight.stalled(298, true, false, 100));
        assert!(!flight.stalled(297, true, true, 283));
        assert!(flight.stalled(309, true, true, 283));
        assert!(flight.stalled(521, false, false, 500));
    }
    #[test]
    fn only_npc_combat_requests_an_automatic_repeat() {
        assert_eq!(attack_repeats(false), 0);
        assert_eq!(attack_repeats(true), 1000);
    }
    #[test]
    fn only_a_known_empty_ship_can_make_two_extra_local_legs_before_the_same_deadline() {
        let start = Circuit::departure(41, 18);
        assert!(Circuit::default().extend(41, 18, 8, 100).is_none());
        let one = start.extend(41, 18, 8, 100).unwrap();
        assert!(one.extend(41, 19, 8, 200).is_none()); // cargo changed
        assert!(one.extend(42, 18, 8, 200).is_none()); // different ship
        assert!(one.extend(41, 18, 9, 200).is_none()); // other system
        assert!(one.extend(41, 18, 8, 700).is_none());
        let two = one.extend(41, 18, 8, 360).unwrap();
        assert!(two.current(41, 18, 8, 540));
        assert!(!two.current(41, 18, 8, 700));
        assert!(two.extend(41, 18, 8, 540).is_none());
    }

    #[test]
    fn a_circuit_survives_leg_reset_but_not_reconnection_or_another_station_visit() {
        let mut w = Work {
            circuit: Circuit::departure(41, 18).extend(41, 18, 8, 100).unwrap(),
            target: 77,
            firing: 120,
            missing_since: 120,
            group_ready: true,
            ..Default::default()
        };
        w.leg();
        assert_eq!((w.target, w.firing, w.missing_since), (0, 0, 0));
        assert!(w.group_ready);
        assert_eq!(w.circuit.extra, 1);
        w.reconnect();
        assert!(!w.circuit.current(41, 18, 8, 121));
        assert!(!w.group_ready);
        let fresh = Circuit::departure(41, 20);
        assert_eq!(fresh.extra, 0);
    }

    #[test]
    fn another_belt_requires_known_health_and_a_different_local_destination() {
        let mut fit = Fit::default();
        assert!(!rested(&fit, None));
        assert!(!rested(&fit, Some([0.75, 1., 1.])));
        assert!(!rested(&fit, Some([1., 0.98, 1.])));
        assert!(!rested(&fit, Some([1., 1., 0.98])));
        assert!(rested(&fit, Some([0.94, 1., 1.])));
        fit.damaged = true;
        assert!(!rested(&fit, Some([1., 1., 1.])));
        let allowed = |system, place| local_leg(Destination { system, place }, 10, 21);
        assert!(allowed(10, Place::Belt(22)));
        assert!(!allowed(10, Place::Belt(21)));
        assert!(!allowed(11, Place::Belt(22)));
        assert!(!allowed(10, Place::Station(22)));
    }

    #[test]
    fn a_regenerating_shield_does_not_hide_structural_damage() {
        assert_eq!(integrity([0.12, 0., 0.3]), ("hull", 0.3));
        assert_eq!(integrity([0.13, 0.6, 1.]), ("armor", 0.6));
        assert_eq!(integrity([0.91, 1., 1.]), ("shield", 0.91));
    }
    #[test]
    fn pickup_window_never_extends_a_dangerous_fight() {
        let hp = [0., 0.71, 1.];
        assert!(safe_to_recover(hp, 5, false));
        assert!(!safe_to_recover(hp, 19, false));
        assert!(!safe_to_recover(hp, 2, true));
        assert!(!safe_to_recover([0., 0.4, 1.], 4, false));
        assert!(!safe_to_recover([0., 0.71, 0.95], 4, false));
    }
}

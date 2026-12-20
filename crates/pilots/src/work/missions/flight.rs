use super::*;
use crate::wire::Refused;
mod defence;

#[derive(Default)]
pub(super) struct Flight {
    defence: defence::Defence,
    entered: bool,
    command: u64,
    last_gate: i64,
    quiet: u64,
    next_read: u64,
    observed: u64,
    return_by: u64,
    retries: u8,
    #[cfg(feature = "day-test")]
    fire: Option<crate::sight::Fire>,
    #[cfg(feature = "day-test")]
    paired: bool,
}

fn close_to(me: &Contact, at: [f64; 3]) -> bool {
    let [x, y, z] = std::array::from_fn(|i| me.pos[i] - at[i]);
    x * x + y * y + z * z <= 200_000.0_f64.powi(2)
}
fn must_withdraw([shield, armor, hull]: [f64; 3], fast: bool, plated: bool) -> bool {
    if hull < 0.98 {
        return true;
    }
    // The armor plate and station repair bill are part of the plan. A
    // rapid loss of the small shield on a plated ship alone says little
    // about the time available to align. Leave a generous armor reserve.
    if plated {
        armor < if fast { 0.88 } else { 0.63 }
    } else {
        armor < 0.92 || (fast && shield < 0.38)
    }
}

fn engagement_cost(distance: f64, reach: f64, hit_points: f64, attacking: bool) -> i64 {
    // Avoid a long approach under fire when a lighter guard is already
    // in reach. These are public type attributes and visible distances.
    let close = (distance - reach).max(0.) / 300.;
    let work = hit_points.max(1.) / 10.;
    ((close + work) * if attacking { 8. } else { 10. }) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plated_ships_use_armor_and_leave_before_structure_damage() {
        assert!(!must_withdraw([0., 1., 1.], true, true));
        assert!(must_withdraw([0., 0.87, 1.], true, true));
        assert!(!must_withdraw([0., 0.84, 1.], false, true));
        assert!(must_withdraw([0., 0.62, 1.], false, true));
        assert!(must_withdraw([0.2, 1., 1.], true, false));
        assert!(must_withdraw([1., 1., 0.95], false, true));
    }
    #[test]
    fn drop_light_nearby_guards_before_chasing_a_heavy_one() {
        let close = engagement_cost(4000., 5000., 80., false);
        assert!(close < engagement_cost(3400., 5000., 360., true));
        assert!(close < engagement_cost(15000., 5000., 80., true));
    }
}
fn enemy(c: &Contact, map: &Catalog) -> bool {
    !c.hidden
        && c.character == 0
        // A faction-owned overseer's structure is scenery for a ship
        // objective. Its name also starts with "Deadspace" in the SDE.
        && map.types.get(&c.ty).is_some_and(|k|
            !matches!(k.group, 319 | 494 | 495 | 496) && (k.deadspace || k.rat))
        && map
            .npc_factions
            .get(&c.owner)
            .is_some_and(|id| planning::pirate(*id))
}

impl Pilot<'_> {
    pub(in crate::work) fn on_mission_grid(&self) -> bool {
        let Some(job) = self.memory.work.missions.job else {
            return false;
        };
        self.w.settings.security_missions
            && job.accepted
            && !job.agent.freight
            && self.c.session.system == job.agent.system
            && self.c.session.station == 0
            && self
                .memory
                .helm
                .course
                .is_some_and(|d| d.place == Place::Mission(job.agent.id))
    }
    pub(in crate::work) fn mission_enemy(&self, c: &Contact) -> bool {
        self.on_mission_grid() && enemy(c, &self.w.chart)
    }
    pub(in crate::work) fn mission_retreat(&self, fast: bool) -> Option<&'static str> {
        if !self.on_mission_grid() {
            return Some("assignment changed");
        }
        if self.taking_fire()
            && self
                .c
                .sight
                .aggressor
                .and_then(|(id, _)| self.visible(id))
                .is_some_and(|c| c.character > 0 && c.character != self.c.session.character)
        {
            return Some("another pilot opened fire");
        }
        if let Some(hp) = self.c.sight.damage
            && must_withdraw(
                hp,
                fast,
                self.fit.equipment.iter().any(|m| m.online && m.ty == 1302),
            )
        {
            return Some("mission damage");
        }
        None
    }
    pub(in crate::work) fn failed_sortie(&mut self) {
        #[cfg(feature = "day-test")]
        self.measure_sortie(false);
        let s = &mut self.memory.work.missions;
        s.attempts = s.attempts.saturating_add(1);
        s.retry = now() + 90;
    }
    // Owner diagnostics only. A trip ends on confirmed objective completion
    // or withdrawal. Payment remains a separate agent conversation.
    #[cfg(feature = "day-test")]
    fn measure_sortie(&mut self, clear: bool) {
        let state = &mut self.memory.work.missions;
        let Some(job) = state.job else { return };
        let Some(start) = state.flight.fire.take() else {
            return;
        };
        let end = self.c.sight.fire;
        let hull = self.fit.ty;
        let level = job.agent.level;
        let guns = self
            .fit
            .guns
            .iter()
            .filter(|m| planning::ready_gun(m))
            .count();
        let mut row = self.record.row();
        let groups = &mut row.sorties;
        let idx = groups
            .iter()
            .position(|g| (g.hull, g.level, g.guns) == (hull, level, guns))
            .unwrap_or_else(|| {
                groups.push(crate::overview::Sorties {
                    hull,
                    level,
                    guns,
                    ..Default::default()
                });
                groups.len() - 1
            });
        let group = &mut groups[idx];
        group.trips += 1;
        group.clear += u64::from(clear);
        group.paired += u64::from(state.flight.paired);
        group.boosts += state.flight.defence.boosts;
        group.burns += state.flight.defence.burns;
        group.orbits += state.flight.defence.orbits;
        group.shots += end.shots.saturating_sub(start.shots);
        group.hits += end.hits.saturating_sub(start.hits);
        group.dealt += (end.dealt - start.dealt).round() as u64;
        group.received += (end.received - start.received).round() as u64;
    }
    fn home_from_mission(&mut self, job: Job) {
        self.stand_down();
        self.memory.work.leg();
        self.memory.helm.course = Some(job.agent.port());
        self.record
            .activity(format!("Returning to L{} agent", job.agent.level));
    }
    async fn engage_guard(&mut self, job: Job, target: Contact) -> Result<u64> {
        let now = now();
        if target.id == self.memory.work.target
            && now.saturating_sub(self.memory.work.last_progress) > 180
        {
            self.failed_sortie();
            self.record
                .event("Breaking off · unable to damage the target");
            self.home_from_mission(job);
            return Ok(400);
        }
        let Some(main) = self
            .fit
            .guns
            .iter()
            .filter(|m| planning::ready_gun(m))
            .max_by_key(|m| (!matches!(m.ty, 3634 | 3636 | 3638 | 3640), m.range as i64))
            .copied()
        else {
            self.failed_sortie();
            self.home_from_mission(job);
            return Ok(500);
        };
        let closing = self
            .range(target.id)
            .is_some_and(|d| d > main.range + main.falloff + 2500.);
        self.support_cycle(closing).await?;
        if self.seek_safety().await?
            || self.record.interrupted()
            || self.visible(target.id).is_none()
        {
            return Ok(350);
        }
        let delay = self.pursue(main, target).await?;
        if self.on_mission_grid()
            && self.memory.work.firing > 0
            && self.c.sight.targets.contains(&target.id)
        {
            for index in 0..self.fit.guns.len() {
                let gun = self.fit.guns[index];
                if gun.id == main.id
                    || !planning::ready_gun(&gun)
                    || self.c.sight.active.contains(&gun.id)
                    || self
                        .range(target.id)
                        .is_none_or(|d| d > gun.range + gun.falloff)
                {
                    continue;
                }
                if !self.on_mission_grid()
                    || self.record.interrupted()
                    || !self.c.sight.targets.contains(&target.id)
                {
                    break;
                }
                if let Some(effect) = gun.effect {
                    self.operate(gun, effect, target.id, 1000).await?;
                }
            }
            self.orbit_guard(main, target.id).await?;
        }
        Ok(delay)
    }
    async fn mission_loot(&mut self, job: Job) -> Result<u64> {
        let at = now();
        let s = &mut self.memory.work.missions.flight;
        if s.return_by == 0 {
            s.return_by = at + 55;
        }
        if self.w.settings.looting
            && at < s.return_by
            && !self.taking_fire()
            && self.c.sight.incoming.is_empty()
            && let Some(me) = self.c.sight.me()
            && let Some(wreck) = self
                .c
                .sight
                .contacts
                .values()
                .filter(|c| {
                    c.owner == self.c.session.character
                        && c.group == 186
                        && !c.empty
                        && !c.hidden
                        && !self.memory.work.loot.contains(&c.id)
                        && me.distance(c) < 9500.
                })
                .min_by_key(|c| me.distance(c) as i64)
                .copied()
        {
            return self.collect(wreck).await;
        }
        self.home_from_mission(job);
        Ok(350)
    }
    pub(in crate::work) async fn fly_mission(&mut self) -> Result<u64> {
        let Some(job) = self
            .memory
            .work
            .missions
            .job
            .filter(|_| self.on_mission_grid())
        else {
            self.return_to_station();
            return Ok(500);
        };
        #[cfg(feature = "day-test")]
        if !job.complete {
            let s = &mut self.memory.work.missions.flight;
            s.fire.get_or_insert(self.c.sight.fire);
            if !s.paired {
                s.paired = self
                    .fit
                    .guns
                    .iter()
                    .filter(|g| self.c.sight.active.contains(&g.id))
                    .take(2)
                    .count()
                    == 2;
            }
        }
        if job.complete {
            return self.mission_loot(job).await;
        }
        let at = now();
        let Some(me) = self.c.sight.me().copied().filter(|me| !me.warping) else {
            return Ok(750);
        };
        let mut gate = None;
        let mut target = None;
        let mut priority = (true, true, i64::MAX, i64::MAX);
        let reach = self
            .fit
            .guns
            .iter()
            .filter(|m| planning::ready_gun(m))
            .map(|m| m.range + m.falloff * 0.6)
            .fold(0., f64::max);
        for c in self
            .c
            .sight
            .contacts
            .values()
            .filter(|c| !c.hidden && c.id != me.id)
        {
            if me.distance(c) > 180_000. {
                continue;
            }
            if c.group == 366
                || self
                    .w
                    .chart
                    .types
                    .get(&c.ty)
                    .is_some_and(|k| k.group == 366)
            {
                if gate.is_none_or(|other: Contact| me.distance(c) < me.distance(&other)) {
                    gate = Some(*c);
                }
                continue;
            }
            if !enemy(c, &self.w.chart) {
                continue;
            }
            let emplacement = self
                .w
                .chart
                .types
                .get(&c.ty)
                .is_some_and(|k| k.group == 383);
            // Ships are objectives. A battery matters when shooting or
            // pinning the pilot, not when it is out of range and silent.
            let attacking = self.c.sight.incoming.contains(&c.id)
                || self
                    .c
                    .sight
                    .aggressor
                    .is_some_and(|(id, t)| id == c.id && at.saturating_sub(t) < 8);
            if emplacement && !attacking {
                continue;
            }
            let hp = self.w.chart.types.get(&c.ty).map_or(100., |k| k.hit_points);
            let rank = (
                self.memory.work.target != c.id || self.memory.work.firing == 0,
                emplacement,
                engagement_cost(me.distance(c), reach, hp, attacking),
                c.id,
            );
            if rank < priority {
                priority = rank;
                target = Some(*c);
            }
        }
        let s = &mut self.memory.work.missions.flight;
        if target.is_some() || gate.is_some() || job.entry.is_some_and(|pos| close_to(&me, pos)) {
            s.entered = true;
        }
        if !s.entered {
            if at < s.command {
                return Ok(1100);
            }
            if s.retries >= 3 {
                self.failed_sortie();
                self.home_from_mission(job);
                return Ok(1000);
            }
            s.command = at + 90;
            s.retries += 1;
            self.record
                .activity(format!("Warping to L{} Security", job.agent.level));
            self.c
                .agent(
                    job.agent.id,
                    "WarpToLocation",
                    vec![tag("dungeon"), I(0), F(0.), B(false), Nil],
                )
                .await?;
            return Ok(1000);
        }
        if let Some(t) = target
            && !priority.1
        {
            s.quiet = 0;
            s.retries = 0;
            return self.engage_guard(job, t).await;
        }
        if s.quiet == 0 {
            s.quiet = at
        }
        let quiet = at.saturating_sub(s.quiet);
        if s.next_read <= at && (s.observed != self.c.sight.mission_change || quiet >= 7) {
            s.next_read = at + 10;
            s.observed = self.c.sight.mission_change;
            let current = agency::objective(self.c, job.agent)
                .await?
                .filter(|j| j.accepted && j.ticket == job.ticket);
            self.memory.work.missions.set(current);
            let Some(current) = current else {
                self.home_from_mission(job);
                return Ok(300);
            };
            if current.complete {
                #[cfg(feature = "day-test")]
                self.measure_sortie(true);
                self.record
                    .event(format!("L{} Security · objectives clear", job.agent.level));
                return self.mission_loot(current).await;
            }
        }
        if let Some(t) = target
            && gate.is_none()
            && quiet > 8
        {
            return self.engage_guard(job, t).await;
        }
        if quiet < 8 {
            self.record.activity("Watching for reinforcements");
            return Ok(1000);
        }
        let s = &mut self.memory.work.missions.flight;
        if let Some(g) = gate {
            if s.last_gate == g.id && at < s.command {
                return Ok(1000);
            }
            if g.id != s.last_gate {
                s.retries = 0;
            }
            if s.retries >= 3 || quiet > 720 {
                self.failed_sortie();
                self.home_from_mission(job);
                return Ok(600);
            }
            self.record.activity("Approaching acceleration gate");
            if self.approach(g.id, 1800., false).await? && !self.record.interrupted() {
                let s = &mut self.memory.work.missions.flight;
                s.last_gate = g.id;
                s.command = now() + 40;
                s.retries += 1;
                s.quiet = 0;
                match self
                    .c
                    .service("keeper", "ActivateAccelerationGate", vec![I(g.id)])
                    .await
                {
                    Ok(_) => self.record.event("Taking acceleration gate"),
                    Err(e) if e.downcast_ref::<Refused>().is_some() => {
                        self.record.activity("Waiting for gate clearance")
                    }
                    Err(e) => return Err(e),
                }
            }
        } else if quiet >= 60 {
            s.entered = false;
            s.quiet = 0;
            s.retries += 1;
            if s.retries >= 3 {
                self.failed_sortie();
                self.home_from_mission(job);
            } else {
                self.resync().await?
            }
        }
        Ok(1050)
    }
}

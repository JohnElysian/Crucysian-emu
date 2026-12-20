use super::*;
use crate::inventory::wallet;
use agency::{
    ACCEPT, COMPLETE, CONFIRM, DECLINE, QUIT, REMOTE, REQUEST, Shipment, decline_delay, objective,
    talk,
};

// The objective volume covers the complete manifest. Never divide a single
// item, round up a fractional unit, or count unrelated stock as an issued parcel.
fn leg_size(quantity: i64, volume: f64, free: f64) -> i64 {
    if quantity <= 0 || !volume.is_finite() || volume <= 0. || !free.is_finite() || free <= 0. {
        return 0;
    }
    (((free + 1e-6) * quantity as f64 / volume).floor() as i64).min(quantity)
}

fn fits(load: Shipment, hold: &[Item], capacity: f64, map: &Catalog) -> bool {
    units(hold, load.ty) == 0
        && leg_size(load.quantity, load.volume, capacity - used(hold, map))
            >= load.quantity / 2 + load.quantity % 2
}

#[test]
fn reserve_whole_parcels_for_at_most_two_trips() {
    assert_eq!(leg_size(5, 400., 250.), 3);
    assert_eq!(leg_size(5, 400., 239.), 2);
    assert_eq!(leg_size(1, 400., 250.), 0);
    assert_eq!(leg_size(2, 400., 199.99), 0);
    assert_eq!(leg_size(2, 400., 200.), 1);
    assert_eq!(leg_size(2, 400., 500.), 2);
    assert_eq!(leg_size(1, f64::NAN, 999.), 0);
}

impl Pilot<'_> {
    pub(super) async fn request_work(&mut self, a: Agent) -> Result<()> {
        let mut menu = talk(self.c, a, None).await?;
        if let Some(key) = menu.button(REQUEST) {
            self.memory.work.missions.deferred.remove(&a.id);
            menu = talk(self.c, a, Some(key)).await?;
        }
        let Some(key) = menu.button(ACCEPT) else {
            if menu.button(QUIT).is_some() || menu.button(COMPLETE).is_some() {
                self.memory.work.missions.known = false;
            } else {
                self.memory.work.missions.skip(a, 900);
            }
            return Ok(());
        };
        let Some(offer) = objective(self.c, a).await? else {
            self.memory.work.missions.skip(a, 300);
            return Ok(());
        };
        if offer.accepted {
            self.memory.work.missions.set(Some(offer));
            return Ok(());
        }
        let valid = if let Some(load) = offer.cargo {
            self.delivery_route(load.port)
                && fits(
                    load,
                    &Container::Ship.list(self.c).await?,
                    self.fit.capacity,
                    &self.w.chart,
                )
        } else {
            self.ready_for(a)
                && (!self.rookie() || offer.progress.is_none_or(|(_, total)| total <= 4))
        };
        if !valid {
            let mut declined = false;
            let cooldown = decline_delay(self.c, offer).await?;
            if let Some(no) = menu.button(DECLINE)
                && cooldown == Some(0)
            {
                declined = talk(self.c, a, Some(no)).await?.removed;
            }
            // A second immediate decline costs standings. A deferred offer
            // can be reconsidered after an upgrade or the cooldown.
            let state = &mut self.memory.work.missions;
            if declined {
                state.deferred.remove(&a.id);
                state.skip(a, 300);
            } else {
                state.deferred.insert(
                    a.id,
                    (
                        now() + cooldown.unwrap_or(4 * 3600),
                        offer.cargo.map_or(0., |load| load.volume),
                    ),
                );
                state.skip(a, 120);
            }
            // Give the pilot one more station visit before the next belt trip.
            if state.deferred.len() < 8 {
                state.next = 0;
            }
            self.record.event(format!(
                "{} L{} {} · checking other agents",
                if declined { "Declined" } else { "Deferred" },
                a.level,
                a.label()
            ));
            return Ok(());
        }
        if self.record.interrupted() || self.memory.end_shift {
            return Ok(());
        }
        // If an answer is lost, the next turn must recover from the journal.
        self.memory.work.missions.known = false;
        let _reply = talk(self.c, a, Some(key)).await?;
        let Some(job) = objective(self.c, a)
            .await?
            .filter(|j| j.accepted && j.ticket == offer.ticket)
        else {
            self.memory.work.missions.skip(a, 600);
            return Ok(());
        };
        self.memory.work.missions.set(Some(job));
        self.record.event(format!(
            "Accepted L{} {} · {:.0} ISK + {} LP",
            a.level,
            a.label(),
            job.reward,
            job.lp
        ));
        if job.cargo.is_none()
            && let Some(dest) = self.mission_course()
        {
            self.launch(dest).await?;
        }
        Ok(())
    }

    async fn turn_in(&mut self, job: Job) -> Result<()> {
        let a = job.agent;
        let menu = talk(self.c, a, None).await?;
        let Some(key) = menu.button(REMOTE).or_else(|| menu.button(COMPLETE)) else {
            self.memory.work.missions.known = false;
            return Ok(());
        };
        self.memory.work.missions.known = false;
        let answer = talk(self.c, a, Some(key)).await?;
        if !answer.paid {
            return Ok(());
        }
        let state = &mut self.memory.work.missions;
        state.set(None);
        state.refresh = 0;
        state.delivered += 1;
        if (state.delivered + self.slot).is_multiple_of(5)
            && (a.freight && self.w.settings.hauling || !a.freight && self.w.settings.ratting)
        {
            state.next = now() + 240;
        } else {
            state.next = 0
        }
        self.memory.work.check_empty_hold = 0;
        self.memory.work.next_fit = 0;
        self.memory.work.market_wait = None;
        self.memory.work.turn = self.memory.work.turn.wrapping_add(1);
        {
            let mut row = self.record.row();
            if a.freight {
                row.distribution_completed += 1
            } else {
                row.security_completed += 1
            }
            row.highest_mission = row.highest_mission.max(a.level);
            row.mission_lp = row.mission_lp.saturating_add(job.lp);
        }
        self.record
            .event(format!("Paid L{} {} · {} LP", a.level, a.label(), job.lp));
        // Rely on the posted balance for bonuses, tax and other activity.
        wallet(self.c, self.record).await?;
        Ok(())
    }

    pub(super) async fn abandon(&mut self, job: Job, reason: &str) -> Result<()> {
        let a = job.agent;
        let menu = talk(self.c, a, None).await?;
        self.memory.work.missions.known = false;
        if let Some(quit) = menu.button(QUIT)
            && let Some(yes) = talk(self.c, a, Some(quit)).await?.button(CONFIRM)
            && talk(self.c, a, Some(yes)).await?.removed
        {
            let state = &mut self.memory.work.missions;
            state.skip(a, 4 * 3600);
            state.refresh = 0;
            if !a.freight {
                state.combat_after = now() + 3600;
            }
            self.record
                .event(format!("Stopped L{} {} · {reason}", a.level, a.label()));
        }
        Ok(())
    }

    async fn take_freight(&mut self, job: Job, load: Shipment) -> Result<()> {
        let station = self.c.session.station;
        let mut hold = Container::Ship.list(self.c).await?;
        // Both the hangar and the hold can contain multiple stacks. Only
        // take the manifest quantity. The agent confirms the actual load.
        let stock = Container::Hangar.list(self.c).await?;
        let aboard = units(&hold, load.ty);
        let (verified, stored) = load.split.unwrap_or((aboard, 0));
        let remaining = load.quantity - stored - verified;
        if verified != aboard || remaining <= 0 {
            self.memory.work.missions.known = false;
            self.memory.work.missions.retry = now() + 20;
            return Ok(());
        }
        if units(&stock, load.ty) < remaining {
            self.abandon(job, "cargo missing after a loss").await?;
            return Ok(());
        }
        let free = self.fit.capacity - used(&hold, &self.w.chart);
        let mut missing = remaining.min(leg_size(load.quantity, load.volume, free));
        if (missing == 0 && aboard == 0) || (missing < remaining && load.split.is_none()) {
            hold.retain(|i| i.ty != load.ty);
            if hold.is_empty() {
                self.abandon(job, "replacement ship has too little room")
                    .await?;
            } else {
                self.unload(&hold).await?;
            }
            return Ok(());
        }
        for item in stock.iter().filter(|i| i.ty == load.ty) {
            if missing <= 0 || self.record.interrupted() {
                break;
            }
            let n = missing.min(item.quantity);
            Container::Ship
                .add(self.c, item.id, station, item.packaged.then_some(n))
                .await?;
            missing -= n;
        }
        let current = objective(self.c, job.agent)
            .await?
            .filter(|j| j.ticket == job.ticket && j.accepted);
        self.memory.work.missions.set(current);
        let aboard = current.and_then(|j| j.cargo).map_or(0, |c| {
            if c.loaded {
                load.quantity - stored
            } else {
                c.split.map_or(0, |s| s.0)
            }
        });
        if aboard > 0 && !self.record.interrupted() {
            self.record.event(format!(
                "Loaded {:.1} m³ · bound for {}",
                load.volume * aboard as f64 / load.quantity as f64,
                self.w.chart.system_name(load.port.system)
            ));
            self.launch(load.port).await?;
        } else {
            self.memory.work.missions.retry = now() + 20;
        }
        Ok(())
    }

    async fn deliver_part(
        &mut self,
        job: Job,
        load: Shipment,
        aboard: i64,
        stored: i64,
    ) -> Result<()> {
        let hold = Container::Ship.list(self.c).await?;
        if units(&hold, load.ty) != aboard {
            self.memory.work.missions.known = false;
            self.memory.work.missions.retry = now() + 20;
            return Ok(());
        }
        // A transfer interrupted after any stack must resume from a fresh
        // journal, without posting an ordinary trade receipt for mission goods.
        self.memory.work.missions.known = false;
        let ship = self.c.session.ship;
        for item in hold.iter().filter(|i| i.ty == load.ty && i.flag == 5) {
            if self.record.interrupted() {
                return Ok(());
            }
            Container::Hangar
                .add(
                    self.c,
                    item.id,
                    ship,
                    item.packaged.then_some(item.quantity),
                )
                .await?;
        }
        let next = objective(self.c, job.agent)
            .await?
            .filter(|j| j.ticket == job.ticket && j.accepted);
        self.memory.work.missions.set(next);
        if next.and_then(|j| j.cargo).and_then(|c| c.split) == Some((0, stored + aboard)) {
            self.record.event(format!(
                "Delivered {} of {} units · returning for the balance",
                stored + aboard,
                load.quantity
            ));
            if !self.record.interrupted() {
                self.launch(job.agent.port()).await?;
            }
        } else {
            self.memory.work.missions.retry = now() + 20;
        }
        Ok(())
    }

    pub(in crate::work) async fn mission_arrival(&mut self, arrival: bool) -> Result<Option<u64>> {
        let Some(mut job) = self.memory.work.missions.job else {
            return Ok(None);
        };
        let at = now();
        if self.record.interrupted() || self.memory.end_shift {
            return Ok(Some(1000));
        }
        if arrival || at.saturating_sub(self.memory.work.missions.last_read) > 60 {
            self.record.activity(if job.cargo.is_some() {
                "Checking the delivery manifest"
            } else {
                "Checking mission progress with the agent"
            });
            let current = objective(self.c, job.agent)
                .await?
                .filter(|j| j.ticket == job.ticket && j.accepted);
            self.memory.work.missions.set(current);
            let Some(current) = current else {
                return Ok(None);
            };
            job = current;
        }
        let station = self.c.session.station;
        let issuer = job.agent.station == station;
        let delivery = job
            .cargo
            .is_some_and(|c| c.port.place == Place::Station(station));
        if job.complete && (issuer || delivery) {
            self.record.activity("Completing the agent contract");
            self.turn_in(job).await?;
            return Ok(Some(450));
        }
        if let Some(load) = job.cargo {
            if self.memory.work.missions.retry > at || self.memory.work.stay_safe_until > at {
                self.record.idle("Waiting to resume delivery");
                return Ok(Some(2000));
            }
            if !load.loaded && issuer {
                self.record.activity("Loading mission cargo");
                self.take_freight(job, load).await?;
            } else if let Some((aboard, stored)) = load.split
                && aboard > 0
                && delivery
            {
                self.deliver_part(job, load, aboard, stored).await?;
            } else if (load.loaded || load.split.is_some_and(|(n, _)| n > 0)) && !delivery {
                self.launch(load.port).await?;
            } else if !issuer {
                self.launch(job.agent.port()).await?;
            }
            return Ok(Some(950));
        }
        if job.complete && !issuer {
            self.launch(job.agent.port()).await?;
            return Ok(Some(1000));
        }
        Ok(None)
    }
}

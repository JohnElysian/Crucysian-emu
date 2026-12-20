//! A restart must not put a scout straight back on the same patrol.
//! Reconstruct the rest period from their ordinary personal combat report.
//! An old loss has no effect on this run's recorded loss count.
use super::*;
use crucysian_domain::clock::unix_seconds;
use crucysian_protocol::Value;

fn personal_losses(rows: Node<'_>, character: i64, at: u64) -> Option<Vec<u64>> {
    if character <= 0 || !matches!(rows.value(), Value::List(_)) {
        return None;
    }
    let mut seen = HashSet::new();
    let mut times = Vec::new();
    for entry in rows.items() {
        if entry.int("victimCharacterID") != Some(character) {
            continue;
        }
        let kill = entry.int("killID").filter(|&n| n > 0)?;
        let stamp = entry.int("killTime").filter(|&n| n > 0)?;
        let time = u64::try_from(unix_seconds(stamp as u64)).ok()?;
        if time <= at.saturating_add(5)
            && at.saturating_sub(time) < 4 * 3600
            && seen.insert(kill)
            && entry
                .int("victimShipTypeID")
                .is_some_and(|ty| ty > 0 && ty != 670)
        {
            times.push(time.min(at));
        }
    }
    times.sort_unstable();
    Some(times)
}

impl Work {
    fn restore_losses(&mut self, times: &[u64], at: u64) -> Option<u64> {
        // Apply in chronological order. The earlier report matters for a
        // repeated loss less than two hours before the latest one.
        for &time in times {
            if self.last_loss.is_none_or(|last| time > last) && time <= at {
                self.after_loss(time);
            }
        }
        self.last_loss.filter(|&t| at.saturating_sub(t) < 15 * 60)
    }
    pub(crate) fn patrol_resume(&self, at: u64) -> u64 {
        if self.watch_loss_until > at {
            self.watch_loss_until
        } else {
            0
        }
    }
}

impl Pilot<'_> {
    pub(super) async fn check_recent_losses(&mut self) -> Result<bool> {
        let work = &mut self.memory.work;
        if work.checked_losses
            || self.fit.ty != 670 && !(self.w.settings.pvp && self.career == Career::Scout)
        {
            return Ok(true);
        }
        let now = now();
        if work.next_history > now {
            return Ok(false);
        }
        work.next_history = now + 45;
        let character = self.c.session.character;
        // Combat history is a direct charMgr service call. The bound
        // personal-assets object only handles inventory queries.
        let data = self
            .c
            .service("charMgr", "GetRecentShipKillsAndLosses", vec![I(8), Nil])
            .await?;
        if self.c.session.character != character || self.c.session.station <= 0 {
            return Ok(false);
        }
        let Some(losses) = personal_losses(data.root(), character, now) else {
            self.record.idle("Checking recent loss reports");
            return Ok(false);
        };
        work.checked_losses = true;
        if let Some(time) = work.restore_losses(&losses, now) {
            self.memory.recovery.remember(time);
            work.stay_safe_until = work.stay_safe_until.max(time + 15 * 60);
        }
        if work.patrol_resume(now) > 0 {
            self.record
                .event("Recent ship loss · taking other work before the next patrol");
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::Graph;
    const AT: u64 = 1_797_426_500;
    #[test]
    fn restart_restores_two_losses_once_and_excludes_outgoing_kills_and_old_history() {
        let row = |id: i64, owner: i64, age: u64| {
            Kv(vec![
                ("killID", I(id)),
                ("victimCharacterID", I(owner)),
                ("victimShipTypeID", I(601)),
                (
                    "killTime",
                    I(((AT - age + 11_644_473_600) * 10_000_000) as i64),
                ),
            ])
        };
        let mut g = Graph {
            root: 0,
            nodes: vec![],
        };
        g.root = List(vec![
            row(7, 4, 60),
            row(7, 4, 60),
            row(6, 5, 900),
            row(5, 4, 3945),
            row(3, 4, 15000),
        ])
        .put(&mut g);
        let losses = personal_losses(
            Node {
                g: &g,
                id: g.root,
                t: &[],
            },
            4,
            AT,
        )
        .unwrap();
        assert_eq!(losses, [AT - 3945, AT - 60]);
        let mut w = Work::default();
        assert_eq!(w.restore_losses(&losses, AT), Some(AT - 60));
        let turns = w.turn;
        assert_eq!(w.patrol_resume(AT), AT + 7140);
        assert_eq!(w.restore_losses(&losses, AT + 840), None);
        assert_eq!(w.turn, turns);
        assert_eq!(w.patrol_resume(AT + 7140), 0);
        assert_eq!(Work::default().restore_losses(&[AT - 2300], AT), None);
        let mut single = Work::default();
        single.restore_losses(&[AT - 30, AT - 30], AT);
        assert_eq!(single.patrol_resume(AT), AT + 2670);
    }
}

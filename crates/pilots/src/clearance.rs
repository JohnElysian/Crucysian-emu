//! A pilot's own aggression timers. Times are for scheduling a recheck only.
//! Only an explicit clean reply in the current docked session permits flight.
use crate::{
    pilot::Pilot,
    settings::now,
    wire::{Arg::I, Node},
};
use anyhow::Result;
use crucysian_domain::{
    clock::{FILETIME_SECOND, unix_seconds},
    ids,
};
use crucysian_protocol::Value;
use crucysian_storage::aggression::AGGRESSION_WINDOW;

const WINDOW: u64 = AGGRESSION_WINDOW as u64 / FILETIME_SECOND;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Unknown,
    Clear,
    Checking(u64),
    Held(u64),
}

#[derive(Default)]
pub(crate) struct Clearance {
    revision: u64,
    state: State,
    // A global flag can outlive the battle. A pilot in a ship must
    // recheck before heading home. Local NPC hunting is independent.
    check_route: bool,
}

fn number(node: Node<'_>) -> Option<i64> {
    node.integer()
        .filter(|&v| v > 0 && !matches!(node.value(), Value::Bool(_)))
}

fn exposure(entries: Node<'_>) -> Option<u64> {
    if !matches!(entries.value(), Value::Dict(_)) {
        return None;
    }
    let mut deadline = 0;
    for (owner, stamp) in entries.pairs() {
        let last = number(stamp)? as u64;
        // Ordinary hunting also sets a directed flag against the NPC owner.
        // It is not a global criminal timer or a player retaliation window.
        if !owner.none() {
            let id = number(owner)?;
            if ids::is_npc_corporation(id) {
                continue;
            }
        }
        let end = last.checked_add(AGGRESSION_WINDOW as u64)?;
        let second = u64::try_from(unix_seconds(end.checked_add(FILETIME_SECOND - 1)?)).ok()?;
        deadline = deadline.max(second);
    }
    Some(deadline)
}

impl Clearance {
    pub(crate) fn check_after_combat(&mut self) {
        if !self.check_route {
            self.invalidate();
        }
        self.check_route = true;
    }
    pub(crate) fn port_hold(&self, capsule: bool) -> bool {
        self.check_route && !capsule
    }
    pub fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.state = State::Unknown;
    }

    // A push can take permission away while binding, boarding or queued at
    // the station. An empty push never grants it.
    pub fn observe(&mut self, by_character: Node<'_>, character: i64) {
        if character > 0
            && let Some(inner) = by_character.key(character)
        {
            self.invalidate();
            // A notification can add a restriction. Only a full, current
            // reply can lift one, even when the latest push is empty.
            self.check_route |= inner.pairs().any(|(key, _)| key.none());
            if let Some(end) = exposure(inner).filter(|&end| end > 0) {
                self.state = State::Held(end);
            }
        }
    }

    fn due(&self, at: u64) -> bool {
        match self.state {
            State::Unknown => true,
            State::Clear => false,
            State::Held(until) | State::Checking(until) => at >= until,
        }
    }

    fn reply(&mut self, revision: u64, entries: Node<'_>, at: u64) {
        if revision != self.revision {
            return;
        }
        let deadline = exposure(entries);
        if deadline.is_some() {
            self.check_route = entries.pairs().any(|(key, _)| key.none());
        }
        self.state = match deadline {
            Some(0) => State::Clear,
            // The simulation clock can drift from the Windows clock.
            Some(end) => State::Held(end.clamp(at + 3, at + WINDOW)),
            None => State::Checking(at + 10),
        };
    }

    pub fn ready(&self) -> bool {
        self.state == State::Clear
    }
}

#[derive(Default)]
pub(crate) struct Recovery {
    until: u64,
    reported: bool,
}
impl Recovery {
    pub(crate) fn remember(&mut self, at: u64) {
        self.until = self.until.max(at.saturating_add(WINDOW));
    }
    pub fn lost(&mut self, at: u64) {
        self.until = at + WINDOW;
        self.reported = false;
    }

    pub fn report(&self, status: &Clearance, row: &mut crate::overview::Row, at: u64) {
        row.recovery_until = if self.until > at { self.until } else { 0 };
        row.pvp_recheck_at = match status.state {
            State::Held(end) => end,
            _ => 0,
        };
        row.checking_pvp = matches!(status.state, State::Checking(_));
    }

    fn hold(&self, status: State, at: u64) -> Option<&'static str> {
        match status {
            State::Held(_) => Some("PvP timer · staying docked"),
            _ if self.until > at => Some("Ship loss recovery · staying docked"),
            State::Clear => None,
            _ => Some("Checking PvP timer · staying docked"),
        }
    }
}

impl Pilot<'_> {
    pub(crate) async fn check_aggression(&mut self) -> Result<()> {
        let at = now();
        if self.c.sight.clearance.due(at) {
            let revision = self.c.sight.clearance.revision;
            self.c.sight.clearance.state = State::Checking(at + 10);
            let reply = self
                .c
                .bound(
                    "aggressionMgr",
                    "GetCriminalTimeStamps",
                    vec![I(self.c.session.character)],
                )
                .await?;
            self.c.sight.clearance.reply(revision, reply.root(), now());
        }
        Ok(())
    }
    pub(crate) async fn cleared_to_depart(&mut self) -> Result<bool> {
        let station = self.c.session.station;
        if station <= 0 || self.c.session.ship != self.fit.id || self.fit.ty == 670 {
            return Ok(false);
        }
        self.check_aggression().await?;
        let recovery = &mut self.memory.recovery;
        if let Some(message) = recovery.hold(self.c.sight.clearance.state, now()) {
            if !recovery.reported {
                self.record.event(message);
                recovery.reported = true;
            }
            self.record.idle(message);
            return Ok(false);
        }
        if recovery.reported {
            self.record.event("Recovery complete · PvP timer clear");
            recovery.reported = false;
        }
        Ok(self.c.session.station == station && self.c.session.ship == self.fit.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::Graph;
    const AT: u64 = 1_797_391_000;
    const STAMP: i64 = ((AT + 11_644_473_600) * FILETIME_SECOND) as i64 + 19;

    fn root(g: &Graph) -> Node<'_> {
        Node {
            g,
            id: g.root,
            t: &[],
        }
    }
    fn flags(owner: Value) -> Graph {
        Graph {
            root: 2,
            nodes: vec![owner, Value::Int(STAMP), Value::Dict(vec![(0, 1)])],
        }
    }
    #[test]
    fn replacement_and_reconnect_cannot_release_a_flagged_scout() {
        let global = flags(Value::None);
        let empty = Graph {
            root: 0,
            nodes: vec![Value::Dict(vec![])],
        };
        let mut recovery = Recovery::default();
        recovery.lost(AT + 1);
        for count in [80, 50, 46, 87, 68] {
            let mut c = Clearance::default();
            for i in 0..count {
                let at = AT + 1 + i * 899 / count;
                c.invalidate();
                c.reply(c.revision, root(&global), at);
                assert!(!c.ready() && !c.due(at));
                assert!(recovery.hold(c.state, at).unwrap().contains("PvP timer"));
                assert!(recovery.hold(State::Clear, at).is_some());
            }
            assert!(!c.due(AT + 900));
            assert!(c.due(AT + 901) && !c.ready());
            c.reply(c.revision, root(&global), AT + 901);
            assert!(!c.ready());
            c.reply(c.revision, root(&empty), AT + 904);
            assert!(c.ready() && recovery.hold(c.state, AT + 904).is_none());
        }
    }
    #[test]
    fn notification_during_a_read_beats_old_clear_reply() {
        let mut c = Clearance::default();
        let mut update = flags(Value::Int(90_000_002));
        update
            .nodes
            .extend([Value::Int(90_000_001), Value::Dict(vec![(3, 2)])]);
        update.root = 4;
        let old = c.revision;
        c.observe(root(&update), 90_000_003);
        assert_eq!(old, c.revision);
        c.observe(root(&update), 90_000_001);
        let empty = Graph {
            root: 0,
            nodes: vec![Value::Dict(vec![])],
        };
        c.reply(old, root(&empty), AT);
        assert_eq!(c.state, State::Held(AT + 901));
        c.invalidate();
        assert!(!c.ready() && c.due(AT));
        c.reply(
            c.revision,
            root(&Graph {
                root: 0,
                nodes: vec![Value::None],
            }),
            AT,
        );
        assert!(!c.ready() && !c.due(AT));
        assert_eq!(exposure(root(&flags(Value::Bool(true)))), None);
    }
    #[test]
    fn surviving_scout_holds_the_return_trip_until_a_current_global_check() {
        let mut c = Clearance::default();
        c.check_after_combat();
        assert!(c.port_hold(false) && !c.port_hold(true));
        let old = c.revision;
        let mut push = flags(Value::None);
        push.nodes
            .extend([Value::Int(90_000_001), Value::Dict(vec![(3, 2)])]);
        push.root = 4;
        c.observe(root(&push), 90_000_001);
        let directed = flags(Value::Int(90_000_002));
        c.reply(old, root(&directed), AT + 20);
        assert!(c.port_hold(false));
        c.invalidate();
        assert!(c.port_hold(false));
        c.reply(
            c.revision,
            root(&Graph {
                root: 0,
                nodes: vec![Value::Bool(false)],
            }),
            AT + 100,
        );
        assert!(c.port_hold(false));
        c.reply(c.revision, root(&directed), AT + 150);
        assert!(!c.port_hold(false));
        assert!(!c.ready());
    }
    #[test]
    fn hunting_an_npc_alone_is_not_pvp() {
        let mut npc = flags(Value::Int(1_000_002));
        assert_eq!(exposure(root(&npc)), Some(0));
        npc.nodes.push(Value::None);
        npc.nodes[2] = Value::Dict(vec![(3, 1), (0, 1)]);
        assert_eq!(exposure(root(&npc)), Some(AT + 901));
    }
}

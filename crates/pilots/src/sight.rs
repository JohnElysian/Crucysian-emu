//! What a pilot can see. A solar-system change invalidates every old observation.
//! No entity is taken from another client's private view or the universe tables.
use crate::wire::{Node, Session};
use anyhow::{Context, Result, ensure};
use crucysian_protocol::destiny::{
    MAX_STATE_BALLS, MAX_STATE_BYTES, Mode, StateLimits, decode_state, view_action,
};
use crucysian_simulation::recharge::{ChargedSample, RechargeParameters, SimTime100ns};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, Default)]
pub struct Contact {
    pub id: i64,
    pub ty: i64,
    pub group: i64,
    pub owner: i64,
    pub character: i64,
    pub corp: i64,
    pub alliance: i64,
    pub jump: Option<(i64, i64)>,
    pub empty: bool,
    pub hidden: bool,
    pub abandoned: bool,
    pub launcher: Option<i64>,
    pub warping: bool,
    pub pos: [f64; 3],
    pub radius: f64,
    pub max_speed: f64,
}
impl Contact {
    fn details(&mut self, slim: Node<'_>) {
        self.ty = slim.int("typeID").unwrap_or(0);
        self.owner = slim.int("ownerID").unwrap_or(0);
        self.character = slim.int("charID").unwrap_or(0);
        self.corp = slim.int("corpID").unwrap_or(0);
        self.alliance = slim.int("allianceID").unwrap_or(0);
        self.group = slim.int("groupID").unwrap_or(0);
        self.empty = slim.int("isEmpty") == Some(1);
        self.launcher = slim.int("launcherID");
        self.abandoned = slim
            .get("lootRights")
            .is_some_and(|rights| rights.items().any(Node::none));
        if let Some(j) = slim
            .get("jumps")
            .and_then(|n| n.items().next())
            .and_then(Node::row)
        {
            self.jump = j.int("toCelestialID").zip(j.int("locationID"));
        }
    }
    pub fn distance(&self, other: &Self) -> f64 {
        let [x, y, z] = std::array::from_fn(|i| self.pos[i] - other.pos[i]);
        ((x * x + y * y + z * z).sqrt() - self.radius - other.radius).max(0.)
    }
}
#[derive(Default)]
pub struct Sight {
    pub(crate) clearance: crate::clearance::Clearance,
    motion: Option<crate::motion::Motion>,
    pub contacts: HashMap<i64, Contact>,
    pub revision: u64,
    pub ego: i64,
    pub last_tick: i64,
    pub targets: HashSet<i64>,
    pub incoming: HashSet<i64>,
    pub active: HashSet<i64>,
    // Only ships that fitted active defences need capacitor deltas.
    capacitor: Option<(i64, ChargedSample)>,
    pub damage: Option<[f64; 3]>,
    pub opponent: Option<(i64, [f64; 3])>,
    // Session totals survive a gate transition. The day-test takes a
    // difference per trip without storing packets or writing a combat log.
    #[cfg(feature = "day-test")]
    pub fire: Fire,
    pub inventory_change: u64,
    pub mission_change: u64,
    pub wallet: Option<f64>,
    pub market_change: u64,
    /// Server FILETIME for the next level, or zero to reconcile a stopped or
    /// finished queue. Slot-level changes persist across station transitions.
    pub training_update: Option<i64>,
    pub last_problem: Option<String>,
    pub last_cycle_ms: Option<f64>,
    pub unread_chat: u32,
    pub scan: Option<(i64, Vec<(i64, i64)>)>,
    pub aggressor: Option<(i64, u64)>,
}
#[cfg(feature = "day-test")]
#[derive(Clone, Copy, Default)]
pub(crate) struct Fire {
    pub shots: u64,
    pub hits: u64,
    pub dealt: f64,
    pub received: f64,
}
#[cfg(feature = "day-test")]
impl Fire {
    fn observe(&mut self, outgoing: bool, amount: f64) {
        if outgoing {
            self.shots += 1;
            self.hits += u64::from(amount > 0.);
            self.dealt += amount;
        } else {
            self.received += amount;
        }
    }
}
#[cfg(all(test, feature = "day-test"))]
#[test]
fn sortie_fire_keeps_misses_and_separates_incoming_damage() {
    let mut fire = Fire::default();
    fire.observe(true, 0.);
    fire.observe(true, 7.5);
    fire.observe(false, 11.);
    assert_eq!(
        (fire.shots, fire.hits, fire.dealt, fire.received),
        (2, 1, 7.5, 11.)
    );
}
#[test]
fn capacitor_uses_only_the_active_ships_current_charge_and_can_stop_watching() {
    use crate::wire::Arg::*;
    use crucysian_protocol::Graph;
    let mut sight = Sight::default();
    let mut session = Session::default();
    session.character = 9;
    session.ship = 42;
    assert!(!sight.watches("OnModuleAttributeChanges"));
    sight.observe_capacitor(42, Some((86., 100., 120_000.)));
    assert!(sight.watches("OnModuleAttributeChanges"));
    assert!(sight.capacitor(43).is_none());
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let delta = |owner, ship, attr, value| {
        Tuple(vec![
            Nil,
            I(owner),
            I(ship),
            I(attr),
            I(1),
            F(value),
            F(86.),
        ])
    };
    g.root = Tuple(vec![List(vec![
        delta(9, 42, 18, 41.),
        delta(9, 43, 18, 8.),
        delta(9, 42, 264, 1000.),
        delta(2, 42, 18, 6.),
    ])])
    .put(&mut g);
    sight
        .receive(
            "OnModuleAttributeChanges",
            Node {
                g: &g,
                id: g.root,
                t: &[],
            },
            &session,
        )
        .unwrap();
    let (value, maximum) = sight.capacitor(42).unwrap();
    assert_eq!(maximum, 100.);
    assert!((41.0..42.0).contains(&value));
    sight.observe_capacitor(43, None);
    assert!(!sight.watches("OnModuleAttributeChanges"));
    assert!(sight.capacitor(42).is_none());
    sight.observe_capacitor(43, Some((90., 100., 0.)));
    assert!(sight.capacitor(43).is_none());
}
impl Sight {
    pub fn transition(&mut self) {
        self.clearance.invalidate();
        self.motion = None;
        self.contacts.clear();
        self.ego = 0;
        self.last_tick = 0;
        self.targets.clear();
        self.incoming.clear();
        self.active.clear();
        self.damage = None;
        self.opponent = None;
        self.last_problem = None;
        self.last_cycle_ms = None;
        self.scan = None;
        self.aggressor = None;
    }
    pub fn me(&self) -> Option<&Contact> {
        self.contacts.get(&self.ego)
    }
    pub fn advance(&mut self, tick: Option<i32>) {
        if let Some(m) = self.motion.as_mut()
            && let Some(me) = self.contacts.get_mut(&self.ego)
            && !m.advance(tick, me)
        {
            // Navigation already asks for a fresh grid when our ship is
            // missing. Keep the session, incoming fire and real locks.
            self.motion = None;
            self.contacts.remove(&self.ego);
        }
    }
    pub fn nearest(&self, filter: impl Fn(&Contact) -> bool) -> Option<Contact> {
        let me = self.me()?;
        self.contacts
            .values()
            .filter(|item| item.id != self.ego && !item.hidden && filter(item))
            .min_by(|a, b| {
                me.distance(a)
                    .total_cmp(&me.distance(b))
                    .then(a.id.cmp(&b.id))
            })
            .copied()
    }
    pub fn watches(&self, name: &str) -> bool {
        if name == "OnModuleAttributeChanges" {
            return self.capacitor.is_some();
        }
        matches!(
            name,
            "DoDestinyUpdate"
                | "OnAgentMissionChange"
                | "OnAggressionChange"
                | "OnGodmaShipEffect"
                | "OnTarget"
                | "OnAccountChange"
                | "OnDamageStateChange"
                | "OnRemoteMessage"
                | "OnItemsChanged"
                | "OnItemChange"
                | "OnOwnOrderChanged"
                | "OnSkillStartTraining"
                | "OnSkillTrained"
                | "OnSkillTrainingStopped"
                | "OnSkillInjected"
                | "OnLSC"
                | "OnCargoScanComplete"
                | "OnDamageMessage"
        )
    }
    fn charge_time() -> Option<SimTime100ns> {
        let filetime = crucysian_domain::clock::filetime_now().ok()?;
        Some(SimTime100ns(i64::try_from(filetime).ok()?))
    }
    pub(crate) fn observe_capacitor(&mut self, ship: i64, charge: Option<(f64, f64, f64)>) {
        self.capacitor = charge.and_then(|(value, capacity, duration)| {
            let curve = RechargeParameters::new(capacity, duration).ok()?;
            let sample = ChargedSample::new(value, Self::charge_time()?, curve).ok()?;
            (ship > 0 && capacity > 0.).then_some((ship, sample))
        });
    }
    pub(crate) fn capacitor(&self, ship: i64) -> Option<(f64, f64)> {
        let (_, sample) = self.capacitor.filter(|(id, _)| *id == ship)?;
        Some((
            sample.value_at(Self::charge_time()?).ok()?,
            sample.parameters().capacity(),
        ))
    }
    fn charge_delta(&mut self, s: &Session, row: Node<'_>) {
        let Some((id, sample)) = self.capacitor else {
            return;
        };
        if id != s.ship
            || row.index(1).and_then(Node::integer) != Some(s.character)
            || row.index(2).and_then(Node::integer) != Some(id)
            || row.index(3).and_then(Node::integer) != Some(18)
        {
            return;
        }
        let curve = sample.parameters();
        self.observe_capacitor(
            id,
            row.index(5)
                .and_then(Node::float)
                .map(|n| (n, curve.capacity(), curve.recharge_millis())),
        );
    }
    pub fn receive(&mut self, name: &str, a: Node<'_>, s: &Session) -> Result<()> {
        let num = |idx| a.index(idx).and_then(Node::integer).unwrap_or(0);
        match name {
            "OnModuleAttributeChanges" if s.station == 0 => {
                if let Some(changes) = a.index(0) {
                    for row in changes.items() {
                        self.charge_delta(s, row);
                    }
                }
            }
            "OnAgentMissionChange" => self.mission_change = self.mission_change.wrapping_add(1),
            "OnAggressionChange" if num(0) == s.system && s.system > 0 => {
                if let Some(rows) = a.index(1) {
                    self.clearance.observe(rows, s.character);
                }
            }
            "DoDestinyUpdate" if s.station == 0 => {
                for entry in a.index(0).context("No Destiny updates")?.items() {
                    let (tick, method, args) = view_action(entry.g, entry.id)?;
                    let cmd = entry.at(method).text().context("Invalid Destiny command")?;
                    #[cfg(feature = "day-test")]
                    crate::wire::volume::action(cmd);
                    if self.last_tick != tick {
                        self.advance(i32::try_from(tick).ok());
                    }
                    if let Some(m) = self.motion.as_mut() {
                        m.action(cmd, entry.at(args), &self.contacts);
                    }
                    self.action(cmd, entry.at(args), s)?;
                    self.last_tick = tick;
                }
            }
            "OnAccountChange"
                if num(1) == s.character && a.index(0).and_then(Node::text) == Some("cash") =>
            {
                self.wallet = a.index(2).and_then(Node::float);
            }
            "OnTarget" => match a.index(0).and_then(Node::text) {
                Some("add") => {
                    self.targets.insert(num(1));
                }
                Some("lost") => {
                    self.targets.remove(&num(1));
                }
                Some("clear") => self.targets.clear(),
                Some("otheradd") => {
                    self.incoming.insert(num(1));
                }
                Some("otherlost") => {
                    self.incoming.remove(&num(1));
                }
                _ => {}
            },
            "OnDamageMessage" if s.station == 0 => {
                #[cfg(feature = "day-test")]
                if let Some(args) = a.index(1) {
                    let outgoing = args.int("target").is_some() && args.int("weapon").is_some();
                    if outgoing || args.get("source").is_some() || args.get("owner").is_some() {
                        self.fire.observe(
                            outgoing,
                            args.get("damage")
                                .and_then(Node::float)
                                .filter(|d| d.is_finite() && *d >= 0.)
                                .unwrap_or_default(),
                        );
                    }
                }
                if let Some(args) = a.index(1)
                    && let Some(source) = args.int("source")
                    && args
                        .get("damage")
                        .and_then(Node::float)
                        .is_some_and(|n| n > 0.)
                {
                    self.aggressor = Some((source, crate::settings::now()));
                }
            }
            "OnCargoScanComplete" if s.station == 0 => {
                if let Some(data) = a.index(1) {
                    let items = data
                        .items()
                        .take(512)
                        .filter_map(|item| {
                            Some((item.index(0)?.integer()?, item.index(1)?.integer()?))
                        })
                        .collect();
                    self.scan = Some((num(0), items));
                }
            }
            "OnGodmaShipEffect" => {
                if num(3) != 0 && num(4) != 0 {
                    self.active.insert(num(0));
                    self.last_cycle_ms = a.index(7).and_then(Node::float).filter(|v| *v > 0.);
                } else {
                    self.active.remove(&num(0));
                }
                if let Some(msg) = a.index(10).and_then(|v| v.index(0)).and_then(Node::text) {
                    self.last_problem = Some(msg.chars().take(80).collect());
                }
            }
            "OnDamageStateChange" => {
                if let Some(state) = a.index(1) {
                    self.health(num(0), state);
                }
            }
            "OnRemoteMessage" => {
                self.last_problem = a
                    .index(0)
                    .and_then(Node::text)
                    .map(|v| v.chars().take(80).collect());
            }
            "OnItemsChanged" | "OnItemChange" => {
                self.inventory_change = self.inventory_change.wrapping_add(1)
            }
            "OnOwnOrderChanged" => self.market_change = self.market_change.wrapping_add(1),
            "OnSkillStartTraining" => self.training_update = Some(num(1)),
            "OnSkillTrained" | "OnSkillTrainingStopped" | "OnSkillInjected" => {
                self.training_update = Some(0);
            }
            "OnLSC" if a.index(2).and_then(Node::text) == Some("SendMessage") => {
                self.unread_chat = self.unread_chat.saturating_add(1)
            }
            _ => {}
        }
        Ok(())
    }
    fn health(&mut self, id: i64, state: Node<'_>) {
        if id != self.ego && !self.targets.contains(&id) {
            return;
        }
        if let (Some(shield), Some(armor), Some(hull)) = (
            state.index(0).and_then(|q| q.index(0).unwrap_or(q).float()),
            state.index(1).and_then(Node::float),
            state.index(2).and_then(Node::float),
        ) {
            let hp = [shield, armor, hull].map(|x| x.clamp(0., 1.));
            if id == self.ego {
                self.damage = Some(hp);
            } else {
                self.opponent = Some((id, hp));
            }
        }
    }
    fn action(&mut self, cmd: &str, args: Node<'_>, s: &Session) -> Result<()> {
        let Some(a) = args.index(0) else {
            return Ok(());
        };
        let id = a.integer().unwrap_or(0);
        match cmd {
            "SetState" => {
                if a.int("ego") != Some(s.ship)
                    || a.get("solItem").and_then(|n| n.int("itemID")) != Some(s.system)
                {
                    return Ok(());
                }
                self.contacts.clear();
                self.motion = None;
                self.ego = s.ship;
                if let Some(rows) = a.get("aggressors") {
                    self.clearance.observe(rows, s.character);
                }
                self.add(
                    a.get("state").context("No system state")?,
                    a.get("slims").context("No item state")?,
                )?;
                ensure!(self.me().is_some(), "Pilot absent from its own grid");
                if let Some(data) = a.get("damageState") {
                    if let Some(hp) = data.key(s.ship) {
                        self.health(s.ship, hp);
                    }
                    if let Some(&target) = self.targets.iter().next()
                        && let Some(hp) = data.key(target)
                    {
                        self.health(target, hp);
                    }
                }
                self.revision = self.revision.wrapping_add(1);
            }
            "AddBalls" if self.ego == s.ship && self.ego != 0 => {
                self.add(
                    a.index(0).context("Grid state missing")?,
                    a.index(1).context("Grid objects missing")?,
                )?;
            }
            "RemoveBalls" => {
                for id in a.items().filter_map(Node::integer) {
                    if let Some(m) = self.motion.as_mut() {
                        m.lost(id);
                    }
                    self.contacts.remove(&id);
                    self.targets.remove(&id);
                    self.incoming.remove(&id);
                }
            }
            "OnDamageStateChange" => {
                if let Some(n) = args.index(1) {
                    self.health(id, n)
                }
            }
            _ => {
                if let Some(c) = self.contacts.get_mut(&id) {
                    match cmd {
                        "WarpTo" | "EntityWarpIn" => c.warping = true,
                        "Stop" | "FollowBall" | "Orbit" | "GotoPoint" => c.warping = false,
                        "SetBallPosition" => {
                            for (i, v) in c.pos.iter_mut().enumerate() {
                                *v = args
                                    .index(i + 1)
                                    .and_then(Node::float)
                                    .context("Invalid position")?;
                            }
                        }
                        "CloakBall" => c.hidden = true,
                        "UncloakBall" => c.hidden = false,
                        "OnSlimItemChange" => {
                            if let Some(slim) = args.index(1) {
                                c.details(slim);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }
    fn add(&mut self, body: Node<'_>, slims: Node<'_>) -> Result<()> {
        let data = body.bytes().context("Invalid grid data")?;
        let state = decode_state(
            data,
            StateLimits {
                bytes: MAX_STATE_BYTES,
                balls: MAX_STATE_BALLS,
            },
        )?;
        for ball in state.balls {
            if ball.id == self.ego {
                self.motion = crate::motion::Motion::new(&ball, state.tick);
            }
            self.contacts.insert(
                ball.id,
                Contact {
                    id: ball.id,
                    pos: ball.position,
                    radius: f64::from(ball.radius),
                    hidden: ball.dynamics.as_ref().is_some_and(|d| d.cloaked != 0),
                    max_speed: ball.free.map_or(0., |free| f64::from(free.max_velocity)),
                    warping: matches!(ball.mode, Mode::Warp { .. }),
                    ..Contact::default()
                },
            );
        }
        if let Some(m) = self.motion.as_mut() {
            m.attach(&self.contacts);
        }
        for slim in slims.items() {
            if let Some(id) = slim.int("itemID")
                && let Some(c) = self.contacts.get_mut(&id)
            {
                c.details(slim);
            }
        }
        Ok(())
    }
}

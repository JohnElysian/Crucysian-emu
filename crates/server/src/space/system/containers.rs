//! What stands in a system after a loss or a jettison: one
//! map of debris, each with its slim, and for a player wreck or a jetcan its
//! container state (owner, corporation, abandoned, expiry). Storage
//! (`space_cargo.rs`) is the authority; this is the system's view of it, kept
//! current by commands sent after each commit, never read in a tick.
use super::{OneShot, SYNC_TICKS, SystemTask, id, surface_distance};
use crate::space::{
    combat::Timer,
    wire::{self, Action, DebrisSlim, ShipDamage},
};
use crucysian_simulation::recharge::SimTime100ns;
use crucysian_simulation::destiny::{Ball, Vector};
use crucysian_storage::{
    item_moves::SpaceCustody,
    space_cargo::{ContainerKind, LootPermit, LootedWreck, SpaceContainer, loot_permit},
};
use std::collections::BTreeSet;

/// Target `const.maxCargoContainerTransferDistance` (01750:2885): how far from a
/// container's surface a pilot may take from or put into it.
pub(crate) const CARGO_TRANSFER_RANGE: f64 = 2_500.0;
/// A failed retirement is tried again after this, doubling up to
/// `RETIRE_RETRY_MAX`, in simulation ticks (100 ns).
const RETIRE_RETRY_FIRST: i64 = 10_000_000;
const RETIRE_RETRY_MAX: i64 = 60 * 10_000_000;

/// What the reach check found for one container ID.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Reach {
    /// Not debris in this system: storage resolves it (a container in the pilot's
    /// own hold, or nothing).
    NotInSpace,
    InRange,
    /// The ship's surface is this many metres from the container's.
    TooFar(f64),
    /// It has expired and is being destroyed: a jetcan answers
    /// `CargoContainerImploding`, anything else `CargoContainerNotFound`.
    Retiring { jetcan: bool, type_id: u32 },
    /// An empty NPC wreck in range: a transient ball, no item, that holds
    /// nothing; its facts are what the pilot sees of it.
    Transient { type_id: u32, owner: u64 },
    /// An NPC wreck in range with loot in it, which storage does not have yet
    /// (`Command::Unopened`).
    Unopened,
    /// Not while the ship is cloaked.
    Cloaked,
}

/// Where a jettison's new can would go.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum JettisonSite {
    /// The ship is not in this system's park.
    NotHere,
    /// The system already holds its budget of containers (`space_containers`).
    Full,
    Cloaked,
    /// The ship's position: the can appears there (Continuum places it so,
    /// `combat_custody.rs:440`; reconstruction).
    At(Vector),
}

/// The system's containers against its budget: a spawn
/// loads no more, a jettison stops there; a loss's wreck and corpse always stand.
pub(crate) struct Budget {
    capacity: usize,
    count: usize,
}
impl Budget {
    pub(crate) fn new(capacity: usize) -> Self {
        Self { capacity, count: 0 }
    }
    pub(crate) fn added(&mut self, debris: &Debris) {
        if debris.container.is_some() {
            self.count += 1;
        }
    }
    fn removed(&mut self, debris: &Debris) {
        if debris.container.is_some() {
            self.count = self.count.saturating_sub(1);
        }
    }
    fn full(&self) -> bool {
        self.count >= self.capacity
    }
}

/// A ball's debris: its slim, and its container state if it is one.
pub(crate) struct Debris {
    pub slim: DebrisSlim,
    pub container: Option<ContainerState>,
    /// What an NPC wreck holds until a pilot first reaches into it. Most are never
    /// opened, so storage has only those that are.
    pub unopened: Option<Box<LootedWreck>>,
}

/// A player wreck's, jetcan's or corpse's state in its system.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ContainerState {
    pub kind: ContainerKind,
    pub owner: u64,
    pub corporation: u64,
    pub abandoned: bool,
    /// Simulation time it leaves (`space_containers.expires_sim`).
    pub expires: i64,
    /// The sequence of its current expiry timer (0: none set yet).
    pub timer: u64,
}
impl ContainerState {
    /// A container as storage has it.
    pub(crate) fn standing(row: &SpaceContainer) -> Self {
        Self {
            kind: row.kind,
            owner: row.owner,
            corporation: row.owner_corporation,
            abandoned: row.abandoned,
            expires: row.expires_sim,
            timer: 0,
        }
    }
}

/// A container on its way out of storage: the retirement job's
/// timer, how often it failed, and the simulation time it is destroyed at (its
/// expiry, so a retry names the same moment).
pub(crate) struct Retirement {
    seq: u64,
    attempts: u32,
    at: i64,
    wreck_system: Option<u64>,
}

impl Debris {
    /// What a client's view carries for it: a wreck's or can's damage has a
    /// plain-number shield (00318:824-825); a corpse, or a transient wreck, none.
    pub(crate) fn damage(&self) -> Option<ShipDamage> {
        self.container.filter(|c| c.kind.holds_items()).map(|_| ShipDamage::unshielded())
    }
}

impl SystemTask {
    /// Whether the ship reaches each container (0: none asked). Range is the
    /// surface distance the client measures, with the same sync allowance dock and
    /// jump have; O(1) per ID.
    pub(super) fn reach(&self, ship_id: u64, containers: [u64; 2]) -> [Reach; 2] {
        let ship = self.park.ball(id(ship_id));
        containers.map(|container| {
            let Some((debris, body)) = (container != 0)
                .then(|| self.debris.get(&id(container)).zip(self.park.ball(id(container))))
                .flatten()
            else {
                return Reach::NotInSpace;
            };
            if self.retirements.contains_key(&id(container)) {
                let jetcan = debris.container.is_some_and(|state| state.kind == ContainerKind::Jetcan);
                return Reach::Retiring { jetcan, type_id: debris.slim.type_id };
            }
            let Some(ship) = ship else {
                return Reach::TooFar(f64::INFINITY);
            };
            if self.hidden(ship.id) { return Reach::Cloaked; }
            let distance = surface_distance(ship, body.position, f64::from(body.radius));
            if distance > CARGO_TRANSFER_RANGE + SYNC_TICKS * f64::from(ship.max_velocity) {
                Reach::TooFar(distance)
            } else if debris.unopened.is_some() {
                Reach::Unopened
            } else if debris.container.is_none() {
                Reach::Transient { type_id: debris.slim.type_id, owner: debris.slim.owner_id }
            } else {
                Reach::InRange
            }
        })
    }

    /// After a committed move: a wreck left empty says so, a jetcan left empty is
    /// gone (it implodes), and a take without rights is a theft.
    pub(super) fn custody(&mut self, ship_id: u64, character: u64, changes: &[SpaceCustody]) {
        let mut gone = Vec::new();
        for change in changes {
            let ball = id(change.container);
            if let Some(LootPermit::Theft { owner, corporation }) = change.permit {
                self.record_theft(ship_id, character, owner, corporation);
            }
            if change.destroyed {
                if self.remove_debris(ball) {
                    self.exploding.insert(ball);
                    gone.push(ball);
                }
                continue;
            }
            if let Some(expires) = change.expires_sim
                && let Some(state) = self.debris.get_mut(&ball).and_then(|debris| debris.container.as_mut())
            {
                state.expires = expires;
                self.schedule_expiry(ball);
            }
            if change.emptied
                && let Some(debris) = self.debris.get_mut(&ball)
                && let Some(wreck) = debris.slim.wreck.as_mut()
                && !wreck.empty
            {
                wreck.empty = true;
                self.slim_changed(ball);
            }
        }
        if !gone.is_empty() {
            self.route_bubbles(Vec::new());
        }
    }

    /// `CheckLootRightExceptions` (a reconstruction: the client does not
    /// say what "exceptions" covers): true unless a take would be a theft. A
    /// transient NPC wreck is no one's to steal from; a container not here, false.
    pub(super) fn loot_right(&self, character: u64, corporation: u64, container: u64) -> bool {
        let Some(debris) = self.debris.get(&id(container)) else { return false };
        let permit = match (&debris.container, &debris.unopened) {
            (Some(state), _) => loot_permit(state.owner, state.corporation, state.abandoned, character, corporation),
            (None, Some(wreck)) => wreck.container.permit(character, corporation),
            (None, None) => return true,
        };
        !matches!(permit, LootPermit::Theft { .. })
    }

    /// The wrecks among these that storage does not have yet.
    pub(super) fn unopened(&self, containers: &[u64]) -> Vec<LootedWreck> {
        containers.iter().filter_map(|&container| self.debris.get(&id(container))?.unopened.as_deref().cloned()).collect()
    }

    /// Storage has these wrecks now: they are containers like any other.
    pub(super) fn opened(&mut self, wrecks: &[SpaceContainer]) {
        for row in wrecks {
            let ball = id(row.item_id);
            let Some(debris) = self.debris.get_mut(&ball) else { continue };
            if debris.unopened.take().is_none() { continue; }
            debris.container = Some(ContainerState::standing(row));
            self.containers.added(&self.debris[&ball]);
            self.schedule_expiry(ball);
        }
    }

    /// Committed abandons: each container's `lootRights` gains None,
    /// the client's mark of an abandoned one (`IsAbandoned`, 00318:1187-1190), and
    /// its bubble is told.
    pub(super) fn abandoned(&mut self, containers: &[u64]) {
        for &container in containers {
            let ball = id(container);
            let Some(debris) = self.debris.get_mut(&ball) else { continue };
            let Some(state) = debris.container.as_mut().filter(|state| !state.abandoned) else { continue };
            state.abandoned = true;
            debris.slim.loot_rights = Some(crate::space::loss::loot_rights(state.owner, Some(state.corporation), true));
            self.slim_changed(ball);
        }
    }

    /// Set the container's expiry timer from its state; an earlier one is void.
    pub(super) fn schedule_expiry(&mut self, ball: i64) {
        let seq = self.combat.next_seq();
        let Some(state) = self.debris.get_mut(&ball).and_then(|debris| debris.container.as_mut()) else { return };
        state.timer = seq;
        self.combat.schedule(SimTime100ns(state.expires), seq, Timer::ContainerExpiry { ball, seq });
    }

    /// A container already expired when its system spawned: it is not shown, and
    /// its retirement starts with the first timers run.
    pub(super) fn retire_unshown(&mut self, ball: i64, at: i64) {
        let seq = self.combat.next_seq();
        self.retirements.insert(ball, Retirement { seq, attempts: 0, at, wreck_system: None });
        self.combat.schedule(self.now, seq, Timer::ContainerExpiry { ball, seq });
    }

    /// Destroy the wrecks in the pilot's bubble. Stored wrecks leave only after
    /// the writer commits their retirement and the contents' destruction.
    pub(super) fn clear_wrecks(&mut self, ship: u64) -> (usize, usize) {
        let Some(bubble) = self.park.bubble_of(id(ship)) else { return (0, 0) };
        let (stored, transient): (Vec<_>, Vec<_>) = self.park.bubble_members(bubble)
            .filter_map(|ball| {
                let debris = self.debris.get(&ball)?;
                debris.slim.wreck.as_ref()?;
                (!self.retirements.contains_key(&ball)).then_some((ball, debris.container.is_some()))
            })
            .partition(|(_, stored)| *stored);
        let mut removed = BTreeSet::new();
        for (ball, _) in transient {
            if self.remove_debris(ball) {
                self.exploding.insert(ball);
                removed.insert(ball);
            }
        }
        if !removed.is_empty() {
            self.transient_wrecks.retain(|(_, ball)| !removed.contains(ball));
            self.route_bubbles(Vec::new());
        }

        let system = self.statics.system_id();
        for &(ball, _) in &stored {
            let seq = self.combat.next_seq();
            self.retirements.insert(ball, Retirement { seq, attempts: 0, at: self.now.0, wreck_system: Some(system) });
            self.container_due(ball, seq);
        }
        (removed.len(), stored.len())
    }

    /// A container's expiry timer: from now on reach answers
    /// `Retiring`, and a writer job destroys it off the tick; a retry of a failed
    /// job comes here too.
    pub(super) fn container_due(&mut self, ball: i64, seq: u64) {
        let (at, wreck_system) = match self.retirements.get(&ball) {
            Some(retirement) if retirement.seq == seq => (retirement.at, retirement.wreck_system),
            Some(_) => return,
            None => {
                let Some(state) = self.debris.get(&ball).and_then(|debris| debris.container).filter(|state| state.timer == seq) else {
                    return;
                };
                self.retirements.insert(ball, Retirement { seq, attempts: 0, at: state.expires, wreck_system: None });
                (state.expires, None)
            }
        };
        // A job that could not even be queued (the pool is full) is retried like a
        // failed one: the container stays standing in storage until it is gone.
        if let Ok(container) = u64::try_from(ball)
            && !self.profiles.retire_container(container, at, wreck_system)
        {
            self.retire_failed(container);
        }
    }

    /// Storage has retired the container: it leaves its bubble, a jetcan as an
    /// implosion (`TerminalExplosion`), anything else plainly.
    pub(super) fn container_gone(&mut self, container: u64) {
        let ball = id(container);
        let cleared = self.retirements.remove(&ball).is_some_and(|retirement| retirement.wreck_system.is_some());
        let jetcan = self.debris.get(&ball).and_then(|debris| debris.container).is_some_and(|state| state.kind == ContainerKind::Jetcan);
        if self.remove_debris(ball) {
            if jetcan || cleared {
                self.exploding.insert(ball);
            }
            self.route_bubbles(Vec::new());
        }
    }

    /// The retirement job failed: the same job again after a growing pause.
    pub(super) fn retire_failed(&mut self, container: u64) {
        let ball = id(container);
        let seq = self.combat.next_seq();
        let Some(retirement) = self.retirements.get_mut(&ball) else { return };
        retirement.attempts = retirement.attempts.saturating_add(1);
        retirement.seq = seq;
        let delay = RETIRE_RETRY_FIRST.saturating_mul(1 << (retirement.attempts - 1).min(6)).min(RETIRE_RETRY_MAX);
        self.combat.schedule(SimTime100ns(self.now.0.saturating_add(delay)), seq, Timer::ContainerExpiry { ball, seq });
    }

    /// Take debris out of the park; true when it was there.
    pub(super) fn remove_debris(&mut self, ball: i64) -> bool {
        let Some(debris) = self.debris.remove(&ball) else {
            return false;
        };
        self.containers.removed(&debris);
        self.towed.remove(&ball);
        self.salvaged.remove(&ball);
        self.park.remove(ball);
        true
    }

    /// Where the ship would jettison: at itself, unless the system is full.
    pub(super) fn jettison_site(&self, ship_id: u64) -> JettisonSite {
        match self.park.ball(id(ship_id)) {
            None => JettisonSite::NotHere,
            Some(ship) if self.hidden(ship.id) => JettisonSite::Cloaked,
            Some(_) if self.containers.full() => JettisonSite::Full,
            Some(ship) => JettisonSite::At(ship.position),
        }
    }

    /// A committed jettison's can: added to the park, then shown to the ship's
    /// bubble as `AddBalls` followed by the jettison effect on the ship
    /// (`effects.Jettison`, a ship effect positioned on the ball, 00945:158-163;
    /// its sender is not in the client: reconstruction).
    pub(super) fn jettisoned(&mut self, ship_id: u64, debris: (Ball, Debris)) {
        if let Err(error) = self.insert_debris(debris) {
            // The can stands in storage; the system's next spawn shows it.
            eprintln!("space: jettisoned can not shown in system {}: {error:#}", self.statics.system_id());
            return;
        }
        self.goods_thrown_out(ship_id);
        let ship = id(ship_id);
        let extra = self.park.bubble_of(ship).map(|bubble| (bubble, OneShot { ball: ship, guid: wire::FX_JETTISON }));
        self.route_bubbles(extra.into_iter().collect());
    }

    /// Tell every synced pilot in the debris' bubble its slim changed.
    pub(super) fn slim_changed(&mut self, ball: i64) {
        let Some(debris) = self.debris.get(&ball) else {
            return;
        };
        let actions = [Action::SlimItemChange { slim: debris.slim.clone() }];
        let pilots = self.pilots_seeing(ball);
        self.broadcast(&pilots, &actions);
    }
}

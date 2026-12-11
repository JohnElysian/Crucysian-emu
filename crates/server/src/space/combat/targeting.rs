//! Targeting: what a lock is, why one is refused, and the OnTarget
//! notification. The system task owns the order of events (system.rs); this module
//! holds the shapes and the rules that need no ballpark.
//!
//! The client's flow: `LockTarget` -> `GetDogmaLM().AddTarget(tid)`; a false `flag`
//! means "locked now" and the client adds the target as the call returns, while a
//! `UserError` runs `FailLockTarget` (00964:774-796, 831-849). A failure reported any
//! other way would leave the ID in `targeting` forever (00964:674-684, 799), so the
//! reply is held until the lock completes or fails. The lock countdown is the
//! client's own (00018:735-765); no progress notification exists.
use super::CombatProfile;
use crate::outbound::SelectedEvent;
use anyhow::{Result, ensure};
use crucysian_protocol::{Graph, Limits, Value, encode_legacy};
use std::{sync::Arc, time::Duration};
use tokio::sync::oneshot;

/// AddTarget's answer once the lock completes: the IDs locked now (`targetList`,
/// which the client does not read, 00964:784-786), or why the lock failed.
pub(crate) type LockResult = Result<Vec<i64>, TargetRefusal>;

/// How an AddTarget started.
pub(crate) enum LockStart {
    /// Already locked: answered at once.
    Locked(Vec<i64>),
    /// Locking: `done` answers when the lock completes or fails, within `wait`.
    Held { wait: Duration, done: oneshot::Receiver<LockResult> },
}

/// One of a seat's targets.
pub(crate) enum Lock {
    /// Locking until its timer (`seq`) is due; `reply` is the held AddTarget.
    Locking { seq: u64, reply: oneshot::Sender<LockResult> },
    Locked,
}

/// How a refusal names its target: a ship by its pilot (the client shows the
/// owner's name, `UE_OWNERID`, 00682:175), anything else by its type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetName {
    Pilot(u64),
    Type(u32),
}

/// Why a lock is refused or fails. Each maps to one message of the client's table
/// (`errors.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetRefusal {
    /// The target is gone or not in the locker's view.
    CantValidate,
    SelfTarget,
    /// A sun, planet, moon or belt, by type.
    Celestial(u32),
    SelfWarping(TargetName),
    OtherWarping(TargetName),
    Jumping,
    /// The ship's `maxLockedTargets` is 0 (a capsule).
    NotInstalled,
    /// The ship's own limit, then the character's (00964:705).
    ShipLimit(u32),
    SkillLimit(u32),
    OutOfRange(TargetName),
    /// An ECM cycle has the locker jammed (ECM).
    Jammed(TargetName),
    /// One of the client's messages that take no parameters.
    Refused(&'static str),
    /// A second AddTarget for a target still locking: the client never sends it
    /// (it refuses IDs in `targeting`, 00964:799).
    Duplicate,
}

/// Whether one more lock fits: pending locks count, the ship's limit first, then
/// the character's (`min(char.maxLockedTargets, ship.maxLockedTargets)`, 00964:705).
pub(crate) fn check_limits(count: usize, profile: &CombatProfile) -> Result<(), TargetRefusal> {
    let ship = whole(profile.hull.max_locked_targets);
    let character = whole(profile.character_max_locked_targets);
    if ship == 0 {
        return Err(TargetRefusal::NotInstalled);
    }
    let count = u32::try_from(count).unwrap_or(u32::MAX);
    if count >= ship {
        return Err(TargetRefusal::ShipLimit(ship));
    }
    if count >= character {
        return Err(TargetRefusal::SkillLimit(character));
    }
    Ok(())
}
/// An evaluated count attribute as a whole number (dogma keeps them as floats).
fn whole(value: f64) -> u32 {
    if value.is_finite() && value > 0.0 { value.floor().min(f64::from(u32::MAX)) as u32 } else { 0 }
}

/// OnTarget's `what` (00964:465-476).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetEvent {
    /// Every lock dropped (ClearTargets, own warp; 00964:878-880).
    Clear,
    Lost,
    OtherAdd,
    OtherLost,
}
impl TargetEvent {
    fn word(self) -> &'static [u8] {
        match self {
            Self::Clear => b"clear",
            Self::Lost => b"lost",
            Self::OtherAdd => b"otheradd",
            Self::OtherLost => b"otherlost",
        }
    }
}
/// `OnTarget(what, tid, reason)`, standalone (svc.target's `__notifyevents__`).
/// `reason` is never read by the client (00964:674-730, 00018:794-844): None (A1).
pub(crate) fn on_target_event(event: TargetEvent, tid: Option<i64>, limits: Limits) -> Result<Arc<SelectedEvent>> {
    let mut nodes = vec![Value::Bytes(event.word().to_vec()), tid.map_or(Value::None, Value::Int), Value::None];
    nodes.push(Value::Tuple(vec![0, 1, 2]));
    let g = Graph { root: nodes.len() - 1, nodes };
    ensure!(encode_legacy(&g, limits).is_ok(), "OnTarget not encodable");
    Ok(Arc::new(SelectedEvent { name: "OnTarget", arguments: Arc::new(g) }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::combat::tests::profile;

    #[test]
    fn limits_count_pending_locks_ship_first() {
        // The test profile: ship 4, character 7.
        let p = profile();
        assert_eq!(check_limits(3, &p), Ok(()));
        assert_eq!(check_limits(4, &p), Err(TargetRefusal::ShipLimit(4)));
        let mut skill = (*p).clone();
        skill.character_max_locked_targets = 2.0;
        assert_eq!(check_limits(2, &skill), Err(TargetRefusal::SkillLimit(2)));
        let mut capsule = (*p).clone();
        capsule.hull.max_locked_targets = 0.0;
        assert_eq!(check_limits(0, &capsule), Err(TargetRefusal::NotInstalled));
    }

    #[test]
    fn on_target_is_what_tid_reason() {
        let event = on_target_event(TargetEvent::OtherAdd, Some(1001), Limits::default()).unwrap();
        assert_eq!(event.name, "OnTarget");
        let g = &event.arguments;
        let Value::Tuple(args) = &g.nodes[g.root] else { panic!("arguments") };
        assert!(matches!(&g.nodes[args[0]], Value::Bytes(w) if w == b"otheradd"));
        assert!(matches!(g.nodes[args[1]], Value::Int(1001)));
        assert!(matches!(g.nodes[args[2]], Value::None));
        let clear = on_target_event(TargetEvent::Clear, None, Limits::default()).unwrap();
        let Value::Tuple(args) = &clear.arguments.nodes[clear.arguments.root] else { panic!("arguments") };
        assert!(matches!(clear.arguments.nodes[args[1]], Value::None));
    }
}

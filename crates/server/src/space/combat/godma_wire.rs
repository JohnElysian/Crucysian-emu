//! Godma's notification of a module's effect starting and stopping:
//! `OnGodmaShipEffect(itemID, effectID, t, start, active, environment, startTime,
//! duration, repeat, randomSeed, error)` (00109:1264; svc.godma forwards it to its
//! state manager, 00109:239-240). `environment` is the list the client builds for
//! itself, `[itemID, ownerID, shipID, targetID, otherID, area, effectID]`
//! (00109:2490; indices 00109:906-912): godma acts on it only when its ship index is
//! the session's ship (00109:1471-1473). `duration` is the cycle in milliseconds
//! (the repeater waits that long, 00109:1328-1341), times are simulation time, and
//! `error` is the `(msgKey, dict)` the HUD shows when a cycle stops for a reason
//! (00300:1522-1534). The online effect has no cycle: its duration and repeat are
//! -1, as godma sends them for it itself (00109:2490). One builder serves both.
//! `randomSeed` is the `(x, y, z)` godma sets as its repeater's `WichmannHill`
//! state (`self.random._seed = randomSeed`, 00109:1316-1317) for an effect with a
//! target; None otherwise.
use crate::outbound::SelectedEvent;
use anyhow::{Result, ensure};
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, exceptions::{MessageParams, message_param_entries}, push};
use std::sync::Arc;

/// One start or stop of one module's effect.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ShipEffect {
    pub module: u64,
    pub effect: u32,
    pub character: u64,
    pub ship: u64,
    pub target: Option<i64>,
    /// When this happens, and when the running cycles began.
    pub at: i64,
    pub start_time: i64,
    pub start: bool,
    pub active: bool,
    /// The cycle in milliseconds and the repeats left; None for the online effect.
    pub cycle: Option<(f64, i64)>,
    pub seed: Option<(i64, i64, i64)>,
    pub error: Option<(&'static str, MessageParams)>,
}
pub(crate) fn ship_effect_event(effect: &ShipEffect, limits: Limits) -> Result<Arc<SelectedEvent>> {
    let mut g = Graph { root: 0, nodes: Vec::new() };
    let int = |g: &mut Graph, v: i64| push(g, Value::Int(v));
    let id = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
    let none = push(&mut g, Value::None);
    let module = int(&mut g, id(effect.module));
    let effect_id = int(&mut g, i64::from(effect.effect));
    let environment = {
        let character = int(&mut g, id(effect.character));
        let ship = int(&mut g, id(effect.ship));
        let target = effect.target.map_or(none, |t| int(&mut g, t));
        let area = push(&mut g, Value::List(Vec::new()));
        push(&mut g, Value::List(vec![module, character, ship, target, none, area, effect_id]))
    };
    let error = match &effect.error {
        None => none,
        Some((key, params)) => {
            let key = push(&mut g, Value::Bytes(key.as_bytes().to_vec()));
            let entries = message_param_entries(&mut g, params);
            let dict = push(&mut g, Value::Dict(entries));
            push(&mut g, Value::Tuple(vec![key, dict]))
        }
    };
    let arguments = vec![
        module,
        effect_id,
        int(&mut g, effect.at),
        int(&mut g, i64::from(effect.start)),
        int(&mut g, i64::from(effect.active)),
        environment,
        int(&mut g, effect.start_time),
        push(&mut g, effect.cycle.map_or(Value::Int(-1), |(ms, _)| Value::Float(ms))),
        int(&mut g, effect.cycle.map_or(-1, |(_, repeat)| repeat)),
        match effect.seed {
            Some((x, y, z)) => {
                let parts = vec![int(&mut g, x), int(&mut g, y), int(&mut g, z)];
                push(&mut g, Value::Tuple(parts))
            }
            None => none,
        },
        error,
    ];
    g.root = push(&mut g, Value::Tuple(arguments));
    ensure!(encode_legacy(&g, limits).is_ok(), "OnGodmaShipEffect not encodable");
    Ok(Arc::new(SelectedEvent { name: "OnGodmaShipEffect", arguments: Arc::new(g) }))
}
/// What a pilot is told of electronic warfare on their own ship: `OnEwarStart` and
/// `OnEwarEnd(source, module, target, type)` put its icon on the attacker's overview
/// row (00993:225-258), `OnJamStart(source, module, target, type, startTime,
/// duration)` and `OnJamEnd` run the HUD's jam timer (00300:1562-1600). All four act
/// only when `target` is the pilot's own ship, so they come from the server: the
/// client's own copies name its targets (00109:1338-1375).
pub(crate) fn ewar_event(
    name: &'static str,
    (source, module, target): (i64, u64, i64),
    kind: &'static [u8],
    timer: Option<(crucysian_simulation::recharge::SimTime100ns, f64)>,
    limits: Limits,
) -> Result<Arc<SelectedEvent>> {
    let mut nodes = vec![
        Value::Int(source),
        Value::Int(i64::try_from(module)?),
        Value::Int(target),
        Value::Bytes(kind.to_vec()),
    ];
    if let Some((start, duration_ms)) = timer {
        nodes.extend([Value::Int(start.0), Value::Float(duration_ms)]);
    }
    nodes.push(Value::Tuple((0..nodes.len()).collect()));
    let g = Graph { root: nodes.len() - 1, nodes };
    ensure!(encode_legacy(&g, limits).is_ok(), "electronic warfare notice not encodable");
    Ok(Arc::new(SelectedEvent { name, arguments: Arc::new(g) }))
}

/// One combat-log line of a turret shot, as
/// `OnDamageMessage(msgKey, args)` reads it (00109:353-421): the hit grade is the
/// key's tenth character (`AttackHit1`..`6`; a miss is `AttackMiss1`), `Banked` in
/// the key makes the turret visuals act for the whole group, and a victim's
/// `BankedR` becomes `R` before the line is logged (00109:420). The shooter's
/// lines name `weapon` (the turret's type) and `target` (a ball the client names
/// itself, 00109:404-418); the victim's name the `source` ship. A missile's victim
/// reads `AttackHit3RD {weapon, owner, damage}` instead, `owner` the launching
/// pilot (`ownerData, ownerID = args['owner']`, 00109:375-381; grade 3 and `RD`
/// are a reconstruction; impacts are never banked). Each line goes as
/// its own notification: batched into `OnMultiEvent` the client would skip the
/// turret visuals when damage messages are switched off (`OnDamageMessages`,
/// 00109:425-430), which the standalone call never does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DamageMessage {
    /// The grade, 1..=6; None for a miss.
    pub grade: Option<u8>,
    pub banked: bool,
    pub side: DamageSide,
    pub damage: f64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DamageSide {
    Shooter { weapon: u32, target: i64 },
    Victim { source: i64 },
    /// A victim of a weapon reported by its owner (a missile).
    Owned { weapon: u32, owner: u64 },
}
pub(crate) fn damage_message_event(message: &DamageMessage, limits: Limits) -> Result<Arc<SelectedEvent>> {
    use crucysian_protocol::exceptions::MessageParam;
    let grade = message.grade.filter(|g| (1..=6).contains(g));
    let mut key = match grade {
        Some(grade) => format!("AttackHit{grade}"),
        None => "AttackMiss1".to_owned(),
    };
    if message.banked {
        key.push_str("Banked");
    }
    let mut fields = Vec::with_capacity(3);
    match message.side {
        DamageSide::Shooter { weapon, target } => {
            fields.push(("weapon", MessageParam::Int(i64::from(weapon))));
            fields.push(("target", MessageParam::Int(target)));
        }
        DamageSide::Victim { source } => {
            key.push('R');
            fields.push(("source", MessageParam::Int(source)));
        }
        DamageSide::Owned { weapon, owner } => {
            key.push_str("RD");
            fields.push(("weapon", MessageParam::Int(i64::from(weapon))));
            fields.push(("owner", MessageParam::Owner(owner)));
        }
    }
    if grade.is_some() {
        fields.push(("damage", MessageParam::float(message.damage)));
    }
    let params = MessageParams::new(&fields)?;
    let mut g = Graph { root: 0, nodes: Vec::new() };
    let key = push(&mut g, Value::Bytes(key.into_bytes()));
    let entries = message_param_entries(&mut g, &params);
    let args = push(&mut g, Value::Dict(entries));
    g.root = push(&mut g, Value::Tuple(vec![key, args]));
    ensure!(encode_legacy(&g, limits).is_ok(), "OnDamageMessage not encodable");
    Ok(Arc::new(SelectedEvent { name: "OnDamageMessage", arguments: Arc::new(g) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_carries_its_message_and_the_environment_names_the_ship() {
        let params = MessageParams::new(&[("launcher", crucysian_protocol::exceptions::MessageParam::Type(3841))]).unwrap();
        let stop = ShipEffect {
            module: 9001,
            effect: 48,
            character: 90_000_001,
            ship: 1001,
            target: None,
            at: 2_000,
            start_time: 1_000,
            start: false,
            active: false,
            cycle: Some((12_000.0, 1000)),
            seed: None,
            error: Some(("NoCharges", params)),
        };
        let event = ship_effect_event(&stop, Limits::default()).unwrap();
        assert_eq!(event.name, "OnGodmaShipEffect");
        let g = &event.arguments;
        let Value::Tuple(args) = &g.nodes[g.root] else { panic!("arguments") };
        assert_eq!(args.len(), 11);
        let Value::List(environment) = &g.nodes[args[5]] else { panic!("environment") };
        assert!(matches!(g.nodes[environment[2]], Value::Int(1001)) && matches!(g.nodes[environment[6]], Value::Int(48)));
        assert!(matches!(g.nodes[args[3]], Value::Int(0)) && matches!(g.nodes[args[9]], Value::None));
        let Value::Tuple(error) = &g.nodes[args[10]] else { panic!("error") };
        assert!(matches!(&g.nodes[error[0]], Value::Bytes(k) if k == b"NoCharges"));
        assert!(matches!(&g.nodes[error[1]], Value::Dict(d) if d.len() == 1));
    }

    #[test]
    fn damage_messages_name_the_grade_the_group_and_the_side() {
        let key_and_len = |message: DamageMessage| {
            let event = damage_message_event(&message, Limits::default()).unwrap();
            let g = &event.arguments;
            let Value::Tuple(args) = &g.nodes[g.root] else { panic!("arguments") };
            let Value::Bytes(key) = &g.nodes[args[0]] else { panic!("key") };
            let Value::Dict(dict) = &g.nodes[args[1]] else { panic!("args") };
            (String::from_utf8(key.clone()).unwrap(), dict.len())
        };
        let shooter = DamageSide::Shooter { weapon: 3057, target: 1002 };
        let victim = DamageSide::Victim { source: 1001 };
        let hit = |grade, banked, side| DamageMessage { grade, banked, side, damage: 51.5 };
        assert_eq!(key_and_len(hit(Some(4), false, shooter)), ("AttackHit4".to_owned(), 3));
        assert_eq!(key_and_len(hit(Some(6), true, shooter)), ("AttackHit6Banked".to_owned(), 3));
        assert_eq!(key_and_len(hit(None, true, shooter)), ("AttackMiss1Banked".to_owned(), 2));
        assert_eq!(key_and_len(hit(Some(2), true, victim)), ("AttackHit2BankedR".to_owned(), 2));
        assert_eq!(key_and_len(hit(None, false, victim)), ("AttackMiss1R".to_owned(), 1));
        let owned = DamageSide::Owned { weapon: 203, owner: 90_000_001 };
        assert_eq!(key_and_len(hit(Some(3), false, owned)), ("AttackHit3RD".to_owned(), 3));
    }
}

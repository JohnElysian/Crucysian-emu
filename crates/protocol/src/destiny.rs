//! Destiny ball-state stream and target update-graph subset.
//! The stream layout is the one build 360229's own `bin\destiny.dll` reads
//! (packet 0x100389d2-0x10038a1c, tick 0x10039575, ball record 0x1003a510,
//! mode table 0x1003ab64): see docs/DESTINY_WIRE_EVIDENCE.md. Field names are
//! the 2014 Carbon Destiny writer's, which emits the same sizes in the same
//! order. The installed scripts establish the consumer and action envelope.
use crate::{Error, Graph, Limits, NodeId, Result, Value};

/// Ball flag bits. The target passes bits 0-4 to the ball it creates
/// (0x1003a75b-0x1003a797) and reads miniballs when bit 6 is set (0x1003a8d8).
/// Names: 2014 `IDstConstants.h`.
pub const BALL_IS_FREE: u8 = 0x01;
pub const BALL_IS_GLOBAL: u8 = 0x02;
pub const BALL_IS_MASSIVE: u8 = 0x04;
pub const BALL_IS_INTERACTIVE: u8 = 0x08;
/// `DSTBALL_ISSPACEJUNK` in the 2014 header; the target's own name is unknown.
pub const BALL_BIT_4: u8 = 0x10;
pub const BALL_HAS_MINIBALLS: u8 = 0x40;
const KNOWN_FLAGS: u8 = BALL_IS_FREE
    | BALL_IS_GLOBAL
    | BALL_IS_MASSIVE
    | BALL_IS_INTERACTIVE
    | BALL_BIT_4
    | BALL_HAS_MINIBALLS;

/// Ball mode bytes, the index into the target's table at 0x1003ab64. It refuses
/// 7 (boid) and 9 (miniball) as a ball's own mode (0x1003ab22).
const MODE_GOTO: u8 = 0;
const MODE_FOLLOW: u8 = 1;
const MODE_STOP: u8 = 2;
const MODE_WARP: u8 = 3;
const MODE_ORBIT: u8 = 4;
const MODE_MISSILE: u8 = 5;
const MODE_MUSHROOM: u8 = 6;
const MODE_TROLL: u8 = 8;
const MODE_FIELD: u8 = 10;
const MODE_RIGID: u8 = 11;
const MODE_FORMATION: u8 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateKind {
    Full,
    Balls,
}
#[derive(Debug, Clone, PartialEq)]
pub struct Dynamics {
    pub mass: f64,
    pub cloaked: u8,
    pub harmonic: i64,
    pub corporation: i32,
    pub alliance: i32,
}
#[derive(Debug, Clone, PartialEq)]
pub struct FreeMotion {
    pub max_velocity: f32,
    pub velocity: [f64; 3],
    pub agility: f32,
    pub speed_fraction: f32,
}
/// A ball's mode with the data the stream carries for it, fields in wire order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Goto([f64; 3]),
    Follow { target: i64, range: f32 },
    Stop,
    /// The three 8-byte fields travel in the ball's `mLastCollision`, `mFollowId`
    /// and `mOwnerId` slots (2014 writer: "total length of warp", "minimum range
    /// (as double)", "warp factor"). The target proves their sizes; their number
    /// types are that source's reading until the warp code is checked against them.
    Warp {
        destination: [f64; 3],
        effect_stamp: i32,
        total_distance: f64,
        minimum_range: f64,
        warp_factor: i64,
    },
    Orbit { target: i64, range: f32 },
    Missile {
        target: i64,
        range: f32,
        owner: i64,
        effect_stamp: i32,
        destination: [f64; 3],
    },
    Mushroom {
        range: f32,
        span: f64,
        effect_stamp: i32,
        owner: i64,
    },
    Troll { effect_stamp: i32 },
    Field,
    Rigid,
    Formation { target: i64, range: f32, effect_stamp: i32 },
}
impl Mode {
    fn byte(&self) -> u8 {
        match self {
            Mode::Goto(_) => MODE_GOTO,
            Mode::Follow { .. } => MODE_FOLLOW,
            Mode::Stop => MODE_STOP,
            Mode::Warp { .. } => MODE_WARP,
            Mode::Orbit { .. } => MODE_ORBIT,
            Mode::Missile { .. } => MODE_MISSILE,
            Mode::Mushroom { .. } => MODE_MUSHROOM,
            Mode::Troll { .. } => MODE_TROLL,
            Mode::Field => MODE_FIELD,
            Mode::Rigid => MODE_RIGID,
            Mode::Formation { .. } => MODE_FORMATION,
        }
    }
    /// Bytes of mode data after the formation byte.
    fn wire_len(&self) -> usize {
        match self {
            Mode::Stop | Mode::Field | Mode::Rigid => 0,
            Mode::Troll { .. } => 4,
            Mode::Follow { .. } | Mode::Orbit { .. } => 12,
            Mode::Formation { .. } => 16,
            Mode::Goto(_) | Mode::Mushroom { .. } => 24,
            Mode::Missile { .. } => 48,
            Mode::Warp { .. } => 52,
        }
    }
}
/// One sphere of a ball's collision shape, relative to the ball.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MiniBall {
    pub position: [f64; 3],
    pub radius: f32,
}
/// Bytes of one miniball: three doubles and a float.
const MINIBALL_LEN: usize = 28;
#[derive(Debug, Clone, PartialEq)]
pub struct Ball {
    pub id: i64,
    pub radius: f32,
    pub position: [f64; 3],
    pub flags: u8,
    pub dynamics: Option<Dynamics>,
    pub free: Option<FreeMotion>,
    pub formation: u8,
    pub mode: Mode,
    /// Present exactly when `flags` has `BALL_HAS_MINIBALLS`.
    pub miniballs: Vec<MiniBall>,
}
#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub kind: StateKind,
    pub tick: i32,
    pub balls: Vec<Ball>,
}
#[derive(Debug, Clone, Copy)]
pub struct StateLimits {
    pub bytes: usize,
    pub balls: usize,
}
/// The largest stream (bytes) and ball count one state may carry.
pub const MAX_STATE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_STATE_BALLS: usize = 1_000_000;
fn check_limits(limits: StateLimits) -> Result<()> {
    if limits.bytes < HEADER_LEN || limits.bytes > MAX_STATE_BYTES || limits.balls > MAX_STATE_BALLS {
        return Err(Error::Limit("destiny limits"));
    }
    Ok(())
}
struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}
impl Reader<'_> {
    fn read<const N: usize>(&mut self) -> Result<[u8; N]> {
        let end = self.offset.checked_add(N).ok_or(Error::Truncated)?;
        let data = self.bytes.get(self.offset..end).ok_or(Error::Truncated)?;
        self.offset = end;
        data.try_into().map_err(|_| Error::Truncated)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.read::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.read()?))
    }
    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.read()?))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.read()?))
    }
    fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_le_bytes(self.read()?))
    }
    fn f64(&mut self) -> Result<f64> {
        Ok(f64::from_le_bytes(self.read()?))
    }
    fn vector(&mut self) -> Result<[f64; 3]> {
        Ok([self.f64()?, self.f64()?, self.f64()?])
    }
}
/// Parse exactly one packet: a kind byte, the tick, then ball records to the end
/// of the stream (the target stops at the first ball ID it cannot read).
pub fn decode_state(input: &[u8], limits: StateLimits) -> Result<State> {
    check_limits(limits)?;
    if input.len() > limits.bytes {
        return Err(Error::Limit("destiny bytes"));
    }
    let mut r = Reader {
        bytes: input,
        offset: 0,
    };
    let kind = match r.u8()? {
        0 => StateKind::Full,
        1 => StateKind::Balls,
        _ => return Err(Error::Invalid("destiny packet kind")),
    };
    let tick = r.i32()?;
    let mut balls = Vec::new();
    while r.offset < input.len() {
        if balls.len() >= limits.balls {
            return Err(Error::Limit("destiny balls"));
        }
        let id = r.i64()?;
        let mode = r.u8()?;
        if !matches!(
            mode,
            MODE_GOTO..=MODE_MUSHROOM | MODE_TROLL | MODE_FIELD | MODE_RIGID | MODE_FORMATION
        ) {
            return Err(Error::Invalid("unsupported destiny ball mode"));
        }
        let radius = r.f32()?;
        let position = r.vector()?;
        let flags = r.u8()?;
        if flags & !KNOWN_FLAGS != 0 {
            return Err(Error::Invalid("unsupported destiny ball flags"));
        }
        let dynamics = if mode == MODE_RIGID {
            None
        } else {
            Some(Dynamics {
                mass: r.f64()?,
                cloaked: r.u8()?,
                harmonic: r.i64()?,
                corporation: r.i32()?,
                alliance: r.i32()?,
            })
        };
        let free = if flags & BALL_IS_FREE == 0 {
            None
        } else {
            Some(FreeMotion {
                max_velocity: r.f32()?,
                velocity: r.vector()?,
                agility: r.f32()?,
                speed_fraction: r.f32()?,
            })
        };
        let formation = r.u8()?;
        // Fields are read in the order written here, which is the wire order.
        let mode = match mode {
            MODE_GOTO => Mode::Goto(r.vector()?),
            MODE_FOLLOW => Mode::Follow {
                target: r.i64()?,
                range: r.f32()?,
            },
            MODE_STOP => Mode::Stop,
            MODE_WARP => Mode::Warp {
                destination: r.vector()?,
                effect_stamp: r.i32()?,
                total_distance: r.f64()?,
                minimum_range: r.f64()?,
                warp_factor: r.i64()?,
            },
            MODE_ORBIT => Mode::Orbit {
                target: r.i64()?,
                range: r.f32()?,
            },
            MODE_MISSILE => Mode::Missile {
                target: r.i64()?,
                range: r.f32()?,
                owner: r.i64()?,
                effect_stamp: r.i32()?,
                destination: r.vector()?,
            },
            MODE_MUSHROOM => Mode::Mushroom {
                range: r.f32()?,
                span: r.f64()?,
                effect_stamp: r.i32()?,
                owner: r.i64()?,
            },
            MODE_TROLL => Mode::Troll {
                effect_stamp: r.i32()?,
            },
            MODE_FIELD => Mode::Field,
            MODE_RIGID => Mode::Rigid,
            MODE_FORMATION => Mode::Formation {
                target: r.i64()?,
                range: r.f32()?,
                effect_stamp: r.i32()?,
            },
            _ => unreachable!(),
        };
        let mut miniballs = Vec::new();
        if flags & BALL_HAS_MINIBALLS != 0 {
            // The writer sets the flag only for a ball that has some.
            let count = usize::from(r.u16()?);
            if count == 0 {
                return Err(Error::Invalid("destiny miniball count"));
            }
            miniballs
                .try_reserve_exact(count)
                .map_err(|_| Error::Limit("destiny allocation"))?;
            for _ in 0..count {
                miniballs.push(MiniBall {
                    position: r.vector()?,
                    radius: r.f32()?,
                });
            }
        }
        balls
            .try_reserve(1)
            .map_err(|_| Error::Limit("destiny allocation"))?;
        balls.push(Ball {
            id,
            radius,
            position,
            flags,
            dynamics,
            free,
            formation,
            mode,
            miniballs,
        });
    }
    Ok(State { kind, tick, balls })
}
/// Bytes of the packet header: the kind byte and the tick.
const HEADER_LEN: usize = 5;
/// Bytes every ball has: ID, mode, radius, position, flags and the formation byte.
const BALL_LEN: usize = 39;
/// Bytes of the block every ball but a rigid one has (`Dynamics`).
const DYNAMICS_LEN: usize = 25;
/// Bytes of the block a free ball has (`FreeMotion`).
const FREE_LEN: usize = 36;
fn put_vector(out: &mut Vec<u8>, vector: [f64; 3]) {
    for value in vector {
        out.extend_from_slice(&value.to_le_bytes());
    }
}
/// Encode one packet. The stream does not carry a ball count; caller-supplied
/// limits bound total bytes and records before allocation.
pub fn encode_state(state: &State, limits: StateLimits) -> Result<Vec<u8>> {
    check_limits(limits)?;
    if state.balls.len() > limits.balls {
        return Err(Error::Limit("destiny balls"));
    }
    let mut size = HEADER_LEN;
    for ball in &state.balls {
        if ball.flags & !KNOWN_FLAGS != 0
            || (ball.flags & BALL_IS_FREE != 0) != ball.free.is_some()
            || matches!(ball.mode, Mode::Rigid) == ball.dynamics.is_some()
            || (ball.flags & BALL_HAS_MINIBALLS != 0) == ball.miniballs.is_empty()
            || ball.miniballs.len() > usize::from(u16::MAX)
        {
            return Err(Error::Invalid("inconsistent destiny ball"));
        }
        let miniballs = if ball.miniballs.is_empty() {
            0
        } else {
            2 + ball.miniballs.len() * MINIBALL_LEN
        };
        size = size
            .checked_add(
                BALL_LEN
                    + usize::from(ball.dynamics.is_some()) * DYNAMICS_LEN
                    + usize::from(ball.free.is_some()) * FREE_LEN
                    + ball.mode.wire_len()
                    + miniballs,
            )
            .ok_or(Error::Limit("destiny bytes"))?;
        if size > limits.bytes {
            return Err(Error::Limit("destiny bytes"));
        }
    }
    let mut out = Vec::new();
    out.try_reserve_exact(size)
        .map_err(|_| Error::Limit("destiny allocation"))?;
    out.push(match state.kind {
        StateKind::Full => 0,
        StateKind::Balls => 1,
    });
    out.extend_from_slice(&state.tick.to_le_bytes());
    for ball in &state.balls {
        out.extend_from_slice(&ball.id.to_le_bytes());
        out.push(ball.mode.byte());
        out.extend_from_slice(&ball.radius.to_le_bytes());
        put_vector(&mut out, ball.position);
        out.push(ball.flags);
        if let Some(v) = &ball.dynamics {
            out.extend_from_slice(&v.mass.to_le_bytes());
            out.push(v.cloaked);
            out.extend_from_slice(&v.harmonic.to_le_bytes());
            out.extend_from_slice(&v.corporation.to_le_bytes());
            out.extend_from_slice(&v.alliance.to_le_bytes());
        }
        if let Some(v) = &ball.free {
            out.extend_from_slice(&v.max_velocity.to_le_bytes());
            put_vector(&mut out, v.velocity);
            out.extend_from_slice(&v.agility.to_le_bytes());
            out.extend_from_slice(&v.speed_fraction.to_le_bytes());
        }
        out.push(ball.formation);
        match ball.mode {
            Mode::Goto(destination) => put_vector(&mut out, destination),
            Mode::Follow { target, range } | Mode::Orbit { target, range } => {
                out.extend_from_slice(&target.to_le_bytes());
                out.extend_from_slice(&range.to_le_bytes());
            }
            Mode::Warp {
                destination,
                effect_stamp,
                total_distance,
                minimum_range,
                warp_factor,
            } => {
                put_vector(&mut out, destination);
                out.extend_from_slice(&effect_stamp.to_le_bytes());
                out.extend_from_slice(&total_distance.to_le_bytes());
                out.extend_from_slice(&minimum_range.to_le_bytes());
                out.extend_from_slice(&warp_factor.to_le_bytes());
            }
            Mode::Missile {
                target,
                range,
                owner,
                effect_stamp,
                destination,
            } => {
                out.extend_from_slice(&target.to_le_bytes());
                out.extend_from_slice(&range.to_le_bytes());
                out.extend_from_slice(&owner.to_le_bytes());
                out.extend_from_slice(&effect_stamp.to_le_bytes());
                put_vector(&mut out, destination);
            }
            Mode::Mushroom {
                range,
                span,
                effect_stamp,
                owner,
            } => {
                out.extend_from_slice(&range.to_le_bytes());
                out.extend_from_slice(&span.to_le_bytes());
                out.extend_from_slice(&effect_stamp.to_le_bytes());
                out.extend_from_slice(&owner.to_le_bytes());
            }
            Mode::Troll { effect_stamp } => out.extend_from_slice(&effect_stamp.to_le_bytes()),
            Mode::Formation {
                target,
                range,
                effect_stamp,
            } => {
                out.extend_from_slice(&target.to_le_bytes());
                out.extend_from_slice(&range.to_le_bytes());
                out.extend_from_slice(&effect_stamp.to_le_bytes());
            }
            Mode::Stop | Mode::Field | Mode::Rigid => {}
        }
        if !ball.miniballs.is_empty() {
            out.extend_from_slice(&(ball.miniballs.len() as u16).to_le_bytes());
            for miniball in &ball.miniballs {
                put_vector(&mut out, miniball.position);
                out.extend_from_slice(&miniball.radius.to_le_bytes());
            }
        }
    }
    debug_assert_eq!(out.len(), size);
    Ok(out)
}

/// The argument shapes are from the 2014 engine bindings; the outer action
/// tuple and dispatch names are visible in the target Python client.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Movement {
    GotoPoint { id: i64, point: [f64; 3] },
    GotoDirection { id: i64, direction: [f64; 3] },
    FollowBall { id: i64, target: i64, range: f32 },
    Orbit { id: i64, target: i64, range: f32 },
    Stop { id: i64 },
    SetSpeedFraction { id: i64, fraction: f32 },
}
/// Build a nonempty list of same-tick `(tick, (method, args))` actions. These
/// are only a payload component; routing and notification transport are not inferred.
pub fn movement_batch(tick: i32, actions: &[Movement], limits: Limits) -> Result<Graph> {
    if actions.is_empty() || actions.len() > limits.container_items || actions.len() > 4096 {
        return Err(Error::Limit("destiny actions"));
    }
    let max_nodes = actions
        .len()
        .checked_mul(9)
        .and_then(|n| n.checked_add(2))
        .ok_or(Error::Limit("destiny nodes"))?;
    if max_nodes > limits.nodes {
        return Err(Error::Limit("destiny nodes"));
    }
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    graph
        .nodes
        .try_reserve(max_nodes)
        .map_err(|_| Error::Limit("destiny allocation"))?;
    graph.nodes.push(Value::Int(i64::from(tick)));
    let mut entries = Vec::with_capacity(actions.len());
    for action in actions {
        let (name, args): (&[u8], Vec<Value>) = match *action {
            Movement::GotoPoint { id, point } => (
                b"GotoPoint",
                vec![
                    Value::Int(id),
                    Value::Float(point[0]),
                    Value::Float(point[1]),
                    Value::Float(point[2]),
                ],
            ),
            Movement::GotoDirection { id, direction } => (
                b"GotoDirection",
                vec![
                    Value::Int(id),
                    Value::Float(direction[0]),
                    Value::Float(direction[1]),
                    Value::Float(direction[2]),
                ],
            ),
            Movement::FollowBall { id, target, range } => (
                b"FollowBall",
                vec![
                    Value::Int(id),
                    Value::Int(target),
                    Value::Float(f64::from(range)),
                ],
            ),
            Movement::Orbit { id, target, range } => (
                b"Orbit",
                vec![
                    Value::Int(id),
                    Value::Int(target),
                    Value::Float(f64::from(range)),
                ],
            ),
            Movement::Stop { id } => (b"Stop", vec![Value::Int(id)]),
            Movement::SetSpeedFraction { id, fraction } => (
                b"SetSpeedFraction",
                vec![Value::Int(id), Value::Float(f64::from(fraction))],
            ),
        };
        let name_id = graph.nodes.len();
        graph.nodes.push(Value::Bytes(name.to_vec()));
        let mut ids = Vec::with_capacity(args.len());
        for value in args {
            ids.push(graph.nodes.len());
            graph.nodes.push(value);
        }
        let args_id = graph.nodes.len();
        graph.nodes.push(Value::Tuple(ids));
        let action_id = graph.nodes.len();
        graph.nodes.push(Value::Tuple(vec![name_id, args_id]));
        entries.push(graph.nodes.len());
        graph.nodes.push(Value::Tuple(vec![0, action_id]));
    }
    graph.root = graph.nodes.len();
    graph.nodes.push(Value::List(entries));
    // Validate the same encoder bounds the eventual caller must use.
    crate::encode_legacy(&graph, limits)?;
    Ok(graph)
}

/// Borrow an action's tuple, preserving opaque argument nodes and order.
pub fn view_action(graph: &Graph, id: NodeId) -> Result<(i64, NodeId, NodeId)> {
    let Some(Value::Tuple(entry)) = graph.nodes.get(id) else {
        return Err(Error::Invalid("destiny action"));
    };
    if entry.len() != 2 {
        return Err(Error::Invalid("destiny action arity"));
    }
    let Some(Value::Int(tick)) = graph.nodes.get(entry[0]) else {
        return Err(Error::Invalid("destiny action tick"));
    };
    let Some(Value::Tuple(action)) = graph.nodes.get(entry[1]) else {
        return Err(Error::Invalid("destiny action call"));
    };
    if action.len() != 2
        || !matches!(
            graph.nodes.get(action[0]),
            Some(Value::Bytes(_) | Value::StringTable(_))
        )
        || !matches!(graph.nodes.get(action[1]), Some(Value::Tuple(_)))
    {
        return Err(Error::Invalid("destiny action shape"));
    }
    Ok((*tick, action[0], action[1]))
}

#[cfg(test)]
mod tests {
    use super::*;
    const LIMITS: StateLimits = StateLimits {
        bytes: 1024,
        balls: 4,
    };

    #[test]
    fn source_layout_fixture_rigid_and_free_stopped_ball() {
        // Written directly from the source's field order and Windows type sizes,
        // not by the encoder: stream header, rigid ball, then a free stop ball.
        let mut bytes = vec![0, 0x78, 0x56, 0x34, 0x12];
        bytes.extend_from_slice(&11i64.to_le_bytes());
        bytes.push(11); // rigid: no dynamics block
        bytes.extend_from_slice(&2f32.to_le_bytes());
        for n in [1f64, 2., 3.] {
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        bytes.extend_from_slice(&[2, 9]); // global, formation
        bytes.extend_from_slice(&22i64.to_le_bytes());
        bytes.push(2); // stop
        bytes.extend_from_slice(&4f32.to_le_bytes());
        for n in [5f64, 6., 7.] {
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        bytes.push(1); // free
        bytes.extend_from_slice(&8f64.to_le_bytes());
        bytes.push(0);
        bytes.extend_from_slice(&(-1i64).to_le_bytes());
        bytes.extend_from_slice(&(-2i32).to_le_bytes());
        bytes.extend_from_slice(&(-3i32).to_le_bytes());
        bytes.extend_from_slice(&9f32.to_le_bytes());
        for n in [10f64, 11., 12.] {
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        bytes.extend_from_slice(&0.5f32.to_le_bytes());
        bytes.extend_from_slice(&0.25f32.to_le_bytes());
        bytes.push(3);
        let state = decode_state(&bytes, LIMITS).unwrap();
        assert_eq!(state.tick, 0x12345678);
        assert_eq!(state.balls.len(), 2);
        assert_eq!(state.balls[0].mode, Mode::Rigid);
        assert_eq!(
            state.balls[1].free.as_ref().unwrap().velocity,
            [10., 11., 12.]
        );
        assert_eq!(encode_state(&state, LIMITS).unwrap(), bytes);
        for n in [1, 4, 6, 14, bytes.len() - 1] {
            assert!(decode_state(&bytes[..n], LIMITS).is_err());
        }
        assert!(matches!(
            decode_state(&bytes, StateLimits { balls: 1, ..LIMITS }),
            Err(Error::Limit(_))
        ));
        let mut unsupported = bytes.clone();
        unsupported[13] = 7;
        assert!(matches!(
            decode_state(&unsupported, LIMITS),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn movement_action_envelope_preserves_tick_and_argument_order() {
        let graph = movement_batch(
            42,
            &[
                Movement::GotoPoint {
                    id: 7,
                    point: [1., 2., 3.],
                },
                Movement::Stop { id: 9 },
            ],
            Limits::default(),
        )
        .unwrap();
        let Value::List(entries) = &graph.nodes[graph.root] else {
            panic!("batch")
        };
        let (tick, method, args) = view_action(&graph, entries[0]).unwrap();
        assert_eq!(tick, 42);
        assert_eq!(graph.nodes[method], Value::Bytes(b"GotoPoint".to_vec()));
        let Value::Tuple(args) = &graph.nodes[args] else {
            panic!("arguments")
        };
        assert_eq!(
            args.iter().map(|&i| &graph.nodes[i]).collect::<Vec<_>>(),
            vec![
                &Value::Int(7),
                &Value::Float(1.),
                &Value::Float(2.),
                &Value::Float(3.)
            ]
        );
        assert_eq!(view_action(&graph, entries[1]).unwrap().0, 42);
        assert!(movement_batch(0, &[], Limits::default()).is_err());
    }

    #[test]
    fn mode_payloads_and_inconsistent_flags() {
        let dynamics = Dynamics {
            mass: 1.0,
            cloaked: 0,
            harmonic: -1,
            corporation: -1,
            alliance: -1,
        };
        let mut ball = Ball {
            id: 8,
            radius: 3.0,
            position: [1.0, 2.0, 3.0],
            flags: 0,
            dynamics: Some(dynamics),
            free: None,
            formation: 0,
            mode: Mode::Goto([4.0, 5.0, 6.0]),
            miniballs: Vec::new(),
        };
        // Each mode with the bytes the target reads for it after the formation
        // byte (destiny.dll table 0x1003ab64).
        for (mode, mode_byte, mode_len) in [
            (Mode::Goto([4.0, 5.0, 6.0]), 0u8, 24usize),
            (
                Mode::Follow {
                    target: 123,
                    range: 7.0,
                },
                1,
                12,
            ),
            (Mode::Stop, 2, 0),
            (
                Mode::Warp {
                    destination: [4.0, 5.0, 6.0],
                    effect_stamp: 9,
                    total_distance: 1.0e9,
                    minimum_range: 15_000.0,
                    warp_factor: 30,
                },
                3,
                52,
            ),
            (
                Mode::Orbit {
                    target: 321,
                    range: 8.0,
                },
                4,
                12,
            ),
            (
                Mode::Missile {
                    target: 123,
                    range: 7.0,
                    owner: 456,
                    effect_stamp: 9,
                    destination: [4.0, 5.0, 6.0],
                },
                5,
                48,
            ),
            (
                Mode::Mushroom {
                    range: 7.0,
                    span: 2.5,
                    effect_stamp: 9,
                    owner: 456,
                },
                6,
                24,
            ),
            (Mode::Troll { effect_stamp: 9 }, 8, 4),
            (Mode::Field, 10, 0),
            (
                Mode::Formation {
                    target: 123,
                    range: 7.0,
                    effect_stamp: 9,
                },
                12,
                16,
            ),
        ] {
            ball.mode = mode;
            let state = State {
                kind: StateKind::Balls,
                tick: 17,
                balls: vec![ball.clone()],
            };
            let wire = encode_state(&state, LIMITS).unwrap();
            // Header 5, the common 39 and the 25-byte dynamics block, then the mode's own.
            assert_eq!(wire.len(), 5 + 39 + 25 + mode_len);
            assert_eq!(wire[5 + 8], mode_byte);
            assert_eq!(decode_state(&wire, LIMITS).unwrap(), state);
            if mode_len > 0 {
                assert!(decode_state(&wire[..wire.len() - 1], LIMITS).is_err());
            }
        }
        // The target refuses boid (7) and miniball (9) as a ball's own mode.
        for refused in [7u8, 9, 13] {
            let state = State {
                kind: StateKind::Balls,
                tick: 17,
                balls: vec![ball.clone()],
            };
            let mut wire = encode_state(&state, LIMITS).unwrap();
            wire[5 + 8] = refused;
            assert!(matches!(decode_state(&wire, LIMITS), Err(Error::Invalid(_))));
        }
        // Miniballs: flag 0x40, a 16-bit count, then three doubles and a float each.
        ball.mode = Mode::Stop;
        ball.flags = BALL_HAS_MINIBALLS;
        ball.miniballs = vec![
            MiniBall {
                position: [1.0, 0.0, 0.0],
                radius: 2.0,
            },
            MiniBall {
                position: [0.0, -1.0, 0.5],
                radius: 3.0,
            },
        ];
        let state = State {
            kind: StateKind::Full,
            tick: 17,
            balls: vec![ball.clone()],
        };
        let wire = encode_state(&state, LIMITS).unwrap();
        assert_eq!(wire.len(), 5 + 39 + 25 + 2 + 2 * 28);
        assert_eq!(&wire[5 + 39 + 25..5 + 39 + 25 + 2], &2u16.to_le_bytes());
        assert_eq!(decode_state(&wire, LIMITS).unwrap(), state);
        assert!(decode_state(&wire[..wire.len() - 1], LIMITS).is_err());
        // The flag and the list must agree, both ways.
        ball.flags = 0;
        let unflagged = State {
            kind: StateKind::Full,
            tick: 0,
            balls: vec![ball.clone()],
        };
        assert!(matches!(
            encode_state(&unflagged, LIMITS),
            Err(Error::Invalid(_))
        ));
        ball.miniballs.clear();
        ball.flags = BALL_HAS_MINIBALLS;
        let empty = State {
            kind: StateKind::Full,
            tick: 0,
            balls: vec![ball.clone()],
        };
        assert!(matches!(encode_state(&empty, LIMITS), Err(Error::Invalid(_))));
        ball.flags = BALL_IS_FREE; // free bit without its conditional data
        let state = State {
            kind: StateKind::Full,
            tick: 0,
            balls: vec![ball],
        };
        assert!(matches!(
            encode_state(&state, LIMITS),
            Err(Error::Invalid(_))
        ));
    }
}

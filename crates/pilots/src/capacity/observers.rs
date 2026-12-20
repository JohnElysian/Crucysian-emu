//! Offline load sample. Identical grids are independent observations with
//! private client state. Every observer decodes each action and advances its
//! own ship. No sockets, world database, private pilot data or game logins.
use crate::{
    sight::Sight,
    wire::{Arg::*, LIMITS, Node, Session, tag},
};
use anyhow::{Result, ensure};
use crucysian_protocol::{
    Graph, Value, decode,
    destiny::{
        self as stream, BALL_IS_FREE, BALL_IS_INTERACTIVE, BALL_IS_MASSIVE, Ball, Dynamics,
        FreeMotion, Mode, Movement, State, StateKind,
    },
    encode_legacy,
};
use std::{hint::black_box, time::Instant};

fn grid(ships: usize) -> Result<Vec<u8>> {
    let balls = (1..=ships as i64)
        .map(|id| Ball {
            id,
            radius: 40.,
            position: [id as f64 * 400., 0., 0.],
            flags: BALL_IS_FREE | BALL_IS_INTERACTIVE | BALL_IS_MASSIVE,
            dynamics: Some(Dynamics {
                mass: 1_200_000.,
                cloaked: 0,
                harmonic: 0,
                corporation: 0,
                alliance: 0,
            }),
            free: Some(FreeMotion {
                max_velocity: 330.,
                velocity: [0.; 3],
                agility: 3.2,
                speed_fraction: 1.,
            }),
            formation: 0,
            mode: Mode::Stop,
            miniballs: Vec::new(),
        })
        .collect();
    Ok(stream::encode_state(
        &State {
            kind: StateKind::Full,
            tick: 1,
            balls,
        },
        stream::StateLimits {
            bytes: 1024 * 1024,
            balls: ships,
        },
    )?)
}
fn initial(body: &[u8], ship: i64, ships: usize) -> Result<Vec<u8>> {
    let state = Kv(vec![
        ("ego", I(ship)),
        ("solItem", Kv(vec![("itemID", I(1))])),
        ("state", Bytes(body.to_vec())),
        (
            "slims",
            List(
                (1..=ships as i64)
                    .map(|id| {
                        Kv(vec![
                            ("itemID", I(id)),
                            ("typeID", I(588)),
                            ("charID", I(id)),
                        ])
                    })
                    .collect(),
            ),
        ),
    ]);
    let entry = Tuple(vec![I(1), Tuple(vec![tag("SetState"), Tuple(vec![state])])]);
    Tuple(vec![List(vec![entry]), B(false)]).encode()
}
fn commands(tick: i32, ships: usize) -> Result<Vec<u8>> {
    let actions = (1..=ships as i64)
        .map(|id| Movement::GotoPoint {
            id,
            point: [id as f64 * 400., 50_000., tick as f64],
        })
        .collect::<Vec<_>>();
    let mut graph = stream::movement_batch(tick, &actions, LIMITS)?;
    let actions = graph.root;
    let wait = graph.nodes.len();
    graph.nodes.push(Value::Bool(false));
    graph.root = graph.nodes.len();
    graph.nodes.push(Value::Tuple(vec![actions, wait]));
    Ok(encode_legacy(&graph, LIMITS)?)
}
fn observe(sight: &mut Sight, session: &Session, graph: &Graph) -> Result<()> {
    sight.receive(
        "DoDestinyUpdate",
        Node {
            g: graph,
            id: graph.root,
            t: &[],
        },
        session,
    )
}
pub(super) fn sample(
    systems: usize,
    ships: usize,
    frames: usize,
    deadline: Instant,
) -> Result<u64> {
    ensure!(
        systems > 0
            && ships > 0
            && systems.saturating_mul(ships) <= 1024
            && (3..=9).contains(&frames),
        "Invalid observation sample"
    );
    let mut clients = Vec::with_capacity(ships * systems);
    let body = grid(ships)?;
    for id in 1..=ships as i64 {
        ensure!(Instant::now() < deadline, "Pilot sample timed out");
        let graph = decode(&initial(&body, id, ships)?, LIMITS)?;
        for _ in 0..systems {
            let mut session = Session::default();
            session.ship = id;
            session.system = 1;
            let mut sight = Sight::default();
            observe(&mut sight, &session, &graph)?;
            ensure!(
                sight.ego == id && sight.contacts.len() == ships,
                "Incomplete observation"
            );
            clients.push((session, sight));
        }
    }
    let mut times = Vec::with_capacity(frames);
    for frame in 0..frames {
        let bytes = commands(2 + frame as i32, ships)?;
        let start = Instant::now();
        for batch in clients.chunks_mut(64) {
            ensure!(Instant::now() < deadline, "Pilot sample timed out");
            for (session, sight) in batch {
                let graph = decode(black_box(&bytes), LIMITS)?;
                observe(sight, session, &graph)?;
            }
        }
        times.push(start.elapsed().as_micros().max(1) as u64);
    }
    ensure!(
        clients
            .iter()
            .all(|(_, s)| s.me().is_some_and(|m| m.pos[1] > 0.)),
        "Missing predicted pilot motion"
    );
    times.sort_unstable();
    Ok(times[frames / 2])
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn each_observer_decodes_a_whole_broadcast_and_moves_its_own_ship() -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        assert!(sample(2, 8, 4, deadline)? > 0);
        assert!(sample(1, 32, 4, deadline)? > 0);
        assert!(sample(1024, 2, 4, deadline).is_err());
        Ok(())
    }
    #[test]
    #[ignore = "offline 1,024-pilot component timings, use an optimised build"]
    fn measure_real_update_paths() -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        for systems in [32, 128] {
            let micros = sample(systems, 1024 / systems, 7, deadline)?;
            eprintln!(
                "{systems} grids, 1,024 independent observers, median {micros} us for one movement broadcast per grid"
            );
        }
        Ok(())
    }
}

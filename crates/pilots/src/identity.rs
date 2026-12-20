//! The normal account character selector and creation flow. A slot never borrows
//! a second pilot, cancels a deletion or rolls a new character to replenish assets.
use crate::{
    pilot::station::{Priority, Stations, Turn},
    wire::{Arg, Arg::*, Client, Refused, tag},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::character_names::character_name_policy_error;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

const SELECTOR: &str = "charUnboundMgr";

/// Stable variation between careers, schools, routes and conversation choices.
/// No game decisions are made with the login secret.
pub fn mix(mut n: u64) -> u64 {
    n = n.wrapping_add(0x9e37_79b9_7f4a_7c15);
    n = (n ^ (n >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    n = (n ^ (n >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    n ^ (n >> 31)
}
pub fn signature(server: &[u8; 32]) -> u64 {
    u64::from_le_bytes(Sha256::digest(server)[..8].try_into().unwrap())
}
fn name(seed: u64) -> String {
    const FIRST: &[&str] = &[
        "Ari", "Sio", "Kel", "Da", "Nai", "Yve", "Ar", "Ta", "Ash", "Oli", "Hel", "Rae", "Lee",
        "El", "Fay", "Rui", "Kai", "Zan", "Nis", "Lys", "Uma", "Ina", "Mei", "Ves", "Sa", "Ren",
        "Dre", "Ra", "Te", "Eli", "Uma", "Cor", "Mae", "Vik", "Zoe", "Iss",
    ];
    const END: &[&str] = &[
        "an", "a", "na", "s", "ro", "n", "ia", "den", "la", "ri", "sha", "el", "ra", "in", "len",
        "ne", "do", "ris", "ya", "ir", "lo", "en", "da", "ryn", "van", "lek", "ra", "mi", "to",
        "xi", "ca", "t",
    ];
    const STEM: &[&str] = &[
        "Kess", "Marren", "Dusk", "Flint", "Had", "Oris", "Fenn", "Tenn", "Ash", "Vall", "Norr",
        "Ish", "Vel", "Sol", "Cor", "Rey", "Hal", "Ell", "Lin", "Cal", "Qin", "Tor", "Winn",
        "Haas", "Lark", "Pet", "Nav", "Nox", "Yar", "Pell", "Des", "Orr", "Ryn", "Enn", "Bast",
        "Kim", "Kair", "Vale", "Tarr", "Shar", "Ald", "Mor", "Sen", "Kell", "Eth", "Dell", "Herr",
        "War",
    ];
    const LAST: &[&str] = &[
        "", "man", "eri", "an", "i", "e", "een", "in", "en", "is", "or", "on", "ix", "ett", "er",
        "well", "ing", "et", "ard", "ani", "ryn", "o", "ian", "ra", "ar", "holm", "as", "son",
        "oro", "enko", "era", "es", "ell", "us", "eri", "ale", "dal", "ow", "ran", "erik",
    ];
    let pick = |i, x: &'static [&'static str]| x[mix(seed ^ i) as usize % x.len()];
    format!(
        "{}{} {}{}",
        pick(1, FIRST),
        pick(2, END),
        pick(3, STEM),
        pick(4, LAST)
    )
}
fn appearance(seed: u64) -> (Arg, Arg) {
    let xyz = || Tuple(vec![F(0.), F(0.), F(0.)]);
    let doll = Kv(vec![
        (
            "appearance",
            Named(
                "paperDoll.AppearanceRow",
                vec![F((seed % 101) as f64 / 100.)],
            ),
        ),
        ("sculpts", List(vec![])),
        ("modifiers", List(vec![])),
        ("colors", List(vec![])),
    ]);
    let portrait = Kv(vec![
        ("cameraPosition", xyz()),
        ("cameraFieldOfView", F(0.3)),
        ("cameraPoi", xyz()),
        ("backgroundID", I(1 + (seed % 81) as i64)),
        ("lightID", I(10866)),
        ("lightColorID", I(10866)),
        ("lightIntensity", F(0.5)),
        (
            "poseData",
            Dict(vec![
                ("PortraitPoseNumber", F((mix(seed) % 6) as f64)),
                ("HeadLookTarget", xyz()),
            ]),
        ),
    ]);
    (doll, portrait)
}

async fn create(
    c: &mut Client,
    slot: usize,
    clustered: bool,
    universe: u64,
    observed: &impl Fn(Duration),
) -> Result<(i64, String)> {
    let basic = c.service(SELECTOR, "GetCharCreationInfo", vec![]).await?;
    let extra = c
        .service(SELECTOR, "GetCharNewExtraCreationInfo", vec![])
        .await?;
    let mut schools: Vec<_> = extra
        .root()
        .get("schools")
        .context("No schools")?
        .items()
        .filter_map(|n| n.int("schoolID").zip(n.int("raceID")))
        .collect();
    schools.sort_unstable();
    ensure!(!schools.is_empty(), "No available schools");
    // A neighbourhood shares markets, belts and Local. Spreading the schools
    // trades throughput for varied starting locations without moving any pilot.
    let group = (slot - 1) / if clustered { 24 } else { 1 };
    let (school, race) = schools[(group + universe as usize % schools.len()) % schools.len()];
    let seed = mix(universe ^ slot as u64);
    let races = basic.root().get("bloodlines").context("No bloodlines")?;
    let choices: Vec<_> = extra
        .root()
        .get("ancestries")
        .context("No ancestries")?
        .items()
        .filter_map(|a| {
            let blood = a.int("bloodlineID")?;
            (races
                .items()
                .any(|b| b.int("bloodlineID") == Some(blood) && b.int("raceID") == Some(race)))
            .then_some((blood, a.int("ancestryID")?))
        })
        .collect();
    ensure!(!choices.is_empty(), "No compatible ancestry");
    let (bloodline, ancestry) = choices[seed as usize % choices.len()];
    for attempt in 0..16 {
        let candidate = name(mix(seed ^ attempt));
        if character_name_policy_error(&candidate).is_some() {
            continue;
        }
        let text = Text(candidate.clone());
        match c
            .service(SELECTOR, "ValidateNameEx", vec![text.clone()])
            .await?
            .root()
            .integer()
        {
            Some(1) => {}
            Some(-101) => continue,
            _ => bail!("New character name was declined"),
        }
        let (doll, portrait) = appearance(seed);
        let started = Instant::now();
        let created = c
            .service(
                SELECTOR,
                "CreateCharacterWithDoll",
                vec![
                    text,
                    I(bloodline),
                    I(((seed >> 8) % 2) as i64),
                    I(ancestry),
                    doll,
                    portrait,
                    I(school),
                ],
            )
            .await;
        observed(started.elapsed());
        let id = created?
            .root()
            .integer()
            .filter(|n| *n > 0)
            .context("Character creation did not return an ID")?;
        return Ok((id, candidate));
    }
    bail!("No unique pilot name available")
}
pub async fn enter(
    c: &mut Client,
    slot: usize,
    clustered: bool,
    universe: u64,
    stations: &Stations,
    observed: impl Fn(Duration),
) -> Result<(String, Option<Turn>, Option<i64>)> {
    let list = c.service(SELECTOR, "GetCharactersToSelect", vec![]).await?;
    let (id, name) = if list.root().seq().is_empty() {
        ensure!(
            matches!(
                list.root().value(),
                crucysian_protocol::Value::NewObj { .. }
                    | crucysian_protocol::Value::Reduce { .. }
                    | crucysian_protocol::Value::List(_)
            ),
            "Invalid character list"
        );
        create(c, slot, clustered, universe, &observed).await?
    } else {
        ensure!(
            list.root().seq().len() == 1,
            "A pilot account has multiple characters. Slot held"
        );
        let row = list.rows().next().context("Invalid selection")?;
        ensure!(
            row.int("deletePrepareDateTime").unwrap_or(0) == 0,
            "The pilot is awaiting deletion"
        );
        (
            row.int("characterID").context("No character ID")?,
            row.text("characterName")
                .context("No character name")?
                .to_owned(),
        )
    };
    let (station, queue_end) = {
        let detail = c
            .service(SELECTOR, "GetCharacterToSelect", vec![I(id)])
            .await?;
        let row = detail.rows().next().context("Missing character details")?;
        (
            row.int("stationID").filter(|&id| id > 0),
            row.int("skillQueueEndTime").filter(|&end| end > 0),
        )
    };
    // A character already in space has no station queue. Time just the
    // selection RPC, with the turn held until the next service reply.
    let turn = match station {
        Some(station) => {
            stations
                .wait(station, c, |_| Some(Priority::Routine))
                .await?
        }
        None => None,
    };
    let started = Instant::now();
    let selected = c
        .service(SELECTOR, "SelectCharacterID", vec![I(id), B(false), Nil])
        .await;
    observed(started.elapsed());
    selected?;
    ensure!(
        c.session.character == id && c.session.system > 0,
        "Waiting for character session"
    );
    Ok((name, turn, queue_end))
}
pub fn channel(field: &str, id: i64) -> Arg {
    Tuple(vec![Tuple(vec![tag(field), I(id)])])
}
fn join_backoff(error: &anyhow::Error, pilot: i64, attempt: u32) -> Option<Duration> {
    let refused = error.downcast_ref::<Refused>()?;
    if !refused.busy() || refused.method != "JoinChannels" || attempt >= 5 {
        return None;
    }
    let delay = 85_u64 << attempt;
    Some(Duration::from_millis(
        delay + mix(pilot as u64 ^ u64::from(attempt)) % delay,
    ))
}
pub async fn join(c: &mut Client) -> Result<()> {
    let pilot = c.session.character;
    let mut attempt = 0;
    loop {
        let s = &c.session;
        ensure!(pilot > 0 && s.character == pilot, "Chat selection changed");
        let mut channels = vec![
            channel("solarsystemid2", s.system),
            channel("corpid", s.corp),
        ];
        if s.alliance > 0 {
            channels.push(channel("allianceid", s.alliance));
        }
        let Err(error) = c
            .service("LSC", "JoinChannels", vec![List(channels), I(s.role)])
            .await
        else {
            return Ok(());
        };
        // A peer can be changing Local membership. Only the explicit Busy
        // reply is retryable. Drain normal notifications during the wait.
        let Some(delay) = join_backoff(&error, pilot, attempt) else {
            return Err(error);
        };
        c.wait(delay).await?;
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_only_busy_channel_joins_with_a_bounded_delay() {
        let refused = |method, busy: bool| {
            anyhow::Error::new(Refused {
                method,
                error: busy.then_some(crucysian_protocol::exceptions::PublicError::Busy),
                reason: "Server busy".into(),
            })
            .context("Calling JoinChannels")
        };
        assert_eq!(join_backoff(&refused("JoinChannels", false), 1, 0), None);
        assert_eq!(join_backoff(&refused("SendMessage", true), 1, 0), None);
        assert_eq!(join_backoff(&anyhow::anyhow!("Server busy"), 1, 0), None);
        let join = refused("JoinChannels", true);
        for attempt in 0..5 {
            let base = 85_u64 << attempt;
            let delay = join_backoff(&join, 1, attempt).unwrap().as_millis() as u64;
            assert!((base..2 * base).contains(&delay));
        }
        assert_eq!(join_backoff(&join, 1, 5), None);
    }
    #[test]
    fn names_cover_a_full_server() {
        let mut used = std::collections::HashSet::new();
        for slot in 1..=9999 {
            let seed = mix(slot);
            assert!((0..16).any(|i| {
                let n = name(mix(seed ^ i));
                character_name_policy_error(&n).is_none() && used.insert(n)
            }));
        }
    }
}

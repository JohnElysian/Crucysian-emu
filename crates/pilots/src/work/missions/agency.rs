//! The directory is public. Offers, objectives, cargo and standings are
//! always read over the selected character's own client connection.
use super::*;
use crate::wire::{Client, Node};
use anyhow::ensure;

pub(super) const REQUEST: i64 = 2;
pub(super) const ACCEPT: i64 = 3;
pub(super) const COMPLETE: i64 = 6;
pub(super) const REMOTE: i64 = 7;
pub(super) const DECLINE: i64 = 9;
pub(super) const QUIT: i64 = 11;
pub(super) const CONFIRM: i64 = 18;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Agent {
    pub id: i64,
    pub system: i64,
    pub station: i64,
    pub corp: i64,
    pub faction: i64,
    pub level: u8,
    pub freight: bool,
}
impl Agent {
    pub fn label(self) -> &'static str {
        if self.freight {
            "Distribution"
        } else {
            "Security"
        }
    }
    pub fn port(self) -> Destination {
        Destination {
            place: Place::Station(self.station),
            system: self.system,
        }
    }
}

#[derive(Default)]
pub(crate) struct Directory {
    pub(super) by_id: HashMap<i64, Agent>,
    pub(super) by_system: HashMap<i64, Vec<Agent>>,
}
impl Directory {
    pub(super) async fn fetch(c: &mut Client, map: &Catalog) -> Result<Self> {
        let reply = c.service("agentMgr", "GetAgents", vec![]).await?;
        let mut directory = Directory::default();
        for row in reply.rows() {
            let (Some(id), Some(station), Some(corp), Some(division), Some(level), Some(2)) = (
                row.int("agentID"),
                row.int("stationID"),
                row.int("corporationID"),
                row.int("divisionID"),
                row.int("level"),
                row.int("agentTypeID"),
            ) else {
                continue;
            };
            if !(1..=4).contains(&level) || !matches!(division, 22 | 24) {
                continue;
            }
            let Some(&system) = map.station_system.get(&station) else {
                continue;
            };
            let agent = Agent {
                id,
                station,
                corp,
                system,
                level: level as u8,
                freight: division == 22,
                faction: map.npc_factions.get(&corp).copied().unwrap_or_default(),
            };
            directory.by_id.insert(id, agent);
            directory.by_system.entry(system).or_default().push(agent);
        }
        ensure!(
            !directory.by_id.is_empty(),
            "Agent directory contains no regular stations"
        );
        Ok(directory)
    }
}

pub(super) async fn standings(c: &mut Client) -> Result<HashMap<i64, f64>> {
    let reply = c.service("standing2", "GetCharStandings", vec![]).await?;
    Ok(reply
        .rows()
        .filter_map(|r| r.int("fromID").zip(r.num("standing")))
        .collect())
}

pub(super) async fn journal(c: &mut Client) -> Result<Vec<(i64, bool)>> {
    let reply = c.service("agentMgr", "GetMyJournalDetails", vec![]).await?;
    let list = reply.root().index(0).context("Missing mission journal")?;
    list.items()
        .map(|row| {
            let id = row
                .index(4)
                .and_then(Node::integer)
                .context("Missing issuer")?;
            let status = row
                .index(0)
                .and_then(Node::integer)
                .context("Missing contract state")?;
            ensure!(matches!(status, 1 | 2), "Unknown contract state");
            Ok((id, status == 2))
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Shipment {
    pub ty: i64,
    pub quantity: i64,
    pub volume: f64,
    pub port: Destination,
    pub loaded: bool,
    // Confirmed through the same personal briefing shown by the Journal.
    pub split: Option<(i64, i64)>,
}
#[derive(Clone, Copy, Debug)]
pub(super) struct Job {
    pub agent: Agent,
    pub ticket: i64,
    pub accepted: bool,
    pub complete: bool,
    pub cargo: Option<Shipment>,
    pub entry: Option<[f64; 3]>,
    pub progress: Option<(u8, u8)>,
    pub reward: f64,
    pub lp: u64,
}
// Only a hint for picking a manageable fight and deciding when to retry.
// Never infer completion or payment from briefing text.
fn objective_count(text: &str) -> Option<(u8, u8)> {
    let before = text.split_once("</b> ships destroyed.")?.0;
    let (done, total) = before.rsplit_once("<b>")?.1.split_once(" of ")?;
    let (done, total) = (done.parse().ok()?, total.parse().ok()?);
    (total > 0 && done <= total).then_some((done, total))
}
#[test]
fn briefing_progress_is_optional_and_bounded() {
    assert_eq!(
        objective_count(
            "Destroy the Angel forces. <b>2 of 4</b> ships destroyed. The next targets are in pocket 2 of 3."
        ),
        Some((2, 4))
    );
    assert_eq!(objective_count("Missing count"), None);
    assert_eq!(objective_count("<b>3 of 2</b> ships destroyed."), None);
}
impl Job {
    pub fn decode(agent: Agent, root: Node<'_>) -> Option<Self> {
        let ticket = root.int("contentID")?;
        let state = root.int("missionState")?;
        let done = root.int("completionStatus")?;
        if ticket <= 0 || !matches!(state, 1 | 2) || !matches!(done, 0 | 1) {
            return None;
        }
        let reward = root
            .get("normalRewards")?
            .items()
            .find(|e| e.index(0).and_then(Node::integer) == Some(29))?
            .index(1)?
            .float()?;
        if reward <= 0. {
            return None;
        }
        let mut entry = None;
        let mut progress = None;
        let mut cargo = None;
        if agent.freight {
            let objective = root.get("objectives")?.index(0)?;
            if objective.index(0)?.text()? != "transport" {
                return None;
            }
            let args = objective.index(1)?;
            let from = args.index(1)?;
            if from.int("locationID")? != agent.station
                || from.int("solarsystemID")? != agent.system
            {
                return None;
            }
            let to = args.index(3)?;
            let port = Destination {
                system: to.int("solarsystemID")?,
                place: Place::Station(to.int("locationID")?),
            };
            let item = args.index(4)?;
            let shipment = Shipment {
                ty: item.int("typeID")?,
                quantity: item.int("quantity")?,
                volume: item.get("volume")?.float()?,
                port,
                loaded: item.int("hasCargo")? == 1,
                split: None,
            };
            if shipment.ty <= 0
                || shipment.quantity <= 0
                || shipment.volume <= 0.
                || port == agent.port()
            {
                return None;
            }
            cargo = Some(shipment);
        } else {
            let site = root.get("dungeons")?.index(0)?;
            progress = site
                .get("briefingMessage")
                .and_then(Node::text)
                .and_then(objective_count);
            let where_to = site.get("location")?;
            if where_to.int("agentID")? != agent.id
                || where_to.int("solarsystemID")? != agent.system
            {
                return None;
            }
            let coords = where_to.get("coords")?;
            entry = Some([
                coords.index(0)?.float()?,
                coords.index(1)?.float()?,
                coords.index(2)?.float()?,
            ]);
        }
        Some(Self {
            agent,
            ticket,
            accepted: state == 2,
            complete: done == 1,
            cargo,
            entry,
            progress,
            reward,
            lp: root.int("loyaltyPoints")?.try_into().ok()?,
        })
    }
}
pub(super) async fn objective(c: &mut Client, agent: Agent) -> Result<Option<Job>> {
    let reply = c.agent(agent.id, "GetMissionObjectiveInfo", vec![]).await?;
    let root = reply.root();
    if root.none() {
        return Ok(None);
    }
    let mut job = Job::decode(agent, root).context("Incomplete mission objective")?;
    if job.accepted
        && !job.complete
        && let Some(load) = &mut job.cargo
        && !load.loaded
        && load.quantity > 1
    {
        let reply = c.agent(agent.id, "GetMissionBriefingInfo", vec![]).await?;
        let info = reply.root();
        if info.int("ContentID") == Some(job.ticket) {
            load.split = info
                .get("Mission Briefing ID")
                .and_then(Node::text)
                .and_then(|text| split_status(text, load.quantity));
        } else {
            return Ok(None);
        }
    }
    Ok(Some(job))
}

// The journal counts only parcels issued to this pilot on this assignment.
// The objective's completion flag remains the sole authority for turn-in.
fn split_status(text: &str, quantity: i64) -> Option<(i64, i64)> {
    let (before, after) = text.split_once(" aboard your active ship, <b>")?;
    let (aboard, total) = before.rsplit_once("<b>")?.1.split_once("</b> of ")?;
    let aboard = aboard.parse::<i64>().ok()?;
    let stored = after
        .split_once("</b> already unloaded at the destination.")?
        .0
        .parse::<i64>()
        .ok()?;
    (total.parse::<i64>().ok()? == quantity
        && aboard >= 0
        && stored >= 0
        && aboard.checked_add(stored)? < quantity)
        .then_some((aboard, stored))
}

#[test]
fn split_counts_require_the_current_manifest_and_bounded_partials() {
    let text = "Carry <b>5 crates</b>. <b>2</b> of 5 aboard your active ship, <b>1</b> already unloaded at the destination.";
    assert_eq!(split_status(text, 5), Some((2, 1)));
    assert_eq!(split_status(text, 3), None);
    assert_eq!(split_status(&text.replace(">1<", ">3<"), 5), None);
    assert_eq!(split_status(&text.replace(">2<", ">-1<"), 5), None);
    assert_eq!(split_status("", 5), None);
}

pub(super) struct Menu {
    choices: Vec<(i64, i64)>,
    pub paid: bool,
    pub removed: bool,
}
impl Menu {
    // Follow the options in the current conversation, never synthesize
    // another ticket's command or resend an uncertain completion.
    pub fn button(&self, code: i64) -> Option<i64> {
        self.choices.iter().find(|c| c.1 == code).map(|c| c.0)
    }
    fn decode(root: Node<'_>) -> Option<Self> {
        let controls = root.index(0)?.index(1)?;
        let state = root.index(1)?;
        let choices = controls
            .items()
            .map(|v| Some((v.index(0)?.integer()?, v.index(1)?.integer()?)))
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            choices,
            paid: state.int("missionCompleted")? == 1,
            removed: state.int("missionDeclined")? == 1 || state.int("missionQuit")? == 1,
        })
    }
}
pub(super) async fn talk(c: &mut Client, agent: Agent, key: Option<i64>) -> Result<Menu> {
    let reply = c
        .agent(agent.id, "DoAction", vec![key.map_or(Nil, I)])
        .await?;
    Menu::decode(reply.root()).context("Incomplete agent conversation")
}
pub(super) async fn decline_delay(c: &mut Client, job: Job) -> Result<Option<u64>> {
    let reply = c
        .agent(job.agent.id, "GetMissionBriefingInfo", vec![])
        .await?;
    let info = reply.root();
    if info.int("ContentID") != Some(job.ticket) {
        return Ok(None);
    }
    Ok(match info.int("Decline Time") {
        Some(-1) => Some(0),
        Some(t) if t > 0 => Some((t as u64).div_ceil(10_000_000)),
        _ => None,
    })
}

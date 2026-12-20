//! Build 360229 conversation, objective and journal projections. Journal
//! refresh mutates both lists and localizes the bookmark hint in place.
use super::catalog::{Catalog, Encounter, landing};
use super::routes::{Job, Port};
use crate::wire::Out;
use anyhow::Result;
use crucysian_storage::missions::{MINUTE, Mission, Outcome, Response};

pub const REQUEST: i64 = 2;
pub const ACCEPT: i64 = 3;
pub const COMPLETE: i64 = 6;
pub const COMPLETE_REMOTE: i64 = 7;
pub const DECLINE: i64 = 9;
pub const DEFER: i64 = 10;
pub const QUIT: i64 = 11;
pub const YES: i64 = 18;
pub const NO: i64 = 19;
pub const SLOT: i64 = 32;

fn dict<const N: usize>(items: [(&'static str, Out); N]) -> Out {
    Out::Dict(items.into_iter().map(|(k, v)| (Out::Name(k), v)).collect())
}
fn num(i: u32) -> Out {
    Out::Int(i64::from(i))
}
fn state(m: Mission) -> Out {
    Out::Int(if m.accepted { 2 } else { 1 })
}
fn button(ticket: i64, button: i64) -> Out {
    Out::Tuple(vec![Out::Int(ticket * SLOT + button), Out::Int(button)])
}
fn dialogue(message: String, buttons: Vec<Out>, out: &Response) -> Out {
    Out::Tuple(vec![
        Out::Tuple(vec![message.into(), Out::List(buttons)]),
        dict([
            (
                "missionCompleted",
                (out.outcome == Outcome::Completed).into(),
            ),
            ("missionDeclined", (out.outcome == Outcome::Declined).into()),
            ("missionQuit", (out.outcome == Outcome::Quit).into()),
            ("loyaltyPoints", out.loyalty.into()),
        ]),
    ])
}

fn status(m: Mission, plan: &Encounter) -> String {
    if m.complete() {
        return "All hostiles destroyed. Dock at the issuing station and report to your agent."
            .to_owned();
    }
    let total = plan.pockets.len();
    let next = plan
        .pockets
        .iter()
        .position(|p| p.mask() & !m.cleared != 0)
        .unwrap_or(0)
        + 1;
    let mut message = format!(
        "Destroy the {} forces. <b>{} of {}</b> ships destroyed.",
        plan.pirates,
        m.cleared.count_ones(),
        m.terms.targets
    );
    if total > 1 {
        message.push_str(&format!(" The next targets are in pocket {next} of {total}. Use the acceleration gate when the way is clear."));
    }
    message
}

fn briefing(plan: &Encounter) -> String {
    let count = plan.pockets.len();
    let intro = match (plan.terms.mission, plan.pirates) {
        (1182, _) => {
            "We lost a pilot following a distress signal. The ambush is still in position beyond the first gate. Break up the patrol before another crew falls for it."
        }
        (3044, _) => {
            "A scout slipped past the outer beacon and picked up two formations lying in wait. Break their blockade and clear the route to the last pocket."
        }
        (_, "Guristas") => {
            "A freighter broadcast its last position before going silent. Intercept the raiders there before they can scatter."
        }
        (_, "Angel Cartel") => {
            "Our pickets have found a Cartel staging point. Take out the escorts before the next convoy comes through."
        }
        (_, "Blood Raider") => {
            "Raiders are stalking the evacuation route. Clear their patrols so the rescue ships can get through."
        }
        (_, "Sansha") => {
            "A Nation patrol has intercepted our reconnaissance flight. Follow the signal and eliminate the ships guarding it."
        }
        _ => {
            "We tracked a smuggling convoy to a guarded site. Break the escort so our inspection team can move in."
        }
    };
    let route = if count == 1 {
        "The signal leads straight to the fight.".to_owned()
    } else if plan.pockets[0].enemies.is_empty() {
        format!(
            "The beacon marks an acceleration gate. Activate it to enter the next pocket. There are {count} pockets in all."
        )
    } else {
        format!(
            "There are {count} pockets. Clear the defenders before activating each acceleration gate."
        )
    };
    format!(
        "{intro}<br><br>{route}<br><br>Watch for reinforcements. Destroy every hostile ship and return to me here. Leave the structures intact."
    )
}

pub(super) fn conversation(
    catalog: &Catalog,
    out: &Response,
    confirm: bool,
    now: i64,
) -> Result<Out> {
    use Outcome::*;
    let mut buttons = Vec::new();
    let message=match out.outcome{
        Standing=>"Your effective standings are too low for this assignment. Build a relationship with a lower-level agent in our corporation first.".to_owned(),
        TooMany=>"Finish an outstanding assignment before taking on another.".to_owned(),
        DockFirst if out.distribution && out.assignment.is_some_and(|m|m.accepted)=>{
            shipment_text(out.assignment.unwrap(),catalog.routes.job(out.assignment.unwrap())?)
        }
        DockFirst=>"Speak to me in person at my station to request, accept or turn in an assignment.".to_owned(),
        Completed=>{
            if !out.distribution {buttons.push(button(0,REQUEST));}
            let bonus=if out.bonus>0{format!(" Your time bonus was {:.2} ISK.",out.bonus as f64/100.)}else{String::new()};
            let result=if out.distribution{"The receiving office has signed for the entire shipment."}else{"The patrol reports a clear passage."};
            format!("{result} I've authorized {:.2} ISK for your work.{bonus} Your loyalty balance is now {} LP.",out.earned as f64/100.,out.loyalty)
        }
        Declined|Quit|Expired=>{
            buttons.push(button(0,REQUEST));
            match out.outcome{Quit=>"The assignment has been cancelled.",Expired=>"That assignment has expired.",_=>"I'll offer this job to another pilot."}.to_owned()
        }
        _ if out.assignment.is_none()=>{
            buttons.push(button(0,REQUEST));
            if out.distribution {"I have a shipment waiting for a pilot. Would you like the destination and cargo manifest?"} else {"I have a security operation in this system. Would you like the details?"}.to_owned()
        }
        _=>{
            let m=out.assignment.expect("assignment checked");
            let choose=|keys:&[i64]|keys.iter().map(|k|button(m.id,*k)).collect::<Vec<_>>();
            if confirm&&m.accepted{
                buttons=choose(&[YES,NO]);
                "Abandon this mission? Your standings will fall and there will be no payment.".to_owned()
            }else if !m.accepted{
                buttons=choose(&[ACCEPT,DECLINE,DEFER]);
                let mut blurb=if out.distribution {shipment_text(m,catalog.routes.job(m)?)}else{briefing(&*catalog.encounter(m)?)};
                if out.free_decline>now{blurb.push_str("<br><br><b>Declining this offer now will lower your standings.</b>")}
                blurb
            }else if out.distribution {
                buttons=choose(&[if m.cargo.docked_at_destination {COMPLETE_REMOTE}else{COMPLETE},QUIT]);
                shipment_text(m,catalog.routes.job(m)?)
            }else{
                buttons=choose(&[COMPLETE,QUIT]);
                let plan=catalog.encounter(m)?;
                if m.complete(){"All targets are down. Confirm completion to receive your payment.".to_owned()}
                else{format!("{}<br><br>Undock and use the mission bookmark in the right-click menu in space. You can also find the destination in your Journal.",status(m,&plan))}
            }
        }
    };
    Ok(dialogue(message, buttons, out))
}

pub(super) fn entry(m: Mission) -> Out {
    Out::Tuple(landing(m, 0).into_iter().map(Out::Float).collect())
}
fn bookmark(m: Mission) -> Out {
    let [x, y, z] = landing(m, 0);
    Out::KeyVal(vec![
        ("bookmarkID", (-m.id).into()),
        ("ownerID", m.pilot.into()),
        ("itemID", num(m.agent.system)),
        ("locationID", num(m.agent.system)),
        // The in-space location service tests this before opening the
        // mission submenu. The celestial menu separately reads locationID.
        ("solarsystemID", num(m.agent.system)),
        ("typeID", Out::Int(5)),
        ("x", x.into()),
        ("y", y.into()),
        ("z", z.into()),
        ("memo", "".into()),
        ("note", "".into()),
        ("flag", Out::None),
        ("created", (m.expires - 7 * 24 * 60 * MINUTE).into()),
        ("hint", Out::Name("UI/Agents/Bookmarks/Encounter/Deadspace")),
        ("agentID", num(m.agent.id)),
        ("referringAgentID", Out::None),
        ("locationType", Out::Name("dungeon")),
        ("locationNumber", 0i64.into()),
        ("deadspace", true.into()),
        ("folderID", Out::None),
    ])
}

pub(crate) fn journal(catalog: &Catalog, rows: &[Mission]) -> Result<Out> {
    let mut missions = Vec::new();
    for &m in rows {
        let (name, kind, bookmarks) = if m.terms.delivery.is_some() {
            let job = catalog.routes.job(m)?;
            let marks = if m.accepted {
                vec![port_bookmark(m, job.from, 0), port_bookmark(m, job.to, 1)]
            } else {
                vec![]
            };
            (job.shipment.name, "UI/Agents/MissionTypes/Courier", marks)
        } else {
            (
                catalog.encounter(m)?.name,
                "UI/Agents/MissionTypes/Encounter",
                if m.accepted {
                    vec![bookmark(m)]
                } else {
                    vec![]
                },
            )
        };
        missions.push(Out::Tuple(vec![
            state(m),
            false.into(),
            Out::Name(kind),
            num(name),
            num(m.agent.id),
            m.expires.into(),
            Out::List(bookmarks),
            false.into(),
            m.agent.distribution.into(),
        ]))
    }
    Ok(Out::Tuple(vec![Out::List(missions), Out::List(Vec::new())]))
}

fn objectives(m: Mission, plan: &Encounter, now: i64) -> Out {
    let where_to = dict([
        ("locationType", Out::Name("dungeon")),
        ("locationID", num(m.agent.system)),
        ("typeID", 5i64.into()),
        ("solarsystemID", num(m.agent.system)),
        ("agentID", num(m.agent.id)),
        ("coords", entry(m)),
    ]);
    let site = dict([
        ("optional", false.into()),
        ("objectiveCompleted", Out::Int(i64::from(m.complete()))),
        ("dungeonID", num(m.terms.dungeon)),
        ("briefingMessage", status(m, plan).into()),
        ("location", where_to),
    ]);
    objectives_with_rewards(
        m,
        plan.name,
        now,
        vec![],
        vec![site],
        vec![num(m.agent.system)],
    )
}
fn objectives_with_rewards(
    m: Mission,
    title: u32,
    now: i64,
    goals: Vec<Out>,
    sites: Vec<Out>,
    systems: Vec<Out>,
) -> Out {
    let duration = if m.accepted {
        (m.bonus_until - now).max(0)
    } else {
        i64::from(m.terms.bonus_minutes) * MINUTE
    };
    let money = |minor: i64| Out::Float(minor as f64 / 100.);
    dict([
        ("completionStatus", Out::Int(i64::from(m.complete()))),
        ("missionTitleID", num(title)),
        ("contentID", m.id.into()),
        ("missionState", state(m)),
        ("objectives", Out::List(goals)),
        ("dungeons", Out::List(sites)),
        ("locations", Out::List(systems)),
        ("agentGift", Out::List(vec![])),
        ("collateral", Out::List(vec![])),
        (
            "normalRewards",
            Out::List(vec![Out::Tuple(vec![
                29i64.into(),
                money(m.terms.reward),
                Out::Dict(vec![]),
            ])]),
        ),
        (
            "bonusRewards",
            Out::List(vec![Out::Tuple(vec![
                duration.into(),
                29i64.into(),
                money(m.terms.bonus),
                Out::Dict(vec![]),
            ])]),
        ),
        ("loyaltyPoints", m.terms.points.into()),
        ("researchPoints", 0i64.into()),
    ])
}
pub(super) fn details(method: &[u8], m: Mission, plan: &Encounter, now: i64, decline: i64) -> Out {
    render(
        method,
        m,
        plan.name,
        || briefing(plan),
        || objectives(m, plan, now),
        now,
        decline,
    )
}
fn render(
    method: &[u8],
    m: Mission,
    title: u32,
    briefing: impl FnOnce() -> String,
    objectives: impl FnOnce() -> Out,
    now: i64,
    decline: i64,
) -> Out {
    match method {
        b"GetMissionBriefingInfo" => dict([
            ("ContentID", m.id.into()),
            ("Mission Keywords", Out::Dict(vec![])),
            ("Mission Title ID", num(title)),
            ("Mission Briefing ID", briefing().into()),
            ("Mission Image", "".into()),
            (
                "Decline Time",
                if m.accepted {
                    Out::None
                } else if decline > now {
                    (decline - now).into()
                } else {
                    Out::Int(-1)
                },
            ),
            ("Expiration Time", m.expires.into()),
        ]),
        b"GetMissionObjectiveInfo" => objectives(),
        b"GetMissionJournalInfo" => dict([
            ("missionNameID", num(title)),
            // BuildJournalHTML (00310:527) indexes this even without artwork.
            ("missionImage", "".into()),
            ("briefingTextID", briefing().into()),
            ("contentID", m.id.into()),
            ("missionState", state(m)),
            ("expirationTime", m.expires.into()),
            ("objectives", objectives()),
        ]),
        _ => Out::None,
    }
}

// The Journal localizes hints in place. CelestialMenu compares locationID
// with the current system, then resolves the station by itemID.
fn port_bookmark(m: Mission, p: Port, slot: i64) -> Out {
    let hint = if slot == 0 {
        "UI/Agents/Bookmarks/Objective/PickupAgentBase"
    } else {
        "UI/Agents/Bookmarks/Objective/DropOff"
    };
    Out::KeyVal(vec![
        (
            "bookmarkID",
            (-1_000_000_000_000i64 - m.id * 2 - slot).into(),
        ),
        ("ownerID", m.pilot.into()),
        ("itemID", num(p.station)),
        ("locationID", num(p.system)),
        ("solarsystemID", num(p.system)),
        ("typeID", num(p.kind)),
        ("x", Out::None),
        ("y", Out::None),
        ("z", Out::None),
        ("memo", "".into()),
        ("note", "".into()),
        ("flag", Out::None),
        ("created", (m.expires - 7 * 24 * 60 * MINUTE).into()),
        ("hint", Out::Name(hint)),
        ("agentID", num(m.agent.id)),
        ("referringAgentID", Out::None),
        ("locationType", Out::Name("objective")),
        ("locationNumber", slot.into()),
        ("deadspace", false.into()),
        ("folderID", Out::None),
    ])
}

fn shipment_text(m: Mission, job: Job<'_>) -> String {
    let manifest = format!(
        "<b>{} × <a href=showinfo:{}>{}</a></b> ({:.2} m³)",
        job.cargo.quantity, job.cargo.type_id, job.shipment.goods, job.shipment.volume
    );
    if m.complete() {
        return format!(
            "The receiving office has located the entire shipment of {manifest}. Confirm delivery to transfer the cargo and collect your payment."
        );
    }
    let warning = if job.low_security {
        "<color=0xffff8557><b>Warning! The destination is in low-security or null-security space.</b></color><br><br>"
    } else {
        ""
    };
    let instructions = if !m.accepted {
        "Accept this job and collect the shipment from your item hangar here.".to_owned()
    } else {
        format!(
            "<b>{}</b> of {} aboard your active ship, <b>{}</b> already unloaded at the destination. Load any remaining units from your item hangar before undocking.",
            m.cargo.aboard, job.cargo.quantity, m.cargo.unloaded
        )
    };
    format!(
        "{warning}Carry {manifest} from the {} to the {}.<br><br>{instructions}<br><br>Set destination from the drop-off link in Objectives. Dock there with the whole shipment in your hold or item hangar. Open your Journal and start a conversation with me to complete the delivery.",
        job.from.link("pickup station"),
        job.to.link("destination station")
    )
}

fn transport(m: Mission, job: Job<'_>, now: i64) -> Out {
    // Station locations in the objective (unlike bookmarks) require a
    // station locationID and no coordinates so the client emits showinfo.
    let location = |p: Port| {
        dict([
            ("locationType", Out::Name("objective")),
            ("locationID", num(p.station)),
            ("solarsystemID", num(p.system)),
            ("typeID", num(p.kind)),
        ])
    };
    let cargo = dict([
        ("typeID", num(job.cargo.type_id)),
        ("quantity", num(job.cargo.quantity)),
        (
            "hasCargo",
            (m.cargo.aboard + m.cargo.unloaded == job.cargo.quantity).into(),
        ),
        ("volume", Out::Float(job.shipment.volume)),
    ]);
    let goal = Out::Tuple(vec![
        Out::Name("transport"),
        Out::Tuple(vec![
            num(job.from.owner),
            location(job.from),
            num(job.to.owner),
            location(job.to),
            cargo,
        ]),
    ]);
    let mut systems = vec![];
    if m.cargo.aboard + m.cargo.unloaded < job.cargo.quantity {
        systems.push(num(job.from.system))
    }
    systems.push(num(job.to.system));
    objectives_with_rewards(m, job.shipment.name, now, vec![goal], vec![], systems)
}
pub(super) fn delivery_details(
    method: &[u8],
    m: Mission,
    job: Job<'_>,
    now: i64,
    decline: i64,
) -> Out {
    render(
        method,
        m,
        job.shipment.name,
        || shipment_text(m, job),
        || transport(m, job, now),
        now,
        decline,
    )
}

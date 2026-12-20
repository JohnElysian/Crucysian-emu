//! The same agent moniker serves conversations, journal refresh and the
//! native mission bookmark. A location is resolved from the selected pilot's
//! current assignment before a movement command can reach the park.
pub(crate) mod catalog;
mod dialogue;
mod routes;

use self::catalog::Catalog;
use crate::{
    agent_service::AgentCatalog,
    blocking_work::BlockingWork,
    inventory_descriptor::InventoryDescriptorService,
    item_packaging_service::{IX_FLAG, IX_LOCATION, item_event},
    login::LoginSession,
    outbound::{OutboundHub, OutboundIdentity, SelectedEvent, SelectedIdentity},
    space::SpaceService,
    static_catalog::InventoryTypeCatalog,
    wire::{Args, In, Out},
};
use anyhow::{Context, Result, ensure};
use crucysian_protocol::{Graph, Limits};
use crucysian_storage::{
    CharacterStateSnapshot, Storage,
    agent_journal::AgentJournalRequest,
    missions::{Action, Agent, Mission, Outcome, Response},
    standings::PersonalStanding,
};
use std::sync::{Arc, OnceLock, Weak};

pub(crate) struct Missions {
    pub catalog: Arc<Catalog>,
    pub space: OnceLock<Weak<SpaceService>>,
    work: BlockingWork,
    storage: Storage,
    hub: Arc<OutboundHub>,
    limits: Limits,
    descriptor: Arc<InventoryDescriptorService>,
    types: Arc<InventoryTypeCatalog>,
}

pub(crate) fn event(
    name: &'static str,
    args: Vec<Out>,
    limits: Limits,
) -> Result<Arc<SelectedEvent>> {
    Ok(Arc::new(SelectedEvent {
        name,
        arguments: Arc::new(Out::Tuple(args).graph(limits)?),
    }))
}
pub(crate) fn changed(
    agent: u32,
    kind: &'static str,
    limits: Limits,
) -> Result<Arc<SelectedEvent>> {
    event(
        "OnAgentMissionChange",
        vec![Out::Name(kind), Out::Int(i64::from(agent))],
        limits,
    )
}
pub(crate) fn notice(text: impl Into<String>, limits: Limits) -> Result<Arc<SelectedEvent>> {
    event(
        "OnRemoteMessage",
        vec![
            Out::Name("CustomNotify"),
            Out::Dict(vec![(Out::Name("notify"), Out::Text(text.into()))]),
        ],
        limits,
    )
}
pub(crate) fn standing(pilot: u64, s: PersonalStanding) -> Arc<SelectedEvent> {
    Arc::new(SelectedEvent {
        name: "OnStandingSet",
        arguments: Arc::new(crate::space::wire::standing_set(
            u64::from(s.from_id),
            pilot,
            s.standing,
        )),
    })
}

fn updates(
    pilot: u64,
    agent: Agent,
    out: &Response,
    limits: Limits,
) -> Result<Vec<Arc<SelectedEvent>>> {
    use Outcome::*;
    let what = match out.outcome {
        Offered => "offered",
        Accepted => "accepted",
        Declined => "declined",
        Quit => "quit",
        Completed => "completed",
        Expired => "reset",
        _ => return Ok(Vec::new()),
    };
    let mut changes = Vec::new();
    if let Some(balance) = out.balance {
        changes.push(crate::slash_service::cash_change_event(pilot, balance)?);
        changes.push(crate::loyalty_service::lp_change_event(
            u64::from(agent.corporation),
            limits,
        )?);
    }
    changes.extend(out.standings.iter().map(|s| standing(pilot, *s)));
    changes.push(changed(agent.id, what, limits)?);
    Ok(changes)
}
pub(crate) fn request(s: &CharacterStateSnapshot) -> AgentJournalRequest {
    AgentJournalRequest {
        account_id: s.account_id,
        character_id: s.character_id,
        expected_context_revision: s.context_revision,
    }
}
/// Build 360229 sends a positional None when this is the issuing agent.
/// Args::get intentionally filters None, so check the raw positional list.
fn destination(args: &Args, warp: bool) -> Result<f64> {
    ensure!(
        args.text(0)? == "dungeon" && args.int(1)? == 0,
        "invalid dungeon destination"
    );
    travel_range(args, warp)
}

fn travel_range(args: &Args, warp: bool) -> Result<f64> {
    let referral = if warp { 4 } else { 2 };
    ensure!(
        args.len() == referral + 1
            && matches!(args.items.get(referral), Some(In::None | In::Int(0))),
        "invalid mission destination"
    );
    let range = if warp { args.float(2)? } else { 0. };
    ensure!(
        (0.0..=100_000.).contains(&range),
        "invalid mission warp range"
    );
    Ok(range)
}

#[cfg(test)]
#[test]
fn native_agent_warp_and_approach_keep_the_null_referral() -> Result<()> {
    use crucysian_protocol::{decode, encode_legacy};
    let limits = Limits::default();
    for warp in [false, true] {
        let mut positional = vec![Out::Name("dungeon"), Out::Int(0)];
        if warp {
            positional.extend([Out::Float(0.), Out::Bool(false)]);
        }
        positional.push(Out::None);
        let graph = Out::Tuple(positional).graph(limits)?;
        let wire = decode(&encode_legacy(&graph, limits)?, limits)?;
        let mut args = Args::read(&wire, wire.root, None, &[])?;
        assert_eq!(destination(&args, warp)?, 0.);
        if warp {
            assert!(!args.truth(3));
            for bad in [f64::NAN, -1., 100_001.] {
                args.items[2] = In::Float(bad);
                assert!(destination(&args, true).is_err());
            }
            args.items[2] = In::Float(20_000.);
            assert_eq!(destination(&args, true)?, 20_000.);
        }
        *args.items.last_mut().unwrap() = In::Int(999);
        assert!(destination(&args, warp).is_err());
        args.items.pop();
        assert!(destination(&args, warp).is_err());
    }
    Ok(())
}

fn now() -> Result<i64> {
    Ok(i64::try_from(crucysian_domain::clock::filetime_now()?)?)
}

pub(crate) fn journal(catalog: &Catalog, rows: &[Mission], limits: Limits) -> Result<Graph> {
    dialogue::journal(catalog, rows)?.graph(limits)
}

impl Missions {
    pub(crate) fn new(
        catalog: Catalog,
        storage: Storage,
        work: BlockingWork,
        hub: Arc<OutboundHub>,
        limits: Limits,
        descriptor: Arc<InventoryDescriptorService>,
        types: Arc<InventoryTypeCatalog>,
    ) -> Self {
        Self {
            catalog: Arc::new(catalog),
            storage,
            work,
            hub,
            space: OnceLock::new(),
            limits,
            descriptor,
            types,
        }
    }
    fn space(&self) -> Result<Arc<SpaceService>> {
        self.space
            .get()
            .and_then(Weak::upgrade)
            .context("mission navigation is unavailable")
    }

    fn converse(
        &self,
        req: AgentJournalRequest,
        agent: Agent,
        identity: OutboundIdentity,
        key: i64,
    ) -> Result<Graph> {
        use dialogue::*;
        let at = now()?;
        let ticket = key / SLOT;
        let code = key % SLOT;
        let action = match (code, ticket) {
            (0, 0) => Action::Inspect,
            (REQUEST, 0) => {
                let last = self.storage.last_assignment(req, agent.id)?;
                Action::Request(self.catalog.offer(agent, req.character_id, last)?)
            }
            (ACCEPT, t) if t > 0 => Action::Accept(t),
            (DECLINE, t) if t > 0 => Action::Decline(t),
            (COMPLETE, t) if t > 0 => Action::Complete(t),
            (COMPLETE_REMOTE, t) if t > 0 && agent.distribution => Action::Complete(t),
            (YES, t) if t > 0 => Action::Quit(t),
            (QUIT | NO | DEFER, t) if t > 0 => Action::Inspect,
            _ => Action::Inspect,
        };
        let selected = SelectedIdentity {
            character_id: req.character_id,
            context_revision: req.expected_context_revision,
        };
        let hub = Arc::clone(&self.hub);
        let limits = self.limits;
        let catalog = Arc::clone(&self.catalog);
        let descriptor = Arc::clone(&self.descriptor);
        let types = Arc::clone(&self.types);
        let (out, (graph, publication)) =
            self.storage
                .prepare_mission_action(req, agent, action, at, move |response| {
                    let confirm =
                        code == QUIT && response.assignment.is_some_and(|m| m.id == ticket);
                    let graph = conversation(&catalog, response, confirm, at)
                        .and_then(|v| v.graph(limits))
                        .map_err(|_| crucysian_storage::Error::Invalid("mission conversation"))?;
                    // A split load can span many stacks, but has at most two
                    // old locations (active hold and destination hangar).
                    let mut groups = std::collections::BTreeMap::new();
                    for change in &response.freight {
                        groups
                            .entry(change.previous)
                            .or_insert_with(Vec::new)
                            .push(change.item.clone());
                    }
                    let mut events = Vec::new();
                    for (old, items) in groups {
                        let fields = [(IX_LOCATION, old.map(|p| p.0)), (IX_FLAG, old.map(|p| p.1))];
                        events.push(
                            item_event(&items, &fields, &descriptor, &types, limits).map_err(
                                |_| crucysian_storage::Error::Invalid("mission cargo publication"),
                            )?,
                        );
                    }
                    let changes = updates(req.character_id, agent, response, limits)
                        .map_err(|_| crucysian_storage::Error::Invalid("mission publication"))?;
                    events.extend(changes);
                    let publication = if events.is_empty() {
                        None
                    } else {
                        Some(
                            hub.try_reserve_selected_at(identity, selected, &events)
                                .map_err(|_| crucysian_storage::Error::PublicationBusy)?,
                        )
                    };
                    Ok((graph, publication))
                })?;
        if let Some(publication) = publication {
            publication.commit()
        }
        if !agent.distribution
            && matches!(out.outcome, Outcome::Quit | Outcome::Completed)
            && let Ok(space) = self.space()
        {
            space.close_encounter(agent.system, ticket);
        }
        Ok(graph)
    }

    pub(crate) async fn invoke(
        self: &Arc<Self>,
        session: &LoginSession,
        agents: &AgentCatalog,
        id: u32,
        method: &[u8],
        args: &Args,
    ) -> Result<Option<Graph>> {
        let Some(agent) = self.catalog.agent(agents, id) else {
            return Ok(None);
        };
        ensure!(
            session.uses_storage(&self.storage),
            "agent belongs to another universe"
        );
        let profile = session
            .selected_character()?
            .context("agent interaction requires a selected pilot")?;
        let req = request(&profile);
        let identity = session.outbound_identity();
        let this = Arc::clone(self);
        let limits = self.limits;
        let result = match method {
            b"DoAction" => {
                let key = match args.items.as_slice() {
                    [] | [In::None] => 0,
                    [In::Int(key)] => *key,
                    _ => anyhow::bail!("invalid dialogue choice"),
                };
                self.work
                    .submit(move || this.converse(req, agent, identity, key))?
                    .await??
            }
            b"GetMyJournalDetails"
            | b"GetMissionBriefingInfo"
            | b"GetMissionJournalInfo"
            | b"GetMissionObjectiveInfo"
            | b"GetEntryPoint"
            | b"WarpToLocation"
            | b"GotoLocation" => {
                let at = now()?;
                let need_decline = method == b"GetMissionBriefingInfo";
                let (m, decline) = self
                    .work
                    .submit(move || -> Result<_> {
                        let m = this.storage.mission_for_agent(req, id, at)?;
                        let free = if need_decline && m.is_some_and(|m| !m.accepted) {
                            this.storage.free_decline(req, id)?
                        } else {
                            0
                        };
                        Ok((m, free))
                    })?
                    .await??;
                ensure!(
                    session
                        .selected_character()?
                        .is_some_and(|s| Arc::ptr_eq(&s, &profile)),
                    "agent selection changed"
                );
                if method == b"GetMyJournalDetails" {
                    journal(&self.catalog, m.as_slice(), limits)?
                } else if let Some(m) = m {
                    ensure!(agent == m.agent, "assignment agent has changed");
                    let value = match method {
                        b"GetEntryPoint" if m.accepted && !agent.distribution => dialogue::entry(m),
                        b"GetEntryPoint" => Out::None,
                        b"WarpToLocation" | b"GotoLocation" if agent.distribution => {
                            let warp = method == b"WarpToLocation";
                            let job = self.catalog.routes.job(m)?;
                            let range = travel_range(args, warp)?;
                            let port = match (args.text(0)?, args.int(1)?) {
                                ("objective", 0) => job.from,
                                ("objective", 1) => job.to,
                                _ => anyhow::bail!("invalid courier destination"),
                            };
                            let reason = if !m.accepted
                                || !profile.is_in_space()
                                || profile.solar_system_id != u64::from(port.system)
                            {
                                Some(
                                    "Accept this delivery and travel to the station's system first.",
                                )
                            } else if warp && args.truth(3) {
                                Some("Use Warp to Location for your own ship.")
                            } else {
                                self.space()?
                                    .visit_port(&profile, port.station, warp, range)
                                    .await?
                            };
                            if let Some(reason) = reason {
                                self.hub.notify_online(&[m.pilot], &notice(reason, limits)?);
                            }
                            Out::None
                        }
                        b"WarpToLocation" | b"GotoLocation" => {
                            let plan = self.catalog.encounter(m)?;
                            let warp = method == b"WarpToLocation";
                            let range = destination(args, warp)?;
                            if !m.accepted
                                || !profile.is_in_space()
                                || profile.solar_system_id != u64::from(agent.system)
                            {
                                self.hub.notify_online(&[m.pilot],&notice("Accept this mission and undock in the agent's system before warping.",limits)?);
                            } else if warp && args.truth(3) {
                                self.hub.notify_online(
                                    &[m.pilot],
                                    &notice("Use Warp to Location for your own ship.", limits)?,
                                );
                            } else if let Some(reason) = self
                                .space()?
                                .visit_encounter(&profile, m, plan, warp, range)
                                .await?
                            {
                                self.hub.notify_online(&[m.pilot], &notice(reason, limits)?);
                            }
                            Out::None
                        }
                        _ if args
                            .opt_int(0)
                            .is_some_and(|owner| owner > 0 && owner != m.pilot as i64)
                            || args
                                .opt_int(1)
                                .is_some_and(|content| content > 0 && content != m.id) =>
                        {
                            Out::None
                        }
                        _ if agent.distribution => dialogue::delivery_details(
                            method,
                            m,
                            self.catalog.routes.job(m)?,
                            at,
                            decline,
                        ),
                        _ => {
                            dialogue::details(method, m, &*self.catalog.encounter(m)?, at, decline)
                        }
                    };
                    value.graph(limits)?
                } else {
                    Out::None.graph(limits)?
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(result))
    }
}

// Real-catalog smoke check. Enumerate the directory rather than assuming
// every listed character has an accessible station on this build.
#[cfg(test)]
pub(crate) fn verify_distribution(
    storage: &Storage,
    catalog: &Catalog,
    agents: &AgentCatalog,
) -> Result<()> {
    use crucysian_protocol::{Value as V, decode, encode_legacy};
    let mut counts = [0usize; 4];
    let limits = Limits::default();
    let now = 134420000000000000i64;
    for row in storage.read_rows(
        "SELECT characterID FROM static_cache_3200016 WHERE agentType=2 AND agentDivisionID=22",
        vec![],
    )? {
        let [rusqlite::types::Value::Integer(id)] = row[..] else {
            anyhow::bail!("bad agent")
        };
        let id = u32::try_from(id)?;
        let Some(agent) = catalog.agent(agents, id) else {
            continue;
        };
        assert!(agent.distribution);
        counts[usize::from(agent.level - 1)] += 1;
        let terms = catalog
            .offer(agent, 90015009, None)
            .with_context(|| format!("distribution agent {id}"))?;
        let delivery = terms.delivery.context("missing shipment")?;
        assert_ne!(agent.station, delivery.station);
        assert_ne!(
            catalog
                .offer(agent, 90015009, Some((1, terms.mission)))?
                .mission,
            terms.mission
        );
        let mut m = Mission {
            id: 1,
            pilot: 90015009,
            agent,
            terms,
            accepted: false,
            expires: now + 6048000000000,
            bonus_until: now + 600000000,
            cleared: 0,
            destroyed: Default::default(),
            cargo: Default::default(),
        };
        let job = catalog.routes.job(m)?;
        if matches!(id, 3009647 | 3015476) {
            assert!(job.low_security);
            assert_eq!(job.to.system, 30005022);
        }
        if !matches!(id, 3011447 | 3016504 | 3013317 | 3014686) {
            continue;
        }
        eprintln!(
            "Distribution L{} #{} -> {} in {}. {} × {} ({} m³)",
            agent.level,
            id,
            delivery.station,
            delivery.system,
            delivery.quantity,
            job.shipment.goods,
            job.shipment.volume
        );
        for phase in 0..3 {
            m.accepted = phase > 0;
            if phase == 2 {
                m.cargo.aboard = delivery.quantity;
                m.cargo.docked_at_destination = true;
            }
            assert_eq!(m.complete(), phase == 2);
            let wire = |out: Out| -> Result<Graph> {
                Ok(decode(
                    &encode_legacy(&out.graph(limits)?, limits)?,
                    limits,
                )?)
            };
            for method in [
                b"GetMissionBriefingInfo".as_slice(),
                b"GetMissionObjectiveInfo",
                b"GetMissionJournalInfo",
            ] {
                let details = wire(dialogue::delivery_details(method, m, job, now, 0))?;
                assert!(matches!(details.nodes[details.root], V::Dict(_)));
                if method != b"GetMissionBriefingInfo" {
                    for key in [
                        "transport",
                        "hasCargo",
                        "volume",
                        "quantity",
                        "typeID",
                        "solarsystemID",
                        "locationID",
                        "completionStatus",
                    ] {
                        assert!(
                            details
                                .nodes
                                .iter()
                                .any(|v| matches!(v,V::Bytes(bytes) if bytes==key.as_bytes())),
                            "missing {key}"
                        );
                    }
                }
            }
            let journal = wire(dialogue::journal(catalog, &[m])?)?;
            let n = &journal.nodes;
            let V::Tuple(a) = &n[journal.root] else {
                anyhow::bail!("journal")
            };
            let V::List(b) = &n[a[0]] else {
                anyhow::bail!("missions")
            };
            let V::Tuple(row) = &n[b[0]] else {
                anyhow::bail!("mission")
            };
            assert_eq!(row.len(), 9);
            let V::List(marks) = &n[row[6]] else {
                anyhow::bail!("bookmarks")
            };
            assert_eq!(marks.len(), if m.accepted { 2 } else { 0 });
            for (&mark, p) in marks.iter().zip([job.from, job.to]) {
                let V::Instance { state, .. } = n[mark] else {
                    anyhow::bail!("bookmark")
                };
                let V::Dict(fields) = &n[state] else {
                    anyhow::bail!("fields")
                };
                for (key, value) in [
                    ("itemID", p.station),
                    ("locationID", p.system),
                    ("solarsystemID", p.system),
                    ("typeID", p.kind),
                ] {
                    assert!(fields.iter().any(
                        |(k, v)| matches!(&n[*k],V::Bytes(bytes) if bytes==key.as_bytes())
                            && n[*v] == V::Int(i64::from(value))
                    ));
                }
            }
        }
    }
    eprintln!("Verified Distribution agents by level {counts:?}");
    assert!(counts.iter().all(|&n| n > 0));
    assert_eq!(counts.iter().sum::<usize>(), 3762);
    Ok(())
}

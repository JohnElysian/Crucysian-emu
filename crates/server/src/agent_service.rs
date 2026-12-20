//! Actual NPC agent assignments from retained target cache 3200016. Character
//! origin careerID is deliberately not treated as a career-agent profession.
//! Mission execution/history and NPC division labels belong to other services.
use crate::{
    bindings::{AgentBinding, BoundService, SelectedContext, SessionBinding},
    bound_objects::PendingBoundBatch,
    bulk_service::BulkBaseline,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use crucysian_domain::{clock::filetime_now, compatibility::matches_target_marshal_table};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy,
    exceptions::PublicError,
    object_refs::build_reference,
    pack_dbrow_literals, resolve_bytes,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::Storage;
use rusqlite::types::ValueRef;
use std::{collections::BTreeMap, sync::Arc};

pub const AGENT_METHODS: &[&str] = &[
    "GetAgents",
    "GetSolarSystemOfAgent",
    "MachoResolveObject",
    "MachoBindObject",
];
/// Target const.typeSolarSystem.
const TYPE_SOLAR_SYSTEM: i64 = 5;
const SOURCE: u64 = 3_200_016;
const MAX_NPCS: usize = 100_000;
const MAX_STATIONS: usize = 100_000;
const COLUMNS: [&str; 8] = [
    "characterID",
    "agentType",
    "agentLevel",
    "deleted",
    "agentDivisionID",
    "corporationID",
    "stationID",
    "bloodlineID",
];
/// The agent row the client reads: its dialogue reads `bloodlineID` for the show-info
/// link (00310:803).
const HEADER: [&[u8]; 7] = [
    b"agentID",
    b"divisionID",
    b"corporationID",
    b"stationID",
    b"level",
    b"agentTypeID",
    b"bloodlineID",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Agent {
    id: i32,
    division: i32,
    corporation: i32,
    station: Option<i32>,
    level: i32,
    kind: i32,
    bloodline: Option<i32>,
}
/// A read projection of the sole prepared assignment catalog, not another
/// mutable agent/corporation/location authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentAssignment {
    pub agent_id: u32,
    pub division_id: u32,
    pub corporation_id: u32,
    /// Actual station when the reviewed period location is a station.
    pub station_id: Option<u32>,
    /// Actual station or in-space solar-system ID, when provenance is present.
    pub location_id: Option<u32>,
    /// The NPC cache's home station, retained as a source fact only.
    pub home_station_id: Option<u32>,
    pub level: u8,
    pub agent_type_id: u32,
}
pub struct AgentCatalog {
    baseline: Arc<BulkBaseline>,
    agents: Box<[Agent]>,
    station_systems: BTreeMap<i32, i32>,
    period_locations: Option<Box<[(i32, i32)]>>,
}
impl AgentCatalog {
    /// Blocking source verification and bounded immutable preparation, before
    /// registering any methods or starting I/O/simulation work.
    pub fn prepare(baseline: Arc<BulkBaseline>) -> Result<Self> {
        let proof = baseline.proof()?;
        let rows = proof.load_verified_source(SOURCE, 64 * 1024 * 1024)?;
        ensure!(
            rows.source().rows > 0 && rows.source().rows <= MAX_NPCS,
            "NPC agent source row bounds"
        );
        let mut indices = Vec::with_capacity(COLUMNS.len());
        for name in COLUMNS {
            let matches = rows
                .columns()
                .iter()
                .enumerate()
                .filter(|(_, column)| column.name.eq_ignore_ascii_case(name))
                .collect::<Vec<_>>();
            ensure!(
                matches.len() == 1,
                "missing or ambiguous agent source column"
            );
            indices.push(matches[0].0);
        }
        let mut agents = Vec::new();
        for row in rows.normalized_rows()? {
            let row = row?;
            let fields = indices
                .iter()
                .map(|&index| row.cells[index])
                .collect::<Vec<_>>();
            if let Some(agent) = parse_agent(&fields)? {
                agents.push(agent);
            }
        }
        drop(rows);
        agents.sort_unstable_by_key(|agent| agent.id);
        ensure!(
            !agents.is_empty() && agents.windows(2).all(|rows| rows[0].id != rows[1].id),
            "empty or duplicate agent catalog"
        );
        let map = proof.open_verified_map_snapshot()?;
        let tables = map
            .tables()
            .iter()
            .filter(|table| table.source_name == "npcStations")
            .collect::<Vec<_>>();
        ensure!(
            tables.len() == 1 && tables[0].rows > 0 && tables[0].rows <= MAX_STATIONS as u64,
            "agent station parent source bounds"
        );
        let mut indices = Vec::new();
        for name in ["stationID", "solarSystemID"] {
            let columns = tables[0]
                .columns
                .iter()
                .enumerate()
                .filter(|(_, column)| column.name == name)
                .collect::<Vec<_>>();
            ensure!(
                columns.len() == 1 && columns[0].1.matches_declaration("INTEGER")?,
                "agent station parent source descriptor"
            );
            indices.push(columns[0].0);
        }
        let mut station_systems = BTreeMap::new();
        map.visit_rows("npcStations", |_, row| {
            let (ValueRef::Integer(station), ValueRef::Integer(system)) =
                (row.cell(indices[0])?, row.cell(indices[1])?)
            else {
                return Err(crucysian_storage::Error::Integrity(
                    "invalid agent station ancestry".into(),
                ));
            };
            let (station, system) = (i32::try_from(station), i32::try_from(system));
            let (Ok(station), Ok(system)) = (station, system) else {
                return Err(crucysian_storage::Error::Integrity(
                    "agent station ancestry exceeds I4".into(),
                ));
            };
            if station <= 0 || system <= 0 || station_systems.insert(station, system).is_some() {
                return Err(crucysian_storage::Error::Integrity(
                    "duplicate or invalid agent station ancestry".into(),
                ));
            }
            Ok(())
        })?;
        // Null station assignments stay null. For declared NPC stations the
        // complete retained map must actually contain the parent relationship.
        ensure!(
            agents
                .iter()
                .filter_map(|agent| agent.station)
                .all(|station| station_systems.contains_key(&station)),
            "declared agent station missing from retained map"
        );
        drop(map);
        Ok(Self {
            baseline,
            agents: agents.into_boxed_slice(),
            station_systems,
            period_locations: None,
        })
    }
    pub fn len(&self) -> usize {
        self.agents.len()
    }
    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }
    pub fn generation(&self) -> u64 {
        self.baseline.generation()
    }
    pub fn manifest_sha256(&self) -> &str {
        self.baseline.manifest_sha256()
    }
    pub fn matches_baseline(&self, baseline: &Arc<BulkBaseline>) -> bool {
        Arc::ptr_eq(&self.baseline, baseline)
    }
    pub fn matches_storage(&self, storage: &Storage) -> Result<bool> {
        Ok(self.baseline.proof()?.uses_storage(storage))
    }
    pub fn assignment(&self, agent_id: u32) -> Option<AgentAssignment> {
        let id = i32::try_from(agent_id).ok()?;
        let index = self
            .agents
            .binary_search_by_key(&id, |agent| agent.id)
            .ok()?;
        let agent = self.agents.get(index)?;
        let location = self
            .period_locations
            .as_ref()
            .and_then(|v| v.get(index))
            .map(|v| v.0);
        Some(AgentAssignment {
            agent_id,
            division_id: agent.division as u32,
            corporation_id: agent.corporation as u32,
            station_id: location
                .filter(|id| agent.station == Some(*id))
                .map(|id| id as u32),
            location_id: location.map(|id| id as u32),
            home_station_id: agent.station.map(|id| id as u32),
            level: agent.level as u8,
            agent_type_id: agent.kind as u32,
        })
    }
    pub fn solar_system_of(&self, agent_id: u32) -> Option<u32> {
        self.solar_system(i32::try_from(agent_id).ok()?)
            .map(|id| id as u32)
    }
    pub(crate) fn has_period_locations(&self) -> bool {
        self.period_locations.is_some()
    }
    fn solar_system(&self, id: i32) -> Option<i32> {
        let locations = self.period_locations.as_ref()?;
        let index = self
            .agents
            .binary_search_by_key(&id, |agent| agent.id)
            .ok()?;
        locations.get(index).map(|(_, system)| *system)
    }

    /// Enrich this shared catalog during preparation with explicitly reviewed
    /// period locations. Callers must validate source provenance and systems.
    pub(crate) fn install_period_locations(&mut self, locations: &[(u32, u32, u32)]) -> Result<()> {
        ensure!(
            self.period_locations.is_none(),
            "agent period locations already installed"
        );
        ensure!(
            locations.len() == self.agents.len(),
            "agent period location count mismatch"
        );
        let mut prepared = Vec::with_capacity(locations.len());
        let mut in_space = 0usize;
        for (agent, &(id, location, system)) in self.agents.iter().zip(locations) {
            ensure!(
                i32::try_from(id)? == agent.id && system > 0 && location > 0,
                "invalid period agent location"
            );
            if location == system {
                in_space += 1;
            } else {
                ensure!(
                    agent.station == Some(i32::try_from(location)?)
                        && solar_system(&self.agents, &self.station_systems, agent.id)
                            == Some(i32::try_from(system)?),
                    "period station agent location mismatch"
                );
            }
            prepared.push((i32::try_from(location)?, i32::try_from(system)?));
        }
        ensure!(in_space == 364, "period in-space agent count mismatch");
        self.period_locations = Some(prepared.into_boxed_slice());
        Ok(())
    }
}
fn solar_system(agents: &[Agent], station_systems: &BTreeMap<i32, i32>, id: i32) -> Option<i32> {
    let agent = agents.get(agents.binary_search_by_key(&id, |agent| agent.id).ok()?)?;
    station_systems.get(&agent.station?).copied()
}
fn optional_i4(cell: NormalizedCell<'_>) -> Result<Option<i32>> {
    match cell {
        NormalizedCell::Null => Ok(None),
        NormalizedCell::Integer(value) => Ok(Some(i32::try_from(value)?)),
        _ => bail!("agent source field is not an integer"),
    }
}
fn positive(cell: NormalizedCell<'_>) -> Result<i32> {
    let value = optional_i4(cell)?.context("agent source identity missing")?;
    ensure!(value > 0, "invalid positive agent source field");
    Ok(value)
}
fn parse_agent(fields: &[NormalizedCell<'_>]) -> Result<Option<Agent>> {
    ensure!(fields.len() == COLUMNS.len(), "agent source field count");
    let kind = optional_i4(fields[1])?;
    // Target const.agentTypeNonAgent=1. NULL/zero declares no agent type;
    // neither is fabricated into a usable agent assignment.
    let Some(kind) = kind else { return Ok(None) };
    ensure!(kind >= 0, "negative agent source type");
    if kind <= 1 {
        return Ok(None);
    }
    let deleted = optional_i4(fields[3])?.context("agent deletion state unknown")?;
    ensure!((0..=1).contains(&deleted), "invalid agent deletion flag");
    if deleted == 1 {
        return Ok(None);
    }
    let level = positive(fields[2])?;
    ensure!(
        (1..=5).contains(&level),
        "agent level outside target source domain"
    );
    let station = optional_i4(fields[6])?;
    ensure!(
        station.is_none_or(|id| id > 0),
        "invalid declared agent station"
    );
    Ok(Some(Agent {
        id: positive(fields[0])?,
        division: positive(fields[4])?,
        corporation: positive(fields[5])?,
        station,
        level,
        kind,
        bloodline: optional_i4(fields[7])?,
    }))
}

pub struct AgentService {
    missions: Option<Arc<crate::missions::Missions>>,
    storage: Storage,
    strings: Arc<[Vec<u8>]>,
    catalog: Arc<AgentCatalog>,
    all: Option<Arc<Graph>>,
    limits: Limits,
}
impl AgentService {
    /// The agent facts Show Info reads through `GetInfoServiceDetails`
    /// (00067:1327-1360). An NPC who is not an agent has none. The services list
    /// fills in with agent conversations, which the client handles being empty.
    fn info_details(&self, agent: u64) -> Result<Graph> {
        let Some(assignment) = u32::try_from(agent)
            .ok()
            .and_then(|id| self.catalog.assignment(id))
        else {
            return Ok(Graph {
                root: 0,
                nodes: vec![Value::None],
            });
        };
        let mut g = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        let mut state = Vec::new();
        for (name, value) in [
            (
                b"stationID".as_slice(),
                assignment
                    .station_id
                    .map_or(Value::None, |station| Value::Int(i64::from(station))),
            ),
            (b"level".as_slice(), Value::Int(i64::from(assignment.level))),
            (b"services".as_slice(), Value::List(vec![])),
            (b"incompatible".as_slice(), Value::None),
        ] {
            let key = push(&mut g, Value::Bytes(name.to_vec()));
            let value = push(&mut g, value);
            state.push((key, value));
        }
        let state = push(&mut g, Value::Dict(state));
        let class = push(&mut g, Value::Bytes(b"util.KeyVal".to_vec()));
        g.root = push(&mut g, Value::Instance { class, state });
        encode_legacy(&g, self.limits)?;
        Ok(g)
    }
    /// Direct calls and nested moniker calls share the same assignment authority.
    /// Other divisions keep their existing no-work response (00310:345–374).
    async fn agent_method(&self, session:&LoginSession, agent: u64, method: &[u8], args:crate::wire::Args) -> Result<Option<Graph>> {
        use crate::wire::Out;
        if let Some(missions)=&self.missions
            && let Ok(id)=u32::try_from(agent)
            && let Some(result)=missions.invoke(session,&self.catalog,id,method,&args).await? {
            return Ok(Some(result));
        }
        let value = match method {
            b"GetInfoServiceDetails" => return self.info_details(agent).map(Some),
            b"DoAction" => {
                let flag = |name: &str| (Out::from(name), Out::Bool(false));
                Out::Tuple(vec![
                    Out::Tuple(vec![
                        Out::from("I have no work for you at the moment."),
                        Out::List(Vec::new()),
                    ]),
                    Out::Dict(vec![flag("missionCompleted"), flag("missionDeclined"), flag("missionQuit")]),
                ])
            }
            b"GetAgentLocationWrap" => {
                let assignment = u32::try_from(agent).ok().and_then(|id| self.catalog.assignment(id));
                let station = assignment.and_then(|assignment| assignment.station_id);
                let system = i32::try_from(agent).ok().and_then(|id| self.catalog.solar_system(id));
                let Some(system) = system else {
                    return Ok(Some(Out::None.graph(self.limits)?));
                };
                let (location, type_id) = match station {
                    Some(station) => {
                        let found = self.storage.read_rows(
                            "SELECT typeID FROM static_npcStations WHERE stationID=?1",
                            vec![rusqlite::types::Value::Integer(i64::from(station))],
                        )?;
                        let type_id = match found.first().and_then(|row| row.first()) {
                            Some(rusqlite::types::Value::Integer(type_id)) => *type_id,
                            _ => TYPE_SOLAR_SYSTEM,
                        };
                        (i64::from(station), type_id)
                    }
                    None => (i64::from(system), TYPE_SOLAR_SYSTEM),
                };
                Out::Dict(vec![
                    ("solarsystemID".into(), Out::Int(i64::from(system))),
                    ("typeID".into(), Out::Int(type_id)),
                    ("locationID".into(), Out::Int(location)),
                ])
            }
            b"GetMyJournalDetails" => Out::Tuple(vec![Out::List(Vec::new()), Out::List(Vec::new())]),
            b"GetMissionKeywords" => Out::Dict(Vec::new()),
            b"GetDungeonShipRestrictions" => Out::List(Vec::new()),
            b"GetMissionBriefingInfo" | b"GetMissionObjectiveInfo" | b"GetMissionJournalInfo" | b"GetOfferJournalInfo"
            | b"RemoveOfferFromJournal" | b"GetEntryPoint" => Out::None,
            _ => return Ok(None),
        };
        Ok(Some(value.graph(self.limits)?))
    }
    /// Target `Moniker('agentMgr', agentID)` (00767:154).
    async fn moniker(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
        method: &[u8],
    ) -> Result<ServiceReply> {
        let g = request.graph();
        let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
            bail!("invalid agent moniker arguments");
        };
        ensure!(args.len() == 2, "invalid agent moniker arity");
        let agent = u64::try_from(crate::bulk_service::integer(
            g.nodes.get(args[0]).context("missing agent identity")?,
        )?)?;
        if method == b"MachoResolveObject" {
            return Ok(ServiceReply::graph(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
            })));
        }
        let mut graph = if matches!(g.nodes.get(args[1]), Some(Value::None)) {
            Graph {
                root: 0,
                nodes: vec![Value::None],
            }
        } else {
            let call = request.nested_call(args[1], &self.strings)?;
            let name = crate::bulk_service::ascii(call.graph(), call.method(), &self.strings)?;
            let args=crate::wire::Args::read(call.graph(),call.args(),call.kwargs(),&self.strings)?;
            match self.agent_method(session,agent, name,args).await? {
                Some(graph) => graph,
                None => return Ok(ServiceReply::public_error(PublicError::Unavailable)),
            }
        };
        let binding = AgentBinding {
            context: SelectedContext::from_session(session)?,
            agent_id: agent,
        };
        let pending = session.bound_objects().reserve_cached(
            binding.cache_key(),
            Arc::new(SessionBinding::Agent(binding)),
            session.next_bound_reference_id(filetime_now()?)?,
        )?;
        let batch = PendingBoundBatch::new(vec![pending])?;
        let result = graph.root;
        let (object, id) = batch.references().next().context("agent reference")?;
        let object_node = graph.nodes.len();
        graph
            .nodes
            .push(Value::Bytes(object.to_string().into_bytes()));
        let id_node = graph.nodes.len();
        graph.nodes.push(Value::Int(i64::try_from(id)?));
        let overlay = build_reference(
            &graph,
            object_node,
            None,
            id_node,
            &self.strings,
            self.limits,
            8,
        )?;
        graph.nodes.extend(overlay.nodes);
        graph.root = graph.nodes.len();
        graph.nodes.push(Value::Tuple(vec![overlay.root, result]));
        encode_legacy(&graph, self.limits)?;
        ServiceReply::bound(Arc::new(graph), batch)
    }
    /// Blocking reply preparation. GetAgents is immutable and shared across
    /// sessions; request handling performs no SQL, I/O or large graph clone.
    pub fn new(
        storage: Storage,
        strings: Arc<[Vec<u8>]>,
        catalog: Arc<AgentCatalog>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings)
                && catalog.baseline.proof()?.uses_storage(&storage),
            "agent service authority mismatch"
        );
        let all = catalog
            .period_locations
            .as_ref()
            .map(|locations| {
                let locations = locations
                    .iter()
                    .map(|(location, _)| Some(*location))
                    .collect::<Vec<_>>();
                project(&catalog.agents, &locations, limits).map(Arc::new)
            })
            .transpose()?;
        Ok(Self {
            storage,
            strings,
            catalog,
            all,
            limits,
            missions: None,
        })
    }
    pub(crate) fn with_missions(mut self,missions:Option<Arc<crate::missions::Missions>>)->Self{
        self.missions=missions;
        self
    }
    /// Optional bounded, blocking preparation diagnostics. This serializes the
    /// immutable reply and reports counts only; it exposes no NPC records.
    pub fn prepared_reply_sizes(&self, limits: Limits) -> Result<(usize, usize)> {
        let Some(graph) = &self.all else {
            // No graph was prepared: the corresponding RPC remains unavailable.
            return Ok((0, 0));
        };
        Ok((
            encode_legacy(graph, limits)?.len(),
            crate::cache_objects::graph_heap_bytes(graph)?,
        ))
    }
    fn execute(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> std::result::Result<Arc<Graph>, PublicError> {
        if !session.uses_storage(&self.storage) {
            return Err(PublicError::PermissionDenied);
        }
        match parse_request(request, &self.strings).map_err(|_| PublicError::BadRequest)? {
            Request::Agents => self
                .all
                .as_ref()
                .map(Arc::clone)
                .ok_or(PublicError::Unavailable),
            Request::SolarSystem(agent) => {
                let system = self
                    .catalog
                    .solar_system(agent)
                    .ok_or(PublicError::Unavailable)?;
                Ok(Arc::new(Graph {
                    root: 0,
                    nodes: vec![Value::Int(i64::from(system))],
                }))
            }
        }
    }
}
impl ServiceHandler for AgentService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            self.execute(session, request)
                .map_err(|_| anyhow::anyhow!("agent catalog request rejected"))
        })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let method = crate::bulk_service::ascii(request.graph(), request.method(), &self.strings)?;
            if matches!(method, b"MachoResolveObject" | b"MachoBindObject") {
                return self.moniker(session, request, method).await;
            }
            Ok(match self.execute(session, request) {
                Ok(graph) => ServiceReply::graph(graph),
                Err(error) => ServiceReply::public_error(error),
            })
        })
    }
}
impl BoundService for AgentService {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let SessionBinding::Agent(binding) = binding else {
                bail!("wrong service for bound agent capability");
            };
            let name = crate::bulk_service::ascii(request.graph(), request.method(), &self.strings)?;
            let args=crate::wire::Args::read(request.graph(),request.args(),request.kwargs(),&self.strings)?;
            Ok(match self.agent_method(session,binding.agent_id, name,args).await? {
                Some(graph) => ServiceReply::graph(Arc::new(graph)),
                None => ServiceReply::public_error(PublicError::Unavailable),
            })
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    Agents,
    SolarSystem(i32),
}
fn parse_request(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<Request> {
    let graph = request.graph();
    let method = match graph.nodes.get(request.method()) {
        Some(Value::Unicode(text)) => text.as_bytes(),
        _ => resolve_bytes(graph, request.method(), strings)?,
    };
    if let Some(kwargs) = request.kwargs() {
        ensure!(
            matches!(graph.nodes.get(kwargs), Some(Value::Dict(fields)) if fields.is_empty()),
            "agent methods take no keywords"
        );
    }
    let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
        bail!("invalid agent arguments")
    };
    match method {
        b"GetAgents" => {
            ensure!(args.is_empty(), "agent catalog takes no arguments");
            Ok(Request::Agents)
        }
        b"GetSolarSystemOfAgent" => {
            ensure!(args.len() == 1, "agent location requires one ID");
            let Some(Value::Int(id)) = graph.nodes.get(args[0]) else {
                bail!("agent ID must be an integer")
            };
            let id = i32::try_from(*id)?;
            ensure!(id > 0, "agent ID must be positive");
            Ok(Request::SolarSystem(id))
        }
        _ => bail!("unsupported agent catalog method"),
    }
}
use crucysian_protocol::push;
/// Nullable I4 CRowset read policy for the target's actual integer fields.
/// Only fields consumed by the target are emitted; no quality is invented.
fn project(agents: &[Agent], locations: &[Option<i32>], limits: Limits) -> Result<Graph> {
    ensure!(
        !agents.is_empty()
            && locations.len() == agents.len()
            && agents.len() <= MAX_NPCS
            && agents.len() <= limits.container_items
            && agents
                .len()
                .checked_add(3 * HEADER.len() + 12)
                .is_some_and(|count| count <= limits.nodes)
            && HEADER.len() <= limits.container_items,
        "agent reply graph budget"
    );
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let class = push(&mut graph, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut columns = Vec::new();
    for name in HEADER {
        let name = push(&mut graph, Value::Bytes(name.to_vec()));
        let kind = push(&mut graph, Value::Int(3));
        columns.push(push(&mut graph, Value::Tuple(vec![name, kind])));
    }
    let columns = push(&mut graph, Value::Tuple(columns));
    let args = push(&mut graph, Value::Tuple(vec![columns]));
    let ctor = push(&mut graph, Value::Tuple(vec![class, args]));
    let descriptor = push(
        &mut graph,
        Value::Reduce {
            data: ctor,
            list: vec![],
            dict: vec![],
        },
    );
    let class = push(&mut graph, Value::Global(b"dbutil.CRowset".to_vec()));
    let class = push(&mut graph, Value::Tuple(vec![class]));
    let header = push(&mut graph, Value::Bytes(b"header".to_vec()));
    let header = push(&mut graph, Value::Dict(vec![(header, descriptor)]));
    let data = push(&mut graph, Value::Tuple(vec![class, header]));
    let mut rows = Vec::with_capacity(agents.len());
    for (agent, location) in agents.iter().zip(locations) {
        let values = [
            Some(agent.id),
            Some(agent.division),
            Some(agent.corporation),
            *location,
            Some(agent.level),
            Some(agent.kind),
            agent.bloodline,
        ];
        // Every column is an I4, then one null bit per column.
        let nulls = HEADER.len() * 4;
        let mut raw = vec![0_u8; nulls + HEADER.len().div_ceil(8)];
        for (index, value) in values.into_iter().enumerate() {
            if let Some(value) = value {
                raw[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
            } else {
                raw[nulls + index / 8] |= 1 << (index % 8);
            }
        }
        rows.push(push(
            &mut graph,
            Value::DbRow {
                descriptor,
                packed: pack_dbrow_literals(&raw, limits.bytes)?,
                objects: vec![],
            },
        ));
    }
    graph.root = push(
        &mut graph,
        Value::NewObj {
            data,
            list: rows,
            dict: vec![],
        },
    );
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::character_service::tests::request;
    use crucysian_protocol::{DbCell, dbrow_cells, decode};

    fn raw(station: Option<i32>) -> Vec<NormalizedCell<'static>> {
        vec![
            NormalizedCell::Integer(3_001_234),
            NormalizedCell::Integer(2),
            NormalizedCell::Integer(4),
            NormalizedCell::Integer(0),
            NormalizedCell::Integer(22),
            NormalizedCell::Integer(1_000_035),
            station.map_or(NormalizedCell::Null, |station| {
                NormalizedCell::Integer(i64::from(station))
            }),
            NormalizedCell::Integer(7),
        ]
    }
    #[test]
    fn actual_assignment_fields_deleted_and_nullable_placement_are_not_invented_defaults()
    -> Result<()> {
        let row = raw(Some(60_003_760));
        let agent = parse_agent(&row)?.context("expected actual agent")?;
        assert_eq!(
            (
                agent.id,
                agent.division,
                agent.corporation,
                agent.level,
                agent.kind,
            ),
            (3_001_234, 22, 1_000_035, 4, 2)
        );
        assert_eq!(
            parse_agent(&raw(None))?
                .context("agent without assigned station")?
                .station,
            None
        );
        let mut deleted = row.clone();
        deleted[3] = NormalizedCell::Integer(1);
        assert_eq!(parse_agent(&deleted)?, None);
        let mut nonagent = vec![NormalizedCell::Null; COLUMNS.len()];
        assert_eq!(parse_agent(&nonagent)?, None);
        nonagent[1] = NormalizedCell::Integer(1);
        assert_eq!(parse_agent(&nonagent)?, None);
        for (index, value) in [
            (0, NormalizedCell::Integer(0)),
            (1, NormalizedCell::Integer(-1)),
            (2, NormalizedCell::Integer(0)),
            (2, NormalizedCell::Integer(6)),
            (3, NormalizedCell::Null),
            (3, NormalizedCell::Integer(2)),
            (4, NormalizedCell::Integer(0)),
            (5, NormalizedCell::Null),
            (6, NormalizedCell::Integer(0)),
        ] {
            let mut invalid = row.clone();
            invalid[index] = value;
            assert!(
                parse_agent(&invalid).is_err(),
                "invalid source column {index}"
            );
        }
        let mut unplaced = agent.clone();
        unplaced.id += 1;
        unplaced.station = None;
        let agents = vec![agent, unplaced];
        let stations = BTreeMap::from([(60_003_760, 30_000_142)]);
        assert_eq!(
            solar_system(&agents, &stations, 3_001_234),
            Some(30_000_142)
        );
        assert_eq!(solar_system(&agents, &stations, 3_001_235), None);
        assert_eq!(solar_system(&agents, &stations, 3_001_236), None);
        Ok(())
    }
    #[test]
    fn typed_agent_catalog_roundtrips_exact_fields_and_nullable_station_with_bounded_requests()
    -> Result<()> {
        let placed = parse_agent(&raw(Some(60_003_760)))?.context("agent")?;
        let mut unplaced = placed.clone();
        unplaced.id += 1;
        unplaced.station = None;
        let agents = [placed, unplaced];
        let locations = [Some(60_003_760), None];
        let graph = project(&agents, &locations, Limits::default())?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::NewObj { list, .. } = &graph.nodes[graph.root] else {
            bail!("expected CRowset")
        };
        assert_eq!(list.len(), 2);
        let (columns, first) = dbrow_cells(&graph, list[0])?;
        assert_eq!(
            columns
                .iter()
                .map(|column| Ok((resolve_bytes(&graph, column.name, &[])?, column.db_type)))
                .collect::<crucysian_protocol::Result<Vec<_>>>()?,
            HEADER.iter().map(|name| (*name, 3)).collect::<Vec<_>>()
        );
        assert_eq!(
            first,
            vec![
                DbCell::Signed(3_001_234),
                DbCell::Signed(22),
                DbCell::Signed(1_000_035),
                DbCell::Signed(60_003_760),
                DbCell::Signed(4),
                DbCell::Signed(2),
                DbCell::Signed(7),
            ]
        );
        let (_, second) = dbrow_cells(&graph, list[1])?;
        assert_eq!(second[3], DbCell::Null);
        assert_eq!(
            parse_request(&request("GetAgents", vec![], false)?, &[])?,
            Request::Agents
        );
        assert_eq!(
            parse_request(
                &request("GetSolarSystemOfAgent", vec![Value::Int(3_001_234)], false)?,
                &[]
            )?,
            Request::SolarSystem(3_001_234)
        );
        for query in [
            request("GetAgents", vec![Value::Int(1)], false)?,
            request("GetAgents", vec![], true)?,
            request("GetSolarSystemOfAgent", vec![], false)?,
            request("GetSolarSystemOfAgent", vec![Value::Int(0)], false)?,
            request("GetSolarSystemOfAgent", vec![Value::Int(i64::MAX)], false)?,
            request("GetSolarSystemOfAgent", vec![Value::Bool(true)], false)?,
            request("GetMyJournalDetails", vec![], false)?,
        ] {
            assert!(parse_request(&query, &[]).is_err());
        }
        assert!(
            project(
                &agents,
                &locations,
                Limits {
                    nodes: 8,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        assert!(
            project(
                &agents,
                &locations,
                Limits {
                    bytes: 8,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        Ok(())
    }
}

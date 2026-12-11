//! The target's actual faction-to-militia catalog, shared with FactionService.
//! Occupation reads use initialized local authority; no enlistment, capture or
//! rank state uses explicit local-world origins and ordered membership changes.
use crate::{
    blocking_work::BlockingWork,
    faction_service::FactionService,
    faction_war_catalog::FactionWarCatalog,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, exceptions::PublicError, rpc::ServiceRequest,
};
use crucysian_storage::Storage;
use std::sync::{Arc, OnceLock};

pub const FACTION_WAR_METHODS: &[&str] = &[
    "GetWarFactions",
    "JoinFactionAsCharacter",
    "JoinFactionAsCharacterRecommendationLetter",
    "GetFWSystems",
    "GetMyCharacterRankOverview",
    "GetFactionMilitiaCorporation",
    "GetCorporationWarFactionID",
    "GetFactionCorporations",
    "IsEnemyFaction",
    "IsEnemyCorporation",
    "GetMyCharacterRankInfo",
    "GetCharacterRankInfo",
    "GetSystemStatus",
    "GetSystemsConqueredThisRun",
    "GetStats_FactionInfo",
    "GetStats_Militia",
    "GetStats_TopAndAllKillsAndVPs",
    "GetStats_Character",
    "GetStats_Corp",
    "GetStats_Alliance",
    "GetStats_CorpPilots",
];
const STAT_KEYS: [&[u8]; 6] = [
    b"killsY",
    b"killsLW",
    b"killsTotal",
    b"vpY",
    b"vpLW",
    b"vpTotal",
];
// Target const.groupCharacter, groupCorporation and groupAlliance.
const STAT_OWNER_GROUPS: [i64; 3] = [1, 2, 32];
// Each empire fights the two outside its alliance: Caldari with Amarr, and
// Minmatar with Gallente (the client expects exactly two enemies, 00440:270).
fn allied_block(faction: i64) -> Option<u8> {
    match faction {
        500_001 | 500_003 => Some(0),
        500_002 | 500_004 => Some(1),
        _ => None,
    }
}
/// Whether two factions' militias fight each other.
pub(crate) fn enemy_militias(a: i64, b: i64) -> bool {
    allied_block(a).zip(allied_block(b)).is_some_and(|(a, b)| a != b)
}
use crucysian_protocol::push;
/// Faction warfare statistics have nothing to count until combat exists.
fn zero_stats(graph: &mut Graph) -> usize {
    let mut entries = Vec::with_capacity(STAT_KEYS.len());
    for name in STAT_KEYS {
        let key = push(graph, Value::Bytes(name.to_vec()));
        let value = push(graph, Value::Int(0));
        entries.push((key, value));
    }
    push(graph, Value::Dict(entries))
}
fn scalar(value: Value) -> Graph {
    Graph {
        root: 0,
        nodes: vec![value],
    }
}

struct Warzones {
    work: BlockingWork,
    catalog: Arc<FactionWarCatalog>,
    limits: Limits,
}

pub struct FactionWarService {
    storage: Storage,
    strings: Arc<[Vec<u8>]>,
    _factions: Arc<FactionService>,
    reply: Arc<Graph>,
    war_factions: Vec<(i64, i64)>,
    warzones: Option<Warzones>,
    transitions: OnceLock<Arc<crate::corporation_transition_service::CorporationTransitions>>,
    limits: Limits,
}
impl FactionWarService {
    /// Cold preparation reuses the existing publication and validated militia
    /// associations. No additional source decode or SQL request is needed.
    pub fn new(
        storage: Storage,
        strings: Arc<[Vec<u8>]>,
        factions: Arc<FactionService>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "war-faction marshal table mismatch"
        );
        let mut graph = Graph {
            root: 0,
            nodes: Vec::with_capacity(9),
        };
        let mut pairs = Vec::with_capacity(4);
        let mut war_factions = Vec::with_capacity(4);
        for &(faction, corporation) in factions.war_factions(&storage)? {
            war_factions.push((i64::from(faction), i64::from(corporation)));
            let key = graph.nodes.len();
            graph.nodes.push(Value::Int(i64::from(faction)));
            let value = graph.nodes.len();
            graph.nodes.push(Value::Int(i64::from(corporation)));
            pairs.push((key, value));
        }
        ensure!(
            pairs.len() == 4,
            "war-faction catalog must contain four empires"
        );
        graph.root = graph.nodes.len();
        graph.nodes.push(Value::Dict(pairs));
        encode_legacy(&graph, limits)?;
        Ok(Self {
            storage,
            strings,
            _factions: factions,
            reply: Arc::new(graph),
            war_factions,
            warzones: None,
            transitions: OnceLock::new(),
            limits,
        })
    }

    pub(crate) fn install_transitions(&self,
        transitions: Arc<crate::corporation_transition_service::CorporationTransitions>) -> Result<()> {
        self.transitions.set(transitions).map_err(|_| anyhow::anyhow!("militia transitions already installed"))
    }
    pub(crate) fn militia_pairs(&self) -> Vec<(u64,u64)> {
        self.war_factions.iter().map(|(f,c)| (*f as u64,*c as u64)).collect()
    }
    async fn enlist(&self, session:&LoginSession, request:&ServiceRequest) -> Result<ServiceReply> {
        if !session.uses_storage(&self.storage) {return Ok(ServiceReply::public_error(PublicError::PermissionDenied));}
        let Some(transitions)=self.transitions.get() else {
            return Ok(ServiceReply::public_error(PublicError::Unavailable));
        };
        let g=request.graph();
        let letter_call=crate::bulk_service::ascii(g,request.method(),&self.strings)?==b"JoinFactionAsCharacterRecommendationLetter";
        let Some(Value::Tuple(args))=g.nodes.get(request.args()) else {anyhow::bail!("militia arguments")};
        ensure!(args.len()==if letter_call {2}else{1},"militia enlistment arguments");
        let letter=if letter_call {Some(u64::try_from(crate::bulk_service::integer(
            g.nodes.get(args[1]).ok_or_else(||anyhow::anyhow!("letter missing"))?)?)?)}else{None};
        if let Some(kwargs)=request.kwargs() {ensure!(matches!(g.nodes.get(kwargs),Some(Value::Dict(v)) if v.is_empty()),"militia keywords");}
        let faction=crate::bulk_service::integer(g.nodes.get(args[0]).ok_or_else(||anyhow::anyhow!("militia faction missing"))?)?;
        let Some((_,corporation))=self.war_factions.iter().find(|(id,_)|*id==faction) else {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        };
        transitions.change(session,*corporation as u64,faction as u64,letter,Arc::new(scalar(Value::None))).await
            .or_else(crate::corporation_transition_service::membership_rejection)
    }
    async fn rank_read(&self, session:&LoginSession, request:&ServiceRequest,
        method:&[u8]) -> Result<ServiceReply> {
        if !session.uses_storage(&self.storage) {return Ok(ServiceReply::public_error(PublicError::PermissionDenied));}
        let selected=session.selected_character()?.ok_or_else(||anyhow::anyhow!("rank selection required"))?;
        let Some(warzones)=&self.warzones else {return Ok(ServiceReply::public_error(PublicError::Unavailable));};
        let g=request.graph();
        let Some(Value::Tuple(args))=g.nodes.get(request.args()) else {anyhow::bail!("rank arguments")};
        let subject=if method==b"GetCharacterRankInfo" {
            ensure!(args.len()==1,"rank subject required");
            u64::try_from(crate::bulk_service::integer(g.nodes.get(args[0]).ok_or_else(||anyhow::anyhow!("rank subject missing"))?)?)?
        } else {ensure!(args.is_empty(),"rank read takes no arguments"); selected.character_id};
        if let Some(kwargs)=request.kwargs() {ensure!(matches!(g.nodes.get(kwargs),Some(Value::Dict(v)) if v.is_empty()),"rank keywords");}
        let (storage,expected,limits,catalog,overview)=(self.storage.clone(),Arc::clone(&selected),
            self.limits,warzones.catalog.catalog_sha256(),method==b"GetMyCharacterRankOverview");
        let result=warzones.work.submit(move || -> Result<_> {
            let snapshot=storage.militia_rank_snapshot(expected.account_id,expected.character_id,
                expected.context_revision,subject,catalog)?;
            let (current,guard)=storage.reserve_character_publication(expected.account_id,expected.character_id)?;
            if !same_inventory_context(&expected,&current) || current.data_revision!=snapshot.profile.data_revision {
                return Err(crucysian_storage::Error::PublicationBusy.into());
            }
            let subject_guard=if subject!=expected.character_id {
                let (current,hold)=storage.reserve_character_publication(snapshot.subject.account_id,subject)?;
                if current.context_revision!=snapshot.subject.context_revision || current.data_revision!=snapshot.subject.data_revision {
                    return Err(crucysian_storage::Error::PublicationBusy.into());
                }
                Some(hold)
            } else {None};
            use crate::wire::Out;
            let mut rows=Vec::new();
            for rank in snapshot.ranks.iter().filter(|r| overview || Some(r.faction_id)==snapshot.active_faction) {
                rows.push(Out::KeyVal(vec![
                    ("factionID",Out::Int(i64::try_from(rank.faction_id)?)),
                    ("currentRank",Out::Int(i64::from(rank.current_rank))),
                    ("highestRank",Out::Int(i64::from(rank.highest_rank)))]));
            }
            let graph=if overview {Out::List(rows)} else {rows.into_iter().next().unwrap_or(Out::None)}.graph(limits)?;
            encode_legacy(&graph,limits)?;
            Ok((graph,(guard,subject_guard)))
        })?.await?;
        match result {
            Ok((graph,guards))=>Ok(ServiceReply::guarded_graph(Arc::new(graph),guards)),
            Err(error)=>match error.downcast_ref::<crucysian_storage::Error>() {
                Some(crucysian_storage::Error::NotFound | crucysian_storage::Error::IncompleteCharacterProfile)
                    =>Ok(ServiceReply::public_error(PublicError::Unavailable)),
                _=>Err(error),
            }
        }
    }
    /// Called after the root's explicit local-universe initializer. Check the
    /// actual domain before registration; a missing initializer fails startup.
    pub fn with_warzones(
        mut self,
        work: BlockingWork,
        catalog: Arc<FactionWarCatalog>,
    ) -> Result<Self> {
        ensure!(
            self.warzones.is_none() && catalog.matches_storage(&self.storage)?,
            "warzone service authority mismatch or duplicate installation"
        );
        let snapshot = self
            .storage
            .faction_warfare_snapshot(catalog.catalog_sha256())?;
        catalog.validate_snapshot(&snapshot)?;
        project_systems(&snapshot, self.limits)?;
        self.warzones = Some(Warzones {
            work,
            catalog,
            limits: self.limits,
        });
        Ok(self)
    }

    fn execute(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> std::result::Result<Arc<Graph>, PublicError> {
        if !session.uses_storage(&self.storage) || session.account().id == 0 {
            return Err(PublicError::PermissionDenied);
        }
        self.validate_request(request, b"GetWarFactions")
            .map_err(|_| PublicError::BadRequest)?;
        Ok(Arc::clone(&self.reply))
    }
    /// Reads the militia window makes before anyone has enlisted. Enlisting is a
    /// corporation change with a session transition, so those methods stay
    /// unregistered rather than pretending to succeed.
    fn militia_read(&self, method: &[u8], request: &ServiceRequest) -> Result<Option<Graph>> {
        let g = request.graph();
        let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
            anyhow::bail!("faction-war arguments")
        };
        let integer = |index: usize| -> Result<i64> {
            let node = *args
                .get(index)
                .ok_or_else(|| anyhow::anyhow!("missing faction-war argument"))?;
            crate::bulk_service::integer(
                g.nodes
                    .get(node)
                    .ok_or_else(|| anyhow::anyhow!("missing faction-war node"))?,
            )
        };
        let graph = match method {
            b"GetFactionMilitiaCorporation" => {
                let faction = integer(0)?;
                scalar(
                    self.war_factions
                        .iter()
                        .find(|(id, _)| *id == faction)
                        .map_or(Value::None, |(_, corporation)| Value::Int(*corporation)),
                )
            }
            b"GetCorporationWarFactionID" => {
                let corporation = integer(0)?;
                scalar(
                    self.war_factions
                        .iter()
                        .find(|(_, id)| *id == corporation)
                        .map_or(Value::None, |(faction, _)| Value::Int(*faction)),
                )
            }
            b"GetFactionCorporations" => {
                let faction = integer(0)?;
                let mut graph = Graph {
                    root: 0,
                    nodes: Vec::new(),
                };
                let mut rows = Vec::new();
                for (id, corporation) in &self.war_factions {
                    if *id == faction {
                        rows.push(push(&mut graph, Value::Int(*corporation)));
                    }
                }
                graph.root = push(&mut graph, Value::List(rows));
                graph
            }
            b"IsEnemyFaction" => {
                scalar(Value::Bool(enemy_militias(integer(0)?, integer(1)?)))
            }
            b"IsEnemyCorporation" => {
                let corporation = integer(0)?;
                let enemy = allied_block(integer(1)?);
                let own = self
                    .war_factions
                    .iter()
                    .find(|(_, id)| *id == corporation)
                    .and_then(|(faction, _)| allied_block(*faction));
                scalar(Value::Bool(
                    own.is_some() && enemy.is_some() && own != enemy,
                ))
            }
            b"GetSystemStatus" => scalar(Value::Int(0)),
            b"GetSystemsConqueredThisRun" => scalar(Value::List(vec![])),
            b"GetStats_CorpPilots" => scalar(Value::Int(0)),
            b"GetStats_Character" | b"GetStats_Corp" | b"GetStats_Alliance" => {
                let mut graph = Graph {
                    root: 0,
                    nodes: Vec::new(),
                };
                graph.root = zero_stats(&mut graph);
                graph
            }
            b"GetStats_TopAndAllKillsAndVPs" => {
                let mut graph = Graph {
                    root: 0,
                    nodes: Vec::new(),
                };
                let mut sides = Vec::with_capacity(2);
                for _ in 0..2 {
                    let mut groups = Vec::with_capacity(STAT_OWNER_GROUPS.len());
                    for group in STAT_OWNER_GROUPS {
                        let key = push(&mut graph, Value::Int(group));
                        let stats = zero_stats(&mut graph);
                        groups.push((key, stats));
                    }
                    sides.push(push(&mut graph, Value::Dict(groups)));
                }
                graph.root = push(&mut graph, Value::Tuple(sides));
                graph
            }
            b"GetStats_Militia" => {
                let mut graph = Graph {
                    root: 0,
                    nodes: Vec::new(),
                };
                let mut header = Vec::with_capacity(self.war_factions.len());
                for (faction, _) in &self.war_factions {
                    header.push(push(&mut graph, Value::Int(*faction)));
                }
                let mut data = Vec::with_capacity(STAT_KEYS.len());
                for name in STAT_KEYS {
                    let mut row = Vec::with_capacity(self.war_factions.len());
                    for (faction, _) in &self.war_factions {
                        let key = push(&mut graph, Value::Int(*faction));
                        let value = push(&mut graph, Value::Int(0));
                        row.push((key, value));
                    }
                    let key = push(&mut graph, Value::Bytes(name.to_vec()));
                    let value = push(&mut graph, Value::Dict(row));
                    data.push((key, value));
                }
                let header_key = push(&mut graph, Value::Bytes(b"header".to_vec()));
                let header = push(&mut graph, Value::List(header));
                let data_key = push(&mut graph, Value::Bytes(b"data".to_vec()));
                let data = push(&mut graph, Value::Dict(data));
                graph.root =
                    push(&mut graph, Value::Dict(vec![(header_key, header), (data_key, data)]));
                graph
            }
            _ => return Ok(None),
        };
        encode_legacy(&graph, self.limits)?;
        Ok(Some(graph))
    }
    fn validate_request(&self, request: &ServiceRequest, expected: &[u8]) -> Result<()> {
        let graph = request.graph();
        ensure!(
            crate::bulk_service::ascii(graph, request.method(), &self.strings)? == expected,
            "unsupported faction-war method"
        );
        ensure!(
            matches!(graph.nodes.get(request.args()), Some(Value::Tuple(args)) if args.is_empty()),
            "faction-war read takes no arguments"
        );
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(kwargs), Some(Value::Dict(args)) if args.is_empty()),
                "faction-war read takes no keyword arguments"
            );
        }
        Ok(())
    }
}
impl ServiceHandler for FactionWarService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            self.execute(session, request)
                .map_err(|_| anyhow::anyhow!("war-faction request rejected"))
        })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let method =
                crate::bulk_service::ascii(request.graph(), request.method(), &self.strings)?;
            if matches!(method,b"JoinFactionAsCharacter"|b"JoinFactionAsCharacterRecommendationLetter") {return self.enlist(session,request).await;}
            if matches!(method,b"GetMyCharacterRankOverview"|b"GetMyCharacterRankInfo"|b"GetCharacterRankInfo") {
                return self.rank_read(session,request,method).await;
            }
            if let Some(graph) = self.militia_read(method, request)? {
                return Ok(ServiceReply::graph(Arc::new(graph)));
            }
            if method == b"GetStats_FactionInfo" {
                let Some(warzones) = &self.warzones else {
                    return Ok(ServiceReply::public_error(PublicError::Unavailable));
                };
                let (storage, catalog, limits, factions) = (
                    self.storage.clone(),
                    Arc::clone(&warzones.catalog),
                    warzones.limits,
                    self.war_factions.clone(),
                );
                let graph = warzones
                    .work
                    .submit(move || -> Result<_> {
                        let snapshot =
                            storage.faction_warfare_snapshot(catalog.catalog_sha256())?;
                        catalog.validate_snapshot(&snapshot)?;
                        let mut graph = Graph {
                            root: 0,
                            nodes: Vec::new(),
                        };
                        use crucysian_storage::alliances::queries as q;
                        use rusqlite::types::Value as Sql;
                        let as_int = |value: Option<&Sql>| match value {
                            Some(Sql::Integer(value)) => *value,
                            _ => 0,
                        };
                        let headcount = storage.read_rows(q::MILITIA_HEADCOUNT, Vec::new())?;
                        let mut rows = Vec::with_capacity(factions.len());
                        for (faction, militia_corporation) in &factions {
                            let systems = snapshot
                                .systems
                                .iter()
                                .filter(|system| {
                                    i64::from(system.occupier_faction_id) == *faction
                                })
                                .count();
                            let total = headcount
                                .iter()
                                .find(|row| as_int(row.first()) == *faction)
                                .map_or(0, |row| as_int(row.get(1)));
                            let militia = as_int(
                                storage
                                    .read_rows(q::CORPORATION_HEADCOUNT, vec![Sql::Integer(*militia_corporation)])?
                                    .first()
                                    .and_then(|row| row.first()),
                            );
                            let mut fields = Vec::with_capacity(4);
                            for (name, value) in [
                                (b"systemsCount".as_slice(), i64::try_from(systems)?),
                                (b"totalMembersCount", total),
                                (b"militiaMembersCount", militia),
                                (b"topMemberCount", 0),
                            ] {
                                let key = push(&mut graph, Value::Bytes(name.to_vec()));
                                let value = push(&mut graph, Value::Int(value));
                                fields.push((key, value));
                            }
                            let key = push(&mut graph, Value::Int(*faction));
                            let class = push(&mut graph, Value::Bytes(b"util.KeyVal".to_vec()));
                            let state = push(&mut graph, Value::Dict(fields));
                            let row = push(&mut graph, Value::Instance { class, state });
                            rows.push((key, row));
                        }
                        graph.root = push(&mut graph, Value::Dict(rows));
                        encode_legacy(&graph, limits)?;
                        Ok(graph)
                    })?
                    .await??;
                return Ok(ServiceReply::graph(Arc::new(graph)));
            }
            if method == b"GetFWSystems" {
                if !session.uses_storage(&self.storage) || session.account().id == 0 {
                    return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
                }
                if self.validate_request(request, b"GetFWSystems").is_err() {
                    return Ok(ServiceReply::public_error(PublicError::BadRequest));
                }
                let Some(warzones) = &self.warzones else {
                    return Ok(ServiceReply::public_error(PublicError::Unavailable));
                };
                let (storage, catalog, limits) = (
                    self.storage.clone(),
                    Arc::clone(&warzones.catalog),
                    warzones.limits,
                );
                let graph = warzones
                    .work
                    .submit(move || -> Result<_> {
                        let snapshot =
                            storage.faction_warfare_snapshot(catalog.catalog_sha256())?;
                        catalog.validate_snapshot(&snapshot)?;
                        project_systems(&snapshot, limits)
                    })?
                    .await??;
                // A global-domain point read, independent of mutable personal
                // inventory. Future combat callers must publish ordered deltas.
                return Ok(ServiceReply::graph(Arc::new(graph)));
            }
            Ok(match self.execute(session, request) {
                Ok(graph) => ServiceReply::graph(graph),
                Err(error) => ServiceReply::public_error(error),
            })
        })
    }
}

fn project_systems(
    snapshot: &crucysian_storage::faction_warfare::WarzoneSnapshot,
    limits: Limits,
) -> Result<Graph> {
    use crucysian_storage::faction_warfare::WARZONE_SYSTEMS;
    ensure!(
        snapshot.systems.len() == WARZONE_SYSTEMS,
        "warzone snapshot row count changed"
    );
    let mut graph = Graph {
        root: 0,
        nodes: Vec::with_capacity(WARZONE_SYSTEMS * 3 + 2),
    };
    let name = graph.nodes.len();
    graph.nodes.push(Value::Bytes(b"occupierID".to_vec()));
    let mut rows = Vec::with_capacity(WARZONE_SYSTEMS);
    let mut previous = 0;
    for state in &snapshot.systems {
        ensure!(
            state.seed.solar_system_id > previous
                && (500_001..=500_004).contains(&state.occupier_faction_id),
            "invalid warzone projection authority"
        );
        previous = state.seed.solar_system_id;
        let system = graph.nodes.len();
        graph
            .nodes
            .push(Value::Int(i64::from(state.seed.solar_system_id)));
        let occupier = graph.nodes.len();
        graph
            .nodes
            .push(Value::Int(i64::from(state.occupier_faction_id)));
        let row = graph.nodes.len();
        graph.nodes.push(Value::Dict(vec![(name, occupier)]));
        rows.push((system, row));
    }
    graph.root = graph.nodes.len();
    graph.nodes.push(Value::Dict(rows));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

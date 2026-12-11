//! Public owner search shared by mail, contacts and chat's native name pickers.
//! Categories whose complete name authority is not yet available stay explicit.
use crate::{
    agent_service::AgentCatalog,
    blocking_work::BlockingWork,
    login::LoginSession,
    owner_service::{OwnerService, StaticContactOwner},
    public_name_catalog::PublicNameCatalog,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    compatibility::matches_target_marshal_table,
    name_search::{MAX_SEARCH_RESULTS, NameSearch},
};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, exceptions::PublicError,
    rpc::ServiceRequest,
};
use crucysian_storage::Storage;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub const SEARCH_METHODS: &[&str] = &["QuickQuery", "Query"];
/// No alliance can exist until alliances are implemented, so this one category
/// is complete and truthful while empty.
const ALLIANCE_RESULTS: u8 = 4;
pub struct SearchService {
    storage: Storage,
    work: BlockingWork,
    owners: Arc<OwnerService>,
    agents: Arc<AgentCatalog>,
    names: Arc<PublicNameCatalog>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl SearchService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        owners: Arc<OwnerService>,
        agents: Arc<AgentCatalog>,
        names: Arc<PublicNameCatalog>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            owners.uses_storage(&storage)
                && agents.matches_storage(&storage)?
                && matches_target_marshal_table(&strings),
            "search authority mismatch"
        );
        Ok(Self {
            storage,
            work,
            owners,
            agents,
            names,
            strings,
            limits,
        })
    }
}
struct Query {
    pattern: NameSearch,
    groups: BTreeSet<u8>,
    hide_npc: bool,
    quick: bool,
}
#[derive(Debug)]
struct UnavailableSearch;
impl std::fmt::Display for UnavailableSearch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("search authority unavailable")
    }
}
impl std::error::Error for UnavailableSearch {}
fn parse(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<Query> {
    let graph = request.graph();
    let method = crate::bulk_service::ascii(graph, request.method(), strings)?;
    let quick = match method {
        b"QuickQuery" => true,
        b"Query" => false,
        _ => bail!("unknown search method"),
    };
    let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
        bail!("search arguments must be a tuple")
    };
    if !quick && args.len() == 1 {
        bail!(UnavailableSearch);
    }
    ensure!(
        args.len() == 2,
        "search requires explicit supported categories"
    );
    let text = crate::wire::client_text(graph, args[0], strings)?;
    let pattern = NameSearch::parse(&text).context("invalid or unanchored search query")?;
    let groups = match graph.nodes.get(args[1]) {
        Some(Value::List(items) | Value::Tuple(items)) => items,
        _ => bail!("search categories must be a list"),
    };
    ensure!(
        !groups.is_empty() && groups.len() <= 10,
        "search category bounds"
    );
    let groups = groups
        .iter()
        .map(|id| {
            let Some(Value::Int(value @ 1..=10)) = graph.nodes.get(*id) else {
                bail!("invalid search category")
            };
            Ok(*value as u8)
        })
        .collect::<Result<BTreeSet<_>>>()?;
    let mut hide_npc = false;
    if let Some(kwargs) = request.kwargs() {
        let Some(Value::Dict(items)) = graph.nodes.get(kwargs) else {
            bail!("invalid search keywords")
        };
        let mut seen = BTreeSet::new();
        for (key, value) in items {
            let key = crate::bulk_service::ascii(graph, *key, strings)?;
            ensure!(seen.insert(key), "duplicate search keyword");
            let value = match graph.nodes.get(*value) {
                Some(Value::Bool(value)) => *value,
                Some(Value::Int(value @ 0..=1)) => *value == 1,
                _ => bail!("invalid search flag"),
            };
            match key {
                b"hideNPC" if quick => hide_npc = value,
                b"onlyAltName" if quick => {
                    if value {
                        bail!(UnavailableSearch);
                    }
                }
                _ => bail!("unknown search keyword"),
            }
        }
    }
    Ok(Query {
        pattern,
        groups,
        hide_npc,
        quick,
    })
}
impl ServiceHandler for SearchService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("search requires typed reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            if !session.uses_storage(&self.storage) {
                return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
            }
            let query = match parse(request, &self.strings) {
                Ok(query) => query,
                Err(error) => {
                    return Ok(ServiceReply::public_error(
                        if error.is::<UnavailableSearch>() {
                            PublicError::Unavailable
                        } else {
                            PublicError::BadRequest
                        },
                    ));
                }
            };
            let (owners, agents, names, limits) = (
                Arc::clone(&self.owners),
                Arc::clone(&self.agents),
                Arc::clone(&self.names),
                self.limits,
            );
            let pending = match self.work.submit(move || -> Result<Graph> {
                let mut groups = BTreeMap::new();
                let mut remaining = MAX_SEARCH_RESULTS;
                for group in query.groups {
                    if remaining == 0 {
                        break;
                    }
                    let mut ids = BTreeSet::new();
                    if group == 2 {
                        ids.extend(owners.search_player_owners(query.pattern.clone(), remaining)?);
                    }
                    if matches!(group,3 | 4) {
                        let scope = if group == 4 {
                            crucysian_storage::owner_lookup::OrganizationScope::Alliances
                        } else {
                            crucysian_storage::owner_lookup::OrganizationScope::Corporations
                        };
                        ids.extend(owners.organization_rows(&query.pattern, remaining, scope)?.into_iter()
                            .map(|row| row.id));
                    }
                    if group >= 6 {
                        ids.extend(
                            names
                                .search(&query.pattern, group, remaining)?
                                .into_iter()
                                .map(|(id, _)| id),
                        );
                    } else if group != ALLIANCE_RESULTS
                        && !query.hide_npc
                        && ids.len() < remaining
                    {
                        ids.extend(owners.search_static_owners(
                            &query.pattern,
                            remaining - ids.len(),
                            |id, kind| match group {
                                1 => {
                                    kind == StaticContactOwner::Character
                                        && agents.assignment(id).is_some()
                                }
                                2 => kind == StaticContactOwner::Character,
                                3 => kind == StaticContactOwner::Corporation,
                                5 => kind == StaticContactOwner::Faction,
                                _ => false,
                            },
                        )?);
                    }
                    remaining -= ids.len();
                    groups.insert(group, ids);
                }
                let mut graph = Graph {
                    root: 0,
                    nodes: Vec::new(),
                };
                let mut entries = Vec::new();
                let mut flat = BTreeSet::new();
                for (group, ids) in groups {
                    if query.quick {
                        flat.extend(ids);
                    } else {
                        let values = ids
                            .into_iter()
                            .map(|id| push(&mut graph, Value::Int(i64::from(id))))
                            .collect();
                        let values = push(&mut graph, Value::List(values));
                        let key = push(&mut graph, Value::Int(i64::from(group)));
                        entries.push((key, values));
                    }
                }
                graph.root = if query.quick {
                    let values = flat
                        .into_iter()
                        .map(|id| push(&mut graph, Value::Int(i64::from(id))))
                        .collect();
                    push(&mut graph, Value::List(values))
                } else {
                    push(&mut graph, Value::Dict(entries))
                };
                encode_legacy(&graph, limits)?;
                Ok(graph)
            }) {
                Ok(pending) => pending,
                Err(_) => return Ok(ServiceReply::public_error(PublicError::Busy)),
            };
            match pending.await {
                Ok(Ok(reply)) => Ok(ServiceReply::graph(Arc::new(reply))),
                Ok(Err(error)) => {
                    let public = match error.downcast_ref::<crucysian_storage::Error>() {
                        Some(crucysian_storage::Error::Conflict(
                            "public search work budget exhausted",
                        )) => PublicError::Busy,
                        Some(crucysian_storage::Error::IncompleteCharacterProfile) => {
                            PublicError::Unavailable
                        }
                        _ => PublicError::InternalError,
                    };
                    eprintln!("public owner search failed: {error:#}");
                    Ok(ServiceReply::public_error(public))
                }
                Err(error) => {
                    eprintln!("public owner search worker failed: {error:#}");
                    Ok(ServiceReply::public_error(PublicError::InternalError))
                }
            }
        })
    }
}
use crucysian_protocol::push;

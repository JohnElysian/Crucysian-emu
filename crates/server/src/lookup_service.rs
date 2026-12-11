//! `lookupSvc`: the name pickers behind Add Contact, chat owners, wallet recipients,
//! corporation standings and station search. All of it is CPU work over prepared
//! indexes plus the indexed public name read, off any simulation thread.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    owner_service::{OwnerLookupRow, OwnerService, StaticContactOwner},
    public_name_catalog::PublicNameCatalog,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    wire_rowset::{Cell, Column, rowset},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    compatibility::matches_target_marshal_table,
    name_search::{MAX_SEARCH_RESULTS, NameSearch},
};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, exceptions::PublicError, rpc::ServiceRequest,
};
use crucysian_storage::{
    Error as StorageError,
    owner_lookup::OrganizationScope,
    public_names::{SEARCH_CONSTELLATION, SEARCH_REGION, SEARCH_SOLAR_SYSTEM, SEARCH_STATION},
};
use std::sync::Arc;

pub const LOOKUP_METHODS: &[&str] = &[
    "LookupOwners",
    "LookupPCOwners",
    "LookupNoneNPCAccountOwners",
    "LookupCorporationsOrAlliances",
    "LookupStations",
    "LookupKnownLocationsByGroup",
];
const OWNER_COLUMNS: [Column; 4] = [
    Column::Int(b"ownerID"),
    Column::Text(b"ownerName"),
    Column::Int(b"typeID"),
    Column::Int(b"groupID"),
];
/// More than the client's limit of 20, so it can say there were too many.
const MAX_STATION_RESULTS: usize = 64;

pub struct LookupService {
    owners: Arc<OwnerService>,
    names: Arc<PublicNameCatalog>,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl LookupService {
    pub fn new(
        owners: Arc<OwnerService>,
        names: Arc<PublicNameCatalog>,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "lookup marshal table mismatch"
        );
        Ok(Self {
            owners,
            names,
            work,
            strings,
            limits,
        })
    }
    fn text(&self, g: &Graph, node: NodeId) -> Result<String> {
        crate::wire::client_text(g, node, &self.strings)
    }
    async fn serve(&self, request: &ServiceRequest) -> Result<ServiceReply> {
        let g = request.graph();
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(g.nodes.get(kwargs), Some(Value::Dict(fields)) if fields.is_empty()),
                "lookups take no keywords"
            );
        }
        let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
            bail!("invalid lookup arguments");
        };
        let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
        let (owners, names, limits) = (
            Arc::clone(&self.owners),
            Arc::clone(&self.names),
            self.limits,
        );
        let job = match method {
            b"LookupOwners" | b"LookupPCOwners" | b"LookupNoneNPCAccountOwners"
                if args.len() == 2 =>
            {
                let query = pattern(&self.text(g, args[0])?, truth(g, args[1])?);
                let npc = method == b"LookupOwners";
                // The wallet's Select Corp or Char dialog must never offer an
                // alliance. Choose the indexed scope before its result limit.
                let organizations = if method == b"LookupNoneNPCAccountOwners" {
                    OrganizationScope::Corporations
                } else {
                    OrganizationScope::Both
                };
                self.work.submit(move || -> Result<Graph> {
                    let rows = match query {
                        Some(query) => {
                            owners.lookup_owner_rows(&query, true, MAX_SEARCH_RESULTS, organizations, |_| npc)?
                        }
                        None => Vec::new(),
                    };
                    owner_rowset(rows, limits)
                })?
            }
            b"LookupCorporationsOrAlliances" if args.len() == 3 => {
                let query = pattern(&self.text(g, args[0])?, truth(g, args[1])?);
                // Wars only reach player corporations and alliances.
                let warable = truth(g, args[2])?;
                self.work.submit(move || -> Result<Graph> {
                    let rows = match query {
                        Some(query) => {
                            let mut rows = owners.organization_rows(&query, MAX_SEARCH_RESULTS, OrganizationScope::Both)?;
                            if !warable && rows.len() < MAX_SEARCH_RESULTS {
                                rows.extend(owners.lookup_owner_rows(
                                    &query,
                                    false,
                                    MAX_SEARCH_RESULTS - rows.len(),
                                    OrganizationScope::Both,
                                    |kind| kind == StaticContactOwner::Corporation,
                                )?);
                            }
                            rows
                        }
                        None => Vec::new(),
                    };
                    owner_rowset(rows, limits)
                })?
            }
            b"LookupStations" if args.len() == 1 => {
                let needle = self.text(g, args[0])?;
                self.work.submit(move || -> Result<Graph> {
                    let needle = needle.trim();
                    let rows = if needle.is_empty() {
                        Vec::new()
                    } else {
                        names.containing(SEARCH_STATION, needle, MAX_STATION_RESULTS)
                    };
                    named_rowset(
                        [Column::Int(b"stationID"), Column::Text(b"stationName")],
                        rows,
                        limits,
                    )
                })?
            }
            b"LookupKnownLocationsByGroup" if args.len() == 2 => {
                let group = crate::bulk_service::integer(
                    g.nodes.get(args[0]).context("missing lookup group")?,
                )?;
                // Other celestials have no name in the target's static tables.
                let Some(category) = location_category(group) else {
                    return Ok(ServiceReply::public_error(PublicError::Unavailable));
                };
                let query = pattern(&self.text(g, args[1])?, false);
                self.work.submit(move || -> Result<Graph> {
                    let rows = match &query {
                        Some(query) => names.search(query, category, MAX_SEARCH_RESULTS)?,
                        None => Vec::new(),
                    };
                    named_rowset(
                        [Column::Int(b"itemID"), Column::Text(b"itemName")],
                        rows,
                        limits,
                    )
                })?
            }
            _ => bail!("unsupported lookup call"),
        };
        match job.await? {
            Ok(graph) => Ok(ServiceReply::graph(Arc::new(graph))),
            Err(error) => match error.downcast_ref::<StorageError>() {
                Some(StorageError::Conflict("public search work budget exhausted")) => {
                    Ok(ServiceReply::public_error(PublicError::Busy))
                }
                _ => Err(error),
            },
        }
    }
}
/// A term the client did not ask to match exactly matches from its start.
fn pattern(text: &str, exact: bool) -> Option<NameSearch> {
    let text = text.trim().trim_end_matches('*');
    if exact {
        NameSearch::parse(text)
    } else {
        NameSearch::parse(&format!("{text}*"))
    }
}
/// Target `const.groupRegion`, `groupConstellation`, `groupSolarSystem`, `groupStation`.
fn location_category(group: i64) -> Option<u8> {
    match group {
        3 => Some(SEARCH_REGION),
        4 => Some(SEARCH_CONSTELLATION),
        5 => Some(SEARCH_SOLAR_SYSTEM),
        15 => Some(SEARCH_STATION),
        _ => None,
    }
}
fn truth(g: &Graph, node: NodeId) -> Result<bool> {
    match g.nodes.get(node) {
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::Int(value)) => Ok(*value != 0),
        Some(Value::None) => Ok(false),
        _ => bail!("invalid lookup flag"),
    }
}
fn owner_rowset(rows: Vec<OwnerLookupRow>, limits: Limits) -> Result<Graph> {
    rowset(
        &OWNER_COLUMNS,
        rows.into_iter()
            .map(|row| {
                vec![
                    Cell::Int(i64::from(row.id)),
                    Cell::Text(row.name),
                    Cell::Int(i64::from(row.type_id)),
                    Cell::Int(i64::from(row.group_id)),
                ]
            })
            .collect(),
        limits,
    )
}
fn named_rowset(columns: [Column; 2], rows: Vec<(u32, &str)>, limits: Limits) -> Result<Graph> {
    rowset(
        &columns,
        rows.into_iter()
            .map(|(id, name)| vec![Cell::Int(i64::from(id)), Cell::Text(name.to_owned())])
            .collect(),
        limits,
    )
}

impl ServiceHandler for LookupService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("lookups require the reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        _: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(self.serve(request))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_term_matches_from_its_start_unless_it_is_exact() {
        let open = pattern("  jita ", false).expect("pattern");
        assert!(open.matches_folded("jita iv - moon 4"));
        assert!(!open.matches_folded("new jita"));
        let exact = pattern("jita", true).expect("pattern");
        assert!(exact.matches_folded("jita"));
        assert!(!exact.matches_folded("jita iv"));
        assert!(pattern("   ", false).is_none());
        assert!(pattern("*", true).is_none());
    }
}

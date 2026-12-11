//! Immutable faction information reconstructed from the verified target caches.
use crate::{
    bulk_service::BulkBaseline,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy, exceptions::PublicError, resolve_bytes,
    rpc::ServiceRequest,
};
use crucysian_storage::Storage;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub const FACTION_METHODS: &[&str] = &["GetFactionInfo"];
const MAX_ROWS: usize = 100_000;

/// Pins the verified publication generation for every prepared response.
pub struct FactionService {
    storage: Storage,
    strings: Arc<[Vec<u8>]>,
    _baseline: Arc<BulkBaseline>,
    reply: Arc<Graph>,
    war_factions: Box<[(u32, u32)]>,
}

fn load(baseline: &BulkBaseline, source: u64, names: &[&str]) -> Result<Vec<Vec<Value>>> {
    let proof = baseline.proof()?;
    let rows = proof.load_verified_source(source, 64 * 1024 * 1024)?;
    ensure!(
        rows.source().rows > 0 && rows.source().rows <= MAX_ROWS,
        "faction source row bounds"
    );
    let mut indices = Vec::with_capacity(names.len());
    for name in names {
        let matches = rows
            .columns()
            .iter()
            .enumerate()
            .filter(|(_, c)| c.name.eq_ignore_ascii_case(name))
            .collect::<Vec<_>>();
        ensure!(
            matches.len() == 1,
            "missing or ambiguous faction source column {name}"
        );
        indices.push(matches[0].0);
    }
    let mut result = Vec::with_capacity(rows.source().rows);
    for row in rows.normalized_rows()? {
        let row = row?;
        let mut out = Vec::with_capacity(names.len());
        for &i in &indices {
            out.push(match row.cells[i] {
                NormalizedCell::Null => Value::None,
                NormalizedCell::Integer(n) => Value::Int(n),
                NormalizedCell::Text(s) => Value::Unicode(std::str::from_utf8(s)?.to_owned()),
                _ => bail!("unsupported faction source field"),
            });
        }
        result.push(out);
    }
    Ok(result)
}
fn positive(v: &Value) -> Result<i64> {
    let n = &match v {
        Value::Int(_) | Value::Long(_) => crate::bulk_service::integer(v)?,
        _ => bail!("missing faction source identity"),
    };
    ensure!(
        *n > 0 && *n <= i64::from(i32::MAX),
        "invalid faction source identity"
    );
    Ok(*n)
}
fn nullable_id(v: &Value) -> Result<Option<i64>> {
    if matches!(v, Value::None) {
        Ok(None)
    } else {
        Ok(Some(positive(v)?))
    }
}
fn nonnegative(v: &Value) -> Result<Option<i64>> {
    match v {
        Value::None => Ok(None),
        Value::Int(n) if *n >= 0 => Ok(Some(*n)),
        _ => bail!("invalid faction count or race mask"),
    }
}
fn code(v: &Value) -> Result<Value> {
    match v {
        Value::None => Ok(Value::None),
        Value::Unicode(s) if s.len() == 1 && s.is_ascii() => {
            Ok(Value::Bytes(s.as_bytes().to_vec()))
        }
        _ => bail!("invalid corporation size or extent"),
    }
}
type FactionFacts = BTreeMap<i64, (Option<i64>, Option<i64>, Option<i64>)>;

#[derive(Default)]
struct Facts {
    corps: BTreeMap<i64, (Option<i64>, Value, Value)>,
    factions: FactionFacts,
    militias: BTreeMap<i64, i64>,
    races: BTreeSet<i64>,
    regions: BTreeMap<i64, Vec<i64>>,
    constellations: BTreeMap<i64, Vec<i64>>,
    systems: BTreeMap<i64, Vec<i64>>,
}
fn locations(rows: Vec<Vec<Value>>, factions: &FactionFacts) -> Result<BTreeMap<i64, Vec<i64>>> {
    let mut seen = BTreeSet::new();
    let mut result = BTreeMap::<i64, Vec<i64>>::new();
    for row in rows {
        let id = positive(&row[0])?;
        ensure!(seen.insert(id), "duplicate faction location");
        if let Some(faction) = nullable_id(&row[1])? {
            ensure!(
                factions.contains_key(&faction),
                "unknown faction location affiliation"
            );
            result.entry(faction).or_default().push(id);
        }
    }
    for ids in result.values_mut() {
        ids.sort_unstable();
    }
    Ok(result)
}
impl Facts {
    fn prepare(baseline: &BulkBaseline) -> Result<Self> {
        let mut facts = Self::default();
        for row in load(baseline, 3_200_001, &["raceID"])? {
            let race = positive(&row[0])?;
            ensure!(
                race & (race - 1) == 0 && facts.races.insert(race),
                "invalid or duplicate race mask identity"
            );
        }
        for row in load(
            baseline,
            3_200_015,
            &[
                "factionID",
                "raceIDs",
                "stationCount",
                "stationSystemCount",
                "militiaCorporationID",
            ],
        )? {
            let id = positive(&row[0])?;
            if let Some(corporation) = nullable_id(&row[4])? {
                ensure!(
                    facts.militias.insert(id, corporation).is_none(),
                    "duplicate faction militia"
                );
            }
            let value = (
                nonnegative(&row[1])?,
                nonnegative(&row[2])?,
                nonnegative(&row[3])?,
            );
            if let Some(mask) = value.0 {
                let known = facts.races.iter().fold(0, |acc, race| acc | race);
                ensure!(
                    mask & !known == 0,
                    "faction race mask contains unknown race"
                );
            }
            ensure!(
                facts.factions.insert(id, value).is_none(),
                "duplicate faction identity"
            );
        }
        for row in load(
            baseline,
            2_800_006,
            &["corporationID", "factionID", "size", "extent"],
        )? {
            let id = positive(&row[0])?;
            let affiliation = nullable_id(&row[1])?;
            ensure!(
                affiliation.is_none_or(|f| facts.factions.contains_key(&f)),
                "unknown corporation faction"
            );
            ensure!(
                facts
                    .corps
                    .insert(id, (affiliation, code(&row[2])?, code(&row[3])?))
                    .is_none(),
                "duplicate corporation identity"
            );
        }
        ensure!(
            facts
                .militias
                .keys()
                .copied()
                .eq([500_001, 500_002, 500_003, 500_004])
                && facts
                    .militias
                    .values()
                    .copied()
                    .collect::<BTreeSet<_>>()
                    .len()
                    == 4,
            "target war-faction catalog mismatch"
        );
        for (&faction, &corporation) in &facts.militias {
            ensure!(
                facts
                    .corps
                    .get(&corporation)
                    .is_some_and(|(owner, _, _)| *owner == Some(faction)),
                "militia corporation faction mismatch"
            );
        }
        facts.regions = locations(
            load(baseline, 1_400_009, &["regionID", "factionID"])?,
            &facts.factions,
        )?;
        facts.constellations = locations(
            load(baseline, 1_400_010, &["constellationID", "factionID"])?,
            &facts.factions,
        )?;
        facts.systems = locations(
            load(baseline, 1_400_011, &["solarSystemID", "factionID"])?,
            &facts.factions,
        )?;
        Ok(facts)
    }
}
use crucysian_protocol::push;
fn number(g: &mut Graph, n: Option<i64>) -> NodeId {
    push(g, n.map_or(Value::None, Value::Int))
}
fn grouped(g: &mut Graph, values: &BTreeMap<i64, Vec<i64>>) -> NodeId {
    let mut entries = Vec::with_capacity(values.len());
    for (id, list) in values {
        let key = number(g, Some(*id));
        let list = list.iter().map(|x| number(g, Some(*x))).collect();
        let value = push(g, Value::List(list));
        entries.push((key, value));
    }
    push(g, Value::Dict(entries))
}
fn project(f: &Facts, limits: Limits) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut corps = Vec::new();
    for (&id, (faction, _, _)) in &f.corps {
        // GetData primes both sides as owner IDs. A missing affiliation is
        // represented by absence; GetFaction's .get still returns None.
        let Some(faction) = faction else { continue };
        let key = number(&mut g, Some(id));
        let value = number(&mut g, Some(*faction));
        corps.push((key, value));
    }
    let corps = push(&mut g, Value::Dict(corps));
    let regions = grouped(&mut g, &f.regions);
    let constellations = grouped(&mut g, &f.constellations);
    let systems = grouped(&mut g, &f.systems);
    let mut race_map = BTreeMap::new();
    for (&id, (mask, _, _)) in &f.factions {
        if let Some(mask) = mask {
            race_map.insert(
                id,
                f.races
                    .iter()
                    .copied()
                    .filter(|race| mask & race != 0)
                    .collect(),
            );
        }
    }
    let races = grouped(&mut g, &race_map);
    let mut station_counts = Vec::new();
    let mut system_counts = Vec::new();
    for (&id, (_, stations, systems)) in &f.factions {
        let key = number(&mut g, Some(id));
        let value = number(&mut g, *stations);
        station_counts.push((key, value));
        let key = number(&mut g, Some(id));
        let value = number(&mut g, *systems);
        system_counts.push((key, value));
    }
    let station_counts = push(&mut g, Value::Dict(station_counts));
    let system_counts = push(&mut g, Value::Dict(system_counts));
    let class = push(&mut g, Value::Bytes(b"util.KeyVal".to_vec()));
    let size_key = push(&mut g, Value::Bytes(b"size".to_vec()));
    let extent_key = push(&mut g, Value::Bytes(b"extent".to_vec()));
    let mut info = Vec::new();
    for (&id, (_, size, extent)) in &f.corps {
        let key = number(&mut g, Some(id));
        let size = push(&mut g, size.clone());
        let extent = push(&mut g, extent.clone());
        let state = push(
            &mut g,
            Value::Dict(vec![(size_key, size), (extent_key, extent)]),
        );
        let value = push(&mut g, Value::Instance { class, state });
        info.push((key, value));
    }
    let info = push(&mut g, Value::Dict(info));
    g.root = push(
        &mut g,
        Value::Tuple(vec![
            corps,
            regions,
            constellations,
            systems,
            races,
            station_counts,
            system_counts,
            info,
        ]),
    );
    ensure!(g.nodes.len() <= limits.nodes, "faction graph node budget");
    let _ = encode_legacy(&g, limits).context("faction reply exceeds marshal limits")?;
    Ok(g)
}
impl FactionService {
    /// Blocking verification and graph preparation; request handling performs no SQL or source I/O.
    pub fn new(
        storage: Storage,
        strings: Arc<[Vec<u8>]>,
        baseline: Arc<BulkBaseline>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings) && baseline.proof()?.uses_storage(&storage),
            "faction service authority mismatch"
        );
        let facts = Facts::prepare(&baseline)?;
        let reply = Arc::new(project(&facts, limits)?);
        let war_factions = facts
            .militias
            .iter()
            .map(|(&faction, &corporation)| (faction as u32, corporation as u32))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Ok(Self {
            storage,
            strings,
            _baseline: baseline,
            reply,
            war_factions,
        })
    }
    pub(crate) fn war_factions(&self, storage: &Storage) -> Result<&[(u32, u32)]> {
        ensure!(
            self.storage.same_authority(storage),
            "war-faction authority mismatch"
        );
        Ok(&self.war_factions)
    }
    fn execute(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> std::result::Result<Arc<Graph>, PublicError> {
        if !session.uses_storage(&self.storage) {
            return Err(PublicError::PermissionDenied);
        }
        self.validate_request(request)
            .map_err(|_| PublicError::BadRequest)?;
        Ok(Arc::clone(&self.reply))
    }
    fn validate_request(&self, request: &ServiceRequest) -> Result<()> {
        let graph = request.graph();
        let method = match graph.nodes.get(request.method()) {
            Some(Value::Unicode(s)) => s.as_bytes(),
            _ => resolve_bytes(graph, request.method(), &self.strings)?,
        };
        ensure!(method == b"GetFactionInfo", "unsupported faction method");
        ensure!(
            matches!(graph.nodes.get(request.args()), Some(Value::Tuple(args)) if args.is_empty()),
            "faction method takes no arguments"
        );
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(kwargs), Some(Value::Dict(args)) if args.is_empty()),
                "faction method takes no keywords"
            );
        }
        Ok(())
    }
}
impl ServiceHandler for FactionService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            self.execute(session, request)
                .map_err(|_| anyhow::anyhow!("faction request rejected"))
        })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            Ok(match self.execute(session, request) {
                Ok(g) => ServiceReply::graph(g),
                Err(e) => ServiceReply::public_error(e),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dict(g: &Graph, id: usize) -> &[(usize, usize)] {
        let Value::Dict(entries) = &g.nodes[id] else {
            panic!("expected dict")
        };
        entries
    }
    fn entry(g: &Graph, id: usize, key: i64) -> usize {
        dict(g, id)
            .iter()
            .find_map(|(k, v)| (g.nodes[*k] == Value::Int(key)).then_some(*v))
            .unwrap()
    }
    #[test]
    fn source_projection_preserves_nullable_membership_grouping_masks_and_keyvals() -> Result<()> {
        let mut f = Facts::default();
        f.races.extend([1, 2, 4, 8, 16]);
        f.factions.insert(500, (Some(9), Some(3), Some(4)));
        f.corps.insert(
            100,
            (
                Some(500),
                Value::Bytes(b"M".to_vec()),
                Value::Bytes(b"R".to_vec()),
            ),
        );
        f.corps.insert(
            101,
            (
                None,
                Value::Bytes(b"S".to_vec()),
                Value::Bytes(b"N".to_vec()),
            ),
        );
        f.regions = locations(
            vec![
                vec![Value::Int(1), Value::Int(500)],
                vec![Value::Int(2), Value::None],
            ],
            &f.factions,
        )?;
        f.constellations = locations(vec![vec![Value::Int(3), Value::Int(500)]], &f.factions)?;
        f.systems = locations(vec![vec![Value::Int(4), Value::Int(500)]], &f.factions)?;
        let prepared = project(&f, Limits::default())?;
        let wire = encode_legacy(&prepared, Limits::default())?;
        let g = crucysian_protocol::decode(&wire, Limits::default())?;
        let Value::Tuple(parts) = &g.nodes[g.root] else {
            panic!("expected tuple")
        };
        assert_eq!(parts.len(), 8);
        let affiliations = dict(&g, parts[0]);
        assert!(
            !affiliations
                .iter()
                .any(|(k, _)| g.nodes[*k] == Value::Int(101))
        );
        assert!(affiliations.iter().all(|(k, v)| {
            matches!(g.nodes[*k], Value::Int(id) if id > 0)
                && matches!(g.nodes[*v], Value::Int(id) if id > 0)
        }));
        assert_eq!(g.nodes[entry(&g, parts[0], 100)], Value::Int(500));
        assert!(matches!(
            g.nodes[entry(&g, parts[7], 101)],
            Value::Instance { .. }
        ));
        for (part, expected) in [(1, 1), (2, 3), (3, 4)] {
            let Value::List(ids) = &g.nodes[entry(&g, parts[part], 500)] else {
                panic!("expected list")
            };
            assert_eq!(
                ids.iter().map(|id| &g.nodes[*id]).collect::<Vec<_>>(),
                vec![&Value::Int(expected)]
            );
        }
        let Value::List(races) = &g.nodes[entry(&g, parts[4], 500)] else {
            panic!("expected races")
        };
        assert_eq!(
            races.iter().map(|id| &g.nodes[*id]).collect::<Vec<_>>(),
            vec![&Value::Int(1), &Value::Int(8)]
        );
        assert_eq!(g.nodes[entry(&g, parts[5], 500)], Value::Int(3));
        assert_eq!(g.nodes[entry(&g, parts[6], 500)], Value::Int(4));
        let Value::Instance { class, state } = g.nodes[entry(&g, parts[7], 100)] else {
            panic!("expected KeyVal")
        };
        assert_eq!(g.nodes[class], Value::Bytes(b"util.KeyVal".to_vec()));
        let fields = dict(&g, state);
        assert!(
            fields
                .iter()
                .any(|(k, v)| g.nodes[*k] == Value::Bytes(b"size".to_vec())
                    && g.nodes[*v] == Value::Bytes(b"M".to_vec()))
        );
        assert!(
            fields
                .iter()
                .any(|(k, v)| g.nodes[*k] == Value::Bytes(b"extent".to_vec())
                    && g.nodes[*v] == Value::Bytes(b"R".to_vec()))
        );
        Ok(())
    }
    #[test]
    fn invalid_or_duplicate_location_and_unpublished_faction_are_rejected() {
        let mut factions = BTreeMap::new();
        factions.insert(500, (Some(1), Some(0), Some(0)));
        let duplicate = vec![
            vec![Value::Int(1), Value::Int(500)],
            vec![Value::Int(1), Value::None],
        ];
        assert!(locations(duplicate, &factions).is_err());
        assert!(locations(vec![vec![Value::Int(2), Value::Int(999)]], &factions).is_err());
    }
}

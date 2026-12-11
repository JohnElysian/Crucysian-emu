//! Dynamic map entries from the explicitly initialized universe authority.
use crate::{
    blocking_work::BlockingWork,
    bulk_service::BulkBaseline,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Result, bail, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy, exceptions::PublicError, resolve_bytes,
    rpc::ServiceRequest,
};
use crucysian_storage::{
    Storage,
    universe::{
        DynamicCelestial, DynamicCelestialSnapshot, EMPTY_NEW_UNIVERSE_V1,
        MAX_DYNAMIC_CELESTIALS_PER_SYSTEM,
    },
};
use std::{collections::BTreeSet, sync::Arc};

pub const DYNAMIC_CELESTIAL_METHODS: &[&str] = &["GetDynamicCelestials"];
const MAX_SYSTEMS: usize = 100_000;

pub struct DynamicCelestialService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    _baseline: Arc<BulkBaseline>,
    systems: BTreeSet<u64>,
    limits: Limits,
}
impl DynamicCelestialService {
    /// Blocking source verification before accepting sessions.
    pub fn prepare(
        storage: Storage,
        work: BlockingWork,
        baseline: Arc<BulkBaseline>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        let proof = baseline.proof()?;
        ensure!(
            proof.uses_storage(&storage) && matches_target_marshal_table(&strings),
            "dynamic celestial authority mismatch"
        );
        let source = proof.load_verified_source(1_400_011, 64 * 1024 * 1024)?;
        ensure!(
            source.source().rows > 0 && source.source().rows <= MAX_SYSTEMS,
            "solar system source bounds"
        );
        let cols = source
            .columns()
            .iter()
            .enumerate()
            .filter(|(_, c)| c.name.eq_ignore_ascii_case("solarSystemID"))
            .collect::<Vec<_>>();
        ensure!(
            cols.len() == 1,
            "missing or ambiguous solar system identity"
        );
        let index = cols[0].0;
        let mut systems = BTreeSet::new();
        for row in source.normalized_rows()? {
            let row = row?;
            let NormalizedCell::Integer(value) = row.cells[index] else {
                bail!("invalid solar system identity")
            };
            ensure!(
                value > 0 && value <= i64::from(i32::MAX) && systems.insert(value as u64),
                "invalid or duplicate solar system identity"
            );
        }
        drop(source);
        Ok(Self {
            storage,
            work,
            strings,
            _baseline: baseline,
            systems,
            limits,
        })
    }
    fn request(&self, request: &ServiceRequest) -> Result<u64> {
        let g = request.graph();
        let method = match g.nodes.get(request.method()) {
            Some(Value::Unicode(s)) => s.as_bytes(),
            _ => resolve_bytes(g, request.method(), &self.strings)?,
        };
        ensure!(
            method == b"GetDynamicCelestials",
            "unsupported config method"
        );
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(g.nodes.get(kwargs), Some(Value::Dict(v)) if v.is_empty()),
                "unexpected keyword argument"
            );
        }
        let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
            bail!("invalid config argument tuple")
        };
        ensure!(args.len() == 1, "system ID required");
        let Some(Value::Int(system)) = g.nodes.get(args[0]) else {
            bail!("system ID must be an integer")
        };
        let system = u64::try_from(*system)?;
        ensure!(self.systems.contains(&system), "unknown solar system");
        Ok(system)
    }
}
fn push(g: &mut Graph, value: Value, limits: Limits) -> Result<NodeId> {
    ensure!(g.nodes.len() < limits.nodes, "dynamic celestial node limit");
    let id = g.nodes.len();
    g.nodes.push(value);
    Ok(id)
}
fn row(g: &mut Graph, object: &DynamicCelestial, limits: Limits) -> Result<NodeId> {
    ensure!(
        object.item_id > 0
            && object.item_id <= i32::MAX as u64
            && object.system_id > 0
            && object.system_id <= i32::MAX as u64
            && object.group_id > 0
            && object.group_id <= i32::MAX as u32
            && object.type_id > 0
            && object.type_id <= i32::MAX as u32
            && object
                .orbit_id
                .is_none_or(|id| id > 0 && id <= i32::MAX as u64)
            && !object.item_name.is_empty()
            && object.item_name.len() <= 4096
            && [object.x, object.y, object.z].iter().all(|x| x.is_finite()),
        "invalid dynamic celestial row"
    );
    let fields = [
        Value::Int(i64::from(object.group_id)),
        Value::Int(i64::from(object.type_id)),
        Value::Int(i64::try_from(object.item_id)?),
        Value::Unicode(object.item_name.clone()),
        Value::Int(i64::try_from(object.system_id)?),
        object
            .orbit_id
            .map_or(Value::None, |id| Value::Int(id as i64)),
        Value::Bool(object.connector),
        Value::Float(f64::from(object.x)),
        Value::Float(f64::from(object.y)),
        Value::Float(f64::from(object.z)),
    ];
    let fields = fields
        .into_iter()
        .map(|v| push(g, v, limits))
        .collect::<Result<Vec<_>>>()?;
    push(g, Value::Tuple(fields), limits)
}
fn project(snapshot: &DynamicCelestialSnapshot, limits: Limits) -> Result<Graph> {
    ensure!(
        snapshot.policy_version == EMPTY_NEW_UNIVERSE_V1
            && snapshot.objects.is_empty()
            && snapshot.objects.len() <= MAX_DYNAMIC_CELESTIALS_PER_SYSTEM
            && snapshot.objects.len() <= limits.container_items
            && limits.container_items >= 10,
        "unsupported dynamic universe state"
    );
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let mut rows = Vec::new();
    for object in &snapshot.objects {
        ensure!(
            object.system_id == snapshot.system_id,
            "dynamic celestial system mismatch"
        );
        rows.push(row(&mut g, object, limits)?);
    }
    g.root = push(&mut g, Value::List(rows), limits)?;
    encode_legacy(&g, limits)?;
    Ok(g)
}
impl ServiceHandler for DynamicCelestialService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("dynamic celestial request requires reply lifecycle") })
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
            let system = match self.request(request) {
                Ok(id) => id,
                Err(_) => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
            };
            let storage = self.storage.clone();
            let limits = self.limits;
            let result = self
                .work
                .submit(move || -> Result<_> {
                    let snapshot = storage.dynamic_celestials(system)?;
                    Ok(Arc::new(project(&snapshot, limits)?))
                })?
                .await?;
            match result {
                Ok(graph) => Ok(ServiceReply::graph(graph)),
                Err(error)
                    if matches!(
                        error.downcast_ref::<crucysian_storage::Error>(),
                        Some(crucysian_storage::Error::NotFound)
                    ) =>
                {
                    Ok(ServiceReply::public_error(PublicError::Unavailable))
                }
                Err(error) => Err(error),
            }
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::decode;
    #[test]
    fn verified_empty_universe_yields_iterable_and_positional_rows_match_client_descriptor()
    -> Result<()> {
        let limits = Limits::default();
        let snapshot = DynamicCelestialSnapshot {
            policy_version: EMPTY_NEW_UNIVERSE_V1,
            origin_receipt_sha256: [7; 32],
            initialized_filetime: 123,
            system_id: 30_000_142,
            objects: Vec::new(),
        };
        let g = decode(
            &encode_legacy(&project(&snapshot, limits)?, limits)?,
            limits,
        )?;
        assert!(matches!(&g.nodes[g.root], Value::List(rows) if rows.is_empty()));
        let item = DynamicCelestial {
            group_id: 3,
            type_id: 4,
            item_id: 5,
            item_name: "Example".into(),
            system_id: 30_000_142,
            orbit_id: None,
            connector: false,
            x: 1.25,
            y: -2.5,
            z: 3.0,
        };
        let mut g = Graph {
            root: 0,
            nodes: vec![],
        };
        g.root = row(&mut g, &item, limits)?;
        let g = decode(&encode_legacy(&g, limits)?, limits)?;
        let Value::Tuple(fields) = &g.nodes[g.root] else {
            bail!("row tuple")
        };
        assert_eq!(fields.len(), 10);
        assert_eq!(g.nodes[fields[0]], Value::Int(3));
        assert_eq!(g.nodes[fields[1]], Value::Int(4));
        assert_eq!(g.nodes[fields[2]], Value::Int(5));
        assert_eq!(g.nodes[fields[3]], Value::Unicode("Example".into()));
        assert_eq!(g.nodes[fields[4]], Value::Int(30_000_142));
        assert_eq!(g.nodes[fields[5]], Value::None);
        assert_eq!(g.nodes[fields[6]], Value::Bool(false));
        assert_eq!(g.nodes[fields[7]], Value::Float(1.25));
        assert_eq!(g.nodes[fields[8]], Value::Float(-2.5));
        assert_eq!(g.nodes[fields[9]], Value::Float(3.0));
        Ok(())
    }
}

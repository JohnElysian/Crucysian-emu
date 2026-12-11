//! Territorial claims. Sovereignty gameplay comes at the end of the programme, and
//! until then nothing can create a claim, so no system in this universe has one.
//! Faction-war occupation is a separate domain, read from the system's factionID.
use crate::{
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    station_map_service::StationMapService,
};
use anyhow::{Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, exceptions::PublicError, rpc::ServiceRequest,
};
use crucysian_storage::Storage;
use std::sync::Arc;

pub const SOVEREIGNTY_METHODS: &[&str] = &["GetSystemSovereigntyInfo"];

pub struct SovereigntyService {
    storage: Storage,
    map: Arc<StationMapService>,
    strings: Arc<[Vec<u8>]>,
    no_alliance_claim: Arc<Graph>,
}
impl SovereigntyService {
    /// Reuse the existing verified map publication; no second catalog or SQL
    /// authority is prepared. Request handling reads only immutable facts.
    pub fn new(
        storage: Storage,
        map: Arc<StationMapService>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            map.uses_storage(&storage) && matches_target_marshal_table(&strings),
            "sovereignty source authority mismatch"
        );
        let no_alliance_claim = Arc::new(Graph {
            root: 0,
            nodes: vec![Value::None],
        });
        encode_legacy(&no_alliance_claim, limits)?;
        Ok(Self {
            storage,
            map,
            strings,
            no_alliance_claim,
        })
    }

    fn requested_system(&self, request: &ServiceRequest) -> Result<u32> {
        let graph = request.graph();
        ensure!(
            crate::bulk_service::ascii(graph, request.method(), &self.strings)?
                == b"GetSystemSovereigntyInfo",
            "unsupported sovereignty method"
        );
        let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
            anyhow::bail!("sovereignty arguments must be a tuple")
        };
        ensure!(args.len() == 1, "sovereignty lookup takes one system ID");
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(kwargs), Some(Value::Dict(values)) if values.is_empty()),
                "sovereignty lookup takes no keyword arguments"
            );
        }
        let system = crate::bulk_service::integer(
            graph
                .nodes
                .get(args[0])
                .ok_or_else(|| anyhow::anyhow!("missing sovereignty system ID"))?,
        )?;
        ensure!(
            (1..=i64::from(i32::MAX)).contains(&system),
            "invalid sovereignty system ID"
        );
        Ok(system as u32)
    }

    fn execute(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> std::result::Result<Arc<Graph>, PublicError> {
        if !session.uses_storage(&self.storage) || session.account().id == 0 {
            return Err(PublicError::PermissionDenied);
        }
        let system = self
            .requested_system(request)
            .map_err(|_| PublicError::BadRequest)?;
        self.map
            .require_solar_system(system)
            .map_err(|_| PublicError::Unavailable)?;
        // The client asks on arrival in any system with no faction owner
        // (00060:369), and every caller handles None (00097:121-123).
        Ok(Arc::clone(&self.no_alliance_claim))
    }
}
impl ServiceHandler for SovereigntyService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            self.execute(session, request)
                .map_err(|_| anyhow::anyhow!("sovereignty request rejected"))
        })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            Ok(match self.execute(session, request) {
                Ok(graph) => ServiceReply::graph(graph),
                Err(error) => ServiceReply::public_error(error),
            })
        })
    }
}

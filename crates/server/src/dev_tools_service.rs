//! User-approved developer tools through build 360229's native loader RPC.
//! The owned Python source is compiled at build time; the server does not run
//! Python, import client code, patch client files or grant gameplay authority.
use crate::{

    blocking_work::BlockingWork,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Result, ensure};
use crucysian_domain::{
    compatibility::{matches_target_marshal_table, sha256_matches_hex},
    roles::ROLE_ADMIN,
};
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::Storage;
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, sync::Arc};

pub const DEV_TOOLS_METHODS: &[&str] = &["GetLoader", "GetShipManifest"];
const MAX_LOADER_BYTES: usize = 64 * 1024;
const LOADER: &[u8] = include_bytes!("../dev_tools/loader.marshal");
const LOADER_SHA256: &str = "7f0dd5b5e8cdb9ce7883344aeb5e2d4fa45a3de4fa3fc18f610eb25ade8b8a4c";
const BOOTSTRAP_SOURCE: &[u8] = include_bytes!("../dev_tools/bootstrap.py");
const BOOTSTRAP_SHA256: &str = "7c2c6ae868f10f7e18fc4f25f0fbcc898a15ffae78aa8b7c5209d228eb16d1ff";
const INSIDER_SOURCE: &[u8] = include_bytes!("../dev_tools/insider.py");
const INSIDER_SHA256: &str = "647f08ec70c42f846fb748dcd67e63573e3bf2beca1b5e260e0e3c60602b6937";

pub struct DevToolsService {
    storage: Storage,
    strings: Arc<[Vec<u8>]>,
    reply: Arc<Graph>,
    work: BlockingWork,
    types: Arc<InventoryTypeCatalog>,
}
impl DevToolsService {
    /// This source-supplying service is never eligible for an exposed listener.
    /// Registration also requires administrator roles.
    pub fn new(
        storage: Storage,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        listen: SocketAddr,
        work: BlockingWork,
        types: Arc<InventoryTypeCatalog>,
    ) -> Result<Self> {
        ensure!(
            listen.ip().is_loopback(),
            "native developer loader requires a loopback listener"
        );
        ensure!(
            matches_target_marshal_table(&strings),
            "developer loader marshal table mismatch"
        );
        ensure!(
            types.matches_storage(&storage)?,
            "developer ship catalog authority mismatch"
        );
        ensure!(
            !LOADER.is_empty() && LOADER.len() <= MAX_LOADER_BYTES,
            "developer loader payload bounds"
        );
        for (bytes, hash) in [
            (LOADER, LOADER_SHA256),
            (BOOTSTRAP_SOURCE, BOOTSTRAP_SHA256),
            (INSIDER_SOURCE, INSIDER_SHA256),
        ] {
            ensure!(
                sha256_matches_hex(&Sha256::digest(bytes).into(), hash),
                "developer loader/source build identity mismatch; regenerate and review payload"
            );
        }
        let reply = Arc::new(Graph {
            root: 0,
            nodes: vec![Value::Bytes(LOADER.to_vec())],
        });
        encode_legacy(&reply, limits)?;
        Ok(Self {
            storage,
            strings,
            reply,
            work,
            types,
        })
    }
}
impl ServiceHandler for DevToolsService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            // The target bootstraps on the account role notification, before
            // selection. Requiring a selected character here would deadlock it.
            ensure!(
                session.uses_storage(&self.storage)
                    && session.account().id > 0
                    && session.peer().ip().is_loopback()
                    && session.roles().contains_all(ROLE_ADMIN),
                "developer loader requires an authorized local administrator"
            );
            let graph = request.graph();
            let method = match graph.nodes.get(request.method()) {
                Some(Value::Unicode(text)) => text.as_bytes(),
                _ => resolve_bytes(graph, request.method(), &self.strings)?,
            };
            let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
                anyhow::bail!("invalid developer arguments")
            };
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs),Some(Value::Dict(args)) if args.is_empty()),
                    "developer loader takes no keywords"
                );
            }
            if method == b"GetLoader" {
                ensure!(args.is_empty(), "developer loader takes no arguments");
                return Ok(Arc::clone(&self.reply));
            }
            ensure!(
                method == b"GetShipManifest" && args.len() == 2,
                "unsupported developer call"
            );
            let selected = session
                .selected_character()?
                .ok_or_else(|| anyhow::anyhow!("select a character first"))?;
            let number = |id| {
                crate::bulk_service::integer(
                    graph
                        .nodes
                        .get(id)
                        .ok_or_else(|| anyhow::anyhow!("missing developer argument"))?,
                )
            };
            let ship = u64::try_from(number(args[0])?)?;
            ensure!(
                number(args[1])? == i64::try_from(selected.character_id)?,
                "developer manifest owner differs"
            );
            let (storage, types) = (self.storage.clone(), Arc::clone(&self.types));
            let account = session.account().id;
            let result=self.work.submit(move || -> Result<String> {
                let manifest=storage.developer_ship_manifest(account,selected.character_id,selected.context_revision,ship)?;
                ensure!(types.classify(manifest.ship.item.type_id)?.category_id == 6, "manifest item is not a ship");
                let contents=manifest.contents.iter().map(|item|serde_json::json!({"itemID":item.item.id,"typeID":item.item.type_id,"quantity":item.item.quantity,"flagID":item.flag_id,"singleton":item.encoded_singleton})).collect::<Vec<_>>();
                Ok(serde_json::to_string_pretty(&serde_json::json!({"shipID":manifest.ship.item.id,"typeID":manifest.ship.item.type_id,"ownerID":manifest.ship.item.owner_id,"stationID":manifest.profile.station_id,"contents":contents}))?)
            })?.await??;
            Ok(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::Unicode(result)],
            }))
        })
    }
}

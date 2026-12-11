//! One narrowly scoped client-reported setting, supplied by signed target code.
use crate::{
    blocking_work::BlockingWork,
    crypto::NetworkIdentity,
    gps::marshal_unique_bytes,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::{Storage, settings_statistics::SettingsStatistic};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub const SETTINGS_STATISTICS_METHODS: &[&str] = &["GetSettingsInfo", "LogSettings"];
const SETTINGS_CODE: &[u8] = include_bytes!("../settings_info/settings_info.marshal");
const SETTINGS_CODE_SHA256: &str =
    "465091f32d1b96e99f9dcca84d6ba0355d788a2977ab18c2ee87c81d7e177091";
pub struct SettingsStatisticsService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    signed: Arc<Graph>,
}
impl SettingsStatisticsService {
    /// Sign the reviewed, digest-pinned target-compiled SettingsInfo code once.
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        identity: &NetworkIdentity,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            crucysian_domain::compatibility::matches_target_marshal_table(&strings),
            "settings statistics marshal table mismatch"
        );
        ensure!(
            !SETTINGS_CODE.is_empty() && SETTINGS_CODE.len() <= 4096,
            "settings statistics code size"
        );
        let digest: [u8; 32] = Sha256::digest(SETTINGS_CODE).into();
        ensure!(
            crucysian_domain::compatibility::sha256_matches_hex(&digest, SETTINGS_CODE_SHA256),
            "settings statistics code digest mismatch"
        );
        let packed = marshal_unique_bytes(SETTINGS_CODE, &strings)?;
        let signature = identity.sign_marshaled(&packed)?;
        let signed = Graph {
            root: 2,
            nodes: vec![
                Value::Bytes(packed),
                Value::Bytes(signature),
                Value::Tuple(vec![0, 1]),
            ],
        };
        encode_legacy(&signed, limits)?;
        Ok(Self {
            storage,
            work,
            strings,
            signed: Arc::new(signed),
        })
    }
}
impl ServiceHandler for SettingsStatisticsService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "settings statistics authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("settings statistics require selected character")?;
            let g = request.graph();
            let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(g.nodes.get(kwargs),Some(Value::Dict(v)) if v.is_empty()),
                    "settings statistics take no keyword arguments"
                );
            }
            let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
                bail!("invalid settings statistics arguments")
            };
            match method {
                b"GetSettingsInfo" => {
                    ensure!(args.is_empty(), "GetSettingsInfo takes no arguments");
                    Ok(Arc::clone(&self.signed))
                }
                b"LogSettings" => {
                    ensure!(
                        args.len() == 1,
                        "LogSettings requires one statistics dictionary"
                    );
                    let Some(Value::Dict(items)) = g.nodes.get(args[0]) else {
                        bail!("settings statistics must be a dictionary")
                    };
                    ensure!(
                        items.len() == 1
                            && resolve_bytes(g, items[0].0, &self.strings)? == b"dockshipsanditems",
                        "unexpected settings statistic"
                    );
                    let Some(Value::Bool(dock)) = g.nodes.get(items[0].1) else {
                        bail!("settings statistic must be boolean")
                    };
                    let dock = *dock;
                    let db = self.storage.clone();
                    let account = selected.account_id;
                    let character = selected.character_id;
                    let context = selected.context_revision;
                    self.work
                        .submit(move || -> Result<()> {
                            let now = crucysian_domain::clock::filetime_now()?;
                            db.record_settings_statistic(SettingsStatistic {
                                account_id: account,
                                character_id: character,
                                expected_context_revision: context,
                                dock_ships_and_items: dock,
                                observed_filetime: now,
                            })?;
                            Ok(())
                        })?
                        .await??;
                    ensure!(
                        session
                            .selected_character()?
                            .is_some_and(|s| Arc::ptr_eq(&s, &selected)),
                        "settings statistics selection revoked"
                    );
                    Ok(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::None],
                    }))
                }
                _ => bail!("unsupported settings statistics method"),
            }
        })
    }
}

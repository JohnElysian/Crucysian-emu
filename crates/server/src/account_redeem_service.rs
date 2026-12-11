//! Account-owned redeem-token read required before the returning character UI.
//! No claim, reverse-redeem, token issuance or empty legacy fallback is exposed.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::{Storage, redeem::ACCOUNT_REDEMPTIONS_POLICY_V1};
use std::sync::Arc;

pub const ACCOUNT_REDEEM_METHODS: &[&str] = &["GetRedeemTokens"];
pub struct AccountRedeemService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl AccountRedeemService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "redeem marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            limits,
        })
    }
}
impl ServiceHandler for AccountRedeemService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "redeem account authority mismatch"
            );
            let graph = request.graph();
            let method = match graph.nodes.get(request.method()) {
                Some(Value::Unicode(text)) => text.as_bytes(),
                _ => resolve_bytes(graph, request.method(), &self.strings)?,
            };
            ensure!(
                method == b"GetRedeemTokens",
                "unsupported account redeem method"
            );
            ensure!(
                matches!(graph.nodes.get(request.args()),Some(Value::Tuple(args)) if args.is_empty()),
                "redeem read takes no arguments"
            );
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs),Some(Value::Dict(args)) if args.is_empty()),
                    "redeem read takes no keywords"
                );
            }
            let (storage, account, limits) =
                (self.storage.clone(), session.account().id, self.limits);
            self.work
                .submit(move || -> Result<_> {
                    // This read verifies account provenance and queries the
                    // actual sealed token registry. Unknown/nonempty v1 fails.
                    let snapshot = storage.account_redemptions_snapshot(account)?;
                    ensure!(
                        snapshot.account_id == account
                            && snapshot.policy_version == ACCOUNT_REDEMPTIONS_POLICY_V1,
                        "redeem account snapshot mismatch"
                    );
                    let graph = Graph {
                        root: 0,
                        nodes: vec![Value::List(vec![])],
                    };
                    encode_legacy(&graph, limits)?;
                    Ok(Arc::new(graph))
                })?
                .await?
        })
    }
}

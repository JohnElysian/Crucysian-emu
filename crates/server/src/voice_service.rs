//! Truthful local voice-service availability. Text chat remains independent of
//! an unimplemented external Vivox provider or paid subscription entitlement.
use crate::{
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::Storage;
use std::sync::Arc;

pub const VOICE_METHODS: &[&str] = &["VoiceEnabled"];
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoicePolicy {
    /// This server has no voice provider, credentials or subscription service.
    Unavailable,
}
pub struct VoiceService {
    storage: Storage,
    strings: Arc<[Vec<u8>]>,
    reply: Arc<Graph>,
}
impl VoiceService {
    pub fn new(
        storage: Storage,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        policy: VoicePolicy,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "voice marshal table mismatch"
        );
        let enabled = match policy {
            VoicePolicy::Unavailable => false,
        };
        let reply = Arc::new(Graph {
            root: 0,
            nodes: vec![Value::Bool(enabled)],
        });
        encode_legacy(&reply, limits)?;
        Ok(Self {
            storage,
            strings,
            reply,
        })
    }
}
impl ServiceHandler for VoiceService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage) && session.account().id > 0,
                "voice account authority mismatch"
            );
            let selected = session
                .selected_character()?
                .ok_or_else(|| anyhow::anyhow!("voice availability requires selected character"))?;
            ensure!(
                selected.account_id == session.account().id
                    && selected.character_id > 0
                    && selected.context_revision > 0,
                "voice selected authority mismatch"
            );
            let graph = request.graph();
            let method = match graph.nodes.get(request.method()) {
                Some(Value::Unicode(text)) => text.as_bytes(),
                _ => resolve_bytes(graph, request.method(), &self.strings)?,
            };
            ensure!(
                method == b"VoiceEnabled",
                "unsupported voice availability method"
            );
            ensure!(
                matches!(graph.nodes.get(request.args()),Some(Value::Tuple(args)) if args.is_empty()),
                "voice availability takes no arguments"
            );
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs),Some(Value::Dict(args)) if args.is_empty()),
                    "voice availability takes no keywords"
                );
            }
            // Availability is an immutable service capability, not a mutable
            // character fact. It needs neither SQL nor a publication fence.
            Ok(Arc::clone(&self.reply))
        })
    }
}

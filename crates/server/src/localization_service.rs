//! Per-login localization QA configuration reported by build 360229.
use crate::{
    login::{LocalizationQaSettings, LoginSession},
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{compatibility::matches_target_marshal_table, roles::ROLE_QA};
use crucysian_protocol::{Graph, Value, rpc::ServiceRequest};
use crucysian_storage::Storage;
use std::sync::Arc;

pub const LOCALIZATION_METHODS: &[&str] = &["UpdateLocalizationQASettings"];

pub struct LocalizationService {
    storage: Storage,
    strings: Arc<[Vec<u8>]>,
    reply: Arc<Graph>,
}
impl LocalizationService {
    pub fn new(storage: Storage, strings: Arc<[Vec<u8>]>) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "localization marshal table mismatch"
        );
        Ok(Self {
            storage,
            strings,
            reply: Arc::new(Graph {
                root: 0,
                nodes: vec![Value::None],
            }),
        })
    }
}
impl ServiceHandler for LocalizationService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "localization session authority mismatch"
            );
            ensure!(
                session.roles().contains_all(ROLE_QA),
                "localization QA role required"
            );
            session
                .selected_character()?
                .context("localization QA requires selected character")?;
            let graph = request.graph();
            ensure!(
                crate::bulk_service::ascii(graph, request.method(), &self.strings)?
                    == b"UpdateLocalizationQASettings",
                "unsupported localization method"
            );
            ensure!(
                matches!(graph.nodes.get(request.args()),Some(Value::Tuple(v)) if v.is_empty()),
                "localization QA takes keyword arguments only"
            );
            let Some(Value::Dict(pairs)) = request.kwargs().and_then(|id| graph.nodes.get(id))
            else {
                bail!("localization QA keywords required")
            };
            ensure!(
                !pairs.is_empty() && pairs.len() <= 5,
                "invalid localization QA keyword count"
            );
            let mut update = LocalizationQaSettings::default();
            let mut seen = 0u8;
            for &(key, value) in pairs {
                let name = crate::bulk_service::ascii(graph, key, &self.strings)?;
                let value = graph
                    .nodes
                    .get(value)
                    .context("missing localization QA value")?;
                let bit = match name {
                    b"showHardcodedStrings" => {
                        update.show_hardcoded_strings = Some(flag(value)?);
                        1
                    }
                    b"showMessageID" => {
                        update.show_message_id = Some(flag(value)?);
                        2
                    }
                    b"enableBoundaryMarkers" => {
                        update.enable_boundary_markers = Some(flag(value)?);
                        4
                    }
                    b"characterReplacementMethod" => {
                        let Value::Int(method) = value else {
                            bail!("invalid localization replacement method")
                        };
                        ensure!(
                            (0..=3).contains(method),
                            "invalid localization replacement method"
                        );
                        update.character_replacement_method = Some(*method as u8);
                        8
                    }
                    b"enableTextExpansion" => {
                        update.enable_text_expansion = Some(flag(value)?);
                        16
                    }
                    _ => bail!("unknown localization QA setting"),
                };
                ensure!(seen & bit == 0, "duplicate localization QA setting");
                seen |= bit;
            }
            session.update_localization_qa_settings(update)?;
            Ok(Arc::clone(&self.reply))
        })
    }
}
fn flag(value: &Value) -> Result<bool> {
    match value {
        Value::Bool(v) => Ok(*v),
        Value::Int(0) => Ok(false),
        Value::Int(1) => Ok(true),
        _ => bail!("localization QA flag must be boolean or 0/1"),
    }
}

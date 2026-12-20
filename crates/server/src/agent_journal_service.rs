//! Selected-character mission/research journal projection for agentMgr.
//!
//! Active assignments share the journal origin and revision guard. Research
//! retains its initial empty domain.
use crate::{
    blocking_work::BlockingWork,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, rpc::ServiceRequest};
use crucysian_storage::{
    Storage,
    agent_journal::{AgentJournalContents, AgentJournalRequest},
};
use std::sync::Arc;

pub const AGENT_JOURNAL_METHODS: &[&str] = &["GetMyJournalDetails"];
pub struct AgentJournalService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    empty: Arc<Graph>,
    limits: Limits,
    catalog: Option<Arc<crate::missions::catalog::Catalog>>,
}
impl AgentJournalService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "agent journal marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            limits,
            catalog:None,
            empty: Arc::new(project_empty(
                AgentJournalContents::InitializedEmpty,
                limits,
            )?),
        })
    }
    pub(crate) fn with_catalog(mut self,catalog:Option<Arc<crate::missions::catalog::Catalog>>)->Self{
        self.catalog=catalog;
        self
    }
}
impl ServiceHandler for AgentJournalService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("agent journal requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "agent journal session authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("agent journal requires selected character")?;
            let g = request.graph();
            ensure!(
                crate::bulk_service::ascii(g, request.method(), &self.strings)?
                    == b"GetMyJournalDetails",
                "unsupported agent journal method"
            );
            ensure!(
                matches!(g.nodes.get(request.args()),Some(Value::Tuple(a)) if a.is_empty()),
                "agent journal takes no arguments"
            );
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(g.nodes.get(kwargs),Some(Value::Dict(a)) if a.is_empty()),
                    "agent journal takes no keyword arguments"
                );
            }
            let db = self.storage.clone();
            let expected = Arc::clone(&selected);
            let graph = Arc::clone(&self.empty);
            let catalog=self.catalog.clone();
            let limits=self.limits;
            let (graph, guard) = self
                .work
                .submit(move || -> Result<_> {
                    let snapshot = db.agent_journal_snapshot(AgentJournalRequest {
                        account_id: expected.account_id,
                        character_id: expected.character_id,
                        expected_context_revision: expected.context_revision,
                    })?;
                    ensure!(
                        same_inventory_context(&expected, &snapshot.profile),
                        "agent journal selected context changed"
                    );
                    let graph=match &snapshot.contents{
                        AgentJournalContents::InitializedEmpty=>graph,
                        AgentJournalContents::Missions(missions)=>Arc::new(crate::missions::journal(
                            catalog.as_deref().context("missing installed mission data")?,missions,limits)?),
                    };
                    let (current, guard) = db.reserve_character_publication(
                        expected.account_id,
                        expected.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &current)
                            && current.data_revision == snapshot.profile.data_revision,
                        "agent journal changed before publication"
                    );
                    Ok((graph, guard))
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|s| Arc::ptr_eq(&s, &selected)),
                "agent journal selection revoked during preparation"
            );
            Ok(ServiceReply::guarded_graph(graph, guard))
        })
    }
}
/// Source consumer requires two mutable lists; the outer tuple is explicit
/// project wire policy rather than a recovered historical return-class capture.
fn project_empty(contents: AgentJournalContents, limits: Limits) -> Result<Graph> {
    ensure!(
        contents == AgentJournalContents::InitializedEmpty,
        "unsupported journal content"
    );
    let graph = Graph {
        root: 2,
        nodes: vec![
            Value::List(vec![]),
            Value::List(vec![]),
            Value::Tuple(vec![0, 1]),
        ],
    };
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::decode;
    #[test]
    fn initialized_empty_wire_is_two_distinct_mutable_lists() -> Result<()> {
        let limits = Limits::default();
        let graph = project_empty(AgentJournalContents::InitializedEmpty, limits)?;
        let decoded = decode(&encode_legacy(&graph, limits)?, limits)?;
        let Value::Tuple(parts) = &decoded.nodes[decoded.root] else {
            bail!("journal is not a tuple")
        };
        ensure!(
            parts.len() == 2
                && parts[0] != parts[1]
                && matches!(&decoded.nodes[parts[0]],Value::List(v) if v.is_empty())
                && matches!(&decoded.nodes[parts[1]],Value::List(v) if v.is_empty()),
            "journal list shape changed"
        );
        let mut bounded = limits;
        bounded.nodes = 2;
        assert!(project_empty(AgentJournalContents::InitializedEmpty, bounded).is_err());
        Ok(())
    }
}

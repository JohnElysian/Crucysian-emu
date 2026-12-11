//! Real career directory RPCs. Tutorial opt-out does not erase career agents.
use crate::{
    blocking_work::BlockingWork,
    career_agent_catalog::CareerAgentCatalog,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Result, bail, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, exceptions::PublicError, resolve_bytes,
    rpc::ServiceRequest,
};
use crucysian_storage::Storage;
use std::{collections::BTreeSet, sync::Arc};

pub const CAREER_AGENT_METHODS: &[&str] = &["GetCareerAgents", "GetTutorialAgents"];
pub struct CareerAgentService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    catalog: Arc<CareerAgentCatalog>,
    directory: Arc<Graph>,
    limits: Limits,
}
impl CareerAgentService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        catalog: Arc<CareerAgentCatalog>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings) && catalog.matches_storage(&storage)?,
            "career service authority mismatch"
        );
        let directory = catalog.directory_graph();
        encode_legacy(&directory, limits)?;
        Ok(Self {
            storage,
            work,
            strings,
            catalog,
            directory,
            limits,
        })
    }
    async fn execute(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> std::result::Result<Arc<Graph>, PublicError> {
        if !session.uses_storage(&self.storage) {
            return Err(PublicError::PermissionDenied);
        }
        match parse_request(request, &self.strings).map_err(|_| PublicError::BadRequest)? {
            Request::Directory => Ok(Arc::clone(&self.directory)),
            Request::Agents(ids) => {
                if ids.iter().any(|id| !self.catalog.contains(*id)) {
                    return Err(PublicError::Unavailable);
                }
                let (catalog, limits) = (Arc::clone(&self.catalog), self.limits);
                let graph = self
                    .work
                    .submit(move || catalog.tutorial_rows(&ids, limits))
                    .map_err(|_| PublicError::Busy)?
                    .await
                    .map_err(|_| PublicError::InternalError)?
                    .map_err(|_| PublicError::InternalError)?;
                Ok(Arc::new(graph))
            }
        }
    }
}
impl ServiceHandler for CareerAgentService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            self.execute(session, request)
                .await
                .map_err(|_| anyhow::anyhow!("career catalog request rejected"))
        })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            Ok(match self.execute(session, request).await {
                Ok(graph) => ServiceReply::graph(graph),
                Err(error) => ServiceReply::public_error(error),
            })
        })
    }
}
#[derive(Debug, PartialEq, Eq)]
enum Request {
    Directory,
    Agents(Vec<u32>),
}
fn parse_request(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<Request> {
    let graph = request.graph();
    let method = match graph.nodes.get(request.method()) {
        Some(Value::Unicode(text)) => text.as_bytes(),
        _ => resolve_bytes(graph, request.method(), strings)?,
    };
    if let Some(kwargs) = request.kwargs() {
        ensure!(
            matches!(graph.nodes.get(kwargs), Some(Value::Dict(fields)) if fields.is_empty()),
            "career methods take no keywords"
        );
    }
    let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
        bail!("invalid career arguments")
    };
    match method {
        b"GetCareerAgents" => {
            ensure!(args.is_empty(), "career directory takes no arguments");
            Ok(Request::Directory)
        }
        b"GetTutorialAgents" => {
            ensure!(args.len() == 1, "career agent query takes one list");
            let Some(Value::List(ids) | Value::Tuple(ids)) = graph.nodes.get(args[0]) else {
                bail!("career IDs must be a finite sequence")
            };
            ensure!(ids.len() <= 4096, "career ID query exceeds bounds");
            let ids = ids
                .iter()
                .map(|&id| -> Result<u32> {
                    let Some(Value::Int(id)) = graph.nodes.get(id) else {
                        bail!("career ID must be an integer")
                    };
                    let id = u32::try_from(*id)?;
                    ensure!(
                        id > 0 && id <= i32::MAX as u32,
                        "career ID must be positive I4"
                    );
                    Ok(id)
                })
                .collect::<Result<BTreeSet<_>>>()?;
            Ok(Request::Agents(ids.into_iter().collect()))
        }
        _ => bail!("unsupported career directory method"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::character_service::tests::request;
    use crucysian_protocol::rpc::build_service_request_payload;
    fn agents(values: Vec<Value>) -> Result<ServiceRequest> {
        let mut graph = Graph {
            root: 0,
            nodes: vec![Value::Bytes(b"GetTutorialAgents".to_vec())],
        };
        let mut ids = Vec::new();
        for value in values {
            ids.push(graph.nodes.len());
            graph.nodes.push(value);
        }
        let values = graph.nodes.len();
        graph.nodes.push(Value::List(ids));
        let args = graph.nodes.len();
        graph.nodes.push(Value::Tuple(vec![values]));
        let payload = build_service_request_payload(&graph, 0, args, None, &[], Limits::default())?;
        graph.nodes.extend(payload.nodes);
        graph.root = payload.root;
        Ok(ServiceRequest::decode(
            &graph,
            graph.root,
            &[],
            Limits::default(),
        )?)
    }
    #[test]
    fn career_rpc_methods_require_bounded_actual_id_sequences_and_no_keywords() -> Result<()> {
        assert_eq!(
            parse_request(&request("GetCareerAgents", vec![], false)?, &[])?,
            Request::Directory
        );
        assert_eq!(
            parse_request(
                &agents(vec![Value::Int(3), Value::Int(1), Value::Int(3)])?,
                &[]
            )?,
            Request::Agents(vec![1, 3])
        );
        assert_eq!(
            parse_request(&agents(vec![])?, &[])?,
            Request::Agents(vec![])
        );
        for query in [
            request("GetCareerAgents", vec![Value::Int(1)], false)?,
            request("GetCareerAgents", vec![], true)?,
            request("GetTutorialAgents", vec![], false)?,
            request("GetTutorialAgents", vec![Value::Int(1)], false)?,
            request("GetAgents", vec![], false)?,
            agents(vec![Value::Int(0)])?,
            agents(vec![Value::Int(-1)])?,
            agents(vec![Value::Int(i64::MAX)])?,
            agents(vec![Value::Bool(true)])?,
            agents(vec![Value::Unicode("3".into())])?,
            agents(vec![Value::Int(1); 4097])?,
        ] {
            assert!(parse_request(&query, &[]).is_err());
        }
        Ok(())
    }
}

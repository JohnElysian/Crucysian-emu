//! Explicit, persisted local account contact-cost preferences.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Value, exceptions::PublicError, rpc::ServiceRequest};
use crucysian_storage::Storage;
use std::sync::Arc;

pub const CHAT_CSPA_METHODS: &[&str] = &["GetDefaultContactCost", "SetContactCost"];
pub struct ChatCspaService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
}
enum Command {
    Get,
    Set(Option<u64>),
}
impl ChatCspaService {
    pub fn new(storage: Storage, work: BlockingWork, strings: Arc<[Vec<u8>]>) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "chat CSPA marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
        })
    }
    fn parse(&self, request: &ServiceRequest) -> Result<Command> {
        let g = request.graph();
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(g.nodes.get(kwargs),Some(Value::Dict(v)) if v.is_empty()),
                "CSPA keywords unsupported"
            );
        }
        let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
            anyhow::bail!("invalid CSPA arguments")
        };
        match crate::bulk_service::ascii(g, request.method(), &self.strings)? {
            b"GetDefaultContactCost" => {
                ensure!(args.is_empty(), "CSPA get arity");
                Ok(Command::Get)
            }
            b"SetContactCost" => {
                ensure!(args.len() == 1, "CSPA set arity");
                if matches!(g.nodes.get(args[0]), Some(Value::None)) {
                    return Ok(Command::Set(None));
                }
                let amount = crate::bulk_service::integer(
                    g.nodes
                        .get(args[0])
                        .ok_or_else(|| anyhow::anyhow!("missing CSPA cost"))?,
                )?;
                ensure!((0..=1_000_000).contains(&amount), "invalid CSPA cost");
                Ok(Command::Set(Some(amount as u64)))
            }
            _ => anyhow::bail!("unknown CSPA method"),
        }
    }
}
impl ServiceHandler for ChatCspaService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { anyhow::bail!("CSPA requires reply lifecycle") })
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
            let command = match self.parse(request) {
                Ok(v) => v,
                Err(_) => return Ok(ServiceReply::public_error(PublicError::BadRequest)),
            };
            let account = session.account().id;
            let storage = self.storage.clone();
            let result = self
                .work
                .submit(move || -> crucysian_storage::Result<Value> {
                    match command {
                        Command::Get => Ok(storage
                            .chat_contact_cost(account)?
                            .cost
                            .map_or(Value::None, |n| Value::Int(n as i64))),
                        Command::Set(cost) => {
                            storage.set_chat_contact_cost(account, cost)?;
                            Ok(Value::None)
                        }
                    }
                })?
                .await?;
            match result {
                Ok(value) => Ok(ServiceReply::graph(Arc::new(Graph {
                    root: 0,
                    nodes: vec![value],
                }))),
                Err(crucysian_storage::Error::IncompleteCharacterProfile) => {
                    Ok(ServiceReply::public_error(PublicError::Unavailable))
                }
                Err(error) => Err(error.into()),
            }
        })
    }
}

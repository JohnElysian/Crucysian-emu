//! The optional, server-configured post-authentication message.
//!
//! Build 360229 requests this with no arguments, treats None as no message,
//! and otherwise reads the result's `message` attribute. No account or
//! gameplay state is changed by this service.
use crate::{
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Result, ensure};
use crucysian_protocol::{Graph, Value, resolve_bytes, rpc::ServiceRequest};
use std::sync::Arc;

/// Prepared once by the composition root; requests share the immutable graph.
pub struct AuthenticationService {
    strings: Arc<[Vec<u8>]>,
    reply: Arc<Graph>,
}
impl AuthenticationService {
    /// None or empty text deliberately disables the server's login message.
    /// This is a local operator policy, not a historical CCP message.
    pub fn new(message: Option<&str>, strings: Arc<[Vec<u8>]>) -> Result<Self> {
        ensure!(
            strings.len() == 195,
            "expected verified client marshal string table"
        );
        let reply = match message.filter(|text| !text.is_empty()) {
            None => Graph {
                root: 0,
                nodes: vec![Value::None],
            },
            Some(text) => {
                ensure!(
                    text.len() <= 4096 && !text.contains('\0'),
                    "invalid post-login message"
                );
                Graph {
                    root: 4,
                    nodes: vec![
                        Value::Bytes(b"util.KeyVal".to_vec()),
                        Value::Bytes(b"message".to_vec()),
                        Value::Unicode(text.to_owned()),
                        Value::Dict(vec![(1, 2)]),
                        Value::Instance { class: 0, state: 3 },
                    ],
                }
            }
        };
        Ok(Self {
            strings,
            reply: Arc::new(reply),
        })
    }

    fn handle(&self, request: &ServiceRequest) -> Result<Arc<Graph>> {
        let graph = request.graph();
        let method = match graph.nodes.get(request.method()) {
            Some(Value::Unicode(text)) => text.as_bytes(),
            _ => resolve_bytes(graph, request.method(), &self.strings)?,
        };
        ensure!(
            method == b"GetPostAuthenticationMessage",
            "unsupported authentication method"
        );
        ensure!(
            matches!(graph.nodes.get(request.args()), Some(Value::Tuple(args)) if args.is_empty()),
            "post-authentication message takes no arguments"
        );
        if let Some(keywords) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(keywords), Some(Value::Dict(entries)) if entries.is_empty()),
                "post-authentication message takes no keyword arguments"
            );
        }
        Ok(Arc::clone(&self.reply))
    }
}
impl ServiceHandler for AuthenticationService {
    fn call<'a>(
        &'a self,
        _session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move { self.handle(request) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{Limits, decode, encode_legacy, rpc::build_service_request_payload};

    fn request(method: &[u8], arguments: Vec<Value>) -> Result<ServiceRequest> {
        let mut graph = Graph {
            root: 0,
            nodes: arguments,
        };
        let method_id = graph.nodes.len();
        graph.nodes.push(Value::Bytes(method.to_vec()));
        let args = graph.nodes.len();
        graph.nodes.push(Value::Tuple((0..method_id).collect()));
        let payload =
            build_service_request_payload(&graph, method_id, args, None, &[], Limits::default())?;
        graph.nodes.extend(payload.nodes);
        Ok(ServiceRequest::decode(
            &graph,
            payload.root,
            &[],
            Limits::default(),
        )?)
    }

    #[test]
    fn optional_message_is_prepared_once_and_obeys_the_observed_consumer_shape() -> Result<()> {
        let table: Arc<[Vec<u8>]> = vec![Vec::new(); 195].into();
        let message_request = request(b"GetPostAuthenticationMessage", vec![])?;
        let disabled = AuthenticationService::new(None, Arc::clone(&table))?;
        assert!(matches!(
            disabled.handle(&message_request)?.nodes[0],
            Value::None
        ));
        let enabled = AuthenticationService::new(Some("Welcome, capsuleer.\nFly safe."), table)?;
        let first = enabled.handle(&message_request)?;
        assert!(Arc::ptr_eq(&first, &enabled.handle(&message_request)?));
        let graph = decode(
            &encode_legacy(&first, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Instance { class, state } = graph.nodes[graph.root] else {
            panic!("expected KeyVal")
        };
        assert_eq!(resolve_bytes(&graph, class, &[])?, b"util.KeyVal");
        let Value::Dict(fields) = &graph.nodes[state] else {
            panic!("expected state")
        };
        assert_eq!(fields.len(), 1);
        assert_eq!(resolve_bytes(&graph, fields[0].0, &[])?, b"message");
        assert!(
            matches!(&graph.nodes[fields[0].1], Value::Unicode(text) if text == "Welcome, capsuleer.\nFly safe.")
        );
        assert!(
            enabled
                .handle(&request(
                    b"GetPostAuthenticationMessage",
                    vec![Value::Int(1)]
                )?)
                .is_err()
        );
        assert!(
            AuthenticationService::new(Some(&"x".repeat(4097)), vec![Vec::new(); 195].into())
                .is_err()
        );
        Ok(())
    }
}

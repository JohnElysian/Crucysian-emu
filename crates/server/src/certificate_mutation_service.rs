//! Atomic claims and visibility updates against verified target prerequisites.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    clock::filetime_now, compatibility::matches_target_marshal_table,
    simulation_clock::SimulationClock, skills::SkillRules,
};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    rpc::ServiceRequest,
};
use crucysian_storage::{
    Storage,
    certificate_mutations::{CertificateMutation, CertificateRules},
    skills::SkillRequest,
};
use std::sync::Arc;

pub const CERTIFICATE_MUTATION_METHODS: &[&str] = &[
    "GrantCertificate",
    "BatchCertificateGrant",
    "UpdateCertificateFlags",
    "BatchCertificateUpdate",
];
pub struct CertificateMutationService {
    storage: Storage,
    work: BlockingWork,
    rules: Arc<SkillRules>,
    certificates: Arc<CertificateRules>,
    clock: Arc<SimulationClock>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl CertificateMutationService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        rules: Arc<SkillRules>,
        certificates: Arc<CertificateRules>,
        clock: Arc<SimulationClock>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings)
                && rules.generation() == certificates.generation
                && *rules.manifest_sha256() == certificates.manifest,
            "certificate mutation source mismatch"
        );
        Ok(Self {
            storage,
            work,
            rules,
            certificates,
            clock,
            strings,
            limits,
        })
    }
}
impl ServiceHandler for CertificateMutationService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("certificate changes require selected reply lifecycle") })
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
            let selected = session
                .selected_character()?
                .context("certificate selection required")?;
            let g = request.graph();
            if let Some(node) = request.kwargs() {
                ensure!(
                    matches!(g.nodes.get(node),Some(Value::Dict(v)) if v.is_empty()),
                    "certificate mutation keywords"
                );
            }
            let args = tuple(g, request.args())?;
            let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
            let batch = method == b"BatchCertificateGrant";
            let action = match method {
                b"GrantCertificate" => {
                    ensure!(args.len() == 1, "certificate grant arity");
                    CertificateMutation::Grant {
                        ids: vec![positive(g, args[0])?],
                        batch: false,
                    }
                }
                b"BatchCertificateGrant" => {
                    ensure!(args.len() == 1, "certificate batch arity");
                    let Some(Value::List(ids)) = g.nodes.get(args[0]) else {
                        bail!("certificate batch must be list")
                    };
                    CertificateMutation::Grant {
                        ids: ids
                            .iter()
                            .map(|&id| positive(g, id))
                            .collect::<Result<_>>()?,
                        batch: true,
                    }
                }
                b"UpdateCertificateFlags" => {
                    ensure!(args.len() == 2, "certificate flag arity");
                    CertificateMutation::Visibility {
                        updates: vec![(positive(g, args[0])?, flags(g, args[1])?)],
                    }
                }
                b"BatchCertificateUpdate" => {
                    ensure!(args.len() == 1, "certificate flags batch arity");
                    let Some(Value::Dict(values)) = g.nodes.get(args[0]) else {
                        bail!("certificate flags must be dict")
                    };
                    CertificateMutation::Visibility {
                        updates: values
                            .iter()
                            .map(|&(k, v)| Ok((positive(g, k)?, flags(g, v)?)))
                            .collect::<Result<_>>()?,
                    }
                }
                _ => bail!("unsupported certificate mutation"),
            };
            let (storage, rules, certificates, clock, expected) = (
                self.storage.clone(),
                Arc::clone(&self.rules),
                Arc::clone(&self.certificates),
                Arc::clone(&self.clock),
                Arc::clone(&selected),
            );
            let result = self
                .work
                .submit(move || -> Result<_> {
                    let req = SkillRequest {
                        account_id: expected.account_id,
                        character_id: expected.character_id,
                        now_filetime: filetime_now()?,
                        at_sim_time: clock.now()?,
                        expected_context_revision: Some(expected.context_revision),
                    };
                    Ok(storage.mutate_certificates(req, rules, certificates, action)?)
                })?
                .await?;
            let changed = match result {
                Ok(v) => v,
                Err(e) => return map_error(e),
            };
            if !session
                .selected_character()?
                .is_some_and(|current| Arc::ptr_eq(&current, &selected))
            {
                return Ok(ServiceReply::public_error(PublicError::Unavailable));
            }
            let graph = if batch {
                let mut nodes = Vec::with_capacity(changed.len() + 1);
                for id in changed {
                    nodes.push(Value::Int(i64::from(id)));
                }
                let items = (0..nodes.len()).collect();
                let root = nodes.len();
                nodes.push(Value::List(items));
                Graph { root, nodes }
            } else {
                Graph {
                    root: 0,
                    nodes: vec![Value::None],
                }
            };
            crucysian_protocol::encode_legacy(&graph, self.limits)?;
            Ok(ServiceReply::graph(Arc::new(graph)))
        })
    }
}
fn map_error(error: anyhow::Error) -> Result<ServiceReply> {
    let key = match error.downcast_ref::<crucysian_storage::Error>() {
        Some(crucysian_storage::Error::Conflict("certificate already owned")) => {
            Some(UserErrorCode::CertificateAlreadyGranted)
        }
        Some(crucysian_storage::Error::Conflict("certificate skill prerequisites")) => {
            Some(UserErrorCode::CertificateSkillPrerequisitesNotMet)
        }
        Some(crucysian_storage::Error::Conflict("certificate parent prerequisites")) => {
            Some(UserErrorCode::CertificateCertPrerequisitesNotMet)
        }
        Some(crucysian_storage::Error::Conflict("certificate not owned")) => {
            Some(UserErrorCode::CertificateNotOwned)
        }
        _ => None,
    };
    if let Some(key) = key {
        return Ok(ServiceReply::user_error(UserError::new(
            key,
            UserErrorArgs::None,
        )?));
    }
    Err(error)
}
fn tuple(g: &Graph, id: NodeId) -> Result<&[NodeId]> {
    match g.nodes.get(id) {
        Some(Value::Tuple(v)) => Ok(v),
        _ => bail!("expected tuple"),
    }
}
fn integer(g: &Graph, id: NodeId) -> Result<i64> {
    crate::bulk_service::integer(g.nodes.get(id).context("missing integer")?)
}
fn positive(g: &Graph, id: NodeId) -> Result<u32> {
    let n = integer(g, id)?;
    ensure!(
        (1..=i64::from(i32::MAX)).contains(&n),
        "invalid certificate ID"
    );
    Ok(n as u32)
}
fn flags(g: &Graph, id: NodeId) -> Result<u8> {
    let n = integer(g, id)?;
    ensure!((0..=1).contains(&n), "invalid certificate flag");
    Ok(n as u8)
}

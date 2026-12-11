//! Stock two-stage pilot-license confirmation and durable redemption.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    outbound::{OutboundHub, SelectedIdentity},
    service_registry::{HandlerFuture, ReplyCommit, ReplyFuture, ServiceHandler, ServiceReply},
    skills_service::SkillUpdateWake,
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::{
    clock::filetime_now, compatibility::matches_target_marshal_table,
    simulation_clock::SimulationClock, skills::SkillRules,
};
use crucysian_protocol::{
    Graph, Value,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    rpc::ServiceRequest,
};
use crucysian_storage::{Storage, skills::SkillRequest};
use std::sync::Arc;

pub const PILOT_LICENSE_METHODS: &[&str] = &["ApplyPilotLicence"];
pub struct PilotLicenseService {
    storage: Storage,
    work: BlockingWork,
    rules: Arc<SkillRules>,
    clock: Arc<SimulationClock>,
    updates: Arc<dyn SkillUpdateWake>,
    hub: Arc<OutboundHub>,
    strings: Arc<[Vec<u8>]>,
}
impl PilotLicenseService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        rules: Arc<SkillRules>,
        clock: Arc<SimulationClock>,
        updates: Arc<dyn SkillUpdateWake>,
        hub: Arc<OutboundHub>,
        strings: Arc<[Vec<u8>]>,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "pilot license marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            rules,
            clock,
            updates,
            hub,
            strings,
        })
    }
}
struct CloseAccount {
    hub: Arc<OutboundHub>,
    account: u64,
}
impl Drop for CloseAccount {
    fn drop(&mut self) {
        self.hub.close_account(self.account);
    }
}
impl ReplyCommit for CloseAccount {
    fn commit(self: Box<Self>) {}
}

impl ServiceHandler for PilotLicenseService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { anyhow::bail!("pilot license requires reply lifecycle") })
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
                .context("pilot license requires a selected character")?;
            let graph = request.graph();
            ensure!(
                crate::bulk_service::ascii(graph, request.method(), &self.strings)?
                    == b"ApplyPilotLicence",
                "invalid pilot license method"
            );
            let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
                anyhow::bail!("invalid pilot license arguments")
            };
            ensure!(args.len() == 1, "pilot license takes one item");
            let item = u64::try_from(crate::bulk_service::integer(
                graph.nodes.get(args[0]).context("missing license item")?,
            )?)?;
            ensure!(item > 0, "invalid license identity");
            let kwargs = request.kwargs().and_then(|id| graph.nodes.get(id));
            let Some(Value::Dict(kwargs)) = kwargs else {
                anyhow::bail!("pilot license requires justQuery")
            };
            ensure!(
                kwargs.len() == 1
                    && crate::bulk_service::ascii(graph, kwargs[0].0, &self.strings)?
                        == b"justQuery",
                "invalid pilot license keyword"
            );
            let query = match graph.nodes.get(kwargs[0].1) {
                Some(Value::Bool(v)) => *v,
                Some(Value::Int(0)) => false,
                Some(Value::Int(1)) => true,
                _ => anyhow::bail!("invalid justQuery value"),
            };
            let identity = session.outbound_identity();
            let capability = SelectedIdentity {
                character_id: selected.character_id,
                context_revision: selected.context_revision,
            };
            if self.hub.live_selected(identity) != Some(capability) {
                return Ok(ServiceReply::public_error(PublicError::Unavailable));
            }
            let (storage, rules, clock, updates, hub) = (
                self.storage.clone(),
                Arc::clone(&self.rules),
                Arc::clone(&self.clock),
                Arc::clone(&self.updates),
                Arc::clone(&self.hub),
            );
            let result = self
                .work
                .submit(move || -> Result<Option<CloseAccount>> {
                    if hub.live_selected(identity) != Some(capability) {
                        return Err(crucysian_storage::Error::Conflict(
                            "selected license session ended",
                        )
                        .into());
                    }
                    let request = SkillRequest {
                        account_id: identity.account_id,
                        character_id: capability.character_id,
                        now_filetime: filetime_now()?,
                        at_sim_time: clock.now()?,
                        expected_context_revision: Some(capability.context_revision),
                    };
                    if query {
                        storage.preview_pilot_license(request, item)?;
                        return Ok(None);
                    }
                    let snapshot = storage.redeem_pilot_license(request, item, rules)?;
                    // The immutable login profile must be refreshed after any account
                    // entitlement change. Drop also closes on RPC cancellation.
                    let close = CloseAccount {
                        hub: Arc::clone(&hub),
                        account: identity.account_id,
                    };
                    updates.wake(identity, capability.context_revision, &snapshot)?;
                    Ok(Some(close))
                })?
                .await?;
            let close = match result {
                Ok(close) => close,
                Err(error) => {
                    return match error.downcast_ref::<crucysian_storage::Error>() {
                        Some(crucysian_storage::Error::Conflict(
                            "nonexpiring account cannot redeem license",
                        )) => Ok(ServiceReply::user_error(UserError::new(
                            UserErrorCode::PilotLicenseNonexpiring,
                            UserErrorArgs::None,
                        )?)),
                        Some(crucysian_storage::Error::NotFound) => {
                            Ok(ServiceReply::public_error(PublicError::PermissionDenied))
                        }
                        Some(crucysian_storage::Error::Invalid(_)) => {
                            Ok(ServiceReply::public_error(PublicError::BadRequest))
                        }
                        Some(
                            crucysian_storage::Error::Conflict(_)
                            | crucysian_storage::Error::SkillRejected(_),
                        ) => Ok(ServiceReply::public_error(PublicError::Busy)),
                        _ => Err(error),
                    };
                }
            };
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|current| Arc::ptr_eq(&selected, &current)),
                "pilot license selection ended"
            );
            if query {
                return Ok(ServiceReply::user_error(UserError::new(
                    UserErrorCode::PilotLicenseConfirmation,
                    UserErrorArgs::None,
                )?));
            }
            let mut reply = ServiceReply::graph(Arc::new(Graph {
                root: 0,
                nodes: vec![Value::None],
            }));
            reply.commit = close.map(|close| Box::new(close) as Box<dyn ReplyCommit>);
            Ok(reply)
        })
    }
}

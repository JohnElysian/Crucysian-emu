//! Local developer entitlement controls. These never assert external billing.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    outbound::OutboundHub,
    service_registry::{HandlerFuture, ReplyCommit, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Result, bail, ensure};
use crucysian_domain::{
    clock::filetime_now, compatibility::matches_target_marshal_table, roles::ROLE_ADMIN,
    simulation_clock::SimulationClock, skills::SkillRules,
};
use crucysian_protocol::{Graph, Value, rpc::ServiceRequest};
use crucysian_storage::{
    Storage,
    account_profile::{AccountProfile, SubscriptionAction, SubscriptionChange},
};
use std::sync::Arc;

pub const DEV_ACCOUNT_METHODS: &[&str] = &[
    "GetSubscription",
    "SetSubscription",
    "SetSubscriptionForAccount",
];
pub struct DevAccountService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    rules: Arc<SkillRules>,
    clock: Arc<SimulationClock>,
    hub: Arc<OutboundHub>,
}
impl DevAccountService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        rules: Arc<SkillRules>,
        clock: Arc<SimulationClock>,
        hub: Arc<OutboundHub>,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "subscription marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            rules,
            clock,
            hub,
        })
    }
}
impl ServiceHandler for DevAccountService {
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            match self.prepare_reply(session, request).await {
                Err(error)
                    if matches!(
                        error.downcast_ref::<crucysian_storage::Error>(),
                        Some(crucysian_storage::Error::SkillRejected(
                            crucysian_domain::skills::SkillRejection::EventBackpressure
                        ))
                    ) =>
                {
                    Ok(ServiceReply::public_error(
                        crucysian_protocol::exceptions::PublicError::Busy,
                    ))
                }
                other => other,
            }
        })
    }
    fn call<'a>(
        &'a self,
        _session: &'a LoginSession,
        _request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async { bail!("subscription requires reply lifecycle") })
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
impl DevAccountService {
    async fn prepare_reply(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> Result<ServiceReply> {
        ensure!(
            session.uses_storage(&self.storage)
                && session.peer().ip().is_loopback()
                && session.roles().contains_all(ROLE_ADMIN),
            "local subscription administration required"
        );
        let graph = request.graph();
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(kwargs),Some(Value::Dict(v)) if v.is_empty()),
                "subscription does not accept keyword arguments"
            );
        }
        let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
            bail!("subscription arguments must be a tuple")
        };
        let method = crate::bulk_service::ascii(graph, request.method(), &self.strings)?;
        let account = session.account().id;
        let prior = session
            .account_profile()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("account profile required"))?;
        let enforce = session.subscription_enforced();
        let mut username = None;
        let change = match method {
            b"GetSubscription" => {
                ensure!(args.is_empty(), "GetSubscription takes no arguments");
                None
            }
            b"SetSubscription" | b"SetSubscriptionForAccount" => {
                let offset = usize::from(method == b"SetSubscriptionForAccount");
                ensure!(
                    args.len() == 3 + offset,
                    "subscription update requires state, days and operation ID"
                );
                if offset == 1 {
                    username = Some(account_name(graph, args[0], &self.strings)?);
                }
                let action = match crate::bulk_service::ascii(graph, args[offset], &self.strings)? {
                    b"paid" => SubscriptionAction::Paid,
                    b"trial" => SubscriptionAction::Trial,
                    b"expired" => SubscriptionAction::Expire,
                    _ => bail!("unknown subscription state"),
                };
                let days = match graph.nodes.get(args[offset + 1]) {
                    Some(Value::Int(n)) => u32::try_from(*n)?,
                    _ => bail!("subscription days must be an integer"),
                };
                let operation = std::str::from_utf8(crate::bulk_service::ascii(
                    graph,
                    args[offset + 2],
                    &self.strings,
                )?)?
                .to_owned();
                Some((action, days, operation))
            }
            _ => bail!("unsupported subscription method"),
        };
        let storage = self.storage.clone();
        let rules = Arc::clone(&self.rules);
        let clock = Arc::clone(&self.clock);
        let hub = Arc::clone(&self.hub);
        let (profile, now, close) = self
            .work
            .submit(move || -> Result<_> {
                let now = filetime_now()?;
                let target = match username {
                    Some(name) => {
                        storage
                            .lookup_account(name)?
                            .ok_or_else(|| anyhow::anyhow!("account not found"))?
                            .id
                    }
                    None => account,
                };
                let close = if let Some((action, days, operation)) = change {
                    storage.change_subscription_with_skills(
                        SubscriptionChange {
                            operation,
                            actor_account_id: account,
                            account_id: target,
                            action,
                            days,
                            at_filetime: now,
                        },
                        rules,
                        clock.now()?,
                    )?;
                    let token = CloseAccount {
                        hub,
                        account: target,
                    };
                    if target == account {
                        Some(token)
                    } else {
                        drop(token);
                        None
                    }
                } else {
                    None
                };
                Ok((storage.account_profile(target)?, now, close))
            })?
            .await??;
        let mut reply = ServiceReply::graph(Arc::new(status(&profile, &prior, enforce, now)?));
        reply.commit = close.map(|token| Box::new(token) as Box<dyn ReplyCommit>);
        Ok(reply)
    }
}
/// Account identities are exact UTF-8 text, unlike bounded ASCII method/state
/// identifiers. Preserve the case and bytes used by the account authority.
fn account_name(graph: &Graph, node: usize, strings: &[Vec<u8>]) -> Result<String> {
    let bytes = match graph.nodes.get(node) {
        Some(Value::Unicode(text)) => text.as_bytes(),
        _ => crucysian_protocol::resolve_bytes(graph, node, strings)?,
    };
    ensure!(
        !bytes.is_empty() && bytes.len() <= 1024 && !bytes.contains(&0),
        "invalid target account name"
    );
    Ok(std::str::from_utf8(bytes)?.to_owned())
}
fn status(
    profile: &AccountProfile,
    session_profile: &AccountProfile,
    enforce: bool,
    now: u64,
) -> Result<Graph> {
    let expires = profile
        .expires_filetime
        .map(|v| i64::try_from(v).map(Value::Int))
        .transpose()?
        .unwrap_or(Value::None);
    let fields = [
        ("userType", Value::Int(i64::from(profile.user_type))),
        ("expiresFiletime", expires),
        (
            "effectiveUserType",
            Value::Int(i64::from(profile.effective_user_type(enforce))),
        ),
        ("enforceRules", Value::Bool(enforce)),
        ("expired", Value::Bool(profile.expired_at(now))),
        (
            "reconnectRequired",
            Value::Bool(
                profile.account_id != session_profile.account_id
                    || profile.user_type != session_profile.user_type
                    || profile.expires_filetime != session_profile.expires_filetime,
            ),
        ),
    ];
    let mut nodes = Vec::with_capacity(fields.len() * 2 + 1);
    let mut pairs = Vec::with_capacity(fields.len());
    for (name, value) in fields {
        let key = nodes.len();
        nodes.push(Value::Bytes(name.as_bytes().to_vec()));
        let val = nodes.len();
        nodes.push(value);
        pairs.push((key, val));
    }
    let root = nodes.len();
    nodes.push(Value::Dict(pairs));
    Ok(Graph { root, nodes })
}

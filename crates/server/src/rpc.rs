//! The shared shape of a docked service method: read plain arguments, do the work on
//! a bounded worker, answer with a plain value, then tell whoever needs to know.
//!
//! Methods run off the session's thread, and notifications go out only after the
//! method's work has committed, so a client never hears of a change that did not happen.
use crate::{
    bindings::{BoundService, BoundServiceKind, KeyedBinding, SelectedContext, SessionBinding},
    blocking_work::BlockingWork,
    bound_objects::PendingBoundBatch,
    login::LoginSession,
    outbound::{OutboundHub, SelectedEvent},
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    wire::{Args, In, Out},
};
use anyhow::{Result, bail, ensure};
use crucysian_domain::clock::filetime_now;
use crucysian_protocol::{
    Limits, Value,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{CharacterStateSnapshot, Storage};
use std::sync::Arc;

/// One event for a set of characters. Offline characters simply miss it, as they do on
/// the real server: anything they need is read fresh when they next log in.
pub(crate) struct Notice {
    pub(crate) name: &'static str,
    pub(crate) args: Vec<Out>,
    pub(crate) characters: Vec<u64>,
}

/// What a method hands back.
pub(crate) enum Answer {
    Value(Out),
    Rows(crate::item_index::PreparedRows),
    User(UserError),
    Public(PublicError),
}
impl From<Out> for Answer {
    fn from(value: Out) -> Self {
        Self::Value(value)
    }
}

/// A method's view of the caller. A `Keyed` moniker's key arrives in `key`.
pub(crate) struct Call<'a> {
    pub(crate) method: &'a str,
    pub(crate) args: Args,
    pub(crate) profile: Arc<CharacterStateSnapshot>,
    pub(crate) key: i64,
    hub: &'a OutboundHub,
    limits: Limits,
    after_commit: Vec<Notice>,
    context: Vec<(
        u64,
        Vec<crate::character_session_notification::AttributeChange>,
    )>,
    events: Vec<(Vec<u64>, Arc<SelectedEvent>)>,
    node: u64,
}
impl Call<'_> {
    /// An event another part of the server has already prepared, such as an item change.
    pub(crate) fn publish(&mut self, characters: Vec<u64>, event: Arc<SelectedEvent>) {
        self.events.push((characters, event));
    }
    /// This node, as a moniker handed to a client names it.
    pub(crate) fn node(&self) -> u64 {
        self.node
    }
    /// An event for other players, sent once this method returns. Use it after the
    /// work has committed: it keeps their caches true and is not itself state.
    pub(crate) fn notify(
        &mut self,
        name: &'static str,
        args: Vec<Out>,
        characters: impl IntoIterator<Item = u64>,
    ) {
        self.after_commit.push(Notice {
            name,
            args,
            characters: crate::wire::distinct(characters),
        });
    }
    /// Session attributes changed for a character, self included. Their own session
    /// applies this on its next idle turn, so it lands in order with their traffic.
    pub(crate) fn change_context(
        &mut self,
        character: u64,
        changes: Vec<crate::character_session_notification::AttributeChange>,
    ) {
        self.context.push((character, changes));
    }
    pub(crate) fn character(&self) -> u64 {
        self.profile.character_id
    }
    pub(crate) fn account(&self) -> u64 {
        self.profile.account_id
    }
    pub(crate) fn corporation(&self) -> u64 {
        self.profile.corporation_id
    }
    pub(crate) fn limits(&self) -> Limits {
        self.limits
    }
    pub(crate) fn is_online(&self, character: u64) -> bool {
        self.hub.is_online(character)
    }
}

/// A docked service: every method it serves, run on a worker thread.
pub(crate) trait DockedService: Send + Sync + 'static {
    fn serve(&self, call: &mut Call<'_>) -> Result<Answer>;
}

/// A user error that takes no parameters.
pub(crate) fn refuse(code: UserErrorCode) -> Result<Answer> {
    Ok(Answer::User(UserError::new(code, UserErrorArgs::None)?))
}
pub(crate) fn unavailable() -> Result<Answer> {
    Ok(Answer::Public(PublicError::Unavailable))
}

/// Hooks a `DockedService` into both ways of reaching one: a remote service call,
/// and a method on a bound moniker.
pub(crate) struct Docked<S> {
    service: Arc<S>,
    storage: Storage,
    work: BlockingWork,
    hub: Arc<OutboundHub>,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl<S: DockedService> Docked<S> {
    pub(crate) fn new(
        service: S,
        storage: Storage,
        work: BlockingWork,
        hub: Arc<OutboundHub>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Self {
        Self {
            service: Arc::new(service),
            storage,
            work,
            hub,
            strings,
            limits,
        }
    }
    pub(crate) fn strings(&self) -> &[Vec<u8>] {
        &self.strings
    }
    pub(crate) async fn run(
        &self,
        session: &LoginSession,
        method: String,
        args: Args,
        key: i64,
    ) -> Result<ServiceReply> {
        let context = SelectedContext::from_session(session)?;
        context.validate(session, &self.storage)?;
        let profile = context.profile_arc();
        let node = session.proxy_node_id();
        let (service, hub, limits) = (
            Arc::clone(&self.service),
            Arc::clone(&self.hub),
            self.limits,
        );
        self.work
            .submit(move || -> Result<ServiceReply> {
                let mut call = Call {
                    method: &method,
                    args,
                    profile,
                    key,
                    hub: &hub,
                    limits,
                    after_commit: Vec::new(),
                    context: Vec::new(),
                    events: Vec::new(),
                    node,
                };
                let answer = service.serve(&mut call)?;
                for (characters, event) in std::mem::take(&mut call.events) {
                    hub.notify_online(&characters, &event);
                }
                for notice in std::mem::take(&mut call.after_commit) {
                    let event = Out::Tuple(notice.args).graph(limits).map(|graph| {
                        Arc::new(SelectedEvent {
                            name: notice.name,
                            arguments: Arc::new(graph),
                        })
                    });
                    match event {
                        Ok(event) => hub.notify_online(&notice.characters, &event),
                        Err(error) => {
                            eprintln!("{} encoding: {error:#}", notice.name)
                        }
                    }
                }
                for (character, changes) in std::mem::take(&mut call.context) {
                    hub.change_context(character, &changes);
                }
                let reply = match answer {
                    Answer::Value(value) => ServiceReply::graph(Arc::new(value.graph(limits)?)),
                    Answer::Rows(rows) => ServiceReply::rows(rows),
                    Answer::User(error) => ServiceReply::user_error(error),
                    Answer::Public(error) => ServiceReply::public_error(error),
                };
                Ok(reply)
            })?
            .await?
    }
}
impl<S: DockedService> Docked<S> {
    /// A moniker's bind: `MachoResolveObject(key, query)` names this node, and
    /// `MachoBindObject(key, call)` makes the reference and runs an optional first call.
    pub(crate) async fn moniker(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
        kind: BoundServiceKind,
        key_of: impl FnOnce(&In) -> Result<i64>,
    ) -> Result<ServiceReply> {
        let graph = request.graph();
        let method = crate::bulk_service::ascii(graph, request.method(), &self.strings)?;
        let Some(Value::Tuple(parts)) = graph.nodes.get(request.args()) else {
            bail!("moniker arguments must be a tuple");
        };
        ensure!(parts.len() == 2, "moniker argument count");
        let key = key_of(&Args::read(graph, request.args(), None, &self.strings)?.items[0])?;
        match method {
            b"MachoResolveObject" => Ok(ServiceReply::graph(Arc::new(
                Out::Int(i64::try_from(session.proxy_node_id())?).graph(self.limits)?,
            ))),
            b"MachoBindObject" => {
                let binding = KeyedBinding {
                    context: SelectedContext::from_session(session)?,
                    kind,
                    key,
                };
                let pending = session.bound_objects().reserve_cached(
                    binding.cache_key(),
                    Arc::new(SessionBinding::Keyed(binding)),
                    session.next_bound_reference_id(filetime_now()?)?,
                )?;
                let batch = PendingBoundBatch::new(vec![pending])?;
                let result = if matches!(graph.nodes.get(parts[1]), Some(Value::None)) {
                    ServiceReply::graph(Arc::new(Out::None.graph(self.limits)?))
                } else {
                    let call = request.nested_call(parts[1], &self.strings)?;
                    let g = call.graph();
                    let name = crate::bulk_service::ascii(g, call.method(), &self.strings)?;
                    let name = String::from_utf8_lossy(name).into_owned();
                    let args = Args::read(g, call.args(), call.kwargs(), &self.strings)?;
                    self.run(session, name, args, key).await?
                };
                result.wrap_bound(batch, Arc::clone(&self.strings), self.limits)
            }
            _ => bail!("not a moniker method"),
        }
    }
}
impl<S: DockedService> ServiceHandler for Docked<S> {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("docked services answer through the reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let graph = request.graph();
            let method = crate::bulk_service::ascii(graph, request.method(), &self.strings)?;
            let method = String::from_utf8_lossy(method).into_owned();
            let args = Args::read(graph, request.args(), request.kwargs(), &self.strings)?;
            self.run(session, method, args, 0).await
        })
    }
}
impl<S: DockedService> BoundService for Docked<S> {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let SessionBinding::Keyed(binding) = binding else {
                bail!("wrong service for this bound capability");
            };
            let graph = request.graph();
            let method = crate::bulk_service::ascii(graph, request.method(), &self.strings)?;
            let method = String::from_utf8_lossy(method).into_owned();
            let args = Args::read(graph, request.args(), request.kwargs(), &self.strings)?;
            self.run(session, method, args, binding.key).await
        })
    }
}

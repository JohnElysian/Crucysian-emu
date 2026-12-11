//! Ordered, owned fresh character selection into the canonical docked station.
use crate::{
    blocking_work::BlockingWork,
    character_service::CharacterDetailService,
    character_session_notification,
    dogma_service::DogmaService,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Limits, Value, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::Storage;
use std::sync::Arc;

pub struct CharacterEntryService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    details: Arc<CharacterDetailService>,
    dogma: Arc<DogmaService>,
    limits: Limits,
}
impl CharacterEntryService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        details: Arc<CharacterDetailService>,
        dogma: Arc<DogmaService>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "character entry marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            details,
            dogma,
            limits,
        })
    }
}
impl ServiceHandler for CharacterEntryService {
    fn call<'a>(
        &'a self,
        _session: &'a LoginSession,
        _request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async { anyhow::bail!("selection requires ordered reply publication") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "character entry authority mismatch"
            );
            ensure!(
                session.selected_character()?.is_none(),
                "character already selected"
            );
            let character = arguments(request, &self.strings)?;
            let mut timer =
                crate::phase_timer::PhaseTimer::start(format!("character entry for {character}"));
            let (storage, account) = (self.storage.clone(), session.account().id);
            let prospective = self
                .work
                .submit(move || -> Result<_> {
                    // Anything left on offer in a trade they walked away from comes back.
                    storage.close_trades_of(Some(i64::try_from(character)?))?;
                    let profile = storage.character_state_snapshot(account, character)?;
                    let tutorial = storage.character_tutorial_state(account, character)?;
                    ensure!(
                        tutorial.disabled && tutorial.policy_version == 1,
                        "entry requires the configured tutorial opt-out policy"
                    );
                    Ok(Arc::new(profile))
                })?
                .await??;
            self.details.validate_docked_profile(&prospective)?;
            timer.mark("trades, profile and tutorial");
            let prepared = self.dogma.prepare_unselected(session, prospective).await?;
            timer.mark("dogma");
            let expected = prepared.snapshot.profile.clone();
            let handle = session.character_control();
            let changes = handle.presence_changes();
            // A station publishing someone else's arrival admits the next pilot
            // the moment it finishes (the dispatcher's deadline bounds the wait).
            let claim = loop {
                let revision = changes.revision();
                let (handle, expected) = (handle.clone(), expected.clone());
                let attempt = self
                    .work
                    .submit(move || -> Result<_> {
                        let pending = handle.reserve(character)?;
                        ensure!(
                            pending.profile() == &expected,
                            "character entry inputs changed before publication"
                        );
                        Ok(pending)
                    })?
                    .await?;
                match attempt {
                    Ok(pending) => break pending,
                    Err(error)
                        if error
                            .downcast_ref::<crate::character_control::StationPresenceBusy>()
                            .is_some() =>
                    {
                        changes.wait(revision).await;
                    }
                    Err(error) => return Err(error),
                }
            };
            self.details.validate_docked_profile(claim.profile())?;
            timer.mark("reserve");
            ensure!(
                session.selected_character()?.is_none(),
                "selection changed while preparing entry"
            );
            // What the session knows of the pilot's corporation, beyond who it is.
            let facts = {
                let storage = self.storage.clone();
                self.work
                    .submit(move || storage.corporation_session_facts(character))?
                    .await??
            };
            timer.mark("corporation facts");
            let notification = character_session_notification::notification_graph_with(
                session,
                session.proxy_node_id(),
                claim.profile(),
                crate::corporation_domain::session_attributes(&facts, claim.profile().station_id),
                self.limits,
            )?;
            timer.mark("session notification");
            timer.finish();
            Ok(ServiceReply::session_transition(
                Arc::new(Graph {
                    root: 0,
                    nodes: vec![Value::None],
                }),
                Arc::new(notification),
                Box::new(claim),
            ))
        })
    }
}
fn arguments(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<u64> {
    let graph = request.graph();
    let method = match graph.nodes.get(request.method()) {
        Some(Value::Unicode(text)) => text.as_bytes(),
        _ => resolve_bytes(graph, request.method(), strings)?,
    };
    ensure!(
        method == b"SelectCharacterID",
        "unsupported character entry method"
    );
    if let Some(kwargs) = request.kwargs() {
        ensure!(
            matches!(graph.nodes.get(kwargs),Some(Value::Dict(entries)) if entries.is_empty()),
            "selection takes no keywords"
        );
    }
    let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
        anyhow::bail!("invalid selection arguments");
    };
    ensure!(
        args.len() == 3,
        "selection requires character, tutorial request and optional alternative"
    );
    let character =
        crate::bulk_service::integer(graph.nodes.get(args[0]).context("missing character")?)?;
    ensure!(character > 0, "invalid selected character");
    ensure!(
        matches!(
            graph.nodes.get(args[1]),
            Some(Value::Bool(_) | Value::Int(0 | 1))
        ),
        "invalid tutorial request flag"
    );
    // The configured disabled tutorial policy is authoritative even when a
    // fresh client's saved preference requests its introductory dungeon.
    ensure!(
        matches!(graph.nodes.get(args[2]), Some(Value::None)),
        "alternative system selection is not a docked entry"
    );
    Ok(character as u64)
}

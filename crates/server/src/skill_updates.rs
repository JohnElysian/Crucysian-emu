//! One bounded, event-driven skills outbox/deadline coordinator.
//! SQL, Dogma evaluation and graph preparation run on admitted blocking work.
use crate::{
    blocking_work::BlockingWork,
    dogma_service::DogmaService,
    outbound::{
        OutboundHub, OutboundIdentity, SelectedIdentity,
        SelectedReserveError, SkillContext, WriteReceipt,
    },
    skills_service::{SkillUpdateWake, wire},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    clock::filetime_now, simulation_clock::SimulationClock, skills::SkillRules,
};
use crucysian_protocol::Limits;
use crucysian_storage::{
    CharacterPublicationGuard, Storage,
    skills::{SkillRequest, SkillSnapshot},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinHandle,
};

const CALLBACK_CHUNK: usize = 32;
const FENCE_RETRY: Duration = Duration::from_millis(50);

enum Wake {
    Character(Slot),
    Stop,
}
#[derive(Clone)]
struct Slot {
    identity: OutboundIdentity,
    character: u64,
    context: u64,
    deadline: Option<u64>,
    // Only an unpublished skill settlement can take one more turn on SQLITE_BUSY.
    settlement_retried: bool,
    // Inventory/attribute frames admitted in an earlier chunk of this exact
    // selected incarnation. The durable Dogma frontier remains until the last
    // associated skill callback is admitted and acknowledged.
    transition_sent: Option<u64>,
}
impl Slot {
    fn selected(&self) -> SelectedIdentity {
        SelectedIdentity {
            character_id: self.character,
            context_revision: self.context,
        }
    }
}
/// A receipt only advances its own session. A global generation made
/// every waiter re-read SQL and enqueue another wake for every other ACK.
/// Bound retained, idle channels by the existing selected-pilot capacity.
struct Drains {
    limit: usize,
    lanes: Mutex<BTreeMap<u64, watch::Sender<u64>>>,
}
impl Drains {
    fn new(limit: usize) -> Self {
        Self { limit, lanes: Mutex::new(BTreeMap::new()) }
    }
    fn subscribe(&self, id: u64) -> Result<watch::Receiver<u64>> {
        let mut lanes = self.lanes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(lane) = lanes.get(&id) {
            return Ok(lane.subscribe());
        }
        if lanes.len() >= self.limit {
            lanes.retain(|_, lane| lane.receiver_count() > 0);
            ensure!(lanes.len() < self.limit, "skill drain capacity exhausted");
        }
        let (sender, receiver) = watch::channel(0);
        lanes.insert(id, sender);
        Ok(receiver)
    }
    fn signal(&self, id: u64) {
        let lane = self.lanes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id).cloned();
        if let Some(lane) = lane {
            lane.send_modify(|generation| *generation = generation.wrapping_add(1));
        }
    }
    fn close(&self) {
        self.lanes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }
}
struct Core {
    storage: Storage,
    work: BlockingWork,
    rules: Arc<SkillRules>,
    clock: Arc<SimulationClock>,
    dogma: Arc<DogmaService>,
    hub: Arc<OutboundHub>,
    limits: Limits,
    running: Arc<AtomicBool>,
    stop: Arc<Notify>,
    completed: mpsc::Sender<Completion>,
    permits: Arc<Semaphore>,
    pilots: usize,
    next_receipt: AtomicU64,
    drain_generation: Arc<Drains>,
}
struct Completion {
    ticket: u64,
    slot: Slot,
    last_skill: Option<u64>,
    pending: Option<(u64, u64, u64)>,
    success: bool,
    _guard: Option<CharacterPublicationGuard>,
    _context: SkillContext,
    _permit: OwnedSemaphorePermit,
}
pub struct SkillUpdatePump {
    sender: mpsc::Sender<Wake>,
    hub: Arc<OutboundHub>,
    healthy: Arc<AtomicBool>,
    stop: Arc<Notify>,
    lifecycle: Mutex<Lifecycle>,
    drain_generation: Arc<Drains>,
}
struct Lifecycle {
    pending: Option<(Arc<Core>, mpsc::Receiver<Wake>, mpsc::Receiver<Completion>)>,
    task: Option<JoinHandle<()>>,
    stopped: bool,
}
impl SkillUpdatePump {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        rules: Arc<SkillRules>,
        clock: Arc<SimulationClock>,
        dogma: Arc<DogmaService>,
        hub: Arc<OutboundHub>,
        limits: Limits,
        pilots: usize,
    ) -> Result<Arc<Self>> {
        ensure!(pilots > 0, "skill update pilot limit");
        let (sender, receiver) = mpsc::channel(pilots);
        let (completed, completions) = mpsc::channel(pilots);
        let healthy = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(Notify::new());
        let drain_generation = Arc::new(Drains::new(pilots));
        let core = Arc::new(Core {
            storage,
            work,
            rules,
            clock,
            dogma,
            hub: Arc::clone(&hub),
            limits,
            running: Arc::clone(&healthy),
            stop: Arc::clone(&stop),
            completed,
            permits: Arc::new(Semaphore::new(pilots)),
            pilots,
            next_receipt: AtomicU64::new(1),
            drain_generation: drain_generation.clone(),
        });
        Ok(Arc::new(Self {
            sender,
            hub,
            healthy,
            stop,
            lifecycle: Mutex::new(Lifecycle {
                pending: Some((core, receiver, completions)),
                task: None,
                stopped: false,
            }),
            drain_generation,
        }))
    }
    /// Host preparation is synchronous; start exactly once on its existing
    /// runtime before accepting any selected sessions.
    pub fn start(&self) -> Result<()> {
        let runtime = tokio::runtime::Handle::try_current()
            .context("skill updater requires server runtime")?;
        let mut lifecycle = self
            .lifecycle
            .lock()
            .map_err(|_| anyhow::anyhow!("skill updater lifecycle lock poisoned"))?;
        ensure!(
            !lifecycle.stopped && lifecycle.task.is_none(),
            "skill updater already started or stopped"
        );
        let (core, receiver, completions) = lifecycle
            .pending
            .take()
            .context("skill updater preparation unavailable")?;
        let running = Arc::clone(&self.healthy);
        let drain_generation = self.drain_generation.clone();
        self.healthy.store(true, Ordering::Release);
        lifecycle.task = Some(runtime.spawn(async move {
            run(core, receiver, completions).await;
            running.store(false, Ordering::Release);
            drain_generation.close();
        }));
        Ok(())
    }
    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }
    /// Called once after the root commits this exact selected lease. Pending
    /// offline facts recover even when the user never opens the skill sheet.
    pub fn attach_selected(
        &self,
        identity: OutboundIdentity,
        selected: SelectedIdentity,
    ) -> Result<()> {
        let slot = Slot {
            identity,
            character: selected.character_id,
            context: selected.context_revision,
            deadline: None,
            settlement_retried: false,
            transition_sent: None,
        };
        if !self.is_healthy() || self.sender.try_send(Wake::Character(slot)).is_err() {
            self.hub.close_selected_at(identity, selected);
            bail!("required skill updater unavailable");
        }
        Ok(())
    }
    /// Invoke after revoking live selections, before shutting down storage/work.
    pub async fn shutdown(&self) -> Result<()> {
        let task = {
            let mut lifecycle = self
                .lifecycle
                .lock()
                .map_err(|_| anyhow::anyhow!("skill updater lifecycle lock poisoned"))?;
            lifecycle.stopped = true;
            lifecycle.pending.take();
            self.healthy.store(false, Ordering::Release);
            self.stop.notify_one();
            lifecycle.task.take()
        };
        if let Some(task) = task {
            let _ = self.sender.send(Wake::Stop).await;
            task.await.context("skill updater task failed")?;
        }
        Ok(())
    }
}
struct PendingRetarget {
    permit: mpsc::OwnedPermit<Wake>,
    slot: Slot,
    hub: Arc<OutboundHub>,
}
impl crate::service_registry::ReplyCommit for PendingRetarget {
    fn commit(self: Box<Self>) {
        let selected = SelectedIdentity { character_id: self.slot.character,
            context_revision: self.slot.context };
        let identity = self.slot.identity;
        let sender = self.permit.send(Wake::Character(self.slot));
        if sender.is_closed() { self.hub.close_selected_at(identity, selected); }
    }
}
impl SkillUpdateWake for SkillUpdatePump {
    fn reserve_retarget(&self, identity: OutboundIdentity, selected: SelectedIdentity)
        -> Result<Box<dyn crate::service_registry::ReplyCommit>> {
        ensure!(self.is_healthy(), "required skill updater unavailable");
        let permit = self.sender.clone().try_reserve_owned()
            .map_err(|_| crucysian_storage::Error::PublicationBusy)?;
        Ok(Box::new(PendingRetarget { permit, hub: Arc::clone(&self.hub),
            slot: Slot { identity, character: selected.character_id,
                context: selected.context_revision, deadline: None, settlement_retried: false, transition_sent: None } }))
    }

    fn subscribe_drain(&self, identity: OutboundIdentity) -> Result<watch::Receiver<u64>> {
        let receiver = self.drain_generation.subscribe(identity.session_id)?;
        ensure!(self.is_healthy(), "skill updater unavailable");
        Ok(receiver)
    }
    fn request_drain(&self, identity: OutboundIdentity, selected: SelectedIdentity)
        -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async move {
            ensure!(self.is_healthy(), "skill updater unavailable");
            self.sender.send(Wake::Character(Slot {
                identity,
                character: selected.character_id,
                context: selected.context_revision,
                deadline: None,
                settlement_retried: false,
                transition_sent: None,
            })).await.map_err(|_| anyhow::anyhow!("skill updater stopped"))
        })
    }
    fn wake_selected(&self, identity: OutboundIdentity, selected: SelectedIdentity) {
        let _ = self.sender.try_send(Wake::Character(Slot {
            identity,
            character: selected.character_id,
            context: selected.context_revision,
            deadline: None,
            settlement_retried: false,
            transition_sent: None,
        }));
    }
    fn wake_training(
        &self,
        identity: OutboundIdentity,
        context_revision: u64,
        character_id: u64,
        training_ends: Option<u64>,
    ) -> Result<()> {
        let slot = Slot {
            identity,
            character: character_id,
            context: context_revision,
            deadline: training_ends,
            settlement_retried: false,
            transition_sent: None,
        };
        if !self.is_healthy() || self.sender.try_send(Wake::Character(slot)).is_err() {
            self.hub.close_selected_at(
                identity,
                SelectedIdentity {
                    character_id,
                    context_revision,
                },
            );
            bail!("required skill updater unavailable");
        }
        Ok(())
    }
}

struct Schedule {
    /// Pilots tracked at once (`[limits] skill_update_pilots`).
    pilots: usize,
    slots: BTreeMap<u64, Slot>,
    deadlines: BTreeSet<(u64, u64)>,
    ready: BTreeSet<u64>,
    cursor: u64,
    blocked: BTreeSet<u64>,
    waiting: BTreeMap<u64, u64>,
}
impl Schedule {
    fn new(pilots: usize) -> Self {
        Self {
            pilots,
            slots: BTreeMap::new(),
            deadlines: BTreeSet::new(),
            ready: BTreeSet::new(),
            cursor: 0,
            blocked: BTreeSet::new(),
            waiting: BTreeMap::new(),
        }
    }
    fn remove(&mut self, id: u64) {
        if let Some(old) = self.slots.remove(&id)
            && let Some(end) = old.deadline
        {
            self.deadlines.remove(&(end, id));
        }
        self.ready.remove(&id);
        self.blocked.remove(&id);
        self.waiting.remove(&id);
    }
    fn insert(&mut self, mut slot: Slot) -> Result<()> {
        let id = slot.identity.session_id;
        let waiting = self.waiting.get(&id).copied();
        let mut same = false;
        if let Some(old) = self.slots.get(&id) {
            if old.identity == slot.identity
                && old.character == slot.character
                && old.context == slot.context
            {
                slot.transition_sent = old.transition_sent;
                slot.settlement_retried = old.settlement_retried;
                same = true;
            }
        } else {
            ensure!(
                self.slots.len() < self.pilots,
                "skill updater selected capacity reached"
            );
        }
        self.remove(id);
        if let Some(end) = slot.deadline
            && !(same && waiting.is_some())
        {
            self.deadlines.insert((end, id));
        }
        self.slots.insert(id, slot);
        if same && let Some(ticket) = waiting {
            self.waiting.insert(id, ticket);
        } else {
            self.ready.insert(id);
        }
        Ok(())
    }
    fn reap_if_full(&mut self, hub: &OutboundHub) {
        if self.slots.len() < self.pilots {
            return;
        }
        let stale = self
            .slots
            .iter()
            .filter_map(|(&id, slot)| {
                (!hub.live_selected(slot.identity).is_some_and(|s| {
                    s.character_id == slot.character && s.context_revision == slot.context
                }))
                .then_some(id)
            })
            .collect::<Vec<_>>();
        for id in stale {
            self.remove(id);
        }
    }
    fn update(&mut self, mut slot: Slot, more: bool) {
        let id = slot.identity.session_id;
        slot.settlement_retried = false;
        self.remove(id);
        if let Some(end) = slot.deadline {
            self.deadlines.insert((end, id));
        }
        self.slots.insert(id, slot);
        if more {
            self.ready.insert(id);
        }
    }
    fn next_ready(&mut self) -> Option<u64> {
        let id = self.ready.range(self.cursor..).next().or_else(|| self.ready.first()).copied()?;
        self.ready.remove(&id);
        self.cursor = id.wrapping_add(1);
        Some(id)
    }
    fn retry_blocked(&mut self) {
        self.ready.append(&mut self.blocked);
    }
    fn due(&mut self, now: u64) {
        while let Some(&(end, id)) = self.deadlines.first() {
            if end > now {
                break;
            }
            self.deadlines.remove(&(end, id));
            if let Some(slot) = self.slots.get_mut(&id) {
                slot.deadline = None;
                self.ready.insert(id);
            }
        }
    }
}
async fn wait_deadline(end: Option<u64>) {
    let Some(end) = end else {
        std::future::pending::<()>().await;
        return;
    };
    let Ok(now) = filetime_now() else { return };
    let ticks = end.saturating_sub(now);
    let delay = Duration::new(
        ticks / 10_000_000,
        ((ticks % 10_000_000) * 100) as u32,
    );
    #[cfg(feature = "day-test")]
    crate::space::exercise::wait(delay).await;
    #[cfg(not(feature = "day-test"))]
    tokio::time::sleep(delay).await;
}
async fn run(
    core: Arc<Core>,
    mut receiver: mpsc::Receiver<Wake>,
    mut completions: mpsc::Receiver<Completion>,
) {
    let mut schedule = Schedule::new(core.pilots);
    let mut fence_retry = None;
    'running: while core.running.load(Ordering::Acquire) {
        // Fold consecutive wakes into the per-selection slots before
        // yielding to SQL. Keep both the inbox and receipts progressing.
        for _ in 0..128 {
            match receiver.try_recv() {
                Ok(Wake::Stop) | Err(mpsc::error::TryRecvError::Disconnected) => break 'running,
                Ok(Wake::Character(slot)) => {
                    let (identity, selected) = (slot.identity, slot.selected());
                    if !schedule.slots.contains_key(&identity.session_id) {
                        schedule.reap_if_full(&core.hub);
                    }
                    if schedule.insert(slot).is_err() {
                        core.hub.close_selected_at(identity, selected);
                    }
                    schedule.retry_blocked();
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
            }
        }
        if let Ok(completion) = completions.try_recv() {
            handle_completion(&core, &mut schedule, completion).await;
            continue;
        }
        let Ok(now) = filetime_now() else { break };
        schedule.due(now);
        if let Some(id) = schedule.next_ready() {
            let Some(slot) = schedule.slots.get(&id).cloned() else {
                continue;
            };
            let worker = Arc::clone(&core);
            let candidate = slot.clone();
            let result = tokio::select! {
                biased;
                _=core.stop.notified()=>break,
                admission=core.work.submit_when_available(move || flush(&worker,candidate))=> {
                    match admission {
                        Ok(job)=>match job.await {Ok(result)=>result,Err(error)=>Err(error.into())},
                        Err(error)=>Err(error.into()),
                    }
                }
            };
            match result {
                Ok(Flush::Current(slot, more)) => schedule.update(slot, more),
                Ok(Flush::Blocked) => {
                    schedule.blocked.insert(id);
                }
                Ok(cause @ (Flush::Fenced | Flush::SettlementBusy)) => {
                    if matches!(cause, Flush::SettlementBusy) {
                        // Re-enter the normal queue with a fresh timestamp,
                        // context pin and pending event check on the next turn.
                        if let Some(current) = schedule.slots.get_mut(&id) {
                            current.settlement_retried = true;
                        }
                        eprintln!("skill delivery deferred: settlement database busy");
                    }
                    schedule.blocked.insert(id);
                    fence_retry.get_or_insert_with(|| tokio::time::Instant::now() + FENCE_RETRY);
                }
                Ok(Flush::Waiting(ticket)) => {
                    if let Some(end) = slot.deadline {
                        schedule.deadlines.remove(&(end, id));
                    }
                    schedule.waiting.insert(id, ticket);
                }
                Ok(Flush::Ended) => schedule.remove(id),
                Err(error) => {
                    report_skill_failure("prepare", &error);
                    core.hub.close_selected_at(slot.identity, slot.selected());
                    schedule.remove(id);
                }
            }
            continue;
        }
        let next = schedule.deadlines.first().map(|&(end, _)| end);
        tokio::select! {
            biased;
            _=core.stop.notified()=>break,
            Some(completion)=completions.recv()=>handle_completion(&core,&mut schedule,completion).await,
            wake=receiver.recv()=>match wake {
                Some(Wake::Character(slot))=> {
                    let (identity,selected)=(slot.identity,slot.selected());
                    schedule.reap_if_full(&core.hub);
                    if schedule.insert(slot).is_err() {core.hub.close_selected_at(identity,selected);}
                    schedule.retry_blocked();
                }
                Some(Wake::Stop)|None=>break,
            },
            _=core.hub.capacity_changed(),if !schedule.blocked.is_empty()=>schedule.retry_blocked(),
            _=tokio::time::sleep_until(fence_retry.unwrap_or_else(tokio::time::Instant::now)),if fence_retry.is_some()=> {
                fence_retry=None;
                schedule.retry_blocked();
            }
            _=wait_deadline(next)=>{},
        }
    }
    for slot in schedule.slots.values() {
        core.hub.close_selected_at(slot.identity, slot.selected());
    }
}
/// Classify a failed handoff without writing SQL, player data or packets to disk.
fn report_skill_failure(step: &str, error: &anyhow::Error) {
    use crucysian_storage::Error;
    let cause = match error.downcast_ref::<Error>() {
        Some(Error::Conflict(why) | Error::Invalid(why)) => *why,
        Some(Error::PublicationBusy) => "publication in progress",
        Some(Error::PendingDogmaTransition) => "pending dogma transition",
        Some(Error::NotFound) => "missing record",
        Some(Error::Sql(sql)) => {
            if let Some(code) = sql.sqlite_error_code() {
                eprintln!("skill delivery {step} failed: database {code:?}");
                return;
            }
            "database operation"
        }
        Some(_) => "storage",
        None => "publication",
    };
    eprintln!("skill delivery {step} failed: {cause}");
}
enum Flush {
    Current(Slot, bool),
    Blocked,
    // A guarded reply holds this character's publication fence until its write
    // ends. That is ordinary ordering, so retry rather than end the session.
    Fenced,
    SettlementBusy,
    Ended,
    Waiting(u64),
}
async fn handle_completion(core: &Arc<Core>, schedule: &mut Schedule, completion: Completion) {
    let id = completion.slot.identity.session_id;
    if schedule.waiting.get(&id) != Some(&completion.ticket) {
        let exhausted = core.permits.available_permits() == 0;
        drop(completion);
        core.drain_generation.signal(id);
        if exhausted {
            schedule.retry_blocked();
        }
        return;
    }
    schedule.waiting.remove(&id);
    if !completion.success {
        core.hub
            .close_selected_at(completion.slot.identity, completion.slot.selected());
        schedule.remove(id);
        drop(completion);
        core.drain_generation.signal(id);
        schedule.retry_blocked();
        return;
    }
    let worker = Arc::clone(core);
    let identity = completion.slot.identity;
    let selected = completion.slot.selected();
    let result = tokio::select! {
        biased;
        _=core.stop.notified()=>return,
        admission=core.work.submit_when_available(move || acknowledge(&worker, completion))=> {
            match admission {
                Ok(job)=>match job.await { Ok(result)=>result, Err(error)=>Err(error.into()) },
                Err(error)=>Err(error.into()),
            }
        }
    };
    match result {
        Ok(Some((slot, more))) => schedule.update(slot, more),
        Ok(None) => schedule.remove(id),
        Err(error) => {
            report_skill_failure("acknowledgement", &error);
            core.hub.close_selected_at(identity, selected);
            schedule.remove(id);
        }
    }
    core.drain_generation.signal(id);
    schedule.retry_blocked();
}
fn acknowledge(core: &Core, mut completion: Completion) -> Result<Option<(Slot, bool)>> {
    let slot = &mut completion.slot;
    if core.hub.live_selected(slot.identity) != Some(slot.selected()) {
        return Ok(None);
    }
    let request = SkillRequest {
        account_id: slot.identity.account_id,
        character_id: slot.character,
        now_filetime: filetime_now()?,
        at_sim_time: core.clock.now()?,
        expected_context_revision: Some(slot.context),
    };
    // Validate the selected context and durable frontier before marking any
    // callbacks delivered. The publication guard survives the complete ACK.
    core.storage
        .current_skills_snapshot(request, Arc::clone(&core.rules))?;
    if let Some((event_id, revision, frontier)) = completion.pending {
        let pending = core
            .storage
            .pending_dogma_transition(request.account_id, request.character_id, slot.context)?
            .context("dogma transition disappeared before socket acknowledgement")?;
        ensure!(
            (
                pending.event_id,
                pending.data_revision,
                pending.through_skill_event_id
            ) == (event_id, revision, frontier),
            "dogma transition changed before socket acknowledgement"
        );
    }
    if let Some(last) = completion.last_skill {
        core.storage
            .ack_skill_events(request.account_id, request.character_id, last)?;
    }
    if let Some((event_id, revision, frontier)) = completion.pending {
        slot.transition_sent = Some(event_id);
        let remaining =
            core.storage
                .pending_skill_events(request.account_id, request.character_id, 1)?;
        if remaining.first().is_none_or(|event| event.id > frontier) {
            core.storage.acknowledge_dogma_transition(
                request.account_id,
                request.character_id,
                slot.context,
                event_id,
                revision,
            )?;
            slot.transition_sent = None;
        }
    }
    let snapshot = core.storage.current_skills_snapshot(request, Arc::clone(&core.rules))?;
    let more = reschedule(&core.storage, request, slot, &snapshot)?;
    Ok(Some((slot.clone(), more)))
}

/// Both the last socket receipt and a flush without frames must preserve
/// whichever comes first, a booster expiry or a training completion.
fn reschedule(storage: &Storage, request: SkillRequest, slot: &mut Slot, snapshot: &SkillSnapshot) -> Result<bool> {
    slot.deadline = snapshot.next_wake();
    Ok(!storage.pending_skill_events(request.account_id, request.character_id, 1)?.is_empty())
}

fn retry_settlement(error: &crucysian_storage::Error, retried: bool) -> bool {
    !retried && matches!(error, crucysian_storage::Error::Sql(sql)
        if sql.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy))
}

fn flush(core: &Core, mut slot: Slot) -> Result<Flush> {
    // A movement that wins admission first will publish a new wake or
    // roll back to this selection. Do not read either revision mid-move.
    let context = match core.hub.pin_skill_context(slot.identity, slot.selected()) {
        Ok(pin) => pin,
        Err(SelectedReserveError::Transition) => return Ok(Flush::Fenced),
        Err(SelectedReserveError::Stale) => return Ok(Flush::Ended),
        Err(error) => return Err(error.into()),
    };
    let request = SkillRequest {
        account_id: slot.identity.account_id,
        character_id: slot.character,
        now_filetime: filetime_now()?,
        at_sim_time: core.clock.now()?,
        expected_context_revision: Some(slot.context),
    };
    let pending = core.storage.pending_dogma_transition(
        request.account_id,
        request.character_id,
        slot.context,
    )?;
    let mut facts = core.storage.pending_skill_events(
        request.account_id,
        request.character_id,
        CALLBACK_CHUNK,
    )?;
    // Recovery precedes settlement: a previously committed transition must not
    // be rebased again or hidden by a newer training transaction.
    if pending.is_none() && facts.is_empty() {
        use crucysian_storage::skills::TrainingWake;
        // Moving between systems retargets a live timer. Recheck the
        // authoritative deadline, but do not request (and persist) a
        // new SP balance just to throw it away.
        match core.storage.training_wake(request, Arc::clone(&core.rules)) {
            Ok(TrainingWake::Idle(deadline)) => {
                slot.deadline = deadline;
                slot.transition_sent = None;
                let more = !core.storage.pending_skill_events(
                    request.account_id, request.character_id, 1,
                )?.is_empty();
                return Ok(Flush::Current(slot, more));
            }
            Ok(TrainingWake::Settle) | Err(crucysian_storage::Error::PendingDogmaTransition) => {}
            Err(crucysian_storage::Error::PublicationBusy) => return Ok(Flush::Fenced),
            Err(error) if retry_settlement(&error, slot.settlement_retried) => return Ok(Flush::SettlementBusy),
            Err(error) => return Err(error.into()),
        }
        match core
            .storage
            .skills_snapshot(request, Arc::clone(&core.rules))
        {
            Ok(_) | Err(crucysian_storage::Error::PendingDogmaTransition) => {}
            Err(crucysian_storage::Error::PublicationBusy) => return Ok(Flush::Fenced),
            // A checkpoint can outlast the SQLite busy timeout. No callbacks
            // have been published. Never retry a socket receipt or an ACK.
            Err(error) if retry_settlement(&error, slot.settlement_retried) => {
                return Ok(Flush::SettlementBusy);
            }
            Err(error) => return Err(error.into()),
        }
        facts = core.storage.pending_skill_events(
            request.account_id,
            request.character_id,
            CALLBACK_CHUNK,
        )?;
    }
    let pending = core.storage.pending_dogma_transition(
        request.account_id,
        request.character_id,
        slot.context,
    )?;
    let mut transition_guard = None;
    let mut events = Vec::new();
    if let Some(pending) = &pending {
        if slot.transition_sent != Some(pending.event_id) {
            let (projected, mut projected_events, guard) =
                match core.dogma.current_transition_events(request) {
                    Ok(prepared) => prepared,
                    Err(error)
                        if matches!(
                            error.downcast_ref::<crucysian_storage::Error>(),
                            Some(crucysian_storage::Error::PublicationBusy)
                        ) =>
                    {
                        return Ok(Flush::Fenced);
                    }
                    Err(error) => return Err(error),
                };
            ensure!(
                projected.event_id == pending.event_id,
                "dogma transition changed during projection"
            );
            events.append(&mut projected_events);
            if let Some(invalidation) = wire::remap_invalidation(&projected) {
                events.push(invalidation);
            }
            transition_guard = Some(guard);
        }
    } else {
        slot.transition_sent = None;
    }
    // Same conservative accounting as admission, prepared once per fragment.
    // Admit only whole callbacks in order; never repeatedly encode an entire
    // large Dogma graph while trimming small callback suffixes.
    let (mut bytes, mut messages) = core.hub.selected_batch_charge(&events)?;
    let outbound = core.hub.limits();
    ensure!(
        bytes <= outbound.session_bytes && messages <= outbound.session_messages,
        "indivisible skill state update exceeds outbound capacity"
    );
    let mut admitted = 0;
    for callback in wire::callbacks(&facts, core.limits)? {
        let (charge, count) = core
            .hub
            .selected_batch_charge(std::slice::from_ref(&callback))?;
        if bytes.saturating_add(charge) > outbound.session_bytes
            || messages + count > outbound.session_messages
        {
            ensure!(
                !events.is_empty(),
                "indivisible skill callback exceeds outbound capacity"
            );
            break;
        }
        bytes += charge;
        messages += count;
        events.push(callback);
        admitted += 1;
    }
    facts.truncate(admitted);
    if !events.is_empty() {
        let Ok(permit) = Arc::clone(&core.permits).try_acquire_owned() else {
            return Ok(Flush::Blocked);
        };
        let ticket = core
            .next_receipt
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
            .map_err(|_| anyhow::anyhow!("skill receipt identity exhausted"))?;
        let completed = core.completed.clone();
        let running = Arc::clone(&core.running);
        let stop = Arc::clone(&core.stop);
        let completion = Completion {
            ticket,
            slot: slot.clone(),
            last_skill: facts.last().map(|event| event.id),
            pending: pending
                .as_ref()
                .map(|p| (p.event_id, p.data_revision, p.through_skill_event_id)),
            success: false,
            _guard: transition_guard,
            _context: context,
            _permit: permit,
        };
        let receipt = WriteReceipt::new(move |success| {
            if completed
                .try_send(Completion {
                    success,
                    ..completion
                })
                .is_err()
            {
                // This should be unreachable while the global receipt permits
                // and receiver are live. Fail closed without SQL or taking the
                // hub lock; the pump closes its selections on exit.
                running.store(false, Ordering::Release);
                stop.notify_one();
            }
        });
        match core.hub.try_reserve_selected_with_receipt(
            slot.identity,
            SelectedIdentity {
                character_id: slot.character,
                context_revision: slot.context,
            },
            &events,
            receipt,
        ) {
            Ok(publication) => {
                publication.commit();
                return Ok(Flush::Waiting(ticket));
            }
            Err(SelectedReserveError::Full | SelectedReserveError::Transition) => {
                return Ok(Flush::Blocked);
            }
            Err(SelectedReserveError::Stale) => return Ok(Flush::Ended),
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(pending) = pending {
        ensure!(facts.is_empty(), "missing skill callback projection");
        core.storage.acknowledge_dogma_transition(
            request.account_id,
            request.character_id,
            slot.context,
            pending.event_id,
            pending.data_revision,
        )?;
        core.drain_generation.signal(slot.identity.session_id);
        slot.transition_sent = None;
    }
    drop(transition_guard);
    let snapshot = core.storage.current_skills_snapshot(request, Arc::clone(&core.rules))?;
    let more = reschedule(&core.storage, request, &mut slot, &snapshot)?;
    Ok(Flush::Current(slot, more))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn slot(session_id: u64, deadline: Option<u64>) -> Slot {
        Slot {
            identity: OutboundIdentity {
                session_id,
                client_id: session_id,
                account_id: 1,
            },
            character: 9,
            context: 1,
            deadline,
            settlement_retried: false,
            transition_sent: None,
        }
    }
    #[test]
    fn only_waiters_for_the_receipted_session_recheck_and_idle_lanes_are_reused() -> Result<()> {
        let drains = Drains::new(2);
        let first = drains.subscribe(1)?;
        let second = drains.subscribe(2)?;
        let same = drains.subscribe(2)?;
        drains.signal(2);
        assert!(!first.has_changed()?);
        assert!(second.has_changed()? && same.has_changed()?);
        assert!(drains.subscribe(3).is_err());
        drop(first);
        let third = drains.subscribe(3)?;
        drains.close();
        assert!(second.has_changed().is_err() && third.has_changed().is_err());
        Ok(())
    }

    #[test]
    fn a_repeatedly_awakened_session_cannot_starve_another() -> Result<()> {
        let mut schedule = Schedule::new(2);
        schedule.insert(slot(1, None))?;
        schedule.insert(slot(2, None))?;
        assert_eq!(schedule.next_ready(), Some(1));
        schedule.insert(slot(1, None))?;
        assert_eq!(schedule.next_ready(), Some(2));
        assert_eq!(schedule.next_ready(), Some(1));
        assert_eq!(schedule.next_ready(), None);
        Ok(())
    }

    #[test]
    fn settlement_retries_only_sqlite_busy_once_per_turn_and_selection() -> Result<()> {
        use crucysian_storage::Error;
        use rusqlite::ffi;
        let sql = |code| Error::Sql(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None));
        let busy = sql(ffi::SQLITE_BUSY);
        assert!(retry_settlement(&busy, false));
        assert!(!retry_settlement(&busy, true));
        for code in [ffi::SQLITE_IOERR, ffi::SQLITE_LOCKED, ffi::SQLITE_CORRUPT, ffi::SQLITE_FULL] {
            assert!(!retry_settlement(&sql(code), false));
        }
        assert!(!retry_settlement(&Error::NotFound, false));
        let mut schedule = Schedule::new(2);
        let mut stalled = slot(1, None);
        stalled.settlement_retried = true;
        schedule.insert(stalled.clone())?;
        schedule.insert(slot(1, None))?;
        assert!(schedule.slots[&1].settlement_retried);
        schedule.update(stalled.clone(), false);
        assert!(!schedule.slots[&1].settlement_retried);
        schedule.remove(1);
        schedule.insert(stalled)?;
        schedule.insert(Slot { context: 2, ..slot(1, None) })?;
        assert!(!schedule.slots[&1].settlement_retried);
        Ok(())
    }
    #[test]
    fn a_final_receipt_rearms_the_earlier_of_booster_expiry_and_training() -> Result<()> {
        use crucysian_storage::skills::TrainingState;
        let f = crate::character_service::tests::fixture()?;
        let request = SkillRequest {
            account_id: f.account, character_id: f.character, now_filetime: 100,
            at_sim_time: 100, expected_context_revision: Some(1),
        };
        let mut snapshot = f.storage.current_skills_snapshot(request, Arc::clone(&f.rules))?;
        let skill = &snapshot.skills[0];
        let active = TrainingState {
            item_id: skill.item_id, type_id: skill.type_id, target_level: 2, anchor_sp: skill.skill_points,
            started: 100, ends: 300, sp_per_minute: 30.0,
        };
        for (training, expiry, due) in [(None, 200, 200), (Some(active.clone()), 200, 200), (Some(active), 400, 300)] {
            let mut schedule = Schedule::new(1);
            let mut current = Slot { character: f.character, ..slot(1, None) };
            snapshot.training = training;
            snapshot.booster_expiry = Some(expiry);
            let more = reschedule(&f.storage, request, &mut current, &snapshot)?;
            assert!(!more);
            schedule.update(current, more);
            schedule.due(due - 1);
            assert!(schedule.ready.is_empty());
            schedule.due(due);
            assert!(schedule.ready.contains(&1));
        }
        Ok(())
    }
    #[test]
    fn repeated_wakes_replace_deadlines_and_preserve_only_exact_selection_frontier() -> Result<()> {
        let mut s = Schedule::new(16);
        s.insert(slot(1, Some(20)))?;
        s.slots.get_mut(&1).unwrap().transition_sent = Some(5);
        s.insert(slot(1, Some(30)))?;
        assert_eq!(s.deadlines.len(), 1);
        assert_eq!(s.slots[&1].transition_sent, Some(5));
        s.ready.clear();
        s.due(29);
        assert!(s.ready.is_empty());
        s.due(30);
        assert_eq!(s.ready.len(), 1);
        let mut changed = slot(1, None);
        changed.context = 2;
        s.insert(changed)?;
        assert_eq!(s.slots[&1].transition_sent, None);
        assert!(s.deadlines.is_empty());
        s.remove(1);
        assert!(s.slots.is_empty());
        Ok(())
    }
    #[test]
    fn in_flight_receipt_coalesces_wakes_and_never_blocks_another_selection() -> Result<()> {
        let mut schedule = Schedule::new(16);
        schedule.insert(slot(1, Some(20)))?;
        schedule.ready.remove(&1);
        schedule.deadlines.remove(&(20, 1));
        schedule.waiting.insert(1, 99);
        schedule.insert(slot(1, Some(10)))?;
        schedule.due(100);
        assert!(!schedule.ready.contains(&1));
        assert_eq!(schedule.waiting.get(&1), Some(&99));
        schedule.insert(slot(2, None))?;
        assert!(schedule.ready.contains(&2));
        let mut replacement = slot(1, None);
        replacement.context = 2;
        schedule.insert(replacement)?;
        assert!(!schedule.waiting.contains_key(&1));
        assert!(schedule.ready.contains(&1));
        Ok(())
    }
}

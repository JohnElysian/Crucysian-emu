//! Account-backed GPS host and bounded live login identities.
//!
//! This supplies core authentication state, not post-login initialization or a
//! playable session. Normal startup remains gated on those missing contracts.
use crate::{
    account_service::{AccountHandle, AccountPolicy},
    blocking_work::BlockingWork,
    character_control::{
        CharacterControlHandle, CharacterControlRegistry, CharacterControlSession,
    },
    gps::{
        AccountRefusal, AccountRequest, ByteCaseTable, PasswordMode, Settings, UpdateInfo,
        crypto_hash_casefold_bytes, crypto_hash_casefold_unicode,
    },
    transport::{Authenticated, HandshakeHost, HostFuture, VipRequest},
};
use crate::{
    bindings::SessionBinding,
    bound_objects::{BoundHandle, BoundRegistry, BoundSession},
    chat::{ChatAuthority, ChatSessionLease},
    game_port::GamePort,
    outbound::{OutboundHub, OutboundIdentity, OutboundReceiver, OutboundSession},
    skill_updates::SkillUpdatePump,
};
use anyhow::Context;
use anyhow::{Result, anyhow, ensure};
use crucysian_domain::roles::{ROLE_LOGIN, ROLE_PLAYER, RoleMask, development_game_master};
use crucysian_protocol::{Graph, NodeId, Value};
use crucysian_storage::{
    Storage,
    account_profile::AccountProfile,
    accounts::{Account, AccountAccess},
};
use rsa::rand_core::{OsRng, RngCore};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{Arc, Mutex},
};

struct RegistryState {
    session_ids: HashSet<u64>,
    /// Each account's one live session: a new login displaces the old one.
    accounts: HashMap<u64, u64>,
    next_client_counter: u64,
}
impl RegistryState {
    fn release(&mut self, session_id: u64, account_id: u64) {
        self.session_ids.remove(&session_id);
        if self.accounts.get(&account_id) == Some(&session_id) {
            self.accounts.remove(&account_id);
        }
    }
}
/// Every live login slot is taken.
#[derive(Debug)]
struct LoginFull;
impl std::fmt::Display for LoginFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("live login capacity reached")
    }
}
impl std::error::Error for LoginFull {}
/// How long a new login waits for the account's displaced session to release
/// its pilot, station presence and chat before it is refused instead.
const DISPLACEMENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
struct RegistryInner {
    state: Mutex<RegistryState>,
    capacity: usize,
    proxy_node_id: u64,
    character_control: CharacterControlRegistry,
    bound_objects: BoundRegistry<SessionBinding>,
    outbound: OnceLock<Arc<OutboundHub>>,
    chat: OnceLock<Arc<ChatAuthority>>,
    skill_updates: OnceLock<Arc<SkillUpdatePump>>,
    /// Woken whenever a session is released.
    released: tokio::sync::Notify,
}
impl RegistryInner {
    /// Even a poisoned registry can release a lease, while new admissions fail.
    fn release(&self, session_id: u64, account_id: u64) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release(session_id, account_id);
        self.released.notify_waiters();
    }
}

pub(crate) struct PortraitSessionLease {
    cleanup: Option<crucysian_storage::character_publication::RecustomizationSessionGuard>,
    registry: Arc<RegistryInner>,
    session_id: u64,
    account_id: u64,
}
impl Drop for PortraitSessionLease {
    fn drop(&mut self) {
        // Queue cleanup before allowing the random session identity to be reused.
        drop(self.cleanup.take());
        self.registry.release(self.session_id, self.account_id);
    }
}
/// Live-session identities have a separate lifetime and namespace from accounts.
#[derive(Clone)]
pub struct LoginRegistry(Arc<RegistryInner>);
/// QA settings reported by this connection. None means the client has not
/// reported that particular field; partial updates retain the other fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalizationQaSettings {
    pub show_hardcoded_strings: Option<bool>,
    pub show_message_id: Option<bool>,
    pub enable_boundary_markers: Option<bool>,
    pub character_replacement_method: Option<u8>,
    pub enable_text_expansion: Option<bool>,
}
pub struct LoginSession {
    registry: Arc<RegistryInner>,
    authority: Storage,
    account: Account,
    profile: Option<AccountProfile>,
    enforce_subscriptions: bool,
    session_id: u64,
    client_id: u64,
    roles: RoleMask,
    language: String,
    peer: SocketAddr,
    character_control: Option<CharacterControlSession>,
    bound_objects: Option<BoundSession<SessionBinding>>,
    last_bound_reference: AtomicU64,
    outbound: Option<OutboundSession>,
    chat: Mutex<Option<ChatSessionLease>>,
    portrait_cleanup: Mutex<Option<Arc<PortraitSessionLease>>>,
    localization_qa: Mutex<LocalizationQaSettings>,
}
impl LoginRegistry {
    pub(crate) fn install_station_lifecycle(
        &self,
        lifecycle: Arc<dyn crate::character_control::StationPresenceLifecycle>,
    ) -> Result<()> {
        self.0
            .character_control
            .install_presence_lifecycle(lifecycle)
    }
    pub(crate) fn office_references(&self, corporation: i64) -> Result<Vec<(u64, String)>> {
        self.0
            .bound_objects
            .active_matching(|binding| match binding {
                SessionBinding::Keyed(binding)
                    if binding.kind == crate::bindings::BoundServiceKind::Offices
                        && binding.key == corporation =>
                {
                    Some(binding.context.profile().character_id)
                }
                _ => None,
            })
    }
    pub(crate) fn selected_character_ids(
        &self,
        storage: &Storage,
    ) -> Result<std::collections::BTreeSet<u64>> {
        self.0.character_control.selected_character_ids(storage)
    }
    pub fn install_skill_updates(&self, updates: Arc<SkillUpdatePump>) -> Result<()> {
        let state = self
            .0
            .state
            .lock()
            .map_err(|_| anyhow!("login registry failed"))?;
        ensure!(
            state.session_ids.is_empty() && self.0.chat.get().is_some(),
            "skill setup requires chat and no live logins"
        );
        self.0
            .skill_updates
            .set(updates)
            .map_err(|_| anyhow!("skill updater already installed"))
    }
    /// What station presence changes are signalled on (a guest read waits on it).
    pub(crate) fn presence_changes(&self) -> Arc<crate::character_control::StationPresenceChanges> {
        self.0.character_control.presence_changes()
    }
    pub(crate) fn reserve_station_guest_read(
        &self,
        storage: &Storage,
        request: &crate::docked_services::StationGuestRequest,
    ) -> Result<(
        Vec<crate::docked_services::StationGuest>,
        crate::character_control::StationGuestReadGuard,
    )> {
        self.0
            .character_control
            .reserve_station_guest_read(storage, request)
    }
    pub fn install_outbound(&self, hub: Arc<OutboundHub>) -> Result<()> {
        let state = self
            .0
            .state
            .lock()
            .map_err(|_| anyhow!("login registry failed"))?;
        ensure!(
            state.session_ids.is_empty(),
            "outbound setup requires no live logins"
        );
        self.0.character_control.install_outbound(Arc::clone(&hub))?;
        self.0
            .outbound
            .set(hub)
            .map_err(|_| anyhow!("outbound hub already installed"))
    }
    pub fn install_chat(&self, chat: Arc<ChatAuthority>) -> Result<()> {
        let state = self
            .0
            .state
            .lock()
            .map_err(|_| anyhow!("login registry failed"))?;
        ensure!(
            state.session_ids.is_empty() && self.0.outbound.get().is_some(),
            "chat setup requires an outbound hub and no live logins"
        );
        self.0
            .chat
            .set(chat)
            .map_err(|_| anyhow!("chat authority already installed"))
    }
    pub fn new(capacity: usize, proxy_node_id: u64) -> Result<Self> {
        ensure!(
            capacity > 0,
            "invalid live login capacity"
        );
        ensure!(
            (1..10_000_000_000).contains(&proxy_node_id),
            "invalid proxy node identity"
        );
        Ok(Self(Arc::new(RegistryInner {
            state: Mutex::new(RegistryState {
                session_ids: HashSet::with_capacity(capacity),
                accounts: HashMap::with_capacity(capacity),
                next_client_counter: 1,
            }),
            released: tokio::sync::Notify::new(),
            capacity,
            proxy_node_id,
            character_control: CharacterControlRegistry::new(capacity)?,
            outbound: OnceLock::new(),
            chat: OnceLock::new(),
            skill_updates: OnceLock::new(),
            bound_objects: {
                let (limits, _) = crate::limits::current();
                BoundRegistry::new(
                    proxy_node_id,
                    capacity,
                    limits.bound_objects_for(capacity),
                    limits.bound_objects_per_session,
                )?
            },
        })))
    }
    /// One connection per account, as on TQ: a login for an account that is
    /// already online closes the old client's session and waits until it is fully
    /// released (pilot, station presence, chat, bound objects), so the new login
    /// reaches character selection with nothing of the old one left.
    async fn displace(&self, account_id: u64) -> Result<()> {
        let deadline = tokio::time::Instant::now() + DISPLACEMENT_TIMEOUT;
        loop {
            let released = self.0.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if !self
                .0
                .state
                .lock()
                .map_err(|_| anyhow!("login registry failed"))?
                .accounts
                .contains_key(&account_id)
            {
                return Ok(());
            }
            let hub = self
                .0
                .outbound
                .get()
                .ok_or_else(|| anyhow!("account is already logged in"))?;
            hub.displace_account(account_id);
            tokio::time::timeout_at(deadline, released)
                .await
                .map_err(|_| anyhow!("the account's previous session did not close"))?;
        }
    }
    pub fn active(&self) -> Result<usize> {
        Ok(self
            .0
            .state
            .lock()
            .map_err(|_| anyhow!("login registry failed"))?
            .session_ids
            .len())
    }
    fn register(
        &self,
        account: Account,
        profile: Option<AccountProfile>,
        authenticated_by: &AccountHandle,
        roles: RoleMask,
        language: String,
        peer: SocketAddr,
    ) -> Result<LoginSession> {
        ensure!(
            profile
                .as_ref()
                .is_none_or(|profile| profile.account_id == account.id),
            "account profile identity mismatch"
        );
        let mut state = self
            .0
            .state
            .lock()
            .map_err(|_| anyhow!("login registry failed"))?;
        if state.session_ids.len() >= self.0.capacity {
            return Err(LoginFull.into());
        }
        ensure!(
            !state.accounts.contains_key(&account.id),
            "account is already logged in"
        );
        // IDs are connection-local server identities. A process restart terminates
        // their sockets; account IDs remain durable and are never derived here.
        // The client routes transport IDs using clientID % 10^10. Retain
        // that target contract even with one logical proxy in one process.
        let client_id = state
            .next_client_counter
            .checked_mul(10_000_000_000)
            .and_then(|x| x.checked_add(self.0.proxy_node_id))
            .filter(|x| *x <= i64::MAX as u64)
            .ok_or_else(|| anyhow!("client identity space exhausted"))?;
        let next = state
            .next_client_counter
            .checked_add(1)
            .ok_or_else(|| anyhow!("client identity counter exhausted"))?;
        let mut sid = None;
        for _ in 0..16 {
            let mut bytes = [0; 8];
            OsRng
                .try_fill_bytes(&mut bytes)
                .map_err(|_| anyhow!("session identity entropy failed"))?;
            let candidate = u64::from_le_bytes(bytes) & i64::MAX as u64;
            if candidate != 0 && !state.session_ids.contains(&candidate) {
                sid = Some(candidate);
                break;
            }
        }
        let session_id = sid.ok_or_else(|| anyhow!("session identity allocation failed"))?;
        let character_control = self.0.character_control.register(
            authenticated_by.authority(),
            account.id,
            session_id,
            client_id,
        )?;
        let bound_objects = self.0.bound_objects.register(
            authenticated_by.authority(),
            account.id,
            session_id,
            client_id,
        )?;
        let outbound = self
            .0
            .outbound
            .get()
            .map(|hub| {
                hub.register(OutboundIdentity {
                    session_id,
                    client_id,
                    account_id: account.id,
                })
            })
            .transpose()?;
        state.session_ids.insert(session_id);
        state.accounts.insert(account.id, session_id);
        state.next_client_counter = next;
        Ok(LoginSession {
            registry: Arc::clone(&self.0),
            authority: authenticated_by.authority(),
            account,
            profile,
            enforce_subscriptions: authenticated_by
                .subscription_policy()
                .enforce_crucible_rules,
            session_id,
            client_id,
            roles,
            language,
            peer,
            character_control: Some(character_control),
            bound_objects: Some(bound_objects),
            last_bound_reference: AtomicU64::new(0),
            outbound,
            chat: Mutex::new(None),
            portrait_cleanup: Mutex::new(None),
            localization_qa: Mutex::new(LocalizationQaSettings::default()),
        })
    }
}
impl LoginSession {
    /// Arrange exact-session stage cleanup before any Force4 stage can commit.
    pub(crate) fn ensure_portrait_cleanup(&self) -> Result<Arc<PortraitSessionLease>> {
        let mut cleanup = self
            .portrait_cleanup
            .lock()
            .map_err(|_| anyhow!("portrait session cleanup unavailable"))?;
        if cleanup.is_none() {
            *cleanup = Some(Arc::new(PortraitSessionLease {
                cleanup: Some(
                    self.authority
                        .recustomization_session_guard(self.account.id, self.session_id)?,
                ),
                registry: Arc::clone(&self.registry),
                session_id: self.session_id,
                account_id: self.account.id,
            }));
        }
        Ok(Arc::clone(
            cleanup.as_ref().expect("portrait cleanup installed"),
        ))
    }
    pub fn subscription_enforced(&self) -> bool {
        self.enforce_subscriptions
    }
    pub fn effective_user_type(&self) -> Option<i32> {
        self.profile
            .as_ref()
            .map(|profile| profile.effective_user_type(self.enforce_subscriptions))
    }
    /// Return this connection's last reported QA configuration for diagnostics.
    pub fn localization_qa_settings(&self) -> Result<LocalizationQaSettings> {
        Ok(*self
            .localization_qa
            .lock()
            .map_err(|_| anyhow!("localization QA state unavailable"))?)
    }

    pub(crate) fn update_localization_qa_settings(
        &self,
        update: LocalizationQaSettings,
    ) -> Result<()> {
        ensure!(
            update.character_replacement_method.is_none_or(|v| v <= 3),
            "invalid character replacement method"
        );
        let mut current = self
            .localization_qa
            .lock()
            .map_err(|_| anyhow!("localization QA state unavailable"))?;
        if update.show_hardcoded_strings.is_some() {
            current.show_hardcoded_strings = update.show_hardcoded_strings;
        }
        if update.show_message_id.is_some() {
            current.show_message_id = update.show_message_id;
        }
        if update.enable_boundary_markers.is_some() {
            current.enable_boundary_markers = update.enable_boundary_markers;
        }
        if update.character_replacement_method.is_some() {
            current.character_replacement_method = update.character_replacement_method;
        }
        if update.enable_text_expansion.is_some() {
            current.enable_text_expansion = update.enable_text_expansion;
        }
        Ok(())
    }
    pub fn account_profile(&self) -> Option<&AccountProfile> {
        self.profile.as_ref()
    }
    pub(crate) fn outbound_receiver(&self) -> Result<Option<OutboundReceiver>> {
        self.outbound
            .as_ref()
            .map(OutboundSession::take_receiver)
            .transpose()
    }
    #[cfg(test)]
    pub(crate) fn test_bind_outbound_selection(
        &self,
        selected: crate::outbound::SelectedIdentity,
        marker: &Arc<crate::chat::ChatSelectionMarker>,
    ) -> Result<()> {
        self.outbound
            .as_ref()
            .context("test outbound session absent")?
            .bind_chat(
                selected.character_id,
                selected.context_revision,
                Arc::downgrade(marker),
            )
    }
    pub fn outbound_identity(&self) -> OutboundIdentity {
        OutboundIdentity {
            session_id: self.session_id,
            client_id: self.client_id,
            account_id: self.account.id,
        }
    }
    pub(crate) async fn ensure_selected_chat(&self) -> Result<()> {
        let Some(selected) = self.selected_character()? else {
            return Ok(());
        };
        let Some(authority) = self.registry.chat.get() else {
            self.finish_station_attachment(&selected).await?;
            return Ok(());
        };
        if self
            .chat
            .lock()
            .map_err(|_| anyhow!("chat session unavailable"))?
            .is_some()
        {
            self.finish_station_attachment(&selected).await?;
            return Ok(());
        }
        let lease = authority.attach_selected(self).await?;
        ensure!(
            self.selected_character()?
                .is_some_and(|current| Arc::ptr_eq(&current, &selected)),
            "selected character changed while attaching chat"
        );
        self.outbound
            .as_ref()
            .context("selected chat has no outbound session")?
            .bind_chat(
                selected.character_id,
                selected.context_revision,
                lease.marker(),
            )?;
        {
            let mut current = self
                .chat
                .lock()
                .map_err(|_| anyhow!("chat session unavailable"))?;
            ensure!(current.is_none(), "selected chat was attached twice");
            *current = Some(lease);
        }
        if let Some(updates) = self.registry.skill_updates.get() {
            updates.attach_selected(
                self.outbound_identity(),
                crate::outbound::SelectedIdentity {
                    character_id: selected.character_id,
                    context_revision: selected.context_revision,
                },
            )?;
        }
        self.finish_station_attachment(&selected).await?;
        Ok(())
    }
    async fn finish_station_attachment(
        &self,
        selected: &Arc<crucysian_storage::CharacterStateSnapshot>,
    ) -> Result<()> {
        let control = self.character_control();
        if control.selection_attachment_fenced(selected)?
            && let Some(lifecycle) = control.presence_lifecycle()
        {
            lifecycle
                .attach(control.clone(), Arc::clone(selected))
                .await?;
        }
        control.finish_selection_attachment(selected)
    }
    pub fn proxy_node_id(&self) -> u64 {
        self.registry.proxy_node_id
    }
    pub fn bound_objects(&self) -> BoundHandle<SessionBinding> {
        self.bound_objects
            .as_ref()
            .expect("live login owns bound objects")
            .handle()
    }

    /// Use the observed FILETIME clock, advancing at least one unit per
    /// publication so delayed releases can never equal a newer reference.
    pub fn next_bound_reference_id(&self, wallclock_filetime: u64) -> Result<u64> {
        ensure!(
            (1..=i64::MAX as u64).contains(&wallclock_filetime),
            "invalid reference clock"
        );
        let previous = self
            .last_bound_reference
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |last| {
                last.checked_add(1)
                    .map(|next| next.max(wallclock_filetime))
                    .filter(|next| *next <= i64::MAX as u64)
            })
            .map_err(|_| anyhow!("bound reference clock exhausted"))?;
        Ok((previous + 1).max(wallclock_filetime))
    }

    /// A capability bound to this login's lifetime and authenticated authority.
    /// Its blocking reserve operation must run on a bounded worker.
    pub fn character_control(&self) -> CharacterControlHandle {
        self.character_control
            .as_ref()
            .expect("live login owns character control")
            .handle()
    }
    pub fn selected_character(
        &self,
    ) -> Result<Option<Arc<crucysian_storage::CharacterStateSnapshot>>> {
        self.character_control
            .as_ref()
            .expect("live login owns character control")
            .active()
    }
    /// Bind account-scoped operations to the authority that authenticated it.
    pub(crate) fn uses_storage(&self, storage: &Storage) -> bool {
        self.authority.same_authority(storage)
    }
    pub fn account(&self) -> &Account {
        &self.account
    }
    pub fn session_id(&self) -> u64 {
        self.session_id
    }
    pub fn client_id(&self) -> u64 {
        self.client_id
    }
    pub fn roles(&self) -> RoleMask {
        self.roles
    }
    pub fn language(&self) -> &str {
        &self.language
    }
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    fn acknowledgement(&self) -> Graph {
        use crucysian_protocol::push;
        fn unsigned(g: &mut Graph, value: u64) -> NodeId {
            let value = if let Ok(value) = i64::try_from(value) {
                Value::Int(value)
            } else {
                let mut bytes = value.to_le_bytes().to_vec();
                bytes.push(0); // positive Python long, including an unsigned high bit
                Value::Long(bytes)
            };
            push(g, value)
        }
        fn dict(g: &mut Graph, fields: &[(&[u8], NodeId)]) -> NodeId {
            let pairs = fields
                .iter()
                .map(|(name, value)| (push(g, Value::Bytes(name.to_vec())), *value))
                .collect();
            push(g, Value::Dict(pairs))
        }
        let mut graph = Graph {
            root: 0,
            nodes: Vec::with_capacity(26),
        };
        let none = push(&mut graph, Value::None);
        let user = unsigned(&mut graph, self.account.id);
        let roles = unsigned(&mut graph, self.roles.bits());
        let language = push(&mut graph, Value::Bytes(self.language.as_bytes().to_vec()));
        let game_type = push(&mut graph, Value::Int(5));
        let mut fields: Vec<(&[u8], NodeId)> = vec![
            (b"userid", user),
            (b"role", roles),
            (b"languageID", language),
            (b"sessionType", game_type),
            (b"charid", none),
        ];
        if let Some(profile) = &self.profile {
            let user_type = push(
                &mut graph,
                Value::Int(i64::from(
                    profile.effective_user_type(self.enforce_subscriptions),
                )),
            );
            fields.push((b"userType", user_type));
        }
        let initial = dict(&mut graph, &fields);
        let sid = unsigned(&mut graph, self.session_id);
        let client = unsigned(&mut graph, self.client_id);
        // This server distributes no client hotpatches or live Python updates.
        // These represent that explicit policy, not historical update contents.
        let updates = push(&mut graph, Value::List(Vec::new()));
        graph.root = dict(
            &mut graph,
            &[
                (b"sessionID", sid),
                (b"user_clientid", client),
                (b"session_init", initial),
                (b"live_updates", updates),
                (b"client_hash", none),
            ],
        );
        graph
    }
}
impl Drop for LoginSession {
    fn drop(&mut self) {
        {
            drop(
                self.chat
                    .get_mut()
                    .unwrap_or_else(|error| error.into_inner())
                    .take(),
            );
            drop(self.outbound.take());
        }
        drop(self.bound_objects.take());
        // Release the character-control slot before exposing free login
        // capacity, so a racing new admission cannot observe a full owner pool.
        drop(self.character_control.take());
        if let Some(cleanup) = self
            .portrait_cleanup
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            // An in-flight canceled handler can still be running on the bounded
            // worker. The last lease queues cleanup only after that job ends.
            drop(cleanup);
            return;
        }
        self.registry.release(self.session_id, self.account.id);
    }
}

pub struct LoginHost {
    accounts: AccountHandle,
    registry: LoginRegistry,
    marshal_table: Arc<Vec<Vec<u8>>>,
    byte_locale: Option<Arc<ByteCaseTable>>,
    profiles: Option<BlockingWork>,
    game_port: Option<Arc<GamePort>>,
}
impl LoginHost {
    /// A byte-case table must be independently tied to the client's actual C
    /// locale. None deliberately denies byte VIP names; Unicode remains supported.
    pub fn new(
        accounts: AccountHandle,
        registry: LoginRegistry,
        marshal_table: Arc<Vec<Vec<u8>>>,
        byte_locale: Option<Arc<ByteCaseTable>>,
    ) -> Self {
        Self {
            accounts,
            registry,
            marshal_table,
            byte_locale,
            profiles: None,
            game_port: None,
        }
    }
    /// Check which program is at the other end of every connection.
    pub fn with_game_port(mut self, game_port: Arc<GamePort>) -> Self {
        self.game_port = Some(game_port);
        self
    }
    /// Enable actual account-origin/entitlement reads on the shared bounded gate.
    /// Legacy accounts with unknown metadata remain an explicit startup failure.
    pub fn with_account_profiles(mut self, work: BlockingWork) -> Self {
        self.profiles = Some(work);
        self
    }
}
impl HandshakeHost for LoginHost {
    type Session = LoginSession;
    fn admits(&self, local: SocketAddr, peer: SocketAddr) -> HostFuture<'_, bool> {
        match &self.game_port {
            Some(game_port) => Box::pin(game_port.admits(local, peer)),
            None => Box::pin(std::future::ready(Ok(true))),
        }
    }
    fn settings(&self, base: &Settings) -> Result<Settings> {
        let mut settings = base.clone();
        settings.logged_on_users = self.registry.active()?.try_into()?;
        settings.proxy_node_id = self.registry.0.proxy_node_id;
        settings.password_mode = match self.accounts.policy() {
            AccountPolicy::Development => PasswordMode::LegacyHashV0,
            AccountPolicy::Password => PasswordMode::PlaintextV1,
        };
        settings.update_info = UpdateInfo::NoConfiguredUpdate;
        Ok(settings)
    }
    fn verify_vip(&self, _peer: SocketAddr, request: VipRequest) -> HostFuture<'_, bool> {
        Box::pin(async move {
            let actual = if request.was_unicode {
                if request.raw_username.is_some() {
                    return Ok(false);
                }
                crypto_hash_casefold_unicode(&request.username)?
            } else if let (Some(raw), Some(locale)) = (request.raw_username, &self.byte_locale) {
                crypto_hash_casefold_bytes(&raw, locale, &self.marshal_table)?
            } else {
                return Ok(false);
            };
            Ok(actual == request.expected)
        })
    }
    fn authenticate(
        &self,
        peer: SocketAddr,
        request: AccountRequest,
    ) -> HostFuture<'_, std::result::Result<Authenticated<Self::Session>, AccountRefusal>> {
        Box::pin(async move {
            // Development logins (any password, full GM roles) come only from this PC.
            if self.accounts.policy() == AccountPolicy::Development && !peer.ip().is_loopback() {
                return Ok(Err(AccountRefusal::AddressNotAllowed(peer.ip())));
            }
            if request.language.is_empty()
                || request.language.len() > 16
                || !request.language.is_ascii()
            {
                return Err(anyhow!("invalid login language"));
            }
            let language = request.language.clone();
            let account = match self.accounts.authenticate(peer, request).await {
                Ok(Some(account)) => account,
                Ok(None) => return Ok(Err(AccountRefusal::BadCredentials)),
                Err(crate::account_service::AccountError::UnusableUsername) => {
                    return Ok(Err(AccountRefusal::UnusableUsername));
                }
                Err(error) => return Err(error.into()),
            };
            let (storage, account_id) = (self.accounts.authority(), account.id);
            let (profile, access, stored_roles) = if let Some(work) = &self.profiles {
                let (profile, access, roles) = work
                    .submit(move || {
                        Ok::<_, crucysian_storage::Error>((
                            storage.account_profile(account_id)?,
                            storage.account_access(account_id)?,
                            storage.account_roles(account_id)?,
                        ))
                    })?
                    .await??;
                (Some(profile), access, roles)
            } else {
                let (access, roles) = tokio::task::spawn_blocking(move || {
                    Ok::<_, crucysian_storage::Error>((
                        storage.account_access(account_id)?,
                        storage.account_roles(account_id)?,
                    ))
                })
                .await??;
                (None, access, roles)
            };
            let roles = match self.accounts.policy() {
                AccountPolicy::Development => development_game_master(),
                // A password account holds the roles on its record (game masters),
                // or an ordinary player's.
                AccountPolicy::Password => stored_roles
                    .map(|bits| RoleMask::from_bits(bits) | ROLE_LOGIN)
                    .unwrap_or(ROLE_LOGIN | ROLE_PLAYER),
            };
            match access {
                AccountAccess::Active => {}
                AccountAccess::Inactive => return Ok(Err(AccountRefusal::Inactive)),
                AccountAccess::Banned => return Ok(Err(AccountRefusal::Banned)),
            }
            if self.accounts.subscription_policy().enforce_crucible_rules {
                let profile = profile.as_ref().ok_or_else(|| {
                    anyhow!("subscription enforcement requires account profile authority")
                })?;
                if !matches!(
                    profile.user_type,
                    crucysian_storage::account_profile::USER_TYPE_PAID
                        | crucysian_storage::account_profile::USER_TYPE_TRIAL
                ) {
                    return Err(anyhow!("unsupported account entitlement type"));
                }
                if profile.expired_at(crucysian_domain::clock::filetime_now()?) {
                    return Ok(Err(AccountRefusal::InsufficientGameTime));
                }
            }
            self.registry.displace(account.id).await?;
            let session = match self
                .registry
                .register(account, profile, &self.accounts, roles, language, peer)
            {
                Ok(session) => session,
                Err(error) if error.downcast_ref::<LoginFull>().is_some() => {
                    return Ok(Err(AccountRefusal::Full {
                        limit: self.registry.0.capacity,
                    }));
                }
                Err(error) => return Err(error),
            };
            let reply = session.acknowledgement();
            Ok(Ok(Authenticated { reply, session }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        account_service::{AccountLimits, AccountService},
        gps::PasswordEvidence,
    };
    use crucysian_storage::Storage;
    use zeroize::Zeroizing;

    fn request(name: &str, password: &str) -> AccountRequest {
        AccountRequest {
            username: name.into(),
            was_unicode: true,
            raw_username: None,
            password: PasswordEvidence::Plaintext(Zeroizing::new(password.into())),
            language: "EN".into(),
            affiliate_id: 0,
        }
    }
    #[tokio::test]
    async fn real_accounts_back_separate_bounded_sessions_and_policy_does_not_leak() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let storage = Storage::open(temp.path().join("authority.sqlite"), 4)?;
        let peer: SocketAddr = "127.0.0.1:26000".parse()?;
        let limits = AccountLimits {
            workers: 1,
            queue_capacity: 2,
        };
        let accounts =
            AccountService::new(storage.clone(), AccountPolicy::Development, peer, limits)?;
        let registry = LoginRegistry::new(1, 1)?;
        let host = LoginHost::new(
            accounts.handle(),
            registry.clone(),
            Arc::new(Vec::new()),
            None,
        );
        let first = host
            .authenticate(peer, request("pilot", "anything"))
            .await?
            .unwrap();
        let account_id = first.session.account().id;
        let client_id = first.session.client_id();
        assert_eq!(client_id, 10_000_000_001);
        assert!(
            first
                .session
                .roles()
                .contains_all(development_game_master())
        );
        assert_eq!(registry.active()?, 1);
        assert!(
            host.authenticate(peer, request("pilot", "other"))
                .await
                .is_err()
        );
        drop(first);
        assert_eq!(registry.active()?, 0);
        let retry = host
            .authenticate(peer, request("pilot", "other"))
            .await?
            .unwrap();
        assert_eq!(retry.session.account().id, account_id);
        assert!(retry.session.client_id() > client_id);
        drop(retry);
        accounts.shutdown().await?;
        let keyring = Arc::new(crucysian_storage::PepperKeyring::generate()?);
        let accounts = AccountService::new_with_subscription(
            storage.clone(),
            AccountPolicy::Password,
            peer,
            limits,
            crate::account_service::SubscriptionPolicy::default(),
            Some(Arc::clone(&keyring)),
        )?;
        let host = LoginHost::new(
            accounts.handle(),
            registry.clone(),
            Arc::new(Vec::new()),
            None,
        );
        // The development account takes its first password, and only that one after.
        drop(host.authenticate(peer, request("pilot", "anything")).await?.unwrap());
        assert!(matches!(
            host.authenticate(peer, request("pilot", "other")).await?,
            Err(AccountRefusal::BadCredentials)
        ));
        let db = storage.clone();
        tokio::task::spawn_blocking(move || {
            db.create_account(2, "player".into(), "real password".into(), &keyring)
        })
        .await??;
        assert!(
            host.authenticate(peer, request("player", "wrong"))
                .await?
                .is_err()
        );
        let player = host
            .authenticate(peer, request("player", "real password"))
            .await?
            .unwrap();
        assert_eq!(player.session.roles(), ROLE_LOGIN | ROLE_PLAYER);
        assert!(
            !player
                .session
                .roles()
                .contains_any(crucysian_domain::roles::ROLE_ADMIN)
        );
        drop(player);
        accounts.shutdown().await?;
        tokio::task::spawn_blocking(move || storage.shutdown()).await??;
        Ok(())
    }

    #[tokio::test]
    async fn refused_logins_carry_their_reason() -> Result<()> {
        use crucysian_storage::accounts::AccountAccess;
        let temp = tempfile::tempdir()?;
        let storage = Storage::open(temp.path().join("authority.sqlite"), 4)?;
        let peer: SocketAddr = "127.0.0.1:26000".parse()?;
        let accounts = AccountService::new(
            storage.clone(),
            AccountPolicy::Development,
            peer,
            AccountLimits {
                workers: 1,
                queue_capacity: 2,
            },
        )?;
        let host = LoginHost::new(
            accounts.handle(),
            LoginRegistry::new(4, 1)?,
            Arc::new(Vec::new()),
            None,
        );
        let gm = host.authenticate(peer, request("gm", "a")).await?.unwrap();
        let actor = gm.session.account().id;
        drop(host.authenticate(peer, request("pilot", "a")).await?.unwrap());
        let set = |access: AccountAccess| {
            let storage = storage.clone();
            tokio::task::spawn_blocking(move || {
                storage.set_account_access(actor, "pilot".into(), access, "test".into(), 1)
            })
        };
        set(AccountAccess::Banned).await??;
        assert!(matches!(
            host.authenticate(peer, request("pilot", "a")).await?,
            Err(AccountRefusal::Banned)
        ));
        set(AccountAccess::Inactive).await??;
        assert!(matches!(
            host.authenticate(peer, request("pilot", "a")).await?,
            Err(AccountRefusal::Inactive)
        ));
        set(AccountAccess::Active).await??;
        assert!(host.authenticate(peer, request("pilot", "a")).await?.is_ok());
        // Development logins come only from this PC.
        let remote: SocketAddr = "192.0.2.7:26000".parse()?;
        assert!(matches!(
            host.authenticate(remote, request("pilot", "a")).await?,
            Err(AccountRefusal::AddressNotAllowed(address)) if address == remote.ip()
        ));
        drop(gm);
        accounts.shutdown().await?;
        tokio::task::spawn_blocking(move || storage.shutdown()).await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_second_login_displaces_the_accounts_live_session() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let storage = Storage::open(temp.path().join("authority.sqlite"), 4)?;
        let peer: SocketAddr = "127.0.0.1:26000".parse()?;
        let limits = AccountLimits {
            workers: 1,
            queue_capacity: 2,
        };
        let accounts =
            AccountService::new(storage.clone(), AccountPolicy::Development, peer, limits)?;
        let registry = LoginRegistry::new(4, 1)?;
        registry.install_outbound(OutboundHub::new(
            1,
            4,
            Arc::from([]),
            crucysian_protocol::Limits::default(),
        )?)?;
        let host = LoginHost::new(
            accounts.handle(),
            registry.clone(),
            Arc::new(Vec::new()),
            None,
        );
        let first = host.authenticate(peer, request("pilot", "a")).await?.unwrap();
        let account_id = first.session.account().id;
        let other = host.authenticate(peer, request("other", "a")).await?.unwrap();
        let mut old_queue = first.session.outbound_receiver()?.unwrap();
        let other_queue = other.session.outbound_receiver()?.unwrap();
        let (second, closed) = tokio::join!(host.authenticate(peer, request("pilot", "b")), async {
            // The old client's session loop ends on its closed queue and releases it.
            let ended = old_queue.recv().await?.is_none();
            let reason = old_queue.close_reason();
            drop(first);
            Ok::<_, anyhow::Error>((ended, reason))
        });
        assert_eq!(closed?, (true, Some("account logged in from another client")));
        let second = second?.unwrap();
        assert_eq!(second.session.account().id, account_id);
        assert_eq!(registry.active()?, 2);
        // Another account's session is untouched.
        assert!(other_queue.close_reason().is_none());
        drop((second, other_queue, other));
        assert_eq!(registry.active()?, 0);
        accounts.shutdown().await?;
        tokio::task::spawn_blocking(move || storage.shutdown()).await??;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the designated private authority copy with the existing wire fixture"]
    async fn private_login_character_control_tracks_session_lifetime() -> Result<()> {
        use crate::{blocking_work::BlockingWork, service_registry::ReplyCommit};
        use anyhow::Context;
        use rusqlite::{Connection, OpenFlags};
        use std::path::PathBuf;

        let project = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let local = project.join("_local").canonicalize()?;
        let designated = local
            .join("research/customization-private-proof.sqlite")
            .canonicalize()?;
        let requested = PathBuf::from(
            std::env::var_os("CRUCYSIAN_PRIVATE_DB_COPY")
                .context("private database copy required")?,
        )
        .canonicalize()?;
        ensure!(
            requested == designated && requested.starts_with(&local),
            "refusing database other than designated private copy"
        );
        // Check the existing fixture read-only before development authentication;
        // the account service must not create a new identity for this test.
        let readonly = Connection::open_with_flags(&requested, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let version: i64 = readonly.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            version == crucysian_storage::SCHEMA_VERSION,
            "private fixture must already use the current schema"
        );
        let (account, character): (i64,i64) = readonly.query_row(
            "SELECT a.id,c.id FROM accounts a JOIN characters c ON c.account_id=a.id WHERE a.username=?1 AND c.name=?2 COLLATE NOCASE",
            ["wire_fixture","Wire Pilot"], |row| Ok((row.get(0)?,row.get(1)?)),
        )?;
        ensure!(
            account > 0 && character > 0,
            "invalid private fixture identity"
        );
        drop(readonly);

        let storage = Storage::open(&requested, 4)?;
        let peer: SocketAddr = "127.0.0.1:26000".parse()?;
        let accounts = AccountService::new(
            storage.clone(),
            AccountPolicy::Development,
            peer,
            AccountLimits {
                workers: 1,
                queue_capacity: 4,
            },
        )?;
        let registry = LoginRegistry::new(2, 1)?;
        let host = LoginHost::new(
            accounts.handle(),
            registry.clone(),
            Arc::new(Vec::new()),
            None,
        );
        let first = host
            .authenticate(peer, request("wire_fixture", "fixture"))
            .await?
            .context("first login rejected")?;
        let second = host
            .authenticate(peer, request("wire_fixture", "fixture"))
            .await?
            .context("second login rejected")?;
        ensure!(
            first.session.account().id == account as u64
                && second.session.account().id == account as u64,
            "private fixture account mismatch"
        );
        let work = BlockingWork::new(2)?;
        let inspect = storage.clone();
        work.submit(move || -> Result<()> {
            let profile = inspect.character_state_snapshot(account as u64, character as u64)?;
            let page = inspect.inventory_page(
                account as u64,
                character as u64,
                profile.station_id.unwrap(),
                0,
                2,
            )?;
            ensure!(
                page.items.len() == 1 && page.next_after.is_none(),
                "private inventory changed"
            );
            let ship = &page.items[0];
            ensure!(
                ship.item.id == profile.ship_item_id
                    && ship.item.type_id == profile.ship_type_id
                    && ship.flag_id == 4
                    && ship.encoded_singleton == 1
                    && ship.wire_quantity()? == -1,
                "private rookie inventory metadata differs from creation policy"
            );
            ensure!(
                matches!(
                    inspect.inventory_page(
                        account as u64 + 1,
                        character as u64,
                        profile.station_id.unwrap(),
                        0,
                        2
                    ),
                    Err(crucysian_storage::Error::NotFound)
                ),
                "foreign account could read private inventory"
            );
            Ok(())
        })?
        .await??;
        let old_handle = first.session.character_control();
        let reserve = old_handle.clone();
        let pending = work
            .submit(move || reserve.reserve(character as u64))?
            .await??;
        assert!(first.session.selected_character()?.is_none());
        let competing = second.session.character_control();
        let attempt = competing.clone();
        assert!(
            work.submit(move || attempt.reserve(character as u64))?
                .await?
                .is_err()
        );
        Box::new(pending).commit();
        assert_eq!(
            first.session.selected_character()?.unwrap().character_id,
            character as u64
        );
        let inventory_proof = {
            use crate::{
                bound_objects::PendingBoundBatch,
                bulk_publication::{test_client_profile, verify_native_bulk},
                bulk_service::BulkBaseline,
                inventory_descriptor::InventoryDescriptorService,
                inventory_service::{InventoryBinding, InventoryBindingKind, InventoryService},
                static_catalog::InventoryTypeCatalog,
            };
            let prepare_storage = storage.clone();
            let prepare_work = work.clone();
            let client = project.join("../Client");
            let (backend, table) = work
                .submit(move || -> Result<_> {
                    let profile = test_client_profile(&prepare_storage)?;
                    let proof = Arc::new(verify_native_bulk(
                        &prepare_storage,
                        &client,
                        Arc::clone(&profile),
                    )?);
                    let baseline = Arc::new(BulkBaseline::prepare_owned(proof)?);
                    let table = Arc::new(profile.marshal_table());
                    let strings: Arc<[Vec<u8>]> = table.as_ref().clone().into();
                    let descriptor = Arc::new(InventoryDescriptorService::new(
                        Arc::clone(&strings),
                        crucysian_protocol::Limits::default(),
                    )?);
                    let types = Arc::new(InventoryTypeCatalog::prepare(baseline)?);
                    let backend = InventoryService::new(
                        prepare_storage,
                        prepare_work,
                        types,
                        descriptor,
                        strings,
                        crucysian_protocol::Limits::default(),
                        1000,
                    )?;
                    Ok((Arc::new(backend), table))
                })?
                .await??;
            let bound = first.session.bound_objects();
            let manager = Arc::new(SessionBinding::Inventory(InventoryBinding::from_session(
                &first.session,
                InventoryBindingKind::StationManager,
            )?));
            let container = Arc::new(SessionBinding::Inventory(InventoryBinding::from_session(
                &first.session,
                InventoryBindingKind::PersonalHangar,
            )?));
            let first_ref = first
                .session
                .next_bound_reference_id(132_000_000_000_000_000)?;
            let second_ref = first
                .session
                .next_bound_reference_id(132_000_000_000_000_000)?;
            assert!(second_ref > first_ref);
            let batch = PendingBoundBatch::new(vec![
                bound.reserve_new(manager, first_ref)?,
                bound.reserve_new(container, second_ref)?,
            ])?;
            let ids = batch.references().map(|(id, _)| id).collect::<Vec<_>>();
            assert!(bound.lookup(ids[0]).is_err());
            assert!(bound.lookup(ids[1]).is_err());
            Box::new(batch).commit();
            assert_eq!(
                bound.lookup(ids[0])?.inventory()?.kind(),
                InventoryBindingKind::StationManager
            );
            let container = bound.lookup(ids[1])?;
            assert!(second.session.bound_objects().lookup(ids[1]).is_err());
            assert!(
                backend
                    .list(&second.session, container.inventory()?)
                    .await
                    .is_err()
            );
            let rows = backend.list(&first.session, container.inventory()?).await?;
            let Value::NewObj { list, .. } = &rows.nodes[rows.root] else {
                anyhow::bail!("inventory result is not a rowset")
            };
            ensure!(list.len() == 1, "private inventory row count changed");
            let (_, cells) = crucysian_protocol::dbrow_cells(&rows, list[0])?;
            assert_eq!(cells[0], crucysian_protocol::DbCell::Signed(100_000_000));
            assert_eq!(cells[4], crucysian_protocol::DbCell::Signed(4));
            assert_eq!(cells[5], crucysian_protocol::DbCell::Signed(-1));
            assert_eq!(cells[7], crucysian_protocol::DbCell::Signed(6));
            (backend, bound, ids, container, table)
        };
        crate::inventory_service::private_wire::exercise(
            first.session,
            Arc::clone(&inventory_proof.0),
            Arc::clone(&inventory_proof.4),
            work.clone(),
        )
        .await?;
        assert!(inventory_proof.1.lookup(inventory_proof.2[1]).is_err());
        let stale = old_handle.clone();
        assert!(
            work.submit(move || stale.reserve(character as u64))?
                .await?
                .is_err()
        );
        let reserve = competing.clone();
        let pending = work
            .submit(move || reserve.reserve(character as u64))?
            .await??;
        assert!(second.session.selected_character()?.is_none());
        Box::new(pending).commit();
        assert_eq!(
            second.session.selected_character()?.unwrap().character_id,
            character as u64
        );
        {
            assert!(
                inventory_proof
                    .0
                    .list(&second.session, inventory_proof.3.inventory()?)
                    .await
                    .is_err()
            );
            drop(inventory_proof);
        }
        drop(second);
        assert_eq!(registry.active()?, 0);
        drop(competing);
        drop(old_handle);
        drop(host);
        accounts.shutdown().await?;
        tokio::task::spawn_blocking(move || storage.shutdown()).await??;
        Ok(())
    }
}

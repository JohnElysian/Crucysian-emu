//! One session-owned capability namespace for gameplay service objects.
use crate::service_registry::ReplyFuture;
use crate::{
    bound_objects::BoundCacheKey, inventory_service::InventoryBinding, login::LoginSession,
};
use anyhow::{Context, Result, ensure};
use crucysian_protocol::rpc::ObjectRequest;
use crucysian_storage::{CharacterStateSnapshot, Storage};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum BoundServiceKind {
    Inventory,
    Skill,
    Dogma,
    Corporation,
    War,
    StationOffice,
    Reprocessing,
    Ship,
    Aggression,
    JumpClone,
    Insurance,
    Repair,
    Assets,
    Agent,
    Fleet,
    Alliance,
    Trade,
    Offices,
    /// A solar system's remote ballpark (`Moniker('beyonce', solarsystemID)`).
    Ballpark,
}
impl BoundServiceKind {
    pub const ALL: &[Self] = &[
        Self::Ballpark,
        Self::Fleet,
        Self::Alliance,
        Self::Trade,
        Self::Offices,
        Self::Inventory,
        Self::Skill,
        Self::Dogma,
        Self::Corporation,
        Self::War,
        Self::StationOffice,
        Self::Reprocessing,
        Self::Ship,
        Self::Aggression,
        Self::JumpClone,
        Self::Insurance,
        Self::Repair,
        Self::Assets,
        Self::Agent,
    ];
}

pub trait BoundService: Send + Sync + 'static {
    fn call_bound<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a>;
}

pub struct BoundRouter {
    services: BTreeMap<BoundServiceKind, Arc<dyn BoundService>>,
}
impl BoundRouter {
    pub fn new(services: Vec<(BoundServiceKind, Arc<dyn BoundService>)>) -> Result<Self> {
        ensure!(
            !services.is_empty() && services.len() <= BoundServiceKind::ALL.len(),
            "invalid bound service count"
        );
        let mut registered = BTreeMap::new();
        for (kind, service) in services {
            ensure!(
                registered.insert(kind, service).is_none(),
                "duplicate bound service"
            );
        }
        Ok(Self {
            services: registered,
        })
    }
    pub fn contains(&self, kind: BoundServiceKind) -> bool {
        self.services.contains_key(&kind)
    }
    pub fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        binding: &'a SessionBinding,
        request: &'a ObjectRequest,
    ) -> ReplyFuture<'a> {
        match self.services.get(&binding.service_kind()) {
            Some(service) => service.call_bound(session, binding, request),
            None => Box::pin(async { anyhow::bail!("bound service is not installed") }),
        }
    }
}

pub enum SessionBinding {
    Inventory(InventoryBinding),
    Skill(SkillBinding),
    Dogma(DogmaBinding),
    Corporation(CorporationBinding),
    War(WarBinding),
    StationOffice(StationOfficeBinding),
    Reprocessing(ReprocessingBinding),
    Ship(ShipBinding),
    Aggression(AggressionBinding),
    JumpClone(JumpCloneBinding),
    Insurance(InsuranceBinding),
    Repair(RepairBinding),
    Assets(AssetsBinding),
    Agent(AgentBinding),
    Ballpark(BallparkBinding),
    /// A moniker whose key is one number, served by a `rpc::DockedService`.
    Keyed(KeyedBinding),
}
impl SessionBinding {
    fn profile(&self) -> Arc<CharacterStateSnapshot> {
        match self {
            Self::Keyed(binding) => binding.context.profile_arc(),
            Self::Inventory(binding) => binding.profile_arc(),
            Self::Skill(binding) => binding.context.profile_arc(),
            Self::Dogma(binding) => binding.context.profile_arc(),
            Self::Corporation(binding) => binding.context.profile_arc(),
            Self::War(binding) => binding.context.profile_arc(),
            Self::StationOffice(binding) => binding.context.profile_arc(),
            Self::Reprocessing(binding) => binding.context.profile_arc(),
            Self::Ship(binding) => binding.context.profile_arc(),
            Self::Aggression(binding) => binding.context.profile_arc(),
            Self::JumpClone(binding) => binding.context.profile_arc(),
            Self::Insurance(binding) => binding.context.profile_arc(),
            Self::Repair(binding) => binding.context.profile_arc(),
            Self::Assets(binding) => binding.context.profile_arc(),
            Self::Agent(binding) => binding.context.profile_arc(),
            Self::Ballpark(binding) => binding.context.profile_arc(),
        }
    }
    fn with_profile(&self, profile: Arc<CharacterStateSnapshot>) -> Self {
        let context = SelectedContext::from_profile(Arc::clone(&profile));
        match self {
            Self::Keyed(binding) => Self::Keyed(KeyedBinding {
                context,
                kind: binding.kind,
                key: binding.key,
            }),
            Self::Inventory(binding) => Self::Inventory(binding.rebased(profile)),
            Self::Skill(_) => Self::Skill(SkillBinding { context }),
            Self::Dogma(_) => Self::Dogma(DogmaBinding { context }),
            Self::Corporation(binding) => Self::Corporation(CorporationBinding {
                target: binding.target,
                context,
            }),
            Self::War(_) => Self::War(WarBinding { context }),
            Self::StationOffice(_) => Self::StationOffice(StationOfficeBinding { context }),
            Self::Reprocessing(_) => Self::Reprocessing(ReprocessingBinding { context }),
            Self::Ship(_) => Self::Ship(ShipBinding { context }),
            Self::Aggression(_) => Self::Aggression(AggressionBinding { context }),
            Self::JumpClone(_) => Self::JumpClone(JumpCloneBinding { context }),
            Self::Insurance(_) => Self::Insurance(InsuranceBinding { context }),
            Self::Repair(_) => Self::Repair(RepairBinding { context }),
            Self::Assets(_) => Self::Assets(AssetsBinding { context }),
            Self::Agent(binding) => Self::Agent(AgentBinding {
                context,
                agent_id: binding.agent_id,
            }),
            Self::Ballpark(binding) => Self::Ballpark(BallparkBinding {
                context,
                system_id: binding.system_id,
            }),
        }
    }
    /// The target scopes a moniker to its location, not to the active ship
    /// (00299:399,431), and keeps calling it across a ship change. This returns
    /// the binding against the current selection while the pilot is still in that
    /// place, and None once the moniker belongs to somewhere the pilot has left.
    pub fn for_current_selection(
        self: &Arc<Self>,
        session: &LoginSession,
    ) -> Result<Option<Arc<Self>>> {
        let Some(current) = session.selected_character()? else {
            return Ok(None);
        };
        let held = self.profile();
        if Arc::ptr_eq(&held, &current) {
            return Ok(Some(Arc::clone(self)));
        }
        if held.account_id != current.account_id
            || held.character_id != current.character_id
        {
            return Ok(None);
        }
        // The stock client retains personal inventory/skill monikers across a
        // corporation change (00299:68-87). A capability keyed by the old corporation
        // is revoked, since retargeting it would authorize a different owner; the
        // client rebinds those on its corpid session check (00767:159). corpStationMgr
        // is keyed by station and checks only stationid2 (00767:94), so it follows the
        // pilot and reads their corporation at call time.
        let keyed_by_old_corporation = match self.as_ref() {
            Self::Corporation(_) | Self::War(_) => true,
            Self::Keyed(binding) => binding.key == held.corporation_id as i64,
            _ => false,
        };
        if held.corporation_id != current.corporation_id && keyed_by_old_corporation {
            return Ok(None);
        }
        if self.is_station_scoped()
            && (held.station_id != current.station_id
                || held.solar_system_id != current.solar_system_id)
        {
            return Ok(None);
        }
        Ok(Some(Arc::new(self.with_profile(current))))
    }
    /// Bound to a station by its moniker. The others name the pilot or their
    /// corporation, and the client keeps those across a move (00767:157-159).
    fn is_station_scoped(&self) -> bool {
        !matches!(
            self,
            Self::Skill(_)
                | Self::Corporation(_)
                | Self::War(_)
                | Self::Assets(_)
                | Self::Agent(_)
                | Self::Keyed(_)
        )
    }
    pub fn service_kind(&self) -> BoundServiceKind {
        match self {
            Self::Keyed(binding) => binding.kind,
            Self::Inventory(_) => BoundServiceKind::Inventory,
            Self::Skill(_) => BoundServiceKind::Skill,
            Self::Dogma(_) => BoundServiceKind::Dogma,
            Self::Corporation(_) => BoundServiceKind::Corporation,
            Self::War(_) => BoundServiceKind::War,
            Self::StationOffice(_) => BoundServiceKind::StationOffice,
            Self::Reprocessing(_) => BoundServiceKind::Reprocessing,
            Self::Ship(_) => BoundServiceKind::Ship,
            Self::Aggression(_) => BoundServiceKind::Aggression,
            Self::JumpClone(_) => BoundServiceKind::JumpClone,
            Self::Insurance(_) => BoundServiceKind::Insurance,
            Self::Repair(_) => BoundServiceKind::Repair,
            Self::Assets(_) => BoundServiceKind::Assets,
            Self::Agent(_) => BoundServiceKind::Agent,
            Self::Ballpark(_) => BoundServiceKind::Ballpark,
        }
    }
    pub fn inventory(&self) -> Result<&InventoryBinding> {
        match self {
            Self::Inventory(binding) => Ok(binding),
            _ => anyhow::bail!("bound capability belongs to a different service"),
        }
    }
}

pub struct CorporationBinding {
    /// The corporation this moniker names: the pilot's own, or any other through
    /// `GetCorpRegistryEx` (00767:163).
    pub target: u64,
    pub context: SelectedContext,
}
pub struct StationOfficeBinding {
    pub context: SelectedContext,
}
pub struct ReprocessingBinding {
    pub context: SelectedContext,
}
impl ReprocessingBinding {
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        Ok(Self {
            context: SelectedContext::from_session(session)?,
        })
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        self.context.cache_key(33)
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}
pub struct ShipBinding {
    pub context: SelectedContext,
}
pub struct AggressionBinding {
    pub context: SelectedContext,
}
pub struct InsuranceBinding {
    pub context: SelectedContext,
}
impl InsuranceBinding {
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        Ok(Self {
            context: SelectedContext::from_session(session)?,
        })
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        self.context.cache_key(37)
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}
pub struct RepairBinding {
    pub context: SelectedContext,
}
impl RepairBinding {
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        Ok(Self {
            context: SelectedContext::from_session(session)?,
        })
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        self.context.cache_key(38)
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}
/// The pilot's own assets across all stations, under the target's global
/// inventory moniker on `charMgr`.
pub struct AssetsBinding {
    pub context: SelectedContext,
}
impl AssetsBinding {
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        Ok(Self {
            context: SelectedContext::from_session(session)?,
        })
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        self.context.cache_key(39)
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}
/// A solar system's remote ballpark, bound by a pilot whose ship is in space
/// there (`Moniker('beyonce', solarsystemID)` with session check solarsystemid,
/// 00767:139-142). Scoped to the place: a dock or a jump revokes it.
pub struct BallparkBinding {
    pub context: SelectedContext,
    pub system_id: u64,
}
impl BallparkBinding {
    pub fn from_session(session: &LoginSession, system_id: u64) -> Result<Self> {
        let context = SelectedContext::from_session(session)?;
        ensure!(
            context.profile().is_in_space() && context.profile().solar_system_id == system_id,
            "ballpark bound outside the pilot's solar system"
        );
        Ok(Self { context, system_id })
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        BoundCacheKey::for_item(
            crate::space::BALLPARK_CACHE_KIND,
            self.system_id,
            self.context.profile_arc(),
        )
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}
/// One agent, under the target's `Moniker('agentMgr', agentID)` (00767:154).
pub struct AgentBinding {
    pub context: SelectedContext,
    pub agent_id: u64,
}
impl AgentBinding {
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        BoundCacheKey::for_item(40, self.agent_id, self.context.profile_arc())
    }
}
pub struct KeyedBinding {
    pub context: SelectedContext,
    pub kind: BoundServiceKind,
    pub key: i64,
}
impl KeyedBinding {
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        BoundCacheKey::for_item(
            50 + self.kind as u8,
            self.key as u64,
            self.context.profile_arc(),
        )
    }
}
pub struct JumpCloneBinding {
    pub context: SelectedContext,
}
impl JumpCloneBinding {
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        Ok(Self {
            context: SelectedContext::from_session(session)?,
        })
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        self.context.cache_key(36)
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}
impl AggressionBinding {
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        Ok(Self {
            context: SelectedContext::from_session(session)?,
        })
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        self.context.cache_key(35)
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}
impl ShipBinding {
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        Ok(Self {
            context: SelectedContext::from_session(session)?,
        })
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        self.context.cache_key(34)
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}
impl StationOfficeBinding {
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        Ok(Self {
            context: SelectedContext::from_session(session)?,
        })
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        self.context.cache_key(32)
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}
impl CorporationBinding {
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        let context = SelectedContext::from_session(session)?;
        Ok(Self {
            target: context.profile().corporation_id,
            context,
        })
    }
    pub fn corporation_id(&self) -> u64 {
        self.target
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        BoundCacheKey::for_item(30, self.target, self.context.profile_arc())
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}
/// This bounded adapter supports the selected NPC corporation, whose known
/// no-alliance affiliation is rechecked in SQLite before every use.
pub struct WarBinding {
    pub context: SelectedContext,
}
impl WarBinding {
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        Ok(Self {
            context: SelectedContext::from_session(session)?,
        })
    }
    pub fn owner_id(&self) -> u64 {
        self.context.profile().corporation_id
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        self.context.cache_key(31)
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}

/// Target `const.groupStation` and `const.groupSolarSystem`.
pub(crate) const GROUP_STATION: i64 = 15;
pub(crate) const GROUP_SOLAR_SYSTEM: i64 = 5;
/// The bind parameters of a moniker scoped to where the pilot is
/// (GetLocationBindParams, 00767:8-16): (stationID, groupStation) docked,
/// (solarsystemID, groupSolarSystem) in space. dogmaIM, invbroker and skillMgr use it.
pub(crate) fn location_bind_params(profile: &CharacterStateSnapshot) -> Result<(i64, i64)> {
    Ok(match profile.station_id {
        Some(station) => (i64::try_from(station)?, GROUP_STATION),
        None => (i64::try_from(profile.solar_system_id)?, GROUP_SOLAR_SYSTEM),
    })
}

/// Retains an exact selected generation, not an independently mutable profile.
#[derive(Clone)]
pub struct SelectedContext {
    profile: Arc<CharacterStateSnapshot>,
}
impl SelectedContext {
    pub(crate) fn from_profile(profile: Arc<CharacterStateSnapshot>) -> Self {
        Self { profile }
    }
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        let profile = session
            .selected_character()?
            .context("no selected character")?;
        ensure!(
            profile.account_id == session.account().id,
            "selected authority mismatch"
        );
        Ok(Self { profile })
    }
    pub fn profile(&self) -> &CharacterStateSnapshot {
        &self.profile
    }
    pub fn profile_arc(&self) -> Arc<CharacterStateSnapshot> {
        Arc::clone(&self.profile)
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        ensure!(session.uses_storage(storage), "bound authority mismatch");
        let current = session
            .selected_character()?
            .context("no selected character")?;
        ensure!(
            Arc::ptr_eq(&current, &self.profile) && current.account_id == session.account().id,
            "bound selection is no longer current"
        );
        Ok(())
    }
    fn cache_key(&self, kind: u8) -> BoundCacheKey {
        BoundCacheKey::new(kind, Arc::clone(&self.profile))
    }
}

pub struct SkillBinding {
    pub context: SelectedContext,
}
impl SkillBinding {
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        Ok(Self {
            context: SelectedContext::from_session(session)?,
        })
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        self.context.cache_key(10)
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}
pub struct DogmaBinding {
    pub context: SelectedContext,
}
impl DogmaBinding {
    pub fn from_session(session: &LoginSession) -> Result<Self> {
        Ok(Self {
            context: SelectedContext::from_session(session)?,
        })
    }
    pub(crate) fn cache_key(&self) -> BoundCacheKey {
        self.context.cache_key(20)
    }
    pub fn validate(&self, session: &LoginSession, storage: &Storage) -> Result<()> {
        self.context.validate(session, storage)
    }
}

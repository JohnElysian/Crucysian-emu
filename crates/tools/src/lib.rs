
use anyhow::{Context, Result, ensure};
pub mod client_profile;
pub use crucysian_domain::limits::{DEFAULT_MAX_SESSIONS, ServerLimits};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    net::{IpAddr, SocketAddr},
    path::Path,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    pub runtime: Runtime,
    pub client: Client,
    pub tools: Tools,
    #[serde(default)]
    pub development: Development,
    #[serde(default)]
    pub station_reports: StationReports,
    #[serde(default)]
    pub station_offices: StationOffices,
    #[serde(default)]
    pub subscriptions: Subscriptions,
    #[serde(default)]
    pub accounts: Accounts,
    #[serde(default)]
    pub market: Market,
    #[serde(default)]
    pub catalogs: Catalogs,
    /// Every capacity limit, in one place.
    #[serde(default)]
    pub limits: ServerLimits,
}
fn default_max_sessions() -> usize {
    DEFAULT_MAX_SESSIONS
}
/// The port the LAN door uses; neither listener may take it.
pub const LAN_PORT: u16 = 26002;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    /// Always on this computer; other PCs come in through the LAN door.
    pub listen: String,
    /// Other PCs on this network may play here.
    #[serde(default)]
    pub lan: bool,
    /// Most players connected at once (connections and every per-session registry).
    #[serde(default = "default_max_sessions")]
    pub max_sessions: usize,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Runtime {
    pub database: String,
    pub simulation_workers: usize,
    pub tick_millis: u64,
    pub idle_system_seconds: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Client {
    pub path: String,
    /// Optional operator-owned mirror of NPC JPEGs, never an upstream URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub npc_portraits: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tools {
    pub listen: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Development {
    pub dev_mode: bool,
    pub starting_station_id: u64,
    pub paid_days: u32,
}
impl Default for Development {
    fn default() -> Self {
        Self {
            dev_mode: false,
            starting_station_id: 60_003_760,
            paid_days: 3650,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StationReports {
    pub recent_days: u16,
    pub max_items: usize,
}
impl Default for StationReports {
    fn default() -> Self {
        Self {
            recent_days: 7,
            max_items: 100,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StationOffices {
    pub npc_capacity: u32,
}
impl Default for StationOffices {
    fn default() -> Self {
        Self { npc_capacity: 24 }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Subscriptions {
    /// Unset: game time is enforced in normal operation and not in development mode.
    pub enforce_crucible_rules: Option<bool>,
    pub normal_trial_days: u32,
}
impl Default for Subscriptions {
    fn default() -> Self {
        Self {
            enforce_crucible_rules: None,
            normal_trial_days: 14,
        }
    }
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Accounts {
    /// While no account holds game master roles, the first account to log in gets
    /// them: how the owner of a new universe becomes its game master.
    pub first_login_game_master: bool,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
#[value(rename_all = "kebab-case")]
pub enum MarketSeed {
    #[default]
    Npc,
    EveryItem,
}
impl MarketSeed {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Npc => "npc",
            Self::EveryItem => "every-item",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Market {
    pub seed: MarketSeed,
    /// NPC orders maintain their initial available quantity after filling.
    pub auto_replenish: bool,
}
/// The reviewed Crucible data the server loads at every start. Each file is checked
/// against this client (and its own receipt) before use; a configured file that is
/// missing or does not match stops the start and says why.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Catalogs {
    pub character_creation: Option<String>,
    pub faction_standings: Option<String>,
    pub npc_divisions: Option<String>,
    pub career_agents: Option<String>,
    pub faction_warfare: Option<String>,
    pub epic_arcs: Option<String>,
    pub agent_locations: Option<String>,
    pub dungeons: Option<String>,
    pub certificates: Option<String>,
    pub insurance_prices: Option<String>,
    pub insurance_receipt: Option<String>,
    pub station_undock: Option<String>,
    pub market: Option<String>,
}
impl Catalogs {
    /// Every configured catalog file, in configuration order.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        [
            &self.character_creation,
            &self.faction_standings,
            &self.npc_divisions,
            &self.career_agents,
            &self.faction_warfare,
            &self.epic_arcs,
            &self.agent_locations,
            &self.dungeons,
            &self.certificates,
            &self.insurance_prices,
            &self.insurance_receipt,
            &self.station_undock,
            &self.market,
        ]
        .into_iter()
        .filter_map(|path| path.as_deref())
    }
}
/// The choices Setup offers for a universe, as they take effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct UniverseSettings {
    /// Other PCs on this network may play here.
    pub lan: bool,
    pub dev_mode: bool,
    /// Crucible's trial and paid game time applies.
    pub game_time: bool,
    pub first_login_game_master: bool,
    #[serde(flatten)]
    pub market: Market,
}
impl Config {
    /// Crucible's game-time rules apply unless development mode is on, or the
    /// configuration says otherwise explicitly.
    pub fn enforces_subscriptions(&self) -> bool {
        self.subscriptions
            .enforce_crucible_rules
            .unwrap_or(!self.development.dev_mode)
    }
    pub fn universe_settings(&self) -> UniverseSettings {
        UniverseSettings {
            lan: self.server.lan,
            dev_mode: self.development.dev_mode,
            game_time: self.enforces_subscriptions(),
            first_login_game_master: self.accounts.first_login_game_master,
            market: self.market,
        }
    }
    /// Paths in configuration are relative to the process working directory (the emulator root).
    /// A sibling local.toml, when present, overlays defaults without changing tracked settings.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = read_config(path)
            .with_context(|| format!("Cannot read configuration {}", path.display()))?;
        let mut value: toml::Value = toml::from_str(&text).context("Invalid configuration TOML")?;
        let local = path.with_file_name("local.toml");
        if local != path && local.exists() {
            let overlay: toml::Value = toml::from_str(&read_config(&local)?)
                .context("Invalid local configuration TOML")?;
            merge(&mut value, overlay);
        }
        let config: Self = value.try_into().context("Configuration schema mismatch")?;
        config.validate()?;
        Ok(config)
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(self.server.max_sessions > 0, "server.max_sessions must be at least 1");
        self.limits.validate().map_err(anyhow::Error::msg)?;
        ensure!(
            self.catalogs.insurance_prices.is_some() == self.catalogs.insurance_receipt.is_some(),
            "catalogs.insurance_prices and catalogs.insurance_receipt go together"
        );
        ensure!(
            (1..=36500).contains(&self.development.paid_days)
                && (1..=36500).contains(&self.subscriptions.normal_trial_days),
            "account time must be between 1 and 36500 days"
        );
        ensure!(
            (1..=i32::MAX as u32).contains(&self.station_offices.npc_capacity),
            "station_offices.npc_capacity must be between 1 and 2147483647"
        );
        ensure!(
            (1..=365).contains(&self.station_reports.recent_days),
            "station_reports.recent_days must be between 1 and 365"
        );
        ensure!(
            (1..=1000).contains(&self.station_reports.max_items),
            "station_reports.max_items must be between 1 and 1000"
        );
        ensure!(
            (1..=i64::MAX as u64).contains(&self.development.starting_station_id),
            "development.starting_station_id must be a positive station ID"
        );
        let server: SocketAddr = self
            .server
            .listen
            .parse()
            .context("server.listen must be an IP address and port")?;
        ensure!(
            matches!(server.ip(), IpAddr::V4(ip) if ip.is_loopback()),
            "server.listen must stay on this computer (127.0.0.1). To let other PCs on your network play, turn on LAN in Setup."
        );
        ensure!(
            !(self.development.dev_mode && self.server.lan),
            "Development mode and LAN cannot both be on, because development mode opens every account with any password. Turn one of them off in Setup."
        );
        ensure!(
            server.port() != 0,
            "server.listen needs a fixed nonzero port"
        );
        let tools: SocketAddr = self
            .tools
            .listen
            .parse()
            .context("tools.listen must be an IP address and port")?;
        ensure!(
            matches!(tools.ip(), IpAddr::V4(ip) if ip.is_loopback()),
            "tools.listen must be an IPv4 loopback address"
        );
        ensure!(tools.port() != 0, "tools.listen needs a fixed nonzero port");
        ensure!(
            server.port() != LAN_PORT && tools.port() != LAN_PORT,
            "port {LAN_PORT} is kept for LAN play"
        );
        ensure!(
            !self.runtime.database.trim().is_empty()
                && self.runtime.database.len() <= 4096
                && !self.runtime.database.contains('\0'),
            "runtime.database is empty"
        );
        ensure!(
            (1..=256).contains(&self.runtime.simulation_workers),
            "simulation_workers must be between 1 and 256"
        );
        ensure!(
            (1..=86_400_000).contains(&self.runtime.tick_millis)
                && (1..=315_360_000).contains(&self.runtime.idle_system_seconds),
            "runtime durations are outside supported bounds"
        );
        ensure!(
            !self.client.path.trim().is_empty()
                && self.client.path.len() <= 4096
                && !self.client.path.contains('\0'),
            "client.path is invalid"
        );
        ensure!(self.client.npc_portraits.as_ref().is_none_or(|path|
            !path.trim().is_empty() && path.len() <= 4096 && !path.contains('\0')),
            "client.npc_portraits is invalid");
        Ok(())
    }
}
fn merge(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(base), toml::Value::Table(overlay)) => {
            for (key, value) in overlay {
                if let Some(existing) = base.get_mut(&key) {
                    merge(existing, value);
                } else {
                    base.insert(key, value);
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

/// Update only the client path in the local overlay, preserving other local settings.
pub fn save_client_path(config_path: &Path, client_path: &str) -> Result<()> {
    ensure!(
        !client_path.trim().is_empty() && client_path.len() <= 4096 && !client_path.contains('\0'),
        "Enter a client directory path"
    );
    let (local, mut value) = read_local(config_path)?;
    local_section(&mut value, "client")?.insert("path".into(), client_path.into());
    validate_overlay(config_path, &value)?;
    write_atomically(&local, &toml::to_string_pretty(&value)?)?;
    Ok(())
}

/// Write Setup's universe choices into the local overlay, preserving other local
/// settings. Game time is written only where it differs from what the mode implies.
pub fn save_universe_settings(config_path: &Path, settings: UniverseSettings) -> Result<()> {
    let (local, mut value) = read_local(config_path)?;
    local_section(&mut value, "server")?.insert("lan".into(), settings.lan.into());
    local_section(&mut value, "development")?.insert("dev_mode".into(), settings.dev_mode.into());
    local_section(&mut value, "accounts")?.insert(
        "first_login_game_master".into(),
        settings.first_login_game_master.into(),
    );
    let subscriptions = local_section(&mut value, "subscriptions")?;
    if settings.game_time == !settings.dev_mode {
        subscriptions.remove("enforce_crucible_rules");
    } else {
        subscriptions.insert("enforce_crucible_rules".into(), settings.game_time.into());
    }
    if subscriptions.is_empty() {
        value
            .as_table_mut()
            .context("Local configuration must be a table")?
            .remove("subscriptions");
    }
    let market = local_section(&mut value, "market")?;
    market.insert("seed".into(), settings.market.seed.as_str().into());
    market.insert("auto_replenish".into(), settings.market.auto_replenish.into());
    validate_overlay(config_path, &value)?;
    write_atomically(&local, &toml::to_string_pretty(&value)?)?;
    Ok(())
}

/// The local overlay beside the tracked configuration, or an empty one.
fn read_local(config_path: &Path) -> Result<(std::path::PathBuf, toml::Value)> {
    let local = config_path.with_file_name("local.toml");
    ensure!(
        local != config_path,
        "Pass the tracked default configuration, not local.toml"
    );
    let value = if local.exists() {
        toml::from_str(&read_config(&local)?).context("Invalid local configuration TOML")?
    } else {
        toml::Value::Table(Default::default())
    };
    Ok((local, value))
}

/// One section of the local overlay, created when missing.
fn local_section<'a>(value: &'a mut toml::Value, name: &str) -> Result<&'a mut toml::Table> {
    value
        .as_table_mut()
        .context("Local configuration must be a table")?
        .entry(name)
        .or_insert_with(|| toml::Value::Table(Default::default()))
        .as_table_mut()
        .with_context(|| format!("Local {name} settings must be a table"))
}

/// Clear the client path override, retaining unrelated local settings.
pub fn clear_client_path(config_path: &Path) -> Result<()> {
    let (local, mut value) = read_local(config_path)?;
    if !local.exists() {
        return Ok(());
    }
    let root = value
        .as_table_mut()
        .context("Local configuration must be a table")?;
    if let Some(client) = root.get_mut("client") {
        let table = client
            .as_table_mut()
            .context("Local client setting must be a table")?;
        table.remove("path");
        if table.is_empty() {
            root.remove("client");
        }
    }
    validate_overlay(config_path, &value)?;
    write_atomically(&local, &toml::to_string_pretty(&value)?)?;
    Ok(())
}

/// The most one settings or setup file holds.
const MAX_CONFIG_BYTES: u64 = 1_048_576;
pub(crate) fn read_config(path: &Path) -> Result<String> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_CONFIG_BYTES,
        "Configuration file is too large"
    );
    String::from_utf8(bytes).context("Configuration is not valid UTF-8")
}

/// Write a settings or setup file whole beside its place, then move it in, so a stop
/// midway never leaves a partial file under the real name.
pub fn write_atomically(path: &Path, contents: &str) -> Result<()> {
    ensure!(
        contents.len() as u64 <= MAX_CONFIG_BYTES,
        "{} would be too large",
        path.display()
    );
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce)
        .map_err(|e| anyhow::anyhow!("Cannot create a temporary settings file: {e}"))?;
    let suffix: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("A settings file needs a file name")?;
    let temp = path.with_file_name(format!("{name}.{suffix}.tmp"));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.with_context(|| format!("Cannot safely write {}", path.display()))
}

fn validate_overlay(default_path: &Path, overlay: &toml::Value) -> Result<()> {
    let mut base: toml::Value =
        toml::from_str(&read_config(default_path)?).context("Invalid configuration TOML")?;
    merge(&mut base, overlay.clone());
    let config: Config = base.try_into().context("Configuration schema mismatch")?;
    config.validate()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn directory() -> std::path::PathBuf {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).unwrap();
        let suffix: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = std::env::temp_dir().join(format!("crucysian-tools-test-{suffix}"));
        fs::create_dir(&path).unwrap();
        fs::write(
            path.join("default.toml"),
            include_str!("../../../config/default.toml"),
        )
        .unwrap();
        path
    }
    fn cleanup(path: &Path) {
        for name in ["default.toml", "local.toml"] {
            let file = path.join(name);
            if file.exists() {
                fs::remove_file(file).unwrap();
            }
        }
        fs::remove_dir(path).unwrap();
    }
    #[test]
    fn local_overlay_is_replaced_and_preserves_other_settings() {
        let dir = directory();
        let config = dir.join("default.toml");
        fs::write(dir.join("local.toml"), "[limits]\nwriter_queue = 77\n").unwrap();
        save_client_path(&config, "C:/A path/client").unwrap();
        let loaded = Config::load(&config).unwrap();
        assert_eq!(loaded.client.path, "C:/A path/client");
        assert_eq!(loaded.limits.writer_queue, 77);
        clear_client_path(&config).unwrap();
        let loaded = Config::load(&config).unwrap();
        assert_eq!(loaded.client.path, "../Client");
        assert_eq!(loaded.limits.writer_queue, 77);
        cleanup(&dir);
    }
    #[test]
    fn normal_operation_by_default_and_listeners_only_on_this_computer() {
        let dir = directory();
        let config = dir.join("default.toml");
        let local = dir.join("local.toml");
        let legacy = fs::read_to_string(&config).unwrap();
        fs::write(&config, legacy.split("[development]").next().unwrap()).unwrap();
        let normal = Config::load(&config).unwrap();
        assert!(!normal.development.dev_mode && normal.enforces_subscriptions());
        assert!(!normal.server.lan);
        let load = |overlay: &str| {
            fs::write(&local, overlay).unwrap();
            Config::load(&config).map_err(|error| format!("{error:#}"))
        };
        // No address opens the game to the network, with LAN play on or off.
        for address in ["0.0.0.0:26000", "192.168.1.20:26000", "[::]:26000", "[::1]:26000"] {
            for lan in [false, true] {
                let refused =
                    load(&format!("[server]\nlisten = \"{address}\"\nlan = {lan}\n")).unwrap_err();
                assert!(refused.contains("turn on LAN in Setup"), "{refused}");
            }
        }
        assert!(load("[server]\nlisten = \"127.0.0.1:26002\"\n").is_err());
        assert!(load("[tools]\nlisten = \"127.0.0.1:26002\"\n").is_err());
        assert!(load("[server]\nlan = true\n").unwrap().server.lan);
        assert!(load("[development]\ndev_mode = true\n").is_ok());
        // Development logins (any password opens any account) never meet other PCs.
        let refused = load("[server]\nlan = true\n[development]\ndev_mode = true\n").unwrap_err();
        assert!(refused.contains("LAN"), "{refused}");
        fs::write(&local, "[development]\nunknown = true\n").unwrap();
        assert!(Config::load(&config).is_err());
        cleanup(&dir);
    }
    #[test]
    fn universe_settings_round_trip_through_the_local_overlay() {
        let dir = directory();
        let config = dir.join("default.toml");
        let local = dir.join("local.toml");
        fs::write(&local, "[client]\npath = \"C:/Client\"\n").unwrap();
        let normal = Config::load(&config).unwrap().universe_settings();
        assert_eq!(
            normal,
            UniverseSettings { lan: false, dev_mode: false, game_time: true, first_login_game_master: false, market: Market::default() }
        );
        for settings in [
            UniverseSettings { lan: true, dev_mode: false, game_time: false, first_login_game_master: true, market: Market::default() },
            UniverseSettings { lan: false, dev_mode: true, game_time: false, first_login_game_master: true, market: Market { seed: MarketSeed::EveryItem, auto_replenish: true } },
            UniverseSettings { lan: true, dev_mode: false, game_time: true, first_login_game_master: true, market: Market::default() },
            UniverseSettings { lan: false, dev_mode: false, game_time: true, first_login_game_master: true, market: Market::default() },
        ] {
            save_universe_settings(&config, settings).unwrap();
            let loaded = Config::load(&config).unwrap();
            assert_eq!(loaded.universe_settings(), settings);
            assert_eq!(loaded.client.path, "C:/Client");
        }
        // Game time that follows the mode leaves no override behind.
        assert!(!fs::read_to_string(&local).unwrap().contains("subscriptions"));
        // Development mode together with LAN play is refused and nothing is written.
        fs::write(&local, "[server]\nlan = true\n").unwrap();
        let refused = UniverseSettings { lan: true, dev_mode: true, game_time: false, first_login_game_master: false, market: Market::default() };
        assert!(save_universe_settings(&config, refused).is_err());
        assert_eq!(fs::read_to_string(&local).unwrap(), "[server]\nlan = true\n");
        cleanup(&dir);
    }
    #[test]
    fn invalid_overlay_and_out_of_bounds_values_are_rejected_without_overwrite() {
        let dir = directory();
        let config = dir.join("default.toml");
        let local = dir.join("local.toml");
        let invalid = "[limits]\nwriter_queue = 0\n";
        fs::write(&local, invalid).unwrap();
        assert!(Config::load(&config).is_err());
        assert!(save_client_path(&config, "C:/Client").is_err());
        assert_eq!(fs::read_to_string(&local).unwrap(), invalid);
        fs::write(&local, "[client]\nunknown = true\n").unwrap();
        assert!(Config::load(&config).is_err());
        assert!(save_client_path(&config, "C:/Client").is_err());
        cleanup(&dir);
    }
}

//! One reversible Setup choice, separate from the emulator's configuration.
//! Only a reference to a Windows user-protected secret is written to the settings.
use crate::windows::{self, Host};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};
use zeroize::Zeroizing;

pub const PATH: &str = "config/pilots.json";
pub const HOME: &str = "runtime/pilots";
pub const OWNER: &str = "runtime/pilots/owner.dat";
pub const DEFAULTS: &str = "config/default.toml";

fn enabled_by_default() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub version: u8,
    pub enabled: bool,
    pub count: usize,
    pub always_online: bool,
    pub clustered: bool,
    pub high_sec: bool,
    pub low_sec: bool,
    pub null_sec: bool,
    pub mining: bool,
    pub reprocessing: bool,
    #[serde(default = "enabled_by_default")]
    pub manufacturing: bool,
    // Only a fresh Setup draft offers capital by default. A pre-existing
    // signed choice that predates this option must not authorise payments.
    #[serde(default)]
    pub fund_builders: bool,
    // Existing owners authorised the smaller pool. Expanding it requires
    // a new setup choice, even when startup capital is already enabled.
    #[serde(default)]
    pub expand_industry: bool,
    // Fund projects only after an owner opts into this feature. This is
    // independent of the optional one-time allocation for new accounts.
    #[serde(default)]
    pub pool_shipyards: bool,
    pub hauling: bool,
    pub trading: bool,
    #[serde(default = "enabled_by_default")]
    pub buying: bool,
    #[serde(default = "enabled_by_default")]
    pub selling: bool,
    #[serde(default = "enabled_by_default")]
    pub cooperation: bool,
    #[serde(default = "enabled_by_default")]
    pub looting: bool,
    pub training: bool,
    pub ratting: bool,
    // New setups enable both. Existing hosts opt in to agent contracts
    // independently of belt hunting and ordinary commercial freight.
    #[serde(default)]
    pub security_missions: bool,
    #[serde(default)]
    pub distribution_missions: bool,
    pub salvage: bool,
    pub corporations: bool,
    pub alliances: bool,
    pub local_chat: bool,
    #[serde(default)]
    pub market_chat: bool,
    pub chat_minutes: u32,
    pub pvp: bool,
    pub piracy: bool,
    pub gate_camps: bool,
    // An existing installation retains its earlier scope. New installations
    // start with all in-game professions listed in Setup.
    #[serde(default)]
    pub station_camps: bool,
    #[serde(default)]
    pub ambushes: bool,
    #[serde(default)]
    pub high_sec_raids: bool,
    pub attack_players: bool,
    pub ai: bool,
    pub model: String,
    pub ai_minutes: u32,
    pub daily_cents: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: 1,
            enabled: false,
            count: 0,
            always_online: true,
            clustered: true,
            high_sec: true,
            low_sec: true,
            null_sec: false,
            mining: true,
            reprocessing: true,
            manufacturing: true,
            fund_builders: true,
            expand_industry: true,
            pool_shipyards: true,
            hauling: true,
            trading: true,
            buying: true,
            selling: true,
            cooperation: true,
            looting: true,
            training: true,
            ratting: true,
            security_missions: true,
            distribution_missions: true,
            salvage: true,
            corporations: true,
            alliances: true,
            local_chat: true,
            market_chat: true,
            chat_minutes: 30,
            pvp: true,
            piracy: true,
            gate_camps: true,
            attack_players: true,
            ambushes: true,
            station_camps: true,
            high_sec_raids: true,
            ai: false,
            model: "gpt-6-luna".into(),
            ai_minutes: 15,
            daily_cents: 0,
        }
    }
}

impl Settings {
    pub fn buys(&self) -> bool {
        self.trading && self.buying
    }
    pub fn sells(&self) -> bool {
        self.trading && self.selling
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1,
            "Update Player Bots to open this configuration"
        );
        ensure!(self.count <= 9999, "Choose Automatic or 1–9,999 pilots");
        ensure!(
            self.high_sec || self.low_sec || self.null_sec,
            "Choose at least one part of space"
        );
        ensure!(
            self.mining
                || self.reprocessing
                || self.manufacturing
                || self.hauling
                || self.trading
                || self.training
                || self.ratting
                || self.security_missions
                || self.distribution_missions
                || self.salvage
                || self.looting
                || self.pvp,
            "Choose at least one activity"
        );
        ensure!(
            !self.trading || self.buying || self.selling,
            "Enable buying or selling to use the market"
        );
        ensure!(
            self.pvp
                || !(self.piracy
                    || self.gate_camps
                    || self.attack_players
                    || self.station_camps
                    || self.ambushes
                    || self.high_sec_raids),
            "Enable PvP to use its other options"
        );
        ensure!(
            (1..=1440).contains(&self.chat_minutes) && (1..=1440).contains(&self.ai_minutes),
            "Intervals must be 1–1,440 minutes"
        );
        ensure!(
            self.daily_cents <= 100000 && (!self.ai || self.daily_cents > 0),
            "Paid decisions need a daily budget from $0.01 to $1,000"
        );
        self.rates()?;
        if self.ai {
            ensure!(
                u64::from(self.daily_cents) >= crate::advisor::minimum_cents(self)?,
                "Increase the daily limit to cover at least one request with this model"
            );
        }
        Ok(())
    }

    /// Nano-USD per token for standard short text, no tools or discounts.
    /// https://developers.openai.com/api/docs/pricing (16 December 2026).
    pub fn rates(&self) -> Result<(u64, u64)> {
        Ok(match self.model.as_str() {
            "gpt-6-luna" => (100, 500),
            "gpt-6.1-terra" => (1000, 5000),
            "gpt-6.2-sol" => (2000, 10000),
            "gpt-6.3-astra" => (8000, 40000),
            _ => bail!("Select a model with known pricing"),
        })
    }
}

#[derive(Serialize, Deserialize, Default, PartialEq, Eq, Clone)]
#[serde(deny_unknown_fields)]
pub struct Installed {
    pub settings: Settings,
    pub program_sha256: String,
    pub key_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    settings: Settings,
    protected_key: Option<String>,
    #[serde(default)]
    remove_key: bool,
}

pub fn now() -> u64 {
    crucysian_domain::clock::calendar()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn hex(bytes: &[u8]) -> String {
    base16ct::lower::encode_string(bytes)
}
pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)?;
    Ok(bytes)
}
pub fn bounded(path: impl AsRef<Path>, limit: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    File::open(path)?
        .take((limit + 1) as u64)
        .read_to_end(&mut buf)?;
    ensure!(buf.len() <= limit, "File too large");
    Ok(buf)
}
pub fn atomic(path: impl AsRef<Path>, bytes: &[u8]) -> Result<()> {
    let path = path.as_ref();
    let tmp = path.with_extension(format!("{}.pending", hex(&random::<8>()?)));
    let mut f = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
    let result = (|| -> Result<()> {
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path).with_context(|| format!("Could not save {}", path.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
pub fn lock(name: &str) -> Result<File> {
    fs::create_dir_all(HOME)?;
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(Path::new(HOME).join(name))?;
    f.try_lock()
        .map_err(|_| anyhow::anyhow!("Another Player Bots process is already doing this"))?;
    Ok(f)
}
pub fn owner(create: bool) -> Result<Zeroizing<Vec<u8>>> {
    if !Path::new(OWNER).try_exists()? && create {
        let s = Zeroizing::new(random::<32>()?);
        atomic(OWNER, &windows::protect(s.as_ref())?)?;
    }
    let s = windows::open_seed(&bounded(OWNER, 4096).context("Open Setup as the owner first")?)?;
    ensure!(s.len() == 32, "Damaged owner record");
    Ok(s)
}

fn key_path(id: &str) -> Result<PathBuf> {
    ensure!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid key reference"
    );
    Ok(Path::new(HOME).join(format!("api-{id}.dat")))
}
fn valid_key(bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let k = windows::unprotect(bytes)?;
    ensure!(
        (12..=1024).contains(&k.len()) && k.iter().all(u8::is_ascii_graphic),
        "Enter a valid API key"
    );
    Ok(k)
}

pub fn digest() -> Result<String> {
    digest_file(&std::env::current_exe()?)
}

pub(crate) fn digest_file(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let mut sha = Sha256::new();
    let mut buf = [0; 32768];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
    }
    Ok(hex(&sha.finalize()))
}

impl Installed {
    pub fn load() -> Result<Self> {
        if !Path::new(PATH).try_exists()? {
            return Ok(Self::default());
        }
        let saved: Self = serde_json::from_slice(&bounded(PATH, 16384)?).map_err(|_| {
            anyhow::anyhow!("Cannot read config/pilots.json. The original file has been kept.")
        })?;
        saved.settings.validate()?;
        if let Some(id) = &saved.key_id {
            key_path(id)?;
        }
        Ok(saved)
    }
    pub fn api_key(&self) -> Result<Option<Zeroizing<Vec<u8>>>> {
        self.key_id
            .as_deref()
            .map(|id| valid_key(&bounded(key_path(id)?, 8192)?))
            .transpose()
    }
}

fn snapshot(installed: &Installed) -> Result<Value> {
    let host = Host::now()?;
    let live = crate::ipc::summary();
    let online = live.as_ref().map_or(0, |v| v.online);
    let mut sizing = host;
    sizing.available_mib =
        crate::capacity::sizing_memory(host.available_mib, host.ram_mib, live.as_ref());
    let (count, measured) = crate::capacity::recommend(&sizing, &installed.settings);
    Ok(
        json!({"settings":installed.settings,"has_key":installed.api_key().ok().flatten().is_some(),
        "estimates":crate::capacity::estimates(&sizing),"motion_sample":crate::capacity::speed(),
        "recommended":count,"measured":measured,"hardware":host.label(),
        "seek_penalty":host.seek_penalty,
        "pilot_limit":crate::capacity::server_limit(),
        "running":live.is_some(),"online":online,
        "needs_approval":installed.settings.enabled && installed.program_sha256!=digest()?}),
    )
}
pub fn describe() -> Result<()> {
    println!("{}", snapshot(&Installed::load()?)?);
    Ok(())
}
pub fn configure() -> Result<()> {
    let mut input = Vec::new();
    std::io::stdin()
        .lock()
        .take(32769)
        .read_to_end(&mut input)?;
    ensure!(input.len() <= 32768, "Setup choices too large");
    let draft: Draft =
        serde_json::from_slice(input.strip_prefix(&[239, 187, 191]).unwrap_or(&input))
            .map_err(|_| anyhow::anyhow!("Check the format of your Player Bots settings"))?;
    draft.settings.validate()?;
    if draft.settings.enabled {
        let config = crucysian_tools::Config::load(DEFAULTS)?;
        ensure!(
            !config.development.dev_mode,
            "Turn off Development mode before enabling Player Bots"
        );
        let limit = crate::capacity::roster_limit(config.server.max_sessions);
        ensure!(
            limit > 0,
            "Allow at least two sessions to enable Player Bots"
        );
        ensure!(
            draft.settings.count <= limit,
            "Leave a connection for the owner"
        );
    }
    let _lock = lock("configure.lock")?;
    let old = Installed::load()?;
    owner(true)?;
    ensure!(
        !draft.remove_key || draft.protected_key.is_none(),
        "Choose whether to replace or remove the key"
    );
    let mut key_id = if draft.remove_key {
        None
    } else {
        old.key_id.clone()
    };
    let mut new_blob = None;
    if let Some(encoded) = draft.protected_key {
        let data = windows::decode_envelope(&encoded)?;
        valid_key(&data)?;
        let id = hex(&random::<16>()?);
        new_blob = Some((key_path(&id)?, data));
        key_id = Some(id);
    }
    let new = Installed {
        settings: draft.settings,
        program_sha256: digest()?,
        key_id,
    };
    if new.settings.ai && new_blob.is_none() {
        ensure!(
            new.api_key()?.is_some(),
            "Enter an API key or turn off paid decisions"
        );
    }
    let data = serde_json::to_vec_pretty(&new)?;
    if let Some((path, blob)) = &new_blob {
        atomic(path, blob)?;
    }
    if let Err(e) = atomic(PATH, &data) {
        if let Some((path, _)) = &new_blob {
            let _ = fs::remove_file(path);
        }
        return Err(e);
    }
    if old.key_id != new.key_id
        && let Some(id) = old.key_id
    {
        let _ = fs::remove_file(key_path(&id)?);
    }
    println!("{}", snapshot(&new)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn safe_before_opt_in_and_no_hidden_paid_calls() {
        let mut s = Settings::default();
        assert!(s.validate().is_ok() && !s.enabled && s.always_online && !s.ai);
        assert!(s.fund_builders && s.expand_industry && s.pool_shipyards);
        let mut legacy = serde_json::to_value(&s).unwrap();
        legacy.as_object_mut().unwrap().remove("expand_industry");
        legacy.as_object_mut().unwrap().remove("pool_shipyards");
        let saved: Settings = serde_json::from_value(legacy.clone()).unwrap();
        assert!(saved.fund_builders && !saved.expand_industry && !saved.pool_shipyards);
        legacy.as_object_mut().unwrap().remove("fund_builders");
        assert!(
            !serde_json::from_value::<Settings>(legacy)
                .unwrap()
                .fund_builders
        );
        assert!(
            s.pvp
                && s.gate_camps
                && s.station_camps
                && s.ambushes
                && s.attack_players
                && s.high_sec_raids
        );
        s.ai = true;
        assert!(s.validate().is_err());
        s.daily_cents = 1;
        assert!(s.validate().is_ok());
        s.model = "unknown".into();
        assert!(s.validate().is_err());
        assert!(key_path("../anything").is_err());
    }
    #[test]
    fn partial_or_conflicting_drafts_are_rejected() {
        let mut s = Settings::default();
        let mut j = serde_json::to_value(&s).unwrap();
        j.as_object_mut().unwrap().remove("attack_players");
        assert!(serde_json::from_value::<Settings>(j).is_err());
        s.pvp = false;
        assert!(s.validate().is_err());
        s.pvp = true;
        s.high_sec = false;
        s.low_sec = false;
        assert!(s.validate().is_err());
        s.low_sec = true;
        assert!(s.validate().is_ok());
        s.buying = false;
        s.selling = false;
        assert!(s.validate().is_err());
        s.trading = false;
        assert!(s.validate().is_ok());
        assert!(!s.buys() && !s.sells());
    }
    #[test]
    fn replace_is_complete_and_consecutive() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let p = temp.path().join("новый файл");
        atomic(&p, b"test")?;
        atomic(&p, b"new")?;
        assert_eq!(bounded(p, 3)?, b"new");
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }
}

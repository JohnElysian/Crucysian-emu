//! Who may reach the game's own port. The game listens on this PC only, so what is
//! left to keep out is a program here that carries a stranger's connection in from
//! the internet (a tunnel such as ngrok, playit or ssh). Only EVE itself,
//! this server's own LAN door, or the local Pilots program the owner enabled in Setup.
use anyhow::{Context, Result};
use std::{
    collections::HashSet,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Programs named in the log before it goes quiet: one line each, however often
/// they try.
const REFUSALS_LOGGED: usize = 32;

/// What this PC says about a connection to the game port.
pub trait Callers: Send + Sync + 'static {
    /// The LAN door's own connection, carrying a pilot at another PC. Never blocks.
    fn is_lan(&self, peer: SocketAddr) -> bool;
    /// The program at the other end of a connection from this PC. May block.
    fn program(&self, local: SocketAddr, peer: SocketAddr) -> Result<PathBuf>;
    /// It is the real Crucible client. May block.
    fn is_eve(&self, program: &Path) -> bool;
}

pub struct GamePort {
    callers: Box<dyn Callers>,
    refused: Mutex<HashSet<PathBuf>>,
}
impl GamePort {
    pub fn new(callers: impl Callers) -> Arc<Self> {
        Arc::new(Self {
            callers: Box::new(callers),
            refused: Mutex::default(),
        })
    }
    /// Whether this connection may start a login. The lookup runs on a blocking
    /// worker, so it holds up neither the accept loop nor other pilots.
    pub async fn admits(self: &Arc<Self>, local: SocketAddr, peer: SocketAddr) -> Result<bool> {
        if self.callers.is_lan(peer) {
            return Ok(true);
        }
        let port = Arc::clone(self);
        tokio::task::spawn_blocking(move || port.may_connect(local, peer))
            .await
            .context("game port check failed")
    }
    fn may_connect(&self, local: SocketAddr, peer: SocketAddr) -> bool {
        // A program that hung up before it was looked up needs no answer.
        let Ok(program) = self.callers.program(local, peer) else {
            return false;
        };
        let admitted = self.callers.is_eve(&program)
            || is_benchmark(&program)
            || (local.ip().is_loopback()
                && peer.ip().is_loopback()
                && program.ends_with("crucysian-pilots.exe")
                && std::env::current_exe().is_ok_and(|server| {
                    installed_pilots(&program, &server, Path::new("config/pilots.json"))
                        .unwrap_or(false)
                }));
        if !admitted {
            self.log_refusal(program);
        }
        admitted
    }
    fn log_refusal(&self, program: PathBuf) {
        let mut refused = self.refused.lock().unwrap_or_else(|e| e.into_inner());
        if refused.len() < REFUSALS_LOGGED && !refused.contains(&program) {
            eprintln!(
                "refused a connection to the game from {}: this program is not an enabled client",
                program.display()
            );
            refused.insert(program);
        }
    }
}

/// Setup records the digest of the exact companion it enables. This only admits a
/// local program to the login screen. It still has to log in like any other player.
fn installed_pilots(program: &Path, server: &Path, settings: &Path) -> Result<bool> {
    use serde::Deserialize;
    use sha2::{Digest, Sha256};
    use std::io::Read;
    #[derive(Deserialize)]
    struct Choice {
        settings: Switch,
        program_sha256: String,
    }
    #[derive(Deserialize)]
    struct Switch {
        version: u8,
        enabled: bool,
    }
    let program = program.canonicalize()?;
    if program != server.canonicalize()?.with_file_name("crucysian-pilots.exe") {
        return Ok(false);
    }
    let mut bytes = Vec::new();
    std::fs::File::open(settings)?.take(16385).read_to_end(&mut bytes)?;
    if bytes.len() > 16384 {
        return Ok(false);
    }
    let choice: Choice = serde_json::from_slice(&bytes)?;
    if choice.settings.version != 1 || !choice.settings.enabled {
        return Ok(false);
    }
    // A login wave can open thousands of connections. Windows holds the running
    // image open. Recheck its identity on a replacement and the opt-in on every call.
    static IMAGE: Mutex<Option<(PathBuf, std::time::SystemTime, u64, String)>> = Mutex::new(None);
    let mut file = std::fs::File::open(&program)?;
    let metadata = file.metadata()?;
    let modified = metadata.modified()?;
    let mut image = IMAGE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((path, time, size, digest)) = &*image
        && path == &program && *time == modified && *size == metadata.len()
    {
        return Ok(digest == &choice.program_sha256);
    }
    let mut hash = Sha256::new();
    let mut block = [0_u8; 32768];
    loop {
        let n = file.read(&mut block)?;
        if n == 0 { break; }
        hash.update(&block[..n]);
    }
    let digest = base16ct::lower::encode_string(&hash.finalize());
    let accepted = digest == choice.program_sha256;
    *image = Some((program, modified, metadata.len(), digest));
    Ok(accepted)
}

/// The login benchmarks, in a developer's own copy only (see build.rs): the programs
/// given to players hold no such exception.
fn is_benchmark(program: &Path) -> bool {
    cfg!(developer_copy)
        && std::env::current_exe().is_ok_and(|server| benchmark_beside(program, &server))
}
/// One of the benchmarks built beside the server.
fn benchmark_beside(program: &Path, server: &Path) -> bool {
    const BENCHMARKS: [&str; 2] = ["login_rush.exe", "gps_probe.exe"];
    let (Ok(program), Ok(server)) = (program.canonicalize(), server.canonicalize()) else {
        return false;
    };
    program.parent() == server.parent()
        && program.file_name().is_some_and(|name| {
            BENCHMARKS.iter().any(|benchmark| name.eq_ignore_ascii_case(benchmark))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A PC where each peer port is one program: 1 EVE, 2 a tunnel, 3 hung up, 4 the
    /// LAN door.
    #[derive(Default)]
    struct Pc(Arc<AtomicUsize>);
    impl Callers for Pc {
        fn is_lan(&self, peer: SocketAddr) -> bool {
            peer.port() == 4
        }
        fn program(&self, _: SocketAddr, peer: SocketAddr) -> Result<PathBuf> {
            self.0.fetch_add(1, Ordering::Relaxed);
            match peer.port() {
                1 => Ok("C:/EVE/bin/ExeFile.exe".into()),
                2 => Ok("C:/tools/tunnel.exe".into()),
                _ => anyhow::bail!("gone"),
            }
        }
        fn is_eve(&self, program: &Path) -> bool {
            program.ends_with("ExeFile.exe")
        }
    }

    #[tokio::test]
    async fn only_eve_and_the_lan_door_may_connect() {
        let lookups = Arc::new(AtomicUsize::new(0));
        let port = GamePort::new(Pc(Arc::clone(&lookups)));
        let local = "127.0.0.1:26000".parse().unwrap();
        let admits = |peer: u16| {
            let port = Arc::clone(&port);
            async move {
                let peer = SocketAddr::from(([127, 0, 0, 1], peer));
                port.admits(local, peer).await.unwrap()
            }
        };
        assert!(admits(1).await);
        assert!(!admits(2).await);
        assert!(!admits(3).await);
        assert_eq!(lookups.load(Ordering::Relaxed), 3);
        // The door's connections are known by their port; nothing is looked up.
        assert!(admits(4).await);
        assert_eq!(lookups.load(Ordering::Relaxed), 3);
        // However often the tunnel tries, it is logged once.
        assert!(!admits(2).await);
        assert_eq!(port.refused.lock().unwrap().len(), 1);
    }
    #[test]
    fn pilots_require_an_explicit_opt_in_and_the_installed_build() -> Result<()> {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let server = dir.path().join("crucysian-server.exe");
        let program = dir.path().join("crucysian-pilots.exe");
        let outside = other.path().join("crucysian-pilots.exe");
        let settings = dir.path().join("pilots.json");
        for path in [&server, &program, &outside] {
            std::fs::write(path, b"original")?;
        }
        let save = |enabled| {
            std::fs::write(&settings, serde_json::json!({
                "program_sha256":base16ct::lower::encode_string(&Sha256::digest(b"original")),
                "settings":{"version":1,"enabled":enabled}
            }).to_string())
        };
        assert!(installed_pilots(&program, &server, &settings).is_err());
        save(true)?;
        assert!(installed_pilots(&program, &server, &settings)?);
        assert!(!installed_pilots(&outside, &server, &settings)?);
        save(false)?;
        assert!(!installed_pilots(&program, &server, &settings)?);
        save(true)?;
        std::fs::write(&program, b"changed")?;
        assert!(!installed_pilots(&program, &server, &settings)?);
        Ok(())
    }
    #[test]
    fn a_benchmark_is_only_one_built_beside_the_server() {
        let build = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        for folder in [build.path(), elsewhere.path()] {
            for name in ["crucysian-server.exe", "login_rush.exe", "tunnel.exe"] {
                std::fs::write(folder.join(name), "").unwrap();
            }
        }
        let server = build.path().join("crucysian-server.exe");
        assert!(benchmark_beside(&build.path().join("login_rush.exe"), &server));
        assert!(!benchmark_beside(&build.path().join("tunnel.exe"), &server));
        assert!(!benchmark_beside(&elsewhere.path().join("login_rush.exe"), &server));
        assert!(!benchmark_beside(&build.path().join("gps_probe.exe"), &server));
    }
}

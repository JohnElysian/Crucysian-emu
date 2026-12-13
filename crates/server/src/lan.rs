//! LAN play. The game and web listeners never leave this PC. One door (crates/lan)
//! tells a joining PC's setup that this server is here. With LAN on it also takes
//! connections from other PCs on the same network, proves them and carries them to
//! those listeners; the game port admits nothing else but EVE.
use crate::game_port::{Callers, GamePort};
use anyhow::Result;
use crucysian_lan::{BoundDoor, Door, Identity, OwnPorts, bind_door, is_eve, peer_program};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::watch;

const _: () = assert!(crucysian_lan::PORT == crucysian_tools::LAN_PORT);

/// The connections to this server's own listeners, as Windows sees them.
struct ThisPc(Arc<OwnPorts>);
impl Callers for ThisPc {
    fn is_lan(&self, peer: SocketAddr) -> bool {
        self.0.contains(peer)
    }
    fn program(&self, local: SocketAddr, peer: SocketAddr) -> Result<PathBuf> {
        peer_program(local, peer)
    }
    fn is_eve(&self, program: &Path) -> bool {
        is_eve(program)
    }
}

pub struct Lan {
    own: Arc<OwnPorts>,
    /// Shut only when it could not be opened with LAN off.
    door: Option<(BoundDoor, Arc<Identity>)>,
}
impl Lan {
    /// Opens the door: to the network with `lan`, otherwise to this PC alone. A door
    /// that cannot open stops the start only when other PCs need it. Call inside the
    /// Tokio runtime.
    pub fn open(lan: bool, game: SocketAddr, web: SocketAddr, keys: &Path) -> Result<Self> {
        let opened = Identity::load(keys).and_then(|identity| {
            let name = pc_name();
            Ok((bind_door(Door { lan, game, web, name })?, Arc::new(identity)))
        });
        let door = match opened {
            Err(error) if !lan => {
                eprintln!("lan: {error:#}; a client setup on this PC will not find this server");
                None
            }
            opened => Some(opened?),
        };
        Ok(Self {
            own: Arc::default(),
            door,
        })
    }
    /// The check on every connection to the game, with LAN on or off.
    pub fn game_port(&self) -> Arc<GamePort> {
        GamePort::new(ThisPc(Arc::clone(&self.own)))
    }
    /// Knows a connection to this server's listeners that comes from another PC.
    pub fn from_lan(&self) -> impl Fn(SocketAddr) -> bool + Send + Sync + 'static {
        let own = Arc::clone(&self.own);
        move |peer| own.contains(peer)
    }
    /// Runs until `shutdown`. `pilots` is how many are logged in.
    pub async fn serve(
        self,
        pilots: impl Fn() -> usize + Send + Sync + 'static,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        match self.door {
            Some((door, identity)) => door.serve(identity, pilots, self.own, shutdown).await,
            None => {
                let _ = shutdown.wait_for(|stop| *stop).await;
                Ok(())
            }
        }
    }
}

/// This PC's name on the network, shown to whoever finds the server.
pub fn pc_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Crucysian".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn a_taken_port_never_stops_a_start_with_lan_off() -> Result<()> {
        use rsa::pkcs8::{EncodePrivateKey, LineEnding};
        use crucysian_domain::compatibility::{ARCHIVE_KEY_BITS, NETWORK_KEY_BITS};
        let keys = tempfile::tempdir()?;
        for (name, bits) in [
            ("server", NETWORK_KEY_BITS),
            ("code-signing", ARCHIVE_KEY_BITS),
        ] {
            rsa::PrivateKey::new(&mut getrandom::SysRng, bits)?.write_pkcs8_pem_file(
                keys.path().join(format!("{name}-private-key.pk8.pem")),
                LineEnding::LF,
            )?;
        }
        // Held here, or already by a server running on this PC. (LAN on is not tried:
        // a test listening to the network raises Windows' firewall prompt.)
        let _held = std::net::TcpListener::bind(("127.0.0.1", crucysian_lan::PORT));
        let anywhere = "127.0.0.1:1".parse()?;
        assert!(Lan::open(false, anywhere, anywhere, keys.path())?.door.is_none());
        Ok(())
    }
    #[tokio::test]
    async fn another_program_on_this_pc_is_refused() -> Result<()> {
        // A door that cannot open stops the start only with LAN on.
        let anywhere = "127.0.0.1:1".parse()?;
        assert!(Lan::open(true, anywhere, anywhere, Path::new("no keys here")).is_err());
        let lan = Lan::open(false, anywhere, anywhere, Path::new("no keys here"))?;
        assert!(lan.door.is_none());
        // This test program is not EVE, so the real check turns it away.
        let game_port = lan.game_port();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let _client = TcpStream::connect(listener.local_addr()?).await?;
        let (server, peer) = listener.accept().await?;
        assert_eq!(
            peer_program(server.local_addr()?, peer)?.canonicalize()?,
            std::env::current_exe()?.canonicalize()?
        );
        assert!(!game_port.admits(server.local_addr()?, peer).await?);
        let (stop, shutdown) = watch::channel(false);
        let serving = tokio::spawn(lan.serve(|| 0, shutdown));
        stop.send(true)?;
        tokio::time::timeout(std::time::Duration::from_secs(5), serving).await???;
        Ok(())
    }
}

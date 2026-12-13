//! The server's LAN door: answers "is there a server here?", and carries proven
//! connections to the game and web listeners on 127.0.0.1.
use crate::awake::Awake;
use crate::{
    Channel, HELLO_BYTES, Hello, Identity, Network, ONE_HOP, PORT, Refusal, parse_probe,
    wire::reply,
};
use anyhow::{Context, Result, ensure};
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};
use std::{
    collections::HashSet,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpSocket, TcpStream, UdpSocket},
    sync::{Semaphore, watch},
    task::JoinSet,
    time::timeout,
};

/// Connections through the door at once. Every pilot holds one and opens a few more
/// for a moment (news, portraits).
const CONNECTIONS: usize = 4096;
/// How long a joining PC has to say its hello, and to take the answer.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// A joining PC that was switched off is noticed after about a minute.
const KEEPALIVE: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct Door {
    /// Let other PCs on the local network in; otherwise only this PC.
    pub lan: bool,
    pub game: SocketAddr,
    pub web: SocketAddr,
    /// This PC's name, shown to whoever finds the server.
    pub name: String,
}

/// The local ports of the door's own connections to the game listener, which that
/// listener lets in without asking which program they come from.
#[derive(Default)]
pub struct OwnPorts(Mutex<HashSet<u16>>);
impl OwnPorts {
    pub fn contains(&self, peer: SocketAddr) -> bool {
        peer.ip().is_loopback() && self.lock().contains(&peer.port())
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, HashSet<u16>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn hold(self: &Arc<Self>, port: u16) -> OwnPort {
        self.lock().insert(port);
        OwnPort {
            ports: Arc::clone(self),
            port,
        }
    }
}
struct OwnPort {
    ports: Arc<OwnPorts>,
    port: u16,
}
impl Drop for OwnPort {
    fn drop(&mut self) {
        self.ports.lock().remove(&self.port);
    }
}

/// The door with both its sockets open, so a start can fail before anything serves.
pub struct BoundDoor {
    door: Door,
    tcp: TcpListener,
    udp: UdpSocket,
}

/// Open the door. Call inside the Tokio runtime.
pub fn bind_door(door: Door) -> Result<BoundDoor> {
    bind_door_at(door, PORT)
}
fn bind_door_at(door: Door, port: u16) -> Result<BoundDoor> {
    ensure!(
        door.game.ip().is_loopback() && door.web.ip().is_loopback(),
        "the LAN door only leads to this PC"
    );
    let ip = if door.lan {
        Ipv4Addr::UNSPECIFIED
    } else {
        Ipv4Addr::LOCALHOST
    };
    let open = |kind: Type, protocol: Protocol, port: u16| -> io::Result<Socket> {
        let socket = Socket::new(Domain::IPV4, kind, Some(protocol))?;
        socket.set_ttl_v4(ONE_HOP)?;
        socket.set_nonblocking(true)?;
        socket.bind(&SocketAddr::from((ip, port)).into())?;
        Ok(socket)
    };
    let tcp = open(Type::STREAM, Protocol::TCP, port)
        .and_then(|socket| socket.listen(1024).map(|()| socket))
        .with_context(|| format!("The LAN port {port} is in use by another program"))?;
    let tcp = TcpListener::from_std(tcp.into())?;
    let udp = open(Type::DGRAM, Protocol::UDP, tcp.local_addr()?.port())
        .with_context(|| format!("The LAN port {port} is in use by another program"))?;
    Ok(BoundDoor {
        door,
        tcp,
        udp: UdpSocket::from_std(udp.into())?,
    })
}

/// Who may come in: their connection's two ends, and what they ask for.
type Allowed = fn(SocketAddr, SocketAddr, Channel) -> bool;
/// A neighbour may join. This PC's own EVE needs no door, for it connects to the game
/// itself, which checks that it is EVE; here it may only ask whether the server is up.
fn allowed(local: SocketAddr, peer: SocketAddr, channel: Channel) -> bool {
    Network::now().is_ok_and(|network| network.admits(local, peer))
        && (channel == Channel::Check || !local.ip().is_loopback())
}

impl BoundDoor {
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.tcp.local_addr()?)
    }
    /// Serve until `shutdown`, then end every connection. `pilots` is how many are
    /// logged in, shown to whoever finds the server.
    pub async fn serve(
        self,
        identity: Arc<Identity>,
        pilots: impl Fn() -> usize + Send + Sync + 'static,
        own: Arc<OwnPorts>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        self.serve_to(allowed, identity, pilots, own, shutdown)
            .await
    }
    async fn serve_to(
        self,
        allowed: Allowed,
        identity: Arc<Identity>,
        pilots: impl Fn() -> usize + Send + Sync + 'static,
        own: Arc<OwnPorts>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        let Self { door, tcp, udp } = self;
        let _awake = door.lan.then(Awake::keep);
        let door = Arc::new(door);
        let permits = Arc::new(Semaphore::new(CONNECTIONS));
        let mut tasks = JoinSet::new();
        tasks.spawn(answer(
            udp,
            Arc::clone(&door),
            Arc::clone(&identity),
            pilots,
        ));
        while !*shutdown.borrow() {
            tokio::select! {
                changed = shutdown.changed() => { if changed.is_err() { break; } }
                _ = tasks.join_next(), if tasks.len() > 1 => {}
                accepted = tcp.accept() => {
                    let Ok((stream, peer)) = accepted else {
                        // Windows reports a caller that gave up here; the door stays open.
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        continue;
                    };
                    let permit = Arc::clone(&permits).try_acquire_owned().ok();
                    let (door, identity, own) =
                        (Arc::clone(&door), Arc::clone(&identity), Arc::clone(&own));
                    tasks.spawn(async move {
                        // A failed visit (gone, too slow) ends only itself.
                        let _ = visitor(stream, peer, allowed, &door, &identity, &own, permit.is_some()).await;
                        drop(permit);
                    });
                }
            }
        }
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        Ok(())
    }
}

/// Answers finders. Only a PC that would be let in is told there is a server.
async fn answer(
    udp: UdpSocket,
    door: Arc<Door>,
    identity: Arc<Identity>,
    pilots: impl Fn() -> usize + Send + Sync + 'static,
) {
    let mut packet = [0; 512];
    loop {
        let Ok((length, peer)) = udp.recv_from(&mut packet).await else {
            // A finder that closed its socket shows up here as a reset; carry on.
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        };
        let Some(nonce) = parse_probe(&packet[..length]) else {
            continue;
        };
        let IpAddr::V4(ip) = peer.ip() else { continue };
        let near =
            ip.is_loopback() || (door.lan && Network::now().is_ok_and(|network| network.near(ip)));
        if !near {
            continue;
        }
        if let Ok(packet) = reply(nonce, &identity.card(&door, pilots())) {
            let _ = udp.send_to(&packet, peer).await;
        }
    }
}

async fn visitor(
    mut stream: TcpStream,
    peer: SocketAddr,
    allowed: Allowed,
    door: &Door,
    identity: &Identity,
    own: &Arc<OwnPorts>,
    room: bool,
) -> Result<()> {
    let local = stream.local_addr()?;
    let options = SockRef::from(&stream);
    options.set_ttl_v4(ONE_HOP)?;
    options.set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(KEEPALIVE)
            .with_interval(KEEPALIVE_INTERVAL),
    )?;
    stream.set_nodelay(true)?;
    let mut bytes = [0; HELLO_BYTES];
    timeout(HELLO_TIMEOUT, stream.read_exact(&mut bytes)).await??;
    let hello = match Hello::decode(&bytes) {
        Ok(hello) => hello,
        Err(Some(refusal)) => return refuse(stream, refusal).await,
        Err(None) => return Ok(()),
    };
    let refusal = if !allowed(local, peer, hello.channel) {
        Some(Refusal::NotLocal)
    } else if SocketAddr::V4(hello.from) != peer || SocketAddr::V4(hello.to) != local {
        Some(Refusal::NotDirect)
    } else if hello.server != identity.id() {
        Some(Refusal::OtherServer)
    } else if !room {
        Some(Refusal::Full)
    } else {
        None
    };
    if let Some(refusal) = refusal {
        eprintln!("lan: {} turned away ({refusal:?})", peer.ip());
        return refuse(stream, refusal).await;
    }
    let to = match hello.channel {
        Channel::Check => None,
        Channel::Game => Some(door.game),
        Channel::Web => Some(door.web),
    };
    let mut inner = match to {
        None => None,
        Some(to) => match inward(to, own).await {
            Ok(connected) => Some(connected),
            Err(_) => return refuse(stream, Refusal::Starting).await,
        },
    };
    let mut answer = vec![0];
    answer.extend(identity.sign(&bytes)?);
    timeout(HELLO_TIMEOUT, stream.write_all(&answer)).await??;
    if let Some((inner, _port)) = &mut inner {
        if hello.channel == Channel::Game {
            eprintln!("lan: {} joined", peer.ip());
        }
        copy_bidirectional(&mut stream, inner).await?;
    } else {
        stream.shutdown().await?;
    }
    Ok(())
}
async fn refuse(mut stream: TcpStream, refusal: Refusal) -> Result<()> {
    timeout(HELLO_TIMEOUT, stream.write_all(&[refusal as u8])).await??;
    stream.shutdown().await?;
    Ok(())
}
/// A connection to one of this server's own listeners, known to it as the door's.
async fn inward(to: SocketAddr, own: &Arc<OwnPorts>) -> Result<(TcpStream, OwnPort)> {
    let socket = TcpSocket::new_v4()?;
    socket.bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
    let held = own.hold(socket.local_addr()?.port());
    let stream = timeout(HELLO_TIMEOUT, socket.connect(to)).await??;
    stream.set_nodelay(true)?;
    Ok((stream, held))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SIGNATURE_BYTES, parse_reply, probe, verify_hello, wire::tests::identity};

    async fn join(
        to: SocketAddr,
        server: [u8; 32],
        lie: bool,
        channel: Channel,
    ) -> Result<(TcpStream, [u8; HELLO_BYTES], u8)> {
        let mut stream = TcpStream::connect(to).await?;
        let (SocketAddr::V4(mut from), SocketAddr::V4(to)) = (stream.local_addr()?, to) else {
            anyhow::bail!("IPv4")
        };
        if lie {
            from.set_port(from.port() ^ 1);
        }
        let bytes = Hello {
            channel,
            nonce: [3; 16],
            from,
            to,
            server,
        }
        .encode();
        stream.write_all(&bytes).await?;
        let status = stream.read_u8().await?;
        Ok((stream, bytes, status))
    }

    #[tokio::test]
    async fn the_door_carries_proven_connections_and_refuses_the_rest() -> Result<()> {
        let game = TcpListener::bind("127.0.0.1:0").await?;
        let identity = Arc::new(identity()?);
        let own = Arc::new(OwnPorts::default());
        let door = bind_door_at(
            Door {
                lan: false,
                game: game.local_addr()?,
                web: game.local_addr()?,
                name: "TEST".into(),
            },
            0,
        )?;
        let at = door.local_addr()?;
        assert!(at.ip().is_loopback(), "Local mode is this PC only");
        let (stop, shutdown) = watch::channel(false);
        let serving = tokio::spawn(door.serve_to(
            |_, _, _| true,
            Arc::clone(&identity),
            || 4,
            Arc::clone(&own),
            shutdown,
        ));

        // Found, with the server's own keys.
        let finder = UdpSocket::bind("127.0.0.1:0").await?;
        finder.send_to(&probe([9; 16]), at).await?;
        let mut packet = [0; 2048];
        let (length, _) = timeout(Duration::from_secs(5), finder.recv_from(&mut packet)).await??;
        let card = parse_reply(&packet[..length], [9; 16]).context("no answer")?;
        assert_eq!(
            (card.name.as_str(), card.pilots, card.game),
            ("TEST", 4, game.local_addr()?.port())
        );

        // A proven connection reaches the game listener, which knows it is the door's.
        let (mut client, hello, status) = join(at, identity.id(), false, Channel::Game).await?;
        assert_eq!(status, 0);
        let mut signature = [0; SIGNATURE_BYTES];
        client.read_exact(&mut signature).await?;
        verify_hello(&card, &hello, &signature)?;
        let (mut inside, peer) = game.accept().await?;
        assert!(own.contains(peer));
        client.write_all(b"ping").await?;
        let mut heard = [0; 4];
        inside.read_exact(&mut heard).await?;
        assert_eq!(&heard, b"ping");
        inside.write_all(b"pong").await?;
        client.read_exact(&mut heard).await?;
        assert_eq!(&heard, b"pong");
        // When EVE leaves, so does its connection to the game.
        drop(client);
        assert_eq!(inside.read(&mut heard).await?, 0);
        drop(inside);

        // An address something in between rewrote, and a different server's client.
        let turned_away = join(at, identity.id(), true, Channel::Game).await?.2;
        assert_eq!(turned_away, Refusal::NotDirect as u8);
        let turned_away = join(at, [0; 32], false, Channel::Game).await?.2;
        assert_eq!(turned_away, Refusal::OtherServer as u8);
        // A check proves the server and opens nothing inside.
        assert_eq!(join(at, identity.id(), false, Channel::Check).await?.2, 0);

        stop.send(true)?;
        timeout(Duration::from_secs(5), serving).await???;
        assert!(own.lock().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_program_on_this_pc_only_learns_that_the_server_is_up() -> Result<()> {
        let game = TcpListener::bind("127.0.0.1:0").await?;
        let identity = Arc::new(identity()?);
        let door = bind_door_at(
            Door {
                lan: false,
                game: game.local_addr()?,
                web: game.local_addr()?,
                name: "TEST".into(),
            },
            0,
        )?;
        let at = SocketAddr::from((Ipv4Addr::LOCALHOST, door.local_addr()?.port()));
        let (_stop, shutdown) = watch::channel(false);
        tokio::spawn(door.serve(Arc::clone(&identity), || 0, Arc::default(), shutdown));
        assert_eq!(join(at, identity.id(), false, Channel::Check).await?.2, 0);
        for channel in [Channel::Game, Channel::Web] {
            let turned_away = join(at, identity.id(), false, channel).await?.2;
            assert_eq!(turned_away, Refusal::NotLocal as u8);
        }
        Ok(())
    }
}

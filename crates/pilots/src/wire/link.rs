//! A regular client on this PC only. Discover the public network key from the
//! existing local status service, verify the server and use the stock login.
//! Wire contract: build 360229 and this project's login_rush (b7c62e6).
use super::values::{
    Arg::{self, *},
    LIMITS, Node, Strings, tag,
};
use crate::settings::{hex, random};
use anyhow::{Context, Result, bail, ensure};
use cbc::cipher::{BlockModeDecrypt, BlockModeEncrypt, InnerIvInit, block_padding::Pkcs7};
use crucysian_lan::{
    Channel, Hello, PORT, SIGNATURE_BYTES, ServerCard, parse_reply, probe, verify_hello,
};
use crucysian_protocol::{Graph, decode, unpack_macho};
use crucysian_server::gps::{crypto_hash_bytes, crypto_hash_casefold_unicode};
use hmac::{Hmac, KeyInit, Mac};
use rsa::PublicKey;
use sha2::Sha256;
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpStream, UdpSocket},
    time::timeout,
};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

const BUILD: i64 = 360229;
const MACHO: i64 = 320;
const RELEASE: &str = "EVE-EVE-TRANQUILITY";
const STALL: Duration = Duration::from_secs(45);
// SIMPLEBLOB v2. Both algorithm identifiers are little-endian DWORDs.
fn session_blob(encrypted: &[u8]) -> Vec<u8> {
    use windows_sys::Win32::Security::Cryptography::{CALG_3DES, CALG_RSA_KEYX};
    let mut key = Vec::with_capacity(12 + encrypted.len());
    key.extend_from_slice(&[1, 2, 0, 0]);
    key.extend_from_slice(&CALG_3DES.to_le_bytes());
    key.extend_from_slice(&CALG_RSA_KEYX.to_le_bytes());
    key.extend(encrypted.iter().rev());
    key
}
const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;

pub struct Endpoint {
    addr: SocketAddr,
    pub pid: u32,
    pub id: [u8; 32],
    pub table: Strings,
    public: PublicKey,
    version: [u8; 20],
}
impl Endpoint {
    pub async fn local(config: &crucysian_tools::Config) -> Result<Self> {
        let addr: SocketAddr = config.server.listen.parse()?;
        ensure!(
            addr.ip() == LOCAL && !config.development.dev_mode,
            "Player Bots require this PC’s normal server"
        );
        let pid = server_pid(addr.port()).context("Waiting for the installed server")?;
        let card = timeout(Duration::from_secs(6), local_card())
            .await
            .context("Server is still preparing")??;
        ensure!(
            card.game == addr.port() && server_pid(addr.port()) == Some(pid),
            "The server changed during discovery"
        );
        let table =
            crucysian_tools::client_profile::ClientProfile::read(&config.client_profile_path())?
                .marshal_table();
        let blob = base16ct::lower::decode_vec(card.network_key.as_bytes())
            .map_err(|_| anyhow::anyhow!("Invalid public identity"))?;
        Ok(Self {
            addr,
            pid,
            id: card.id_bytes()?,
            public: card.network_key()?,
            version: crypto_hash_bytes(&blob, &table)?,
            table: Arc::new(table),
        })
    }
    pub fn alive(&self) -> bool {
        server_pid(self.addr.port()) == Some(self.pid)
    }
}
pub fn server_pid(port: u16) -> Option<u32> {
    let (pid, program) = crucysian_lan::listening_program(port)?;
    let expected = std::env::current_exe()
        .ok()?
        .canonicalize()
        .ok()?
        .with_file_name("crucysian-server.exe");
    (program?.canonicalize().ok()? == expected).then_some(pid)
}

async fn local_card() -> Result<ServerCard> {
    let mut buf = [0; 4096];
    let udp = UdpSocket::bind((LOCAL, 0)).await?;
    udp.connect((LOCAL, PORT)).await?;
    let nonce = random()?;
    udp.send(&probe(nonce)).await?;
    let n = udp.recv(&mut buf).await?;
    let card = parse_reply(&buf[..n], nonce).context("Unrecognized server reply")?;
    let mut check = TcpStream::connect((LOCAL, PORT)).await?;
    let (SocketAddr::V4(from), SocketAddr::V4(to)) = (check.local_addr()?, check.peer_addr()?)
    else {
        bail!("Local IPv4 required")
    };
    let hello = Hello {
        channel: Channel::Check,
        nonce: random()?,
        from,
        to,
        server: card.id_bytes()?,
    }
    .encode();
    check.write_all(&hello).await?;
    ensure!(check.read_u8().await? == 0, "Server is not ready");
    let mut signature = [0; SIGNATURE_BYTES];
    check.read_exact(&mut signature).await?;
    verify_hello(&card, &hello, &signature)?;
    Ok(card)
}

/// Each slot owns one distinct account per installation. The random master
/// secret never leaves the Windows owner. No account names or passwords are
/// supplied by players. There is no interface for targeting an existing login.
pub fn account(seed: &[u8], id: &[u8; 32], slot: usize) -> (String, Zeroizing<String>) {
    let derive = |purpose: &[u8]| {
        let mut mac = Hmac::<Sha256>::new_from_slice(seed).expect("HMAC accepts any length");
        mac.update(purpose);
        mac.update(id);
        mac.update(&(slot as u64).to_le_bytes());
        mac.finalize().into_bytes()
    };
    let mut password = derive(b"crucysian-pilots/password/v1");
    let pass = Zeroizing::new(hex(&password));
    password.as_mut_slice().zeroize();
    (
        format!("cp{}", &hex(&derive(b"crucysian-pilots/login/v1"))[..22]),
        pass,
    )
}

#[derive(ZeroizeOnDrop)]
struct Cipher(des::TdesEde3);
impl Cipher {
    fn new(bytes: &[u8; 24]) -> Self {
        Self(des::TdesEde3::new(bytes.into()))
    }
    fn seal(&self, bytes: &[u8]) -> Vec<u8> {
        cbc::Encryptor::inner_iv_init(&self.0, &Default::default())
            .encrypt_padded_vec::<Pkcs7>(bytes)
    }
    fn open(&self, mut frame: Vec<u8>) -> Result<Vec<u8>> {
        let bytes = cbc::Decryptor::inner_iv_init(&self.0, &Default::default())
            .decrypt_padded::<Pkcs7>(&mut frame)
            .map_err(|_| anyhow::anyhow!("Could not read a server frame"))?;
        // read_frame already checked this allocation against LIMITS.
        // A plain marshal message can keep the socket buffer it came in.
        if matches!(bytes.first(), Some(0x7d | 0x7e)) && bytes.len() <= LIMITS.bytes {
            let size = bytes.len();
            frame.truncate(size);
            Ok(frame)
        } else {
            Ok(unpack_macho(bytes, LIMITS.bytes)?)
        }
    }
}

pub struct Link {
    socket: BufReader<TcpStream>,
    cipher: Cipher,
    #[cfg(feature = "day-test")]
    pub(super) last_size: usize,
    pub user: i64,
}
async fn write_frame(stream: &mut TcpStream, bytes: &[u8]) -> Result<()> {
    ensure!(bytes.len() <= LIMITS.bytes, "Oversize command");
    let mut frame = Vec::with_capacity(bytes.len() + 4);
    frame.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    frame.extend_from_slice(bytes);
    timeout(STALL, stream.write_all(&frame))
        .await
        .context("Server write timeout")??;
    Ok(())
}
async fn read_frame(stream: &mut BufReader<TcpStream>) -> Result<Vec<u8>> {
    let size = stream
        .read_u32_le()
        .await
        .context("Disconnected from Crucysian")? as usize;
    ensure!(
        (1..=LIMITS.bytes).contains(&size),
        "Invalid server frame size"
    );
    let mut data = vec![0; size];
    stream.read_exact(&mut data).await?;
    Ok(data)
}
fn root<'a>(g: &'a Graph, t: &'a [Vec<u8>]) -> Node<'a> {
    Node { g, t, id: g.root }
}
fn credentials(challenge: &[u8], name: &str, pass: Option<&str>) -> Result<Zeroizing<Vec<u8>>> {
    let (password, hash) = if let Some(pass) = pass {
        (Text(pass.into()), Nil)
    } else {
        (Nil, Bytes(crypto_hash_casefold_unicode(name)?.to_vec()))
    };
    let data = Tuple(vec![
        Bytes(challenge.to_vec()),
        Dict(vec![
            ("macho_version", I(MACHO)),
            ("boot_version", F(7.31)),
            ("boot_build", I(BUILD)),
            ("boot_codename", tag(RELEASE)),
            ("boot_region", tag("ccp")),
            ("user_name", Text(name.into())),
            ("user_password", password),
            ("user_password_hash", hash),
            ("user_languageid", tag("EN")),
            ("user_affiliateid", I(0)),
        ]),
    ]);
    let mut graph = Graph {
        nodes: vec![],
        root: 0,
    };
    graph.root = data.put(&mut graph);
    let result = crucysian_protocol::encode_legacy(&graph, LIMITS);
    for value in &mut graph.nodes {
        if let crucysian_protocol::Value::Unicode(s) = value {
            s.zeroize();
        }
    }
    Ok(Zeroizing::new(result?))
}
async fn begin(ep: &Endpoint, request: Arg) -> Result<BufReader<TcpStream>> {
    // A burst of loopback logins can collide with a just-closed local
    // port on Windows. Retry only this transient bind error, before even
    // the version exchange. Never replay any part of a login.
    let mut remaining = 2;
    let s = loop {
        match TcpStream::connect(ep.addr).await {
            Err(e) if remaining > 0 && e.kind() == std::io::ErrorKind::AddrInUse => {
                remaining -= 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            result => break result?,
        }
    };
    s.set_nodelay(true)?;
    let mut socket = BufReader::with_capacity(8192, s);
    let g = decode(&read_frame(&mut socket).await?, LIMITS)?;
    let hello = root(&g, &ep.table);
    ensure!(
        hello.index(1).and_then(Node::integer) == Some(MACHO)
            && hello.index(4).and_then(Node::integer) == Some(BUILD),
        "Crucysian build 360229 required"
    );
    let version = Tuple(vec![
        I(170472),
        I(MACHO),
        I(0),
        F(7.31),
        I(BUILD),
        tag("EVE-EVE-TRANQUILITY@ccp"),
    ]);
    write_frame(socket.get_mut(), &version.encode()?).await?;
    write_frame(socket.get_mut(), &request.encode()?).await?;
    Ok(socket)
}

/// A whole population may leave the same channels and stations together.
/// Send EOF first, then keep accepting the server's last writes until its
/// end closes. Dropping the socket with unread data sends a reset on Windows.
async fn finish(
    stream: &mut BufReader<impl AsyncRead + AsyncWrite + Unpin>,
) -> std::io::Result<()> {
    stream.get_mut().shutdown().await?;
    loop {
        let n = stream.fill_buf().await?.len();
        if n == 0 {
            return Ok(());
        }
        stream.consume(n);
    }
}

impl Link {
    pub(super) async fn leave(&mut self) {
        let _ = timeout(Duration::from_secs(6), finish(&mut self.socket)).await;
    }
    pub async fn login(
        ep: &Endpoint,
        seed: &[u8],
        pool: &crate::provision::Roster,
        slot: usize,
    ) -> Result<Self> {
        let expected = pool
            .accounts
            .get(slot.checked_sub(1).context("Invalid pilot number")?)
            .context("Pilot was not enrolled")?;
        let (name, pass) = account(seed, &pool.namespace, slot);
        let link = timeout(STALL, Self::open(ep, &name, &pass))
            .await
            .context("Login timed out")??;
        ensure!(
            link.user == *expected,
            "This account is outside the prepared roster"
        );
        Ok(link)
    }
    async fn open(ep: &Endpoint, name: &str, pass: &str) -> Result<Self> {
        {
            let mut queue = begin(ep, Tuple(vec![Nil, tag("QC")])).await?;
            let _position = read_frame(&mut queue).await?;
        }
        let mut socket = begin(
            ep,
            Tuple(vec![
                Nil,
                tag("VK"),
                Bytes(crypto_hash_casefold_unicode(name)?.to_vec()),
            ]),
        )
        .await?;
        let (cipher, key) = {
            let bytes = Zeroizing::new(random::<24>()?);
            let key = session_blob(&ep.public.pkcs1v15_encrypt(&*bytes)?);
            (Cipher::new(&bytes), key)
        };
        let context = Tuple(vec![
            Bytes(ep.version.to_vec()),
            Dict(vec![("crypting_sessionkey", Bytes(key))]),
        ]);
        write_frame(socket.get_mut(), &context.encode()?).await?;
        let accepted = decode(&read_frame(&mut socket).await?, LIMITS)?;
        ensure!(
            root(&accepted, &ep.table).bytes() == Some(b"OK CC"),
            "Could not negotiate an encrypted session"
        );
        let challenge = random::<64>()?;
        let mut link = Self {
            socket,
            cipher,
            #[cfg(feature = "day-test")]
            last_size: 0,
            user: 0,
        };
        link.send(&credentials(&challenge, name, None)?).await?;
        let mode = link.read().await?;
        ensure!(
            root(&mode, &ep.table).integer() == Some(1),
            "Only normal password accounts are allowed"
        );
        link.send(&credentials(&challenge, name, Some(pass))?)
            .await?;
        let answer = link.read().await.context("Server declined this pilot")?;
        let issued = root(&answer, &ep.table)
            .index(0)
            .and_then(Node::bytes)
            .context("No server challenge")?;
        let proof = crypto_hash_bytes(issued, &ep.table)?;
        link.send(&Tuple(vec![Bytes(proof.to_vec()), Bytes(vec![]), I(MACHO)]).encode()?)
            .await?;
        let auth = link
            .read()
            .await
            .context("Login declined. Check this account’s game time")?;
        link.user = root(&auth, &ep.table)
            .get("session_init")
            .and_then(|s| s.int("userid"))
            .filter(|&v| v > 0)
            .context("Could not open an ordinary account. Check game time")?;
        Ok(link)
    }
    pub async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        write_frame(self.socket.get_mut(), &self.cipher.seal(bytes)).await
    }
    /// Only wait for buffered data here. Cancelling this future never consumes a
    /// partial packet when a pilot wakes up to decide its next action.
    pub async fn ready(&mut self) -> Result<()> {
        ensure!(
            !self.socket.fill_buf().await?.is_empty(),
            "Disconnected from Crucysian"
        );
        Ok(())
    }
    pub async fn read(&mut self) -> Result<Graph> {
        let frame = timeout(STALL, read_frame(&mut self.socket))
            .await
            .context("Server reply timed out")??;
        #[cfg(feature = "day-test")]
        {
            self.last_size = frame.len();
        }
        Ok(decode(&self.cipher.open(frame)?, LIMITS)?)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plain_server_frames_reuse_the_buffer_and_require_valid_padding() -> Result<()> {
        let cipher = Cipher::new(&[42; 24]);
        for marker in [0x7d, 0x7e] {
            let message = [marker, 0, 0, 0, 0, 1, 2, 3];
            let frame = cipher.seal(&message);
            let allocation = frame.as_ptr();
            let plain = cipher.open(frame)?;
            assert_eq!(plain.as_ptr(), allocation);
            assert_eq!(plain, message);
            let mut truncated = cipher.seal(&message);
            truncated.pop();
            assert!(cipher.open(truncated).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn graceful_exit_drains_the_other_side_after_eof() -> Result<()> {
        let (client, mut peer) = tokio::io::duplex(8);
        let mut client = BufReader::with_capacity(5, client);
        peer.write_all(b"pending").await?;
        let server = async {
            assert_eq!(peer.read(&mut [0u8; 1]).await?, 0);
            peer.write_all(&[7; 128]).await?;
            peer.shutdown().await
        };
        timeout(Duration::from_secs(2), async {
            tokio::try_join!(server, finish(&mut client))
        })
        .await??;
        Ok(())
    }
    #[test]
    fn accounts_are_stable_only_with_the_same_host_slot_and_owner() {
        let a = account(&[4; 32], &[2; 32], 42);
        assert_eq!(a, account(&[4; 32], &[2; 32], 42));
        for b in [
            account(&[4; 32], &[2; 32], 41),
            account(&[5; 32], &[2; 32], 42),
            account(&[4; 32], &[7; 32], 42),
        ] {
            assert_ne!(a.0, b.0);
            assert_ne!(a.1, b.1);
        }
    }
}

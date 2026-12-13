//! The finding and joining messages, and the server identity that signs them.
use crate::Door;
use anyhow::{Context, Result, anyhow, bail, ensure};
use crucysian_domain::compatibility::{ARCHIVE_KEY_BITS, NETWORK_KEY_BITS};
use rsa::{
    PrivateKey, PublicKey,
    pkcs1v15::{Signature, SigningKey, VerifyingKey},
    pkcs8::DecodePrivateKey,
    signature::{RandomizedSigner, SignatureEncoding, Verifier},
    traits::PublicKeyParts,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
};

const FIND: &[u8; 8] = b"CRUCLAN1";
const JOIN: &[u8; 8] = b"CRUCLINK";
const JOIN_VERSION: u8 = 2;
const SIGNED: &[u8] = b"crucysian lan link v2";
pub const PROBE_BYTES: usize = 64;
pub const HELLO_BYTES: usize = 96;
pub const SIGNATURE_BYTES: usize = NETWORK_KEY_BITS / 8;
/// CryptoAPI key kinds in the two public blobs.
const KEY_EXCHANGE: u32 = 0xa400;
const SIGNING: u32 = 0x2400;

/// What a joining PC asks the door for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Channel {
    /// Prove yourself, then close: the server is there and lets this PC in.
    Check = 0,
    Game = 1,
    Web = 2,
}

/// Why the door turned a connection away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Refusal {
    /// The two ends disagree about their addresses: a proxy, tunnel or router is between.
    NotDirect = 1,
    /// The other end is not on this PC's own network.
    NotLocal = 2,
    /// The joining PC was set up for another server.
    OtherServer = 3,
    /// Too many connections.
    Full = 4,
    /// The joining PC runs another version of Crucysian.
    Version = 5,
    /// The server's own game port did not answer.
    Starting = 6,
}
impl Refusal {
    pub fn from_byte(byte: u8) -> Option<Self> {
        use Refusal::*;
        [NotDirect, NotLocal, OtherServer, Full, Version, Starting]
            .into_iter()
            .find(|r| *r as u8 == byte)
    }
}

/// The network key signs LAN hellos. Both public keys identify this installation.
pub struct Identity {
    signing: SigningKey<Sha256>,
    network_key: Vec<u8>,
    identity_key: Vec<u8>,
    id: [u8; 32],
}
impl Identity {
    /// The installation's existing key pair (`config/crypto`).
    pub fn load(keys: &Path) -> Result<Self> {
        let key = |name: &str, bits: usize| -> Result<PrivateKey> {
            let path = keys.join(name);
            let pem = fs::read_to_string(&path)
                .with_context(|| format!("Cannot read the server key {}", path.display()))?;
            let key = PrivateKey::from_pkcs8_pem(&pem).context("Damaged server key")?;
            ensure!(
                key.n().bit_width() as usize == bits,
                "This server identity needs a fresh installation with new keys"
            );
            Ok(key)
        };
        let network = key("server-private-key.pk8.pem", NETWORK_KEY_BITS)?;
        let signing = key("code-signing-private-key.pk8.pem", ARCHIVE_KEY_BITS)?;
        let network_key = public_blob(&PublicKey::from(&network), KEY_EXCHANGE)?;
        let identity_key = public_blob(&PublicKey::from(&signing), SIGNING)?;
        Ok(Self {
            id: server_id(&network_key, &identity_key),
            // Prove possession of the network key, not the smaller archive key.
            signing: SigningKey::new(network),
            network_key,
            identity_key,
        })
    }
    pub fn id(&self) -> [u8; 32] {
        self.id
    }
    pub(crate) fn sign(&self, hello: &[u8; HELLO_BYTES]) -> Result<Vec<u8>> {
        // Blinded: a visitor chooses these bytes, and must learn nothing from the time
        // the key takes over them.
        Ok(self
            .signing
            .try_sign_with_rng(&mut getrandom::SysRng, &signed_bytes(hello))?
            .to_vec())
    }
    pub(crate) fn card(&self, door: &Door, pilots: usize) -> ServerCard {
        ServerCard {
            id: hex(&self.id),
            name: door.name.clone(),
            pilots,
            game: door.game.port(),
            web: door.web.port(),
            network_key: hex(&self.network_key),
            identity_key: hex(&self.identity_key),
        }
    }
}
fn signed_bytes(hello: &[u8; HELLO_BYTES]) -> Vec<u8> {
    [SIGNED, hello].concat()
}
pub fn server_id(network_key: &[u8], identity_key: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(network_key)
        .chain_update(identity_key)
        .finalize()
        .into()
}

/// A CryptoAPI PUBLICKEYBLOB.
fn public_blob(key: &PublicKey, algorithm: u32) -> Result<Vec<u8>> {
    let bytes = key.size();
    let mut modulus = key.n().to_le_bytes().into_vec();
    modulus.resize(bytes, 0);
    let mut exponent = key.e().to_le_bytes_trimmed_vartime().into_vec();
    ensure!(exponent.len() <= 4, "unexpected RSA exponent");
    exponent.resize(4, 0);
    let mut blob = vec![6, 2, 0, 0];
    blob.extend_from_slice(&algorithm.to_le_bytes());
    blob.extend_from_slice(b"RSA1");
    blob.extend_from_slice(&u32::try_from(bytes * 8)?.to_le_bytes());
    blob.extend_from_slice(&exponent);
    blob.extend_from_slice(&modulus);
    Ok(blob)
}
fn key_from_blob(blob: &[u8], algorithm: u32, bits: usize) -> Result<PublicKey> {
    ensure!(blob.len() == 20 + bits / 8, "unexpected public key size");
    let key = PublicKey::new(
        rsa::BoxedUint::from_le_slice_vartime(&blob[20..]),
        rsa::BoxedUint::from_le_slice_vartime(&blob[16..20]),
    )?;
    ensure!(
        key.n().bit_width() as usize == bits && public_blob(&key, algorithm)? == blob,
        "unexpected public key"
    );
    Ok(key)
}

/// What a server says about itself when it is found.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerCard {
    /// SHA-256 of both public keys, so no other server can answer in its name.
    pub id: String,
    /// The hosting PC's name.
    pub name: String,
    pub pilots: usize,
    /// The game and web ports on the hosting PC itself.
    pub game: u16,
    pub web: u16,
    pub network_key: String,
    pub identity_key: String,
}
impl ServerCard {
    pub fn id_bytes(&self) -> Result<[u8; 32]> {
        unhex(&self.id)?
            .try_into()
            .map_err(|_| anyhow!("unexpected server id"))
    }
    /// The key EVE logs in with, as the client stores it.
    pub fn network_key(&self) -> Result<PublicKey> {
        key_from_blob(&unhex(&self.network_key)?, KEY_EXCHANGE, NETWORK_KEY_BITS)
    }
    fn identity_key(&self) -> Result<PublicKey> {
        key_from_blob(&unhex(&self.identity_key)?, SIGNING, ARCHIVE_KEY_BITS)
    }
    /// Both keys are real and the id is theirs.
    pub fn check(&self) -> Result<()> {
        self.network_key()?;
        self.identity_key()?;
        ensure!(
            server_id(&unhex(&self.network_key)?, &unhex(&self.identity_key)?)
                == self.id_bytes()?,
            "the server's id is not its own"
        );
        ensure!(
            !self.name.is_empty()
                && self.name.len() <= 64
                && !self.name.chars().any(char::is_control),
            "unexpected server name"
        );
        ensure!(self.game != 0 && self.web != 0, "unexpected server ports");
        Ok(())
    }
}

/// "Is there a Crucysian server here?" The nonce comes back in the answer.
pub fn probe(nonce: [u8; 16]) -> [u8; PROBE_BYTES] {
    let mut out = [0; PROBE_BYTES];
    out[..8].copy_from_slice(FIND);
    out[8] = 1;
    out[9..25].copy_from_slice(&nonce);
    out
}
pub fn parse_probe(packet: &[u8]) -> Option<[u8; 16]> {
    (packet.len() == PROBE_BYTES && packet[..8] == FIND[..] && packet[8] == 1)
        .then(|| packet[9..25].try_into().expect("sixteen bytes"))
}
pub(crate) fn reply(nonce: [u8; 16], card: &ServerCard) -> Result<Vec<u8>> {
    let mut out = FIND.to_vec();
    out.push(2);
    out.extend_from_slice(&nonce);
    serde_json::to_writer(&mut out, card)?;
    Ok(out)
}
/// A genuine answer to this nonce.
pub fn parse_reply(packet: &[u8], nonce: [u8; 16]) -> Option<ServerCard> {
    if packet.len() < 25 || packet[..8] != FIND[..] || packet[8] != 2 || packet[9..25] != nonce {
        return None;
    }
    let card: ServerCard = serde_json::from_slice(&packet[25..]).ok()?;
    card.check().ok()?;
    Some(card)
}

/// The first thing a joining PC says: what it wants, which server it means, and both
/// addresses as it sees them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub channel: Channel,
    pub nonce: [u8; 16],
    pub from: SocketAddrV4,
    pub to: SocketAddrV4,
    pub server: [u8; 32],
}
impl Hello {
    pub fn encode(&self) -> [u8; HELLO_BYTES] {
        let mut out = [0; HELLO_BYTES];
        out[..8].copy_from_slice(JOIN);
        out[8] = JOIN_VERSION;
        out[9] = self.channel as u8;
        out[10..26].copy_from_slice(&self.nonce);
        for (at, address) in [(26, self.from), (32, self.to)] {
            out[at..at + 4].copy_from_slice(&address.ip().octets());
            out[at + 4..at + 6].copy_from_slice(&address.port().to_be_bytes());
        }
        out[38..70].copy_from_slice(&self.server);
        out
    }
    /// `Err(None)` is not a Crucysian hello at all.
    pub fn decode(bytes: &[u8; HELLO_BYTES]) -> std::result::Result<Self, Option<Refusal>> {
        if bytes[..8] != JOIN[..] {
            return Err(None);
        }
        if bytes[8] != JOIN_VERSION || bytes[70..].iter().any(|b| *b != 0) {
            return Err(Some(Refusal::Version));
        }
        let channel = match bytes[9] {
            0 => Channel::Check,
            1 => Channel::Game,
            2 => Channel::Web,
            _ => return Err(Some(Refusal::Version)),
        };
        let address = |at: usize| {
            let ip: [u8; 4] = bytes[at..at + 4].try_into().expect("four bytes");
            SocketAddrV4::new(
                Ipv4Addr::from(ip),
                u16::from_be_bytes([bytes[at + 4], bytes[at + 5]]),
            )
        };
        Ok(Self {
            channel,
            nonce: bytes[10..26].try_into().expect("sixteen bytes"),
            from: address(26),
            to: address(32),
            server: bytes[38..70].try_into().expect("thirty-two bytes"),
        })
    }
}
/// The server that answered really is the one this card describes.
pub fn verify_hello(
    card: &ServerCard,
    hello: &[u8; HELLO_BYTES],
    signature: &[u8; SIGNATURE_BYTES],
) -> Result<()> {
    let key = VerifyingKey::<Sha256>::new(card.network_key()?);
    key.verify(&signed_bytes(hello), &Signature::try_from(&signature[..])?)
        .context("This is not the server you set up with.")
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn unhex(text: &str) -> Result<Vec<u8>> {
    if !text.is_ascii() || !text.len().is_multiple_of(2) || text.len() > 4096 {
        bail!("invalid hex")
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(Into::into))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rsa::pkcs8::EncodePrivateKey;

    pub(crate) fn door() -> Door {
        Door {
            lan: true,
            game: "127.0.0.1:26000".parse().expect("an address"),
            web: "127.0.0.1:26001".parse().expect("an address"),
            name: "ATTIC".into(),
        }
    }
    pub(crate) fn identity() -> Result<Identity> {
        let folder = tempfile::tempdir()?;
        for (name, bits) in [
            ("server-private-key.pk8.pem", NETWORK_KEY_BITS),
            ("code-signing-private-key.pk8.pem", ARCHIVE_KEY_BITS),
        ] {
            let key = PrivateKey::new(&mut getrandom::SysRng, bits)?;
            fs::write(
                folder.path().join(name),
                key.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)?.as_bytes(),
            )?;
        }
        Identity::load(folder.path())
    }

    #[test]
    fn a_found_server_answers_only_its_own_probe_and_cannot_borrow_an_id() -> Result<()> {
        let mine = identity()?;
        let card = mine.card(&door(), 3);
        let nonce = [7; 16];
        assert_eq!(parse_probe(&probe(nonce)), Some(nonce));
        let packet = reply(nonce, &card)?;
        assert!(packet.len() < 1200, "one packet on any network");
        assert_eq!(parse_reply(&packet, nonce), Some(card.clone()));
        assert_eq!(parse_reply(&packet, [8; 16]), None);
        let mut forged = identity()?.card(&door(), 3);
        forged.id = card.id;
        assert_eq!(parse_reply(&reply(nonce, &forged)?, nonce), None);
        Ok(())
    }

    #[test]
    fn only_the_pinned_server_can_sign_a_hello() -> Result<()> {
        let (mine, other) = (identity()?, identity()?);
        let card = mine.card(&door(), 0);
        let hello = Hello {
            channel: Channel::Game,
            nonce: [1; 16],
            from: "192.168.1.5:50000".parse()?,
            to: "192.168.1.9:26002".parse()?,
            server: mine.id(),
        };
        let bytes = hello.encode();
        assert_eq!(Hello::decode(&bytes), Ok(hello));
        let sign = |who: &Identity| -> [u8; SIGNATURE_BYTES] {
            who.sign(&bytes)
                .unwrap()
                .try_into()
                .expect("a network-key signature")
        };
        assert!(verify_hello(&card, &bytes, &sign(&mine)).is_ok());
        assert!(verify_hello(&card, &bytes, &sign(&other)).is_err());
        let mut moved = bytes;
        moved[26] ^= 1;
        assert!(verify_hello(&card, &moved, &sign(&mine)).is_err());
        moved = bytes;
        moved[8] = 9;
        assert_eq!(Hello::decode(&moved), Err(Some(Refusal::Version)));
        moved[0] = 0;
        assert_eq!(Hello::decode(&moved), Err(None));
        Ok(())
    }
}

//! Crucible 360229 GPS authentication state machine; no network or database I/O.
//!
//! Evidence: local target GPS.py, Crypto.py, eveMachoNetVersion.py and the
//! 2014 official Blue Marshal.cpp. The read-only version proof is deliberately
//! narrow; the historical server-only handshake.Verify contract is unavailable.
//! A verified proof and account acknowledgement do not create a game session.
use crate::crypto::{NetworkIdentity, SessionCipher};
use anyhow::{Context, Result, anyhow, bail, ensure};
use crucysian_protocol::{Graph, Limits, NodeId, Value, decode, encode_legacy, resolve_bytes};
use rsa::rand_core::{OsRng, RngCore};
use sha1::{Digest, Sha1};
use zeroize::{Zeroize, Zeroizing};

const BIRTHDAY: i64 = 170472;
const MACHO: i64 = 320;
const BUILD: i64 = 360229;
const BOOT_VERSION: f64 = 7.31;
const CODENAME: &[u8] = b"EVE-EVE-TRANQUILITY";
const REGION: &[u8] = b"ccp";
/// `macho.mode` of the side that closes a client connection.
const ORIGIN: &[u8] = b"proxy";
// Derived from public CPython v2.7.1 (PSF license; see LICENSES/CPython-2.7.1-LICENSE.txt).
// Its complete source type/index arrays and casing routines were independently
// matched statically to target python27.dll. 1,003 sorted little-endian pairs,
// SHA-256 b200b35b0adcf5e9e98a9297d3f00da5c5785bdb4d8907fc2daf1b50adc22b6d.
const MAX_PACKET: usize = 65536;
const CHALLENGE: usize = 64;
// Python 2.7.18 compile('macho.version', '<crucysian-version-proof>', 'eval').
// Contains LOAD_NAME macho, LOAD_ATTR version, RETURN_VALUE only. The private
// independent Python-2 verification is recorded in _local/protocol/gps.
const READ_ONLY_VERSION_PROOF: &[u8] = &[
    0x63, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x40, 0x00, 0x01,
    0x00, 0x73, 0x07, 0x00, 0x00, 0x00, 0x65, 0x00, 0x00, 0x6a, 0x01, 0x00, 0x53, 0x28, 0x00, 0x00,
    0x00, 0x00, 0x28, 0x02, 0x00, 0x00, 0x00, 0x74, 0x05, 0x00, 0x00, 0x00, 0x6d, 0x61, 0x63, 0x68,
    0x6f, 0x74, 0x07, 0x00, 0x00, 0x00, 0x76, 0x65, 0x72, 0x73, 0x69, 0x6f, 0x6e, 0x28, 0x00, 0x00,
    0x00, 0x00, 0x28, 0x00, 0x00, 0x00, 0x00, 0x28, 0x00, 0x00, 0x00, 0x00, 0x73, 0x19, 0x00, 0x00,
    0x00, 0x3c, 0x63, 0x72, 0x75, 0x63, 0x79, 0x73, 0x69, 0x61, 0x6e, 0x2d, 0x76, 0x65, 0x72, 0x73,
    0x69, 0x6f, 0x6e, 0x2d, 0x70, 0x72, 0x6f, 0x6f, 0x66, 0x3e, 0x74, 0x08, 0x00, 0x00, 0x00, 0x3c,
    0x6d, 0x6f, 0x64, 0x75, 0x6c, 0x65, 0x3e, 0x01, 0x00, 0x00, 0x00, 0x74, 0x00, 0x00, 0x00, 0x00,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    New,
    Compatibility,
    VipOrContext,
    Context,
    SecureInitial,
    SecurePassword,
    VipValidation,
    ProofResponse,
    AccountDecision,
    AuthenticationAcknowledged,
    QueueQueryComplete,
    Failed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
    Plain,
    SessionEncrypted,
}
/// Bodies are raw Blue marshal bytes for Plain or already-encrypted bytes for
/// SessionEncrypted. The transport supplies framing, never encrypts twice.
/// Do not log this enum: AccountRequest contains a plaintext credential.
pub enum Action {
    Send {
        protection: Protection,
        body: Vec<u8>,
    },
    /// The host must verify the exact target util.CaseFold/CryptoHash semantics.
    VerifyVip {
        username: String,
        was_unicode: bool,
        /// Original Python-2 byte string, needed for locale-dependent casing.
        raw_username: Option<Vec<u8>>,
        expected: [u8; 20],
    },
    /// Hand off to bounded blocking account storage, never on network/simulation threads.
    Authenticate(AccountRequest),
}
pub struct AccountRequest {
    pub username: String,
    pub was_unicode: bool,
    /// Original bytes when the client supplied a Python-2 byte string.
    pub raw_username: Option<Vec<u8>>,
    pub password: PasswordEvidence,
    pub language: String,
    pub affiliate_id: i64,
}
/// The host selects the authentication policy explicitly. Legacy hashes are
/// password-equivalent and must not be accepted as production Argon2 passwords.
pub enum PasswordEvidence {
    Plaintext(Zeroizing<String>),
    LegacyHash(Zeroizing<[u8; 20]>),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordMode {
    PlaintextV1,
    LegacyHashV0,
}
/// The target server sends its configured code-update record, or the literal
/// `Unknown` only when the source GetValidClientCodeHash call fails. The record
/// shape itself is not yet implemented; callers must choose a grounded case.
#[derive(Clone, Copy, Debug)]
pub enum UpdateInfo {
    Unavailable,
    NoConfiguredUpdate,
}
/// Empty config is available only as the target's explicit GetGlobalConfig
/// exception fallback. Otherwise the host supplies its authoritative data.
#[derive(Clone, Debug)]
pub enum GlobalConfig {
    Unavailable,
    Provided(Graph),
}
#[derive(Clone, Copy, Debug)]
pub enum VersionProof {
    ReadOnly,
    /// The approved in-memory client-rendered portrait upload hook.
    ClientPortraitUpload,
}
impl VersionProof {
    fn marshal(self) -> Result<&'static [u8]> {
        match self {
            Self::ReadOnly => Ok(READ_ONLY_VERSION_PROOF),
            Self::ClientPortraitUpload => crate::portrait_upload_service::login_proof(),
        }
    }
}
#[derive(Clone, Debug)]
pub struct Settings {
    pub logged_on_users: u32,
    pub queue_position: u32,
    pub proxy_node_id: u64,
    pub update_info: UpdateInfo,
    pub password_mode: PasswordMode,
    pub global_config: GlobalConfig,
    pub version_proof: VersionProof,
}
impl Settings {
    fn validate(&self) -> Result<()> {
        self.version_proof.marshal()?;
        ensure!(
            self.proxy_node_id > 0 && self.proxy_node_id <= i64::MAX as u64,
            "invalid proxy node ID"
        );
        ensure!(
            self.queue_position <= 1,
            "queued logins need a separately implemented queue service"
        );
        if let GlobalConfig::Provided(g) = &self.global_config {
            ensure!(
                g.nodes.len() <= limits().nodes
                    && matches!(g.nodes.get(g.root), Some(Value::Dict(_))),
                "invalid global configuration"
            );
        }
        Ok(())
    }
}
/// A protocol denial is deliberately distinct from account/session success.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denial {
    MalformedPacket,
    UnsupportedUsernameEncoding,
    IncompatibleProtocol,
    IncompatibleVersion,
    IncompatibleBuild,
    IncompatibleRelease,
    IncompatibleRegion,
    PublicKeyMismatch,
    CryptoNegotiation,
    DecryptionFailed,
    VipMismatch,
    ChallengeMismatch,
    ProofMismatch,
    AccountRejected,
    InvalidAccountReply,
}
impl std::fmt::Display for Denial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Denial {}
fn require(value: bool, denial: Denial) -> Result<()> {
    if value { Ok(()) } else { Err(denial.into()) }
}
// Clear parsed byte and string storage, including credentials, on every path.
struct SensitiveGraph(Graph);
impl Drop for SensitiveGraph {
    fn drop(&mut self) {
        for v in &mut self.0.nodes {
            match v {
                Value::Bytes(b) | Value::Long(b) | Value::Global(b) | Value::Stream(b) => {
                    b.zeroize()
                }
                Value::Unicode(s) => s.zeroize(),
                Value::UnicodeUnits(s) => s.zeroize(),
                Value::DbRow { packed, .. } => packed.zeroize(),
                _ => (),
            }
        }
    }
}
struct Credentials {
    username: String,
    was_unicode: bool,
    raw_username: Option<Vec<u8>>,
    password: PasswordEvidence,
    language: String,
    affiliate_id: i64,
}

/// Session-specific state. The public key and string table are fixed at construction.
pub struct GpsHandshake<'a> {
    identity: &'a NetworkIdentity,
    table: &'a [Vec<u8>],
    settings: Settings,
    state: State,
    denial: Option<Denial>,
    key_version: [u8; 20],
    cipher: Option<SessionCipher>,
    /// After a failure the session key serves only the one closed packet.
    closing: Option<SessionCipher>,
    vip: Option<[u8; 20]>,
    client_challenge: Option<[u8; CHALLENGE]>,
    server_challenge: Option<[u8; CHALLENGE]>,
    username: Option<UserName>,
    credentials: Option<Credentials>,
}
fn limits() -> Limits {
    Limits {
        bytes: MAX_PACKET,
        nodes: 20_000,
        depth: 64,
        container_items: 10_000,
        shared: 10_000,
    }
}
fn compact_size(out: &mut Vec<u8>, n: usize) -> Result<()> {
    if n < 255 {
        out.push(n as u8)
    } else {
        out.push(255);
        out.extend_from_slice(&i32::try_from(n)?.to_le_bytes())
    }
    Ok(())
}
/// Encode one Python-2 byte string as native v0 Blue marshal data (no aliases).
/// Unlike the generic encoder this emits no shared-object flags for unique values.
pub fn marshal_unique_bytes(data: &[u8], table: &[Vec<u8>]) -> Result<Vec<u8>> {
    ensure!(data.len() <= MAX_PACKET, "marshal value too large");
    ensure!(table.len() <= 255, "string table too large");
    let mut out = vec![0x7e, 0, 0, 0, 0];
    match data.len() {
        0 => out.push(14),
        1 => {
            out.push(15);
            out.push(data[0])
        }
        _ => {
            if let Some(index) = table.iter().position(|x| x == data) {
                out.push(17);
                out.push(u8::try_from(index + 1)?)
            } else {
                out.push(19);
                compact_size(&mut out, data.len())?;
                out.extend_from_slice(data)
            }
        }
    }
    Ok(out)
}
/// `macho.CryptoHash(value)` hashes `blue.marshal.Save((value,))` with SHA-1.
pub fn crypto_hash_bytes(data: &[u8], table: &[Vec<u8>]) -> Result<[u8; 20]> {
    let data = marshal_unique_bytes(data, table)?;
    let mut packet = Vec::with_capacity(data.len() + 1);
    packet.extend_from_slice(&data[..5]);
    packet.push(37);
    packet.extend_from_slice(&data[5..]);
    Ok(Sha1::digest(packet).into())
}
fn py27_fold_unit(unit: u16) -> u16 {
    crucysian_domain::text::fold_unit(unit)
}
/// Reproduce target Python 2.7 narrow-UCS2 `util.CaseFold`, and hash the
/// native Blue v0 tuple containing its Unicode result. Unpaired units remain
/// intact and use the UTF-16 marshal opcode, exactly as the source specifies.
pub fn crypto_hash_casefold_unicode_units(input: &[u16]) -> Result<[u8; 20]> {
    ensure!(input.len() <= MAX_PACKET / 2, "Unicode username too long");
    let folded: Vec<u16> = input.iter().map(|unit| py27_fold_unit(*unit)).collect();
    let mut packet = vec![0x7e, 0, 0, 0, 0, 37];
    match folded.len() {
        0 => packet.push(40),
        1 => {
            packet.push(41);
            packet.extend_from_slice(&folded[0].to_le_bytes())
        }
        n => {
            let utf8 = String::from_utf16(&folded).ok();
            if let Some(s) = utf8.filter(|s| s.len() < n * 2) {
                packet.push(46);
                compact_size(&mut packet, s.len())?;
                packet.extend_from_slice(s.as_bytes());
            } else {
                packet.push(18);
                compact_size(&mut packet, n)?;
                for unit in folded {
                    packet.extend_from_slice(&unit.to_le_bytes())
                }
            }
        }
    }
    Ok(Sha1::digest(packet).into())
}
pub fn crypto_hash_casefold_unicode(input: &str) -> Result<[u8; 20]> {
    crypto_hash_casefold_unicode_units(&input.encode_utf16().collect::<Vec<_>>())
}
/// Per-byte outputs of Python 2 `str.upper()` and `str.lower()` for a
/// particular observed C locale. These are not Unicode mappings.
pub struct ByteCaseTable {
    pub upper: [u8; 256],
    pub lower: [u8; 256],
}
/// Hash a Python-2 byte username using an explicitly verified client-locale
/// table. No locale is assumed by the server.
pub fn crypto_hash_casefold_bytes(
    input: &[u8],
    case: &ByteCaseTable,
    table: &[Vec<u8>],
) -> Result<[u8; 20]> {
    ensure!(input.len() <= MAX_PACKET, "byte username too long");
    let mut result = input.to_vec();
    for _ in 0..=256 {
        let next: Vec<u8> = result
            .iter()
            .map(|x| case.lower[case.upper[*x as usize] as usize])
            .collect();
        if next == result {
            return crypto_hash_bytes(&result, table);
        }
        result = next;
    }
    bail!("byte case mapping does not converge")
}
// Target inifile.Init sets sys.setdefaultencoding('cp1252'). Undefined CP1252
// byte positions remain errors, as in Python 2's strict Unicode conversion.
fn decode_cp1252(input: &[u8]) -> Result<String> {
    crucysian_domain::text::decode_cp1252(input).ok_or_else(|| anyhow!("undefined cp1252 byte"))
}
#[derive(Clone, PartialEq, Eq)]
struct UserName {
    decoded: String,
    was_unicode: bool,
    raw: Option<Vec<u8>>,
}
fn username(g: &Graph, id: NodeId, table: &[Vec<u8>]) -> Result<UserName> {
    match node(g, id)? {
        Value::Unicode(s) => {
            ensure!(s.len() <= 1024, "username too long");
            Ok(UserName {
                decoded: s.clone(),
                was_unicode: true,
                raw: None,
            })
        }
        Value::UnicodeUnits(_) => Err(Denial::UnsupportedUsernameEncoding.into()),
        Value::Bytes(_) | Value::StringTable(_) => {
            let b = raw(g, id, table)?;
            ensure!(b.len() <= 1024, "username too long");
            let decoded = decode_cp1252(b).map_err(|_| Denial::UnsupportedUsernameEncoding)?;
            Ok(UserName {
                decoded,
                was_unicode: false,
                raw: Some(b.to_vec()),
            })
        }
        _ => Err(Denial::UnsupportedUsernameEncoding.into()),
    }
}
/// Compatibility helper for ASCII usernames. For byte strings it is valid
/// only when the client C locale is independently known to be the C locale.
/// Prefer the Unicode or explicitly supplied byte-case-table APIs.
pub fn crypto_hash_casefold_ascii(
    username: &str,
    was_unicode: bool,
    table: &[Vec<u8>],
) -> Result<[u8; 20]> {
    ensure!(
        username.is_ascii(),
        "non-ASCII Python 2 case folding is not yet verified"
    );
    let folded = username.to_ascii_lowercase();
    if !was_unicode {
        return crypto_hash_bytes(folded.as_bytes(), table);
    }
    let mut packet = vec![0x7e, 0, 0, 0, 0, 37];
    match folded.len() {
        0 => packet.push(40),
        1 => {
            packet.push(41);
            packet.push(folded.as_bytes()[0]);
            packet.push(0)
        }
        _ => {
            packet.push(46);
            compact_size(&mut packet, folded.len())?;
            packet.extend_from_slice(folded.as_bytes())
        }
    }
    Ok(Sha1::digest(packet).into())
}
fn node(g: &Graph, id: NodeId) -> Result<&Value> {
    g.nodes.get(id).ok_or_else(|| anyhow!("invalid graph node"))
}
fn tuple(g: &Graph, id: NodeId, size: usize) -> Result<&[NodeId]> {
    match node(g, id)? {
        Value::Tuple(v) if v.len() == size => Ok(v),
        _ => bail!("unexpected handshake tuple"),
    }
}
fn raw<'a>(g: &'a Graph, id: NodeId, table: &'a [Vec<u8>]) -> Result<&'a [u8]> {
    Ok(resolve_bytes(g, id, table)?)
}
fn text(g: &Graph, id: NodeId, table: &[Vec<u8>], max: usize) -> Result<(String, bool)> {
    match node(g, id)? {
        Value::Unicode(s) if s.len() <= max => Ok((s.clone(), true)),
        Value::Bytes(_) | Value::StringTable(_) => {
            let b = raw(g, id, table)?;
            ensure!(b.len() <= max, "text value too long");
            Ok((decode_cp1252(b)?, false))
        }
        _ => bail!("invalid handshake text"),
    }
}
/// Shown as is in the client's Connection Failed dialog.
const UNUSABLE_USERNAME: &str = "This username cannot be used: the game client can only send usernames written \
     in Latin letters, digits and common punctuation. Your characters' names may use any language.";
/// The longest password the handshake reads.
const MAX_PASSWORD: usize = 4096;
/// The client sends its password as `util.PasswordString` (00889:320; the login
/// screen wraps it, 00001:934), a unicode subclass that never prints itself. A
/// subclass of a builtin is no plain string to Blue's marshaller, so the text
/// arrives inside an object, as its state or a constructor argument. Accept plain
/// text, or an object that names `PasswordString` and carries exactly one text.
fn password_text(g: &Graph, id: NodeId, table: &[Vec<u8>]) -> Result<Zeroizing<String>> {
    match node(g, id)? {
        Value::Unicode(_) | Value::Bytes(_) | Value::StringTable(_) => {
            return Ok(Zeroizing::new(text(g, id, table, MAX_PASSWORD)?.0));
        }
        Value::Instance { .. } | Value::Reduce { .. } | Value::NewObj { .. } => {}
        other => bail!("password arrived as {}", value_kind(other)),
    }
    let names_class = |name: &[u8]| name.ends_with(b"PasswordString");
    let (mut marked, mut texts, mut visited) = (false, Vec::new(), 0);
    let mut pending = vec![(id, 0usize)];
    while let Some((n, depth)) = pending.pop() {
        visited += 1;
        ensure!(visited <= 64 && depth <= 6, "password object too complex");
        match node(g, n)? {
            Value::Global(name) => marked |= names_class(name),
            Value::Bytes(_) | Value::StringTable(_) => marked |= names_class(raw(g, n, table)?),
            Value::Unicode(_) => texts.push(n),
            Value::Tuple(items) | Value::List(items) => {
                pending.extend(items.iter().map(|item| (*item, depth + 1)))
            }
            Value::Dict(pairs) => pending.extend(pairs.iter().map(|(_, v)| (*v, depth + 1))),
            Value::Instance { class, state } => {
                pending.extend([(*class, depth + 1), (*state, depth + 1)])
            }
            Value::Reduce { data, list, dict } | Value::NewObj { data, list, dict } => {
                pending.push((*data, depth + 1));
                pending.extend(list.iter().map(|item| (*item, depth + 1)));
                pending.extend(dict.iter().map(|(_, v)| (*v, depth + 1)));
            }
            _ => {}
        }
    }
    ensure!(marked, "password object is not util.PasswordString");
    ensure!(texts.len() == 1, "password object holds {} texts", texts.len());
    Ok(Zeroizing::new(text(g, texts[0], table, MAX_PASSWORD)?.0))
}
/// A value's kind, for a diagnostic that must never show the value itself.
fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::None => "None",
        Value::Bool(_) => "a bool",
        Value::Int(_) | Value::Long(_) => "an integer",
        Value::Float(_) => "a float",
        Value::UnicodeUnits(_) => "unicode with a lone surrogate",
        Value::Tuple(_) => "a tuple",
        Value::List(_) => "a list",
        Value::Dict(_) => "a dict",
        _ => "another object",
    }
}
fn integer(g: &Graph, id: NodeId) -> Result<i64> {
    match node(g, id)? {
        Value::Int(v) => Ok(*v),
        _ => bail!("invalid integer"),
    }
}
fn dict_find(g: &Graph, id: NodeId, key: &[u8], table: &[Vec<u8>]) -> Result<Option<NodeId>> {
    let entries = match node(g, id)? {
        Value::Dict(v) => v,
        _ => bail!("expected dictionary"),
    };
    let mut found = None;
    for (k, v) in entries {
        let name = match node(g, *k)? {
            Value::Bytes(_) | Value::StringTable(_) => raw(g, *k, table)?,
            Value::Unicode(s) => s.as_bytes(),
            _ => bail!("dictionary key is not a string"),
        };
        if name == key {
            ensure!(found.is_none(), "duplicate handshake key");
            found = Some(*v)
        }
    }
    Ok(found)
}
fn field(g: &Graph, id: NodeId, key: &[u8], table: &[Vec<u8>]) -> Result<NodeId> {
    dict_find(g, id, key, table)?.ok_or_else(|| anyhow!("missing mandatory handshake field"))
}
fn default_text(
    g: &Graph,
    id: NodeId,
    key: &[u8],
    table: &[Vec<u8>],
    expected: &str,
) -> Result<()> {
    if let Some(v) = dict_find(g, id, key, table)?
        && !matches!(node(g, v)?, Value::None)
    {
        require(
            text(g, v, table, 64)?.0 == expected,
            Denial::CryptoNegotiation,
        )?
    }
    Ok(())
}
fn check_version(g: &Graph, id: NodeId, table: &[Vec<u8>]) -> Result<()> {
    require(
        integer(g, field(g, id, b"macho_version", table)?)? == MACHO,
        Denial::IncompatibleProtocol,
    )?;
    require(
        matches!(node(g,field(g,id,b"boot_version",table)?)?,Value::Float(v) if *v==BOOT_VERSION),
        Denial::IncompatibleVersion,
    )?;
    require(
        integer(g, field(g, id, b"boot_build", table)?)? >= BUILD,
        Denial::IncompatibleBuild,
    )?;
    require(
        text(g, field(g, id, b"boot_codename", table)?, table, 128)?
            .0
            .as_bytes()
            == CODENAME,
        Denial::IncompatibleRelease,
    )?;
    require(
        text(g, field(g, id, b"boot_region", table)?, table, 32)?
            .0
            .as_bytes()
            == REGION,
        Denial::IncompatibleRegion,
    )?;
    Ok(())
}
struct Builder {
    nodes: Vec<Value>,
}
impl Builder {
    fn new() -> Self {
        Self { nodes: Vec::new() }
    }
    fn add(&mut self, v: Value) -> NodeId {
        let i = self.nodes.len();
        self.nodes.push(v);
        i
    }
    fn bytes(&mut self, b: &[u8]) -> NodeId {
        self.add(Value::Bytes(b.to_vec()))
    }
    fn int(&mut self, n: i64) -> NodeId {
        self.add(Value::Int(n))
    }
    fn tuple(&mut self, v: Vec<NodeId>) -> NodeId {
        self.add(Value::Tuple(v))
    }
    fn dict(&mut self, pairs: Vec<(&[u8], NodeId)>) -> NodeId {
        let p = pairs.into_iter().map(|(k, v)| (self.bytes(k), v)).collect();
        self.add(Value::Dict(p))
    }
    fn import_data(&mut self, g: &Graph) -> Result<NodeId> {
        ensure!(
            g.nodes.len() <= limits().nodes.saturating_sub(self.nodes.len()),
            "configuration graph too large"
        );
        let off = self.nodes.len();
        let rebase = |id: NodeId| {
            id.checked_add(off)
                .ok_or_else(|| anyhow!("configuration node overflow"))
        };
        for value in &g.nodes {
            let mapped = match value {
                Value::None => Value::None,
                Value::Bool(x) => Value::Bool(*x),
                Value::Int(x) => Value::Int(*x),
                Value::Float(x) => Value::Float(*x),
                Value::Bytes(x) => Value::Bytes(x.clone()),
                Value::Unicode(x) => Value::Unicode(x.clone()),
                Value::UnicodeUnits(x) => Value::UnicodeUnits(x.clone()),
                Value::StringTable(x) => Value::StringTable(*x),
                Value::Long(x) => Value::Long(x.clone()),
                Value::Tuple(v) => {
                    Value::Tuple(v.iter().map(|x| rebase(*x)).collect::<Result<_>>()?)
                }
                Value::List(v) => Value::List(v.iter().map(|x| rebase(*x)).collect::<Result<_>>()?),
                Value::Dict(v) => Value::Dict(
                    v.iter()
                        .map(|(k, v)| Ok((rebase(*k)?, rebase(*v)?)))
                        .collect::<Result<_>>()?,
                ),
                _ => bail!("global configuration contains non-data object"),
            };
            self.nodes.push(mapped);
        }
        rebase(g.root)
    }
    fn finish(self, root: NodeId) -> Result<Vec<u8>> {
        Ok(encode_legacy(
            &Graph {
                root,
                nodes: self.nodes,
            },
            limits(),
        )?)
    }
}
fn plain_action(body: Vec<u8>) -> Action {
    Action::Send {
        protection: Protection::Plain,
        body,
    }
}
impl<'a> GpsHandshake<'a> {
    pub fn new(
        identity: &'a NetworkIdentity,
        table: &'a [Vec<u8>],
        settings: Settings,
    ) -> Result<Self> {
        settings.validate()?;
        ensure!(
            table.len() == 195,
            "expected verified 195-entry target marshal table"
        );
        let unique: std::collections::HashSet<&[u8]> = table.iter().map(Vec::as_slice).collect();
        ensure!(
            unique.len() == table.len() && table.iter().all(|v| !v.is_empty()),
            "invalid marshal string table"
        );
        let blob = identity.public_key_blob()?;
        ensure!(
            blob.len() == 84
                && blob[..16]
                    == [
                        6, 2, 0, 0, 0, 0xa4, 0, 0, b'R', b'S', b'A', b'1', 0, 2, 0, 0
                    ],
            "invalid network public key"
        );
        let key_version = crypto_hash_bytes(&blob, table)?;
        Ok(Self {
            identity,
            table,
            settings,
            state: State::New,
            denial: None,
            key_version,
            cipher: None,
            closing: None,
            vip: None,
            client_challenge: None,
            server_challenge: None,
            username: None,
            credentials: None,
        })
    }
    pub fn state(&self) -> State {
        self.state
    }
    pub fn denial(&self) -> Option<Denial> {
        self.denial
    }
    pub fn session_cipher(&self) -> Option<&SessionCipher> {
        self.cipher.as_ref()
    }
    /// Transfer the negotiated cipher after the engine produced an authoritative
    /// acknowledgement. The caller must send it before handing off the socket;
    /// this does not establish game readiness.
    pub fn into_session_cipher(mut self) -> Result<SessionCipher> {
        ensure!(
            self.state == State::AuthenticationAcknowledged,
            "authentication is not acknowledged"
        );
        self.cipher
            .take()
            .ok_or_else(|| anyhow!("session cipher missing"))
    }
    pub fn start(&mut self) -> Result<Action> {
        ensure!(self.state == State::New, "handshake already started");
        let mut b = Builder::new();
        let x = b.int(BIRTHDAY);
        let y = b.int(MACHO);
        let z = b.int(self.settings.logged_on_users as i64);
        let v = b.add(Value::Float(BOOT_VERSION));
        let build = b.int(BUILD);
        let codename = b.bytes(b"EVE-EVE-TRANQUILITY@ccp");
        let update = match self.settings.update_info {
            UpdateInfo::Unavailable => b.bytes(b"Unknown"),
            UpdateInfo::NoConfiguredUpdate => b.add(Value::None),
        };
        let root = b.tuple(vec![x, y, z, v, build, codename, update]);
        let body = b.finish(root)?;
        self.state = State::Compatibility;
        Ok(plain_action(body))
    }
    fn send_secure(&self, body: Vec<u8>) -> Result<Action> {
        let cipher = self
            .cipher
            .as_ref()
            .ok_or_else(|| anyhow!("session cipher missing"))?;
        Ok(Action::Send {
            protection: Protection::SessionEncrypted,
            body: cipher.encrypt(&body)?,
        })
    }
    /// Accept one complete transport payload, already stripped of its frame header.
    /// Secure states accept ciphertext and authenticate its padding before parsing.
    pub fn receive(&mut self, body: &[u8]) -> Result<Vec<Action>> {
        let result = self.receive_inner(body);
        if result.is_err() {
            self.denial = Some(
                result
                    .as_ref()
                    .err()
                    .and_then(|e| e.downcast_ref::<Denial>())
                    .copied()
                    .unwrap_or(Denial::MalformedPacket),
            );
            self.state = State::Failed;
            self.credentials = None;
            self.end_session_key();
        }
        result
    }
    fn receive_inner(&mut self, body: &[u8]) -> Result<Vec<Action>> {
        ensure!(body.len() <= MAX_PACKET, "handshake packet too large");
        let secure = matches!(
            self.state,
            State::SecureInitial | State::SecurePassword | State::ProofResponse
        );
        let plain = Zeroizing::new(if secure {
            self.cipher
                .as_ref()
                .ok_or_else(|| anyhow!("missing session cipher"))?
                .decrypt(body)
                .map_err(|_| Denial::DecryptionFailed)?
        } else {
            body.to_vec()
        });
        let g = SensitiveGraph(decode(&plain, limits()).context("invalid Blue handshake packet")?);
        match self.state {
            State::Compatibility => {
                self.compatibility(&g.0)?;
                self.state = State::VipOrContext;
                Ok(vec![])
            }
            State::VipOrContext | State::Context => self.context(&g.0),
            State::SecureInitial => self.initial_credentials(&g.0),
            State::SecurePassword => self.password_credentials(&g.0),
            State::ProofResponse => self.proof_response(&g.0),
            _ => bail!("packet not accepted in current handshake state"),
        }
    }
    fn compatibility(&self, g: &Graph) -> Result<()> {
        let t = tuple(g, g.root, 6)?;
        require(
            integer(g, t[0])? == BIRTHDAY && integer(g, t[1])? == MACHO,
            Denial::IncompatibleProtocol,
        )?;
        require(
            matches!(node(g,t[3])?,Value::Float(v) if *v==BOOT_VERSION),
            Denial::IncompatibleVersion,
        )?;
        require(integer(g, t[4])? >= BUILD, Denial::IncompatibleBuild)?;
        let release = text(g, t[5], self.table, 160)?.0;
        let (codename, region) = release.split_once('@').unwrap_or((release.as_str(), ""));
        require(codename.as_bytes() == CODENAME, Denial::IncompatibleRelease)?;
        require(region.as_bytes() == REGION, Denial::IncompatibleRegion)?;
        Ok(())
    }
    fn context(&mut self, g: &Graph) -> Result<Vec<Action>> {
        let t = match node(g, g.root)? {
            Value::Tuple(v) if (2..=3).contains(&v.len()) => v,
            _ => bail!("invalid crypto context packet"),
        };
        if matches!(node(g, t[0])?, Value::None) {
            let command = text(g, t[1], self.table, 8)?.0;
            if command == "VK" && self.state == State::VipOrContext && t.len() == 3 {
                let digest = raw(g, t[2], self.table)?;
                self.vip = Some(
                    digest
                        .try_into()
                        .map_err(|_| anyhow!("invalid VIP hash length"))?,
                );
                self.state = State::Context;
                return Ok(vec![]);
            }
            if command == "QC" && t.len() == 2 {
                let mut b = Builder::new();
                let r = b.int(self.settings.queue_position as i64);
                self.state = State::QueueQueryComplete;
                return Ok(vec![plain_action(b.finish(r)?)]);
            }
            bail!("unsupported queue or VIP request")
        }
        ensure!(t.len() == 2, "invalid crypto context tuple");
        let version = raw(g, t[0], self.table)?;
        require(version == self.key_version, Denial::PublicKeyMismatch)?;
        let d = t[1];
        default_text(
            g,
            d,
            b"crypting_securityprovidertype",
            self.table,
            "RSA_FULL",
        )?;
        default_text(g, d, b"crypting_sessionkeymethod", self.table, "3DES")?;
        default_text(g, d, b"signing_hashmethod", self.table, "SHA")?;
        if let Some(n) = dict_find(g, d, b"crypting_sessionkeylength", self.table)?
            && !matches!(node(g, n)?, Value::None)
        {
            require(integer(g, n)? == 192, Denial::CryptoNegotiation)?
        }
        let key = raw(
            g,
            field(g, d, b"crypting_sessionkey", self.table)?,
            self.table,
        )?;
        self.cipher = Some(
            self.identity
                .unwrap_session(key)
                .map_err(|_| Denial::CryptoNegotiation)?,
        );
        let mut b = Builder::new();
        let r = b.bytes(b"OK CC");
        self.state = State::SecureInitial;
        Ok(vec![plain_action(b.finish(r)?)])
    }
    fn initial_credentials(&mut self, g: &Graph) -> Result<Vec<Action>> {
        let t = tuple(g, g.root, 2)?;
        let challenge = raw(g, t[0], self.table)?;
        let challenge: [u8; CHALLENGE] = challenge
            .try_into()
            .map_err(|_| anyhow!("invalid client challenge length"))?;
        let d = t[1];
        check_version(g, d, self.table)?;
        let username = username(g, field(g, d, b"user_name", self.table)?, self.table)?;
        ensure!(!username.decoded.is_empty(), "empty username");
        ensure!(
            matches!(
                node(g, field(g, d, b"user_password", self.table)?)?,
                Value::None
            ),
            "unexpected initial password"
        );
        let hash = raw(
            g,
            field(g, d, b"user_password_hash", self.table)?,
            self.table,
        )?;
        ensure!(hash.len() == 20, "invalid initial password hash");
        self.username = Some(username.clone());
        self.client_challenge = Some(challenge);
        let mut b = Builder::new();
        let version = b.int(match self.settings.password_mode {
            PasswordMode::PlaintextV1 => 1,
            PasswordMode::LegacyHashV0 => 0,
        });
        let action = self.send_secure(b.finish(version)?)?;
        match self.settings.password_mode {
            PasswordMode::PlaintextV1 => {
                self.state = State::SecurePassword;
                Ok(vec![action])
            }
            PasswordMode::LegacyHashV0 => {
                let password: [u8; 20] = hash
                    .try_into()
                    .map_err(|_| anyhow!("invalid initial password hash"))?;
                let language = text(
                    g,
                    field(g, d, b"user_languageid", self.table)?,
                    self.table,
                    32,
                )?
                .0;
                let affiliate_id = integer(g, field(g, d, b"user_affiliateid", self.table)?)?;
                self.credentials = Some(Credentials {
                    username: username.decoded,
                    was_unicode: username.was_unicode,
                    raw_username: username.raw,
                    password: PasswordEvidence::LegacyHash(Zeroizing::new(password)),
                    language,
                    affiliate_id,
                });
                let mut actions = vec![action];
                actions.extend(self.issue_challenge()?);
                Ok(actions)
            }
        }
    }
    fn password_credentials(&mut self, g: &Graph) -> Result<Vec<Action>> {
        let t = tuple(g, g.root, 2)?;
        let challenge = raw(g, t[0], self.table)?;
        ensure!(
            self.client_challenge
                .as_ref()
                .is_some_and(|x| x.as_slice() == challenge),
            "client challenge changed"
        );
        let d = t[1];
        check_version(g, d, self.table)?;
        let username = username(g, field(g, d, b"user_name", self.table)?, self.table)?;
        ensure!(
            self.username.as_ref() == Some(&username),
            "username changed during authentication"
        );
        let password = password_text(g, field(g, d, b"user_password", self.table)?, self.table)?;
        ensure!(
            !password.is_empty(),
            "empty password requires unverified historical handling"
        );
        ensure!(
            matches!(
                node(g, field(g, d, b"user_password_hash", self.table)?)?,
                Value::None
            ),
            "unexpected second password hash"
        );
        let language = text(
            g,
            field(g, d, b"user_languageid", self.table)?,
            self.table,
            32,
        )?
        .0;
        let affiliate_id = integer(g, field(g, d, b"user_affiliateid", self.table)?)?;
        self.credentials = Some(Credentials {
            username: username.decoded,
            was_unicode: username.was_unicode,
            raw_username: username.raw,
            password: PasswordEvidence::Plaintext(password),
            language,
            affiliate_id,
        });
        self.issue_challenge()
    }
    fn issue_challenge(&mut self) -> Result<Vec<Action>> {
        let challenge = self
            .client_challenge
            .ok_or_else(|| anyhow!("missing client challenge"))?;
        let mut random = [0u8; CHALLENGE];
        OsRng
            .try_fill_bytes(&mut random)
            .map_err(|_| anyhow!("secure random generation failed"))?;
        let response_hash = crypto_hash_bytes(&challenge, self.table)?;
        let packed = marshal_unique_bytes(self.settings.version_proof.marshal()?, self.table)?;
        let signature = self.identity.sign_marshaled(&packed)?;
        let mut b = Builder::new();
        let server = b.bytes(&random);
        let signed_data = b.bytes(&packed);
        let sig = b.bytes(&signature);
        let signed = b.tuple(vec![signed_data, sig]);
        let context = b.add(Value::Dict(vec![]));
        let hash = b.bytes(&response_hash);
        let macho = b.int(MACHO);
        let version = b.add(Value::Float(BOOT_VERSION));
        let build = b.int(BUILD);
        let codename = b.bytes(CODENAME);
        let region = b.bytes(REGION);
        let users = b.int(self.settings.logged_on_users as i64);
        let node = b.int(self.settings.proxy_node_id as i64);
        let queue = b.int(self.settings.queue_position as i64);
        let config = match &self.settings.global_config {
            GlobalConfig::Unavailable => b.add(Value::Dict(vec![])),
            GlobalConfig::Provided(g) => b.import_data(g)?,
        };
        let d = b.dict(vec![
            (b"challenge_responsehash", hash),
            (b"macho_version", macho),
            (b"boot_version", version),
            (b"boot_build", build),
            (b"boot_codename", codename),
            (b"boot_region", region),
            (b"cluster_usercount", users),
            (b"proxy_nodeid", node),
            (b"user_logonqueueposition", queue),
            (b"config_vals", config),
        ]);
        let root = b.tuple(vec![server, signed, context, d]);
        let send = self.send_secure(b.finish(root)?)?;
        self.server_challenge = Some(random);
        if let Some(vip) = self.vip {
            let c = self
                .credentials
                .as_ref()
                .ok_or_else(|| anyhow!("missing credentials"))?;
            self.state = State::VipValidation;
            Ok(vec![
                send,
                Action::VerifyVip {
                    username: c.username.clone(),
                    was_unicode: c.was_unicode,
                    raw_username: c.raw_username.clone(),
                    expected: vip,
                },
            ])
        } else {
            self.state = State::ProofResponse;
            Ok(vec![send])
        }
    }
    /// Report the host's exact target CaseFold/CryptoHash comparison; false rejects.
    pub fn complete_vip_validation(&mut self, valid: bool) -> Result<()> {
        ensure!(
            self.state == State::VipValidation,
            "VIP validation not pending"
        );
        let credential = self
            .credentials
            .as_ref()
            .ok_or_else(|| anyhow!("missing credentials"))?;
        let expected = self.vip.ok_or_else(|| anyhow!("missing VIP hash"))?;
        let checked = if credential.was_unicode {
            crypto_hash_casefold_unicode(&credential.username)? == expected
        } else {
            // Python-2 byte casing depends on the client's C locale. The host
            // callback must use the raw bytes and an independently verified table.
            true
        };
        if !valid || !checked {
            self.state = State::Failed;
            self.denial = Some(Denial::VipMismatch);
            self.credentials = None;
            self.end_session_key();
            return Err(Denial::VipMismatch.into());
        };
        self.state = State::ProofResponse;
        Ok(())
    }
    fn proof_response(&mut self, g: &Graph) -> Result<Vec<Action>> {
        let t = tuple(g, g.root, 3)?;
        let expected = crypto_hash_bytes(
            self.server_challenge
                .as_ref()
                .ok_or_else(|| anyhow!("missing server challenge"))?,
            self.table,
        )?;
        require(
            raw(g, t[0], self.table)? == expected,
            Denial::ChallengeMismatch,
        )?;
        require(raw(g, t[1], self.table)?.is_empty(), Denial::ProofMismatch)?;
        require(integer(g, t[2])? == MACHO, Denial::ProofMismatch)?;
        let c = self
            .credentials
            .take()
            .ok_or_else(|| anyhow!("missing credentials"))?;
        self.state = State::AccountDecision;
        Ok(vec![Action::Authenticate(AccountRequest {
            username: c.username,
            was_unicode: c.was_unicode,
            raw_username: c.raw_username,
            password: c.password,
            language: c.language,
            affiliate_id: c.affiliate_id,
        })])
    }
    /// Emit a host-supplied, authoritative authentication dictionary. This does not
    /// create a session; the host must supply the evidenced live_updates/client_hash.
    pub fn finish_account(&mut self, reply: Graph) -> Result<Action> {
        ensure!(
            self.state == State::AccountDecision,
            "account decision not pending"
        );
        let outcome = (|| {
            let updates = field(&reply, reply.root, b"live_updates", self.table)?;
            ensure!(
                matches!(node(&reply, updates)?, Value::List(_) | Value::Tuple(_)),
                "invalid live-update collection"
            );
            field(&reply, reply.root, b"client_hash", self.table)?;
            ensure!(
                integer(&reply, field(&reply, reply.root, b"sessionID", self.table)?)? > 0,
                "missing authoritative session ID"
            );
            ensure!(
                integer(
                    &reply,
                    field(&reply, reply.root, b"user_clientid", self.table)?
                )? > 0,
                "missing authoritative client ID"
            );
            let session = field(&reply, reply.root, b"session_init", self.table)?;
            ensure!(
                integer(&reply, field(&reply, session, b"userid", self.table)?)? > 0,
                "missing authenticated user ID"
            );
            let body = encode_legacy(&reply, limits())?;
            self.send_secure(body)
        })();
        match outcome {
            Ok(v) => {
                self.state = State::AuthenticationAcknowledged;
                Ok(v)
            }
            Err(e) => {
                self.state = State::Failed;
                self.denial = Some(Denial::InvalidAccountReply);
                self.end_session_key();
                Err(e)
            }
        }
    }
    /// The packet closing this connection at its current stage: plain until the
    /// client's session key was accepted (`OK CC`), encrypted after (00935:233-237,
    /// 549-558).
    pub fn closed_frame(&self, close: &TransportClosed, clock: u64) -> Result<Vec<u8>> {
        let packet = transport_closed(close, self.settings.logged_on_users as usize, clock)?;
        match self.cipher.as_ref().or(self.closing.as_ref()) {
            Some(cipher) => cipher.encrypt(&packet),
            None => Ok(packet),
        }
    }
    /// What the client is told when it stops answering at this stage (00935:171-327).
    pub fn stalled(&self) -> Option<TransportClosed> {
        match self.state {
            State::Compatibility => Some(TransportClosed::coded(
                "HANDSHAKE_TIMEOUT_CLIENTCOMPATIBILITYHANDSHAKE",
            )),
            State::VipOrContext | State::Context | State::SecureInitial | State::SecurePassword => {
                Some(TransportClosed::coded("HANDSHAKE_TIMEOUT_CLIENTSECUREHANDSHAKE"))
            }
            State::ProofResponse => Some(TransportClosed::coded(
                "HANDSHAKE_TIMEOUT_CLIENTRESPONSETOSERVERCHALLENGE",
            )),
            // The server, not the client, is what is slow here.
            State::VipValidation | State::AccountDecision => Some(TransportClosed::server_failure()),
            State::New
            | State::AuthenticationAcknowledged
            | State::QueueQueryComplete
            | State::Failed => None,
        }
    }
    /// A failure before any account decision: a malformed packet, or the server's own.
    pub fn failed(&self) -> TransportClosed {
        match self.state {
            State::VipValidation | State::AccountDecision => TransportClosed::server_failure(),
            _ => TransportClosed::corrupt(),
        }
    }
    pub fn reject_account(&mut self) -> Result<()> {
        ensure!(
            self.state == State::AccountDecision,
            "account decision not pending"
        );
        self.state = State::Failed;
        self.denial = Some(Denial::AccountRejected);
        self.end_session_key();
        Ok(())
    }
    /// Nothing more is read or sent under the session key, except the one closed
    /// packet telling the client why: once the key was accepted it must be
    /// encrypted, or the client cannot read it (00935:549-558).
    fn end_session_key(&mut self) {
        self.closing = self.cipher.take();
    }
}
/// Why a login is refused once the handshake has reached the account decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountRefusal {
    /// Wrong password, unknown account or an invalid name: the client's one message.
    BadCredentials,
    /// No game time left (paid or trial).
    InsufficientGameTime,
    Banned,
    Inactive,
    /// Development logins are accepted only from this machine.
    AddressNotAllowed(std::net::IpAddr),
    /// Every login slot is taken.
    Full { limit: usize },
    /// A new account name the client cannot send in its web requests (cp1252 only).
    UnusableUsername,
}
impl std::fmt::Display for AccountRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "login refused: {self:?}")
    }
}
impl std::error::Error for AccountRefusal {}
/// The refusal travels as the error that ends the handshake.
#[derive(Debug)]
pub struct AccountRefused(pub AccountRefusal);
impl std::fmt::Display for AccountRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "account refused: {:?}", self.0)
    }
}
impl std::error::Error for AccountRefused {}

/// The client's closed-connection reason codes (`gpcs.TRANSPORT_CLOSED_MESSAGES`,
/// 00398:6-44) with the English text of their labels, which the reason carries for
/// the client's log. The client shows the label itself (00112:1583-1591).
const TRANSPORT_CLOSED_TEXT: &[(&str, &str)] = &[
    ("ACCOUNTBANNED", "Your connection to the server has been terminated because your account has been banned. Contact customer support for further information."),
    ("ACCOUNTNOTACTIVE", "Your connection to the server has been terminated because your account is no longer active. Please check your subscription details."),
    ("ACL_IPADDRESSNOTALLOWED", "Your IP address has not been specifically allowed and the cluster is running in exclusive mode"),
    ("ACL_PROXYFULL", "Proxy full"),
    ("ACL_SHUTTINGDOWN", "The cluster is shutting down"),
    ("GAMETIMEEXPIRED", "Connection Closed - Game Time Expired"),
    ("HANDSHAKE_FAILEDVERIFICATION", "Connection Failure - Handshake Error"),
    ("HANDSHAKE_INCOMPATIBLEBUILD", "Incompatible (Build)"),
    ("HANDSHAKE_INCOMPATIBLEPROTOCOL", "Incompatible (Protocol)"),
    ("HANDSHAKE_INCOMPATIBLEPUBLICKEY", "Incompatible (Public Key)"),
    ("HANDSHAKE_INCOMPATIBLEREGION", "Incompatible (Region)"),
    ("HANDSHAKE_INCOMPATIBLERELEASE", "Incompatible (Release)"),
    ("HANDSHAKE_INCOMPATIBLEVERSION", "Incompatible (Version)"),
    ("HANDSHAKE_TIMEOUT_CLIENTCOMPATIBILITYHANDSHAKE", "Connection Timeout - The client did not respond to the compatibility-handshake within a reasonable amount of time"),
    ("HANDSHAKE_TIMEOUT_CLIENTRESPONSETOSERVERCHALLENGE", "Connection Timeout - The client did not respond to the server's secure challenge within a reasonable amount of time"),
    ("HANDSHAKE_TIMEOUT_CLIENTSECUREHANDSHAKE", "Connection Timeout - The client did not initiate the secure-handshake within a reasonable amount of time"),
    ("UNHANDLEDEXCEPTION", "Connection Lost - An unexpected error has occurred"),
];
/// `const.UE_TIMESHRT`: a time argument the client formats as a short time.
const UE_TIMESHRT: i64 = 17;

/// Why the server closes a client connection: the reason text (logged by the client),
/// and the client's own reason code with its message arguments, or none.
#[derive(Debug, Clone, PartialEq)]
pub struct TransportClosed {
    pub reason: &'static str,
    /// A key of `gpcs.TRANSPORT_CLOSED_MESSAGES` or of cfg.messages; the client
    /// shows that message (00112:1583-1591).
    pub code: Option<&'static str>,
    /// The message's arguments (`reasonArgs`).
    pub args: Vec<(&'static str, ClosedArg)>,
}
impl TransportClosed {
    /// A transport-closed code, with its label text as the reason.
    pub(crate) fn coded(code: &'static str) -> Self {
        let reason = TRANSPORT_CLOSED_TEXT
            .iter()
            .find(|(known, _)| *known == code)
            .map_or(code, |(_, text)| text);
        Self { reason, code: Some(code), args: Vec::new() }
    }
    /// A cfg.messages key, sent as TQ's login service sent it: the key as both reason
    /// and code (`self.Close(e.msg, e.msg, e.dict)`, 00935:340-342).
    fn message(key: &'static str) -> Self {
        Self { reason: key, code: Some(key), args: Vec::new() }
    }
    /// Text only: the client shows the reason itself, as TQ's handshake did.
    fn text(reason: &'static str) -> Self {
        Self { reason, code: None, args: Vec::new() }
    }
    /// A new login of the same account took this connection over (00112:3659-3662).
    pub(crate) fn usurped() -> Self {
        Self::text("The user's connection has been usurped on the proxy")
    }
    /// A missing or malformed handshake field (00935:252-255).
    pub(crate) fn corrupt() -> Self {
        Self::text("Handshake corrupt")
    }
    /// Login failed on the server's side (00935:347-350).
    pub(crate) fn server_failure() -> Self {
        Self::text("Handshake Failed - Server Failure")
    }
    /// The cluster is going down (00112:1803-1810), at `when` (FILETIME).
    pub(crate) fn shutting_down(when: u64) -> Self {
        let mut close = Self::coded("ACL_SHUTTINGDOWN");
        close.args.push(("when", ClosedArg::ShortTime(when)));
        close
    }
    /// The connection ends with an error the server could not handle (00112:3872).
    pub(crate) fn unhandled() -> Self {
        Self::coded("UNHANDLEDEXCEPTION")
    }
    /// The account's subscription changed: it logs in again under the new terms.
    pub(crate) fn subscription_changed() -> Self {
        Self::text("Your account's subscription changed; please log in again")
    }
    /// No game time left while playing (00112:2153-2161).
    pub(crate) fn game_time_expired() -> Self {
        Self::coded("GAMETIMEEXPIRED")
    }
    /// A GM banned or deactivated the account while it was online (00112:2232-2240).
    pub(crate) fn access_revoked(banned: bool) -> Self {
        Self::coded(if banned { "ACCOUNTBANNED" } else { "ACCOUNTNOTACTIVE" })
    }
    /// Every connection slot is taken (`Proxy full (limit={limit})`).
    pub(crate) fn full(limit: usize) -> Self {
        let mut close = Self::coded("ACL_PROXYFULL");
        close.args.push(("limit", ClosedArg::Int(i64::try_from(limit).unwrap_or(i64::MAX))));
        close
    }
    /// The handshake refused the client's packet.
    pub(crate) fn denied(denial: Denial) -> Option<Self> {
        Some(match denial {
            Denial::MalformedPacket | Denial::UnsupportedUsernameEncoding | Denial::CryptoNegotiation => {
                Self::corrupt()
            }
            Denial::IncompatibleProtocol => Self::coded("HANDSHAKE_INCOMPATIBLEPROTOCOL"),
            Denial::IncompatibleVersion => Self::coded("HANDSHAKE_INCOMPATIBLEVERSION"),
            Denial::IncompatibleBuild => Self::coded("HANDSHAKE_INCOMPATIBLEBUILD"),
            Denial::IncompatibleRelease => Self::coded("HANDSHAKE_INCOMPATIBLERELEASE"),
            Denial::IncompatibleRegion => Self::coded("HANDSHAKE_INCOMPATIBLEREGION"),
            Denial::PublicKeyMismatch => Self::coded("HANDSHAKE_INCOMPATIBLEPUBLICKEY"),
            // The client's packet did not decrypt: it would not read ours either.
            Denial::DecryptionFailed => return None,
            Denial::VipMismatch => Self::text("Handshake Failed - VIP Key must match user name"),
            Denial::ChallengeMismatch => Self::text(
                "Handshake Failed - Incorrect Response to Server Challenge - Hash Mismatch",
            ),
            Denial::ProofMismatch => Self::coded("HANDSHAKE_FAILEDVERIFICATION"),
            Denial::AccountRejected => Self::message("LoginAuthFailed"),
            Denial::InvalidAccountReply => Self::server_failure(),
        })
    }
    /// A refused login, in the message the client knows for it (cfg.messages keys and
    /// transport-closed codes, 00935:339-350).
    pub(crate) fn refused(refusal: AccountRefusal) -> Self {
        match refusal {
            AccountRefusal::BadCredentials => Self::message("LoginAuthFailed"),
            AccountRefusal::InsufficientGameTime => {
                Self::message("AutLogonFailureInsufficientGameTime")
            }
            AccountRefusal::Banned => Self::coded("ACCOUNTBANNED"),
            AccountRefusal::Inactive => Self::coded("ACCOUNTNOTACTIVE"),
            AccountRefusal::AddressNotAllowed(address) => {
                let mut close = Self::coded("ACL_IPADDRESSNOTALLOWED");
                close.args.push(("address", ClosedArg::Text(address.to_string())));
                close
            }
            AccountRefusal::Full { limit } => Self::full(limit),
            AccountRefusal::UnusableUsername => Self::text(UNUSABLE_USERNAME),
        }
    }
}
/// A closed-connection message argument.
#[derive(Debug, Clone, PartialEq)]
pub enum ClosedArg {
    Int(i64),
    Text(String),
    /// A FILETIME the client formats as a short time: `(UE_TIMESHRT, when)`.
    ShortTime(u64),
}

/// The packet that closes a client connection: a bare `exceptions.GPSTransportClosed`
/// (00935:573-595), reduced as Python reduces an exception, `(class, (reason,), __dict__)`,
/// with the attributes its constructor sets. The client raises it as it reads it
/// (00112:61-65); the caller encrypts it once the session key exists (00935:558).
pub(crate) fn transport_closed(
    close: &TransportClosed,
    logged_on_users: usize,
    clock: u64,
) -> Result<Vec<u8>> {
    let mut g = Graph { root: 0, nodes: Vec::new() };
    let mut put = |value: Value| {
        g.nodes.push(value);
        g.nodes.len() - 1
    };
    let reason = || Value::Bytes(close.reason.as_bytes().to_vec());
    let class = put(Value::Global(b"exceptions.GPSTransportClosed".to_vec()));
    let first = put(reason());
    let args = put(Value::Tuple(vec![first]));
    let mut reason_args = Vec::with_capacity(close.args.len());
    for (name, value) in &close.args {
        let key = put(Value::Bytes(name.as_bytes().to_vec()));
        let value = match value {
            ClosedArg::Int(value) => put(Value::Int(*value)),
            ClosedArg::Text(value) => put(Value::Bytes(value.as_bytes().to_vec())),
            ClosedArg::ShortTime(when) => {
                let kind = put(Value::Int(UE_TIMESHRT));
                let when = put(Value::Int(i64::try_from(*when)?));
                put(Value::Tuple(vec![kind, when]))
            }
        };
        reason_args.push((key, value));
    }
    let mut state = Vec::new();
    for (name, value) in [
        (b"reason".as_slice(), reason()),
        (
            b"reasonCode",
            close
                .code
                .map_or(Value::None, |code| Value::Bytes(code.as_bytes().to_vec())),
        ),
        (b"reasonArgs", Value::Dict(reason_args)),
        (b"machoVersion", Value::Int(MACHO)),
        (b"version", Value::Float(BOOT_VERSION)),
        (b"build", Value::Int(BUILD)),
        (b"codename", Value::Bytes(CODENAME.to_vec())),
        (b"region", Value::Bytes(REGION.to_vec())),
        (b"loggedOnUserCount", Value::Int(i64::try_from(logged_on_users)?)),
        (b"origin", Value::Bytes(ORIGIN.to_vec())),
        (b"clock", Value::Int(i64::try_from(clock)?)),
    ] {
        let key = put(Value::Bytes(name.to_vec()));
        let value = put(value);
        state.push((key, value));
    }
    let state = put(Value::Dict(state));
    let data = put(Value::Tuple(vec![class, args, state]));
    let root = put(Value::Reduce { data, list: Vec::new(), dict: Vec::new() });
    g.root = root;
    Ok(crucysian_protocol::encode_legacy(
        &g,
        crucysian_protocol::Limits { bytes: 4096, nodes: 96, depth: 8, container_items: 32, shared: 96 },
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::{
        BigUint, RsaPrivateKey, RsaPublicKey,
        pkcs1v15::{Signature, VerifyingKey},
        pkcs8::{EncodePrivateKey, LineEnding},
        signature::Verifier,
    };
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
    };
    static FIXTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn unhex(s: &str) -> Vec<u8> {
        s.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|v| u8::from_str_radix(std::str::from_utf8(v).unwrap(), 16).unwrap())
            .collect()
    }
    fn fixture() -> (NetworkIdentity, Vec<u8>) {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/cryptoapi-disposable.json")).unwrap();
        let blob = unhex(fixture["private_blob"].as_str().unwrap());
        let size = u32::from_le_bytes(blob[12..16].try_into().unwrap()) as usize / 8;
        let n = BigUint::from_bytes_le(&blob[20..20 + size]);
        let e = BigUint::from(u32::from_le_bytes(blob[16..20].try_into().unwrap()));
        let p = BigUint::from_bytes_le(&blob[20 + size..20 + size + size / 2]);
        let q = BigUint::from_bytes_le(&blob[20 + size + size / 2..20 + 2 * size]);
        let d = BigUint::from_bytes_le(&blob[20 + size * 7 / 2..20 + size * 9 / 2]);
        let key = RsaPrivateKey::from_components(n, e, d, vec![p, q]).unwrap();
        let name = format!(
            "crucysian-gps-fixture-{}-{}",
            std::process::id(),
            FIXTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        fs::write(&path, key.to_pkcs8_pem(LineEnding::LF).unwrap().as_bytes()).unwrap();
        let identity = NetworkIdentity::load(&path).unwrap();
        fs::remove_file(path).unwrap();
        (
            identity,
            unhex(fixture["session_simpleblob"].as_str().unwrap()),
        )
    }
    fn table() -> Vec<Vec<u8>> {
        let mut v: Vec<Vec<u8>> = (0..195)
            .map(|i| format!("synthetic-entry-{i}").into_bytes())
            .collect();
        v[9] = b"categoryID".to_vec();
        v
    }
    fn settings(mode: PasswordMode) -> Settings {
        Settings {
            logged_on_users: 0,
            queue_position: 1,
            proxy_node_id: 1,
            update_info: UpdateInfo::Unavailable,
            password_mode: mode,
            global_config: GlobalConfig::Unavailable,
            version_proof: VersionProof::ReadOnly,
        }
    }
    // The following tiny wire builders encode the source-described unshared v0
    // primitives directly, rather than invoking the production graph encoder.
    fn wire_bytes(data: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        match data.len() {
            0 => v.push(14),
            1 => {
                v.push(15);
                v.push(data[0])
            }
            _ => {
                v.push(19);
                compact_size(&mut v, data.len()).unwrap();
                v.extend_from_slice(data)
            }
        }
        v
    }
    fn wire_int(n: i64) -> Vec<u8> {
        match n {
            -1 => vec![7],
            0 => vec![8],
            1 => vec![9],
            -128..=127 => vec![6, n as i8 as u8],
            -32768..=32767 => {
                let mut v = vec![5];
                v.extend_from_slice(&(n as i16).to_le_bytes());
                v
            }
            _ => {
                let mut v = vec![4];
                v.extend_from_slice(&(n as i32).to_le_bytes());
                v
            }
        }
    }
    fn wire_tuple(values: Vec<Vec<u8>>) -> Vec<u8> {
        let mut v = match values.len() {
            0 => vec![36],
            1 => vec![37],
            2 => vec![44],
            n => vec![20, n as u8],
        };
        for item in values {
            v.extend_from_slice(&item)
        }
        v
    }
    fn wire_dict(values: Vec<(&str, Vec<u8>)>) -> Vec<u8> {
        let mut v = vec![22, values.len() as u8];
        for (k, value) in values {
            v.extend_from_slice(&value);
            v.extend_from_slice(&wire_bytes(k.as_bytes()))
        }
        v
    }
    fn packet(body: Vec<u8>) -> Vec<u8> {
        let mut v = vec![0x7e, 0, 0, 0, 0];
        v.extend(body);
        v
    }
    fn compatibility(name: &str) -> Vec<u8> {
        let mut version = vec![10];
        version.extend_from_slice(&7.31f64.to_le_bytes());
        packet(wire_tuple(vec![
            wire_int(BIRTHDAY),
            wire_int(MACHO),
            wire_int(0),
            version,
            wire_int(BUILD),
            wire_bytes(name.as_bytes()),
        ]))
    }
    fn context(key_version: &[u8; 20], blob: &[u8]) -> Vec<u8> {
        packet(wire_tuple(vec![
            wire_bytes(key_version),
            wire_dict(vec![("crypting_sessionkey", wire_bytes(blob))]),
        ]))
    }
    fn secure(password: Option<&str>) -> Vec<u8> {
        let mut version = vec![10];
        version.extend_from_slice(&7.31f64.to_le_bytes());
        let none = vec![1];
        let pass = password.map_or_else(|| none.clone(), |p| wire_bytes(p.as_bytes()));
        let hash = if password.is_none() {
            wire_bytes(&[0x27; 20])
        } else {
            none.clone()
        };
        let d = wire_dict(vec![
            ("macho_version", wire_int(320)),
            ("boot_version", version),
            ("boot_build", wire_int(360229)),
            ("boot_codename", wire_bytes(CODENAME)),
            ("boot_region", wire_bytes(REGION)),
            ("user_name", wire_bytes(b"Pilot")),
            ("user_password", pass),
            ("user_password_hash", hash),
            ("user_languageid", wire_bytes(b"EN")),
            ("user_affiliateid", wire_int(0)),
        ]);
        packet(wire_tuple(vec![wire_bytes(&[0x44; 64]), d]))
    }
    fn body(action: &Action, expected: Protection) -> &[u8] {
        match action {
            Action::Send { protection, body } if *protection == expected => body,
            _ => panic!("unexpected action"),
        }
    }
    fn connect<'a>(
        identity: &'a NetworkIdentity,
        table: &'a [Vec<u8>],
        mode: PasswordMode,
        blob: &[u8],
    ) -> GpsHandshake<'a> {
        let mut h = GpsHandshake::new(identity, table, settings(mode)).unwrap();
        let hello = h.start().unwrap();
        let g = decode(body(&hello, Protection::Plain), limits()).unwrap();
        let t = tuple(&g, g.root, 7).unwrap();
        assert_eq!(integer(&g, t[0]).unwrap(), BIRTHDAY);
        assert_eq!(integer(&g, t[1]).unwrap(), MACHO);
        assert!(
            h.receive(&compatibility("EVE-EVE-TRANQUILITY@ccp"))
                .unwrap()
                .is_empty()
        );
        let v = h.key_version;
        let reply = h.receive(&context(&v, blob)).unwrap();
        let g = decode(body(&reply[0], Protection::Plain), limits()).unwrap();
        assert_eq!(raw(&g, g.root, table).unwrap(), b"OK CC");
        h
    }
    fn challenge_response(
        h: &GpsHandshake<'_>,
        action: &Action,
        table: &[Vec<u8>],
        identity: &NetworkIdentity,
    ) -> Vec<u8> {
        let plaintext = h
            .session_cipher()
            .unwrap()
            .decrypt(body(action, Protection::SessionEncrypted))
            .unwrap();
        let g = decode(&plaintext, limits()).unwrap();
        let t = tuple(&g, g.root, 4).unwrap();
        let server = raw(&g, t[0], table).unwrap();
        assert_eq!(server.len(), 64);
        let response = field(&g, t[3], b"challenge_responsehash", table).unwrap();
        assert_eq!(
            raw(&g, response, table).unwrap(),
            crypto_hash_bytes(&[0x44; 64], table).unwrap()
        );
        let signed = tuple(&g, t[1], 2).unwrap();
        let packed = raw(&g, signed[0], table).unwrap();
        let sig = raw(&g, signed[1], table).unwrap();
        let wrapped = decode(packed, limits()).unwrap();
        assert_eq!(
            raw(&wrapped, wrapped.root, table).unwrap(),
            READ_ONLY_VERSION_PROOF
        );
        let blob = identity.public_key_blob().unwrap();
        let n = BigUint::from_bytes_le(&blob[20..]);
        let e = BigUint::from(u32::from_le_bytes(blob[16..20].try_into().unwrap()));
        let public = RsaPublicKey::new(n, e).unwrap();
        let mut signature = sig.to_vec();
        signature.reverse();
        let signature = Signature::try_from(signature.as_slice()).unwrap();
        VerifyingKey::<Sha1>::new(public)
            .verify(packed, &signature)
            .unwrap();
        let digest = crypto_hash_bytes(server, table).unwrap();
        packet(wire_tuple(vec![
            wire_bytes(&digest),
            wire_bytes(b""),
            wire_int(320),
        ]))
    }
    #[test]
    fn source_derived_v0_hash_vectors_and_proof_bytes() {
        let t = table();
        for (input, expected) in [
            (b"".as_slice(), "26199c7219697da4adbcf1829fec36f49b5adb73"),
            (b"A".as_slice(), "f163edd1b361a6df20cab0f3d6901af9f2de4c9e"),
            (
                b"categoryID".as_slice(),
                "ee78fd7b50cc3170a5457d57d5f464546c274cfc",
            ),
            (
                [0, 255].as_slice(),
                "d38731d24f1df20ffd6c82ab5fe80d916bbc526d",
            ),
        ] {
            assert_eq!(
                crypto_hash_bytes(input, &t).unwrap().as_slice(),
                unhex(expected)
            );
        }
        let challenge: Vec<u8> = (0..64).collect();
        assert_eq!(
            crypto_hash_bytes(&challenge, &t).unwrap().as_slice(),
            unhex("7f05834ed8e0631b1b7bf0e3469667e7a0b1ea3e")
        );
        let plain = marshal_unique_bytes(&vec![0x61; 255], &t).unwrap();
        assert_eq!(&plain[5..11], &[19, 255, 255, 0, 0, 0]);
        assert_eq!(READ_ONLY_VERSION_PROOF.len(), 128);
    }
    #[test]
    fn invalid_compatibility_and_wrong_key_are_rejected() {
        let (id, blob) = fixture();
        let table = table();
        let mut h = GpsHandshake::new(&id, &table, settings(PasswordMode::PlaintextV1)).unwrap();
        h.start().unwrap();
        assert!(
            h.receive(&compatibility("EVE-EVE-TRANQUILITY@wrong"))
                .is_err()
        );
        assert_eq!(h.state(), State::Failed);
        assert_eq!(h.denial(), Some(Denial::IncompatibleRegion));
        let mut h = GpsHandshake::new(&id, &table, settings(PasswordMode::PlaintextV1)).unwrap();
        h.start().unwrap();
        h.receive(&compatibility("EVE-EVE-TRANQUILITY@ccp"))
            .unwrap();
        let mut key = h.key_version;
        key[0] ^= 1;
        assert!(h.receive(&context(&key, &blob)).is_err());
        assert_eq!(h.denial(), Some(Denial::PublicKeyMismatch));
        assert!(h.session_cipher().is_none());
    }
    #[test]
    fn encrypted_v0_dev_flow_requires_vip_and_readonly_proof() {
        let (id, blob) = fixture();
        let table = table();
        let mut h = GpsHandshake::new(&id, &table, settings(PasswordMode::LegacyHashV0)).unwrap();
        h.start().unwrap();
        h.receive(&compatibility("EVE-EVE-TRANQUILITY@ccp"))
            .unwrap();
        let vip = crypto_hash_casefold_ascii("Pilot", false, &table).unwrap();
        let vk = packet(wire_tuple(vec![
            vec![1],
            wire_bytes(b"VK"),
            wire_bytes(&vip),
        ]));
        h.receive(&vk).unwrap();
        let v = h.key_version;
        h.receive(&context(&v, &blob)).unwrap();
        let encrypted = h.session_cipher().unwrap().encrypt(&secure(None)).unwrap();
        let actions = h.receive(&encrypted).unwrap();
        assert_eq!(actions.len(), 3);
        let version = h
            .session_cipher()
            .unwrap()
            .decrypt(body(&actions[0], Protection::SessionEncrypted))
            .unwrap();
        let decoded = decode(&version, limits()).unwrap();
        assert_eq!(integer(&decoded, decoded.root).unwrap(), 0);
        let response = challenge_response(&h, &actions[1], &table, &id);
        match &actions[2] {
            Action::VerifyVip {
                username,
                was_unicode,
                raw_username,
                expected,
            } => {
                assert_eq!(username, "Pilot");
                assert!(!was_unicode);
                assert_eq!(raw_username.as_deref(), Some(b"Pilot".as_slice()));
                assert_eq!(*expected, vip)
            }
            _ => panic!("expected VIP verification"),
        };
        h.complete_vip_validation(true).unwrap();
        let encrypted = h.session_cipher().unwrap().encrypt(&response).unwrap();
        let auth = h.receive(&encrypted).unwrap();
        match &auth[0] {
            Action::Authenticate(c) => {
                assert_eq!(c.username, "Pilot");
                assert!(
                    matches!(&c.password,PasswordEvidence::LegacyHash(v) if v.as_slice()==[0x27;20])
                );
            }
            _ => panic!("expected account handoff"),
        };
        assert_eq!(h.state(), State::AccountDecision);
        let mut b = Builder::new();
        let updates = b.add(Value::List(vec![]));
        let hash = b.add(Value::None);
        let userid = b.int(7);
        let session = b.dict(vec![(b"userid", userid)]);
        let session_id = b.int(9);
        let client_id = b.int(11);
        let root = b.dict(vec![
            (b"live_updates", updates),
            (b"client_hash", hash),
            (b"sessionID", session_id),
            (b"user_clientid", client_id),
            (b"session_init", session),
        ]);
        let reply = Graph {
            root,
            nodes: b.nodes,
        };
        let ack = h.finish_account(reply).unwrap();
        let plaintext = h
            .session_cipher()
            .unwrap()
            .decrypt(body(&ack, Protection::SessionEncrypted))
            .unwrap();
        let decoded = decode(&plaintext, limits()).unwrap();
        assert!(field(&decoded, decoded.root, b"live_updates", &table).is_ok());
        assert_eq!(h.state(), State::AuthenticationAcknowledged);
    }
    #[test]
    fn encrypted_v1_plaintext_requires_second_packet_and_bad_proof_rejected() {
        let (id, blob) = fixture();
        let table = table();
        let mut h = connect(&id, &table, PasswordMode::PlaintextV1, &blob);
        let initial = h.session_cipher().unwrap().encrypt(&secure(None)).unwrap();
        let v = h.receive(&initial).unwrap();
        let p = h
            .session_cipher()
            .unwrap()
            .decrypt(body(&v[0], Protection::SessionEncrypted))
            .unwrap();
        let g = decode(&p, limits()).unwrap();
        assert_eq!(integer(&g, g.root).unwrap(), 1);
        let password = h
            .session_cipher()
            .unwrap()
            .encrypt(&secure(Some("correct horse")))
            .unwrap();
        let actions = h.receive(&password).unwrap();
        let mut response = challenge_response(&h, &actions[0], &table, &id);
        let last = response.len() - 1;
        response[last] ^= 1;
        let encrypted = h.session_cipher().unwrap().encrypt(&response).unwrap();
        assert!(h.receive(&encrypted).is_err());
        assert_eq!(h.state(), State::Failed);
        assert_eq!(h.denial(), Some(Denial::ProofMismatch));
        assert!(h.session_cipher().is_none());
        // The closed packet is still encrypted under the key the client holds.
        let client = id.unwrap_session(&blob).unwrap();
        let close = TransportClosed::denied(Denial::ProofMismatch).unwrap();
        let packet = client.decrypt(&h.closed_frame(&close, 1).unwrap()).unwrap();
        assert!(String::from_utf8_lossy(&packet).contains("HANDSHAKE_FAILEDVERIFICATION"));
    }
    #[test]
    fn a_refused_account_is_told_under_the_session_key() {
        let (id, blob) = fixture();
        let table = table();
        let mut h = connect(&id, &table, PasswordMode::PlaintextV1, &blob);
        let initial = h.session_cipher().unwrap().encrypt(&secure(None)).unwrap();
        h.receive(&initial).unwrap();
        let second = h
            .session_cipher()
            .unwrap()
            .encrypt(&secure(Some("correct horse")))
            .unwrap();
        let sent = h.receive(&second).unwrap();
        let proof = challenge_response(&h, &sent[0], &table, &id);
        let encrypted = h.session_cipher().unwrap().encrypt(&proof).unwrap();
        assert!(matches!(h.receive(&encrypted).unwrap()[0], Action::Authenticate(_)));
        h.reject_account().unwrap();
        assert!(h.session_cipher().is_none());
        let client = id.unwrap_session(&blob).unwrap();
        let close = TransportClosed::refused(AccountRefusal::Banned);
        let packet = client.decrypt(&h.closed_frame(&close, 1).unwrap()).unwrap();
        assert!(String::from_utf8_lossy(&packet).contains("ACCOUNTBANNED"));
    }
    #[test]
    fn password_string_arrives_as_text_or_its_object() {
        let read = |nodes: Vec<Value>| {
            let g = Graph { root: 0, nodes };
            password_text(&g, 0, &[]).map(|p| p.as_str().to_owned())
        };
        assert_eq!(read(vec![Value::Unicode("пароль".into())]).unwrap(), "пароль");
        // copy_reg._reconstructor(PasswordString, unicode, text)
        let reduce = vec![
            Value::Reduce { data: 1, list: vec![], dict: vec![] },
            Value::Tuple(vec![2, 3]),
            Value::Global(b"copy_reg._reconstructor".to_vec()),
            Value::Tuple(vec![4, 5, 6]),
            Value::Global(b"util.PasswordString".to_vec()),
            Value::Global(b"__builtin__.unicode".to_vec()),
            Value::Unicode("test1".into()),
        ];
        assert_eq!(read(reduce).unwrap(), "test1");
        let instance = vec![
            Value::Instance { class: 1, state: 2 },
            Value::Bytes(b"util.PasswordString".to_vec()),
            Value::Unicode("test1".into()),
        ];
        assert_eq!(read(instance).unwrap(), "test1");
        // Another class, or two texts, is not a password.
        let foreign = vec![
            Value::Instance { class: 1, state: 2 },
            Value::Global(b"util.KeyVal".to_vec()),
            Value::Unicode("test1".into()),
        ];
        assert!(read(foreign).is_err());
        let two = vec![
            Value::Instance { class: 1, state: 2 },
            Value::Global(b"util.PasswordString".to_vec()),
            Value::Tuple(vec![3, 4]),
            Value::Unicode("a".into()),
            Value::Unicode("b".into()),
        ];
        assert!(read(two).is_err());
        assert!(read(vec![Value::Int(1)]).is_err());
    }
    #[test]
    fn plaintext_handoff_and_authoritative_reply_are_required() {
        let (id, blob) = fixture();
        let table = table();
        let mut h = connect(&id, &table, PasswordMode::PlaintextV1, &blob);
        let initial = h.session_cipher().unwrap().encrypt(&secure(None)).unwrap();
        h.receive(&initial).unwrap();
        let second = h
            .session_cipher()
            .unwrap()
            .encrypt(&secure(Some("correct horse")))
            .unwrap();
        let sent = h.receive(&second).unwrap();
        let proof = challenge_response(&h, &sent[0], &table, &id);
        let encrypted = h.session_cipher().unwrap().encrypt(&proof).unwrap();
        let result = h.receive(&encrypted).unwrap();
        match &result[0] {
            Action::Authenticate(c) => {
                assert_eq!(c.username, "Pilot");
                assert!(
                    matches!(&c.password,PasswordEvidence::Plaintext(p) if p.as_str()=="correct horse")
                );
            }
            _ => panic!("expected account handoff"),
        }
        let invalid = Graph {
            root: 0,
            nodes: vec![Value::Dict(vec![])],
        };
        assert!(h.finish_account(invalid).is_err());
        assert_eq!(h.state(), State::Failed);
        assert_eq!(h.denial(), Some(Denial::InvalidAccountReply));
        assert!(h.session_cipher().is_none());
    }
    #[test]
    fn queue_query_finishes_without_authentication() {
        let (id, _) = fixture();
        let table = table();
        let mut h = GpsHandshake::new(&id, &table, settings(PasswordMode::LegacyHashV0)).unwrap();
        h.start().unwrap();
        h.receive(&compatibility("EVE-EVE-TRANQUILITY@ccp"))
            .unwrap();
        let request = packet(wire_tuple(vec![vec![1], wire_bytes(b"QC")]));
        let output = h.receive(&request).unwrap();
        let graph = decode(body(&output[0], Protection::Plain), limits()).unwrap();
        assert_eq!(integer(&graph, graph.root).unwrap(), 1);
        assert_eq!(h.state(), State::QueueQueryComplete);
        assert!(h.session_cipher().is_none());
    }
    #[test]
    fn unicode_vip_mismatch_cannot_be_approved_by_accident() {
        let (id, blob) = fixture();
        let table = table();
        let mut h = GpsHandshake::new(&id, &table, settings(PasswordMode::LegacyHashV0)).unwrap();
        h.start().unwrap();
        h.receive(&compatibility("EVE-EVE-TRANQUILITY@ccp"))
            .unwrap();
        let vk = packet(wire_tuple(vec![
            vec![1],
            wire_bytes(b"VK"),
            wire_bytes(&[0x22; 20]),
        ]));
        h.receive(&vk).unwrap();
        let v = h.key_version;
        h.receive(&context(&v, &blob)).unwrap();
        let initial = h.session_cipher().unwrap().encrypt(&secure(None)).unwrap();
        h.receive(&initial).unwrap();
        // Even if the host reports success, Unicode is independently checked.
        h.credentials.as_mut().unwrap().was_unicode = true;
        assert!(h.complete_vip_validation(true).is_err());
        assert_eq!(h.denial(), Some(Denial::VipMismatch));
        assert!(h.session_cipher().is_none());
    }
    #[test]
    #[ignore = "requires the client profile of a built universe"]
    fn target_binary_table_resolves_source_derived_hash() {
        let path = crate::bulk_publication::test_profile_path().unwrap();
        let table = crucysian_tools::client_profile::ClientProfile::read(&path)
            .unwrap()
            .marshal_table();
        assert_eq!(table.len(), 195);
        assert_eq!(table[9], b"categoryID");
        assert_eq!(
            crypto_hash_bytes(b"categoryID", &table).unwrap().as_slice(),
            unhex("ee78fd7b50cc3170a5457d57d5f464546c274cfc")
        );
    }
    #[test]
    fn challenge_uses_host_supplied_global_configuration() {
        let (id, blob) = fixture();
        let table = table();
        let mut config = Builder::new();
        let value = config.int(42);
        let root = config.dict(vec![(b"localSetting", value)]);
        let mut options = settings(PasswordMode::LegacyHashV0);
        options.global_config = GlobalConfig::Provided(Graph {
            root,
            nodes: config.nodes,
        });
        let mut h = GpsHandshake::new(&id, &table, options).unwrap();
        h.start().unwrap();
        h.receive(&compatibility("EVE-EVE-TRANQUILITY@ccp"))
            .unwrap();
        let v = h.key_version;
        h.receive(&context(&v, &blob)).unwrap();
        let initial = h.session_cipher().unwrap().encrypt(&secure(None)).unwrap();
        let actions = h.receive(&initial).unwrap();
        let plain = h
            .session_cipher()
            .unwrap()
            .decrypt(body(&actions[1], Protection::SessionEncrypted))
            .unwrap();
        let graph = decode(&plain, limits()).unwrap();
        let tuple = tuple(&graph, graph.root, 4).unwrap();
        let config = field(&graph, tuple[3], b"config_vals", &table).unwrap();
        let value = field(&graph, config, b"localSetting", &table).unwrap();
        assert_eq!(integer(&graph, value).unwrap(), 42);
    }
    #[test]
    fn py27_ucs2_casefold_matches_exhaustive_independent_python2_digest() {
        // Independent owned CPython 2.7.18 (same Unicode 5.2 data as target)
        // generated the SHA-1 over all 65,536 folded little-endian UCS-2 units.
        let mut h = Sha1::new();
        for cp in 0..=u16::MAX {
            h.update(py27_fold_unit(cp).to_le_bytes())
        }
        assert_eq!(
            h.finalize().as_slice(),
            unhex("a7723e1235a68570fdc344e2ce73bd9309865dc6")
        );
    }
    #[test]
    fn python2_unicode_hash_golden_covers_narrow_and_unpaired_units() {
        // Independent owned Python-2.7 helper with source-derived marshal rules.
        let samples: &[(&[u16], &str)] = &[
            (&[], "0b3f2536291426e1b7f7453d6e875c8faf3f0137"),
            (&[0x41], "2e59bb175c3e43d54c7c926757bce88c6d042bfb"),
            (&[0xe9, 0xe9], "91971a9af286b9a70e1247fc9044ac319cc3301a"),
            (&[0x41, 0xe9], "0b1de4a0f7b563bb027426cfa7b4921122a5872e"),
            (&[0xdf], "7737839d56c02590088b872be144b4bca38f4edc"),
            (&[0x3a3, 0x3c2], "6a8c662c332e31d648cf9e446c628af07bcca39b"),
            (&[0x130, 0x131], "a7647862212c2eba9395aecfcc2434ef54cf38b8"),
            (&[0x212a], "d1c399f28ad690009f7314b40f12400b242b7fde"),
            (
                &[0xd801, 0xdc00],
                "30509185f15da1395022fe37037d6d75279a2ccc",
            ),
            (&[0xd800, 0x58], "38a530eadbb7d32d22f161e045549967e88814ab"),
            (
                &[0xd801, 0xdc00, 0x41],
                "b1ec66e7b4c7769cdcb6a43b6f5b8609e9c3922b",
            ),
            (
                &[0x4e2d, 0x56fd],
                "01786b053e193a8242de497ebd09ec0d23782739",
            ),
        ];
        for (units, expected) in samples {
            assert_eq!(
                crypto_hash_casefold_unicode_units(units)
                    .unwrap()
                    .as_slice(),
                unhex(expected)
            );
        }
        // Narrow Python 2 leaves non-BMP case pairs as surrogate code units;
        // modern Unicode lowercasing changes U+10400, so do not use it here.
        assert_eq!(
            crypto_hash_casefold_unicode("\u{10400}").unwrap(),
            crypto_hash_casefold_unicode_units(&[0xd801, 0xdc00]).unwrap()
        );
    }
    #[test]
    fn byte_case_hash_requires_caller_supplied_locale_and_preserves_cp1252() {
        let mut case = ByteCaseTable {
            upper: [0; 256],
            lower: [0; 256],
        };
        for n in 0..=255usize {
            case.upper[n] = n as u8;
            case.lower[n] = n as u8;
        }
        for c in b'a'..=b'z' {
            case.upper[c as usize] = c - 32;
        }
        for c in b'A'..=b'Z' {
            case.lower[c as usize] = c + 32;
        }
        let strings = table();
        assert_eq!(
            crypto_hash_casefold_bytes(&[0x8a, 0x9a, b'A'], &case, &strings)
                .unwrap()
                .as_slice(),
            unhex("496a83adb4fa1d966a02306ec29e10cdf54cada4")
        );
        // Owned Python 2, English_United Kingdom.1252 locale: CRT casing is
        // byte based and may differ even for values interpreted as cp1252.
        case.upper[0xaa] = 0x8a;
        case.lower[0x8a] = 0xaa;
        case.upper[0x9a] = b'z';
        assert_eq!(
            crypto_hash_casefold_bytes(&[0x8a, 0x9a, b'A'], &case, &strings)
                .unwrap()
                .as_slice(),
            unhex("f1fc980bd057244d25eaf719a654557f142e3933")
        );
        assert_eq!(decode_cp1252(&[0x80, 0xe9]).unwrap(), "€é");
        assert!(decode_cp1252(&[0x81]).is_err());
        let mut b = Builder::new();
        let id = b.bytes(&[0x80, 0xe9]);
        let g = decode(&b.finish(id).unwrap(), limits()).unwrap();
        let name = username(&g, id, &strings).unwrap();
        assert_eq!(name.decoded, "€é");
        assert_eq!(name.raw.as_deref(), Some([0x80, 0xe9].as_slice()));
        let mut b = Builder::new();
        let id = b.add(Value::UnicodeUnits(vec![0xd800]));
        let g = decode(&b.finish(id).unwrap(), limits()).unwrap();
        assert!(username(&g, id, &strings).is_err());
    }
}

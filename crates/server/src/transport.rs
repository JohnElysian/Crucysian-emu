//! Bounded TCP transport for the provisional GPS handshake, not a game session.
//! The host supplies real VIP and account decisions; no client is launched here.
use crate::{
    crypto::{NetworkIdentity, SessionCipher},
    gps::{
        AccountRefusal, AccountRefused, AccountRequest, Action, Denial, GpsHandshake, Settings,
        State, TransportClosed,
    },
};
use anyhow::{Result, anyhow, bail, ensure};
use crucysian_protocol::Graph;
use std::{
    future::Future,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

/// Fixed, non-sensitive transport metadata; no packet bytes, account names,
/// credentials or dynamically formatted error messages are retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportOutcome {
    Accepted,
    CapacityRejected,
    /// Not the EVE client: dropped before the handshake.
    ProgramRefused,
    Phase,
    Denied(Denial),
    CleanEof,
    QueueComplete,
    Established,
    ReadIdleTimeout,
    WriteTimeout,
    HandshakeDeadline,
    HostTimeout,
    FrameTruncated,
    FrameTooLarge,
    HandoffClosed,
    Io(io::ErrorKind),
    Failed,
    Cancelled,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportEvent {
    pub connection_id: u64,
    pub peer: SocketAddr,
    pub state: State,
    pub outcome: TransportOutcome,
}
impl TransportEvent {
    /// Serialization is intentionally caller-driven, away from the I/O task.
    pub fn to_json(self) -> serde_json::Value {
        let (outcome, detail) = match self.outcome {
            TransportOutcome::Accepted => ("accepted", None),
            TransportOutcome::CapacityRejected => ("capacity_rejected", None),
            TransportOutcome::ProgramRefused => ("program_refused", None),
            TransportOutcome::Phase => ("phase", None),
            TransportOutcome::Denied(value) => ("denied", Some(format!("{value:?}"))),
            TransportOutcome::CleanEof => ("clean_eof", None),
            TransportOutcome::QueueComplete => ("queue_complete", None),
            TransportOutcome::Established => ("established", None),
            TransportOutcome::ReadIdleTimeout => ("read_idle_timeout", None),
            TransportOutcome::WriteTimeout => ("write_timeout", None),
            TransportOutcome::HandshakeDeadline => ("handshake_deadline", None),
            TransportOutcome::HostTimeout => ("host_timeout", None),
            TransportOutcome::FrameTruncated => ("frame_truncated", None),
            TransportOutcome::FrameTooLarge => ("frame_too_large", None),
            TransportOutcome::HandoffClosed => ("handoff_closed", None),
            TransportOutcome::Io(kind) => ("io", Some(format!("{kind:?}"))),
            TransportOutcome::Failed => ("failed", None),
            TransportOutcome::Cancelled => ("cancelled", None),
        };
        serde_json::json!({"connection_id":self.connection_id,"peer":self.peer.to_string(),
            "state":format!("{:?}",self.state),"outcome":outcome,"detail":detail})
    }
}
#[derive(Clone)]
pub struct TransportObserver {
    sender: mpsc::Sender<TransportEvent>,
    dropped: Arc<AtomicU64>,
}
impl TransportObserver {
    pub fn channel(capacity: usize) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        ensure!(capacity > 0, "invalid transport observer capacity");
        let (sender, receiver) = mpsc::channel(capacity);
        Ok((
            Self {
                sender,
                dropped: Arc::new(AtomicU64::new(0)),
            },
            receiver,
        ))
    }
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
    fn record(&self, event: TransportEvent) {
        if self.sender.try_send(event).is_err() {
            let _ = self
                .dropped
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    Some(n.saturating_add(1))
                });
        }
    }
}

#[derive(Clone)]
struct Trace {
    observer: Option<TransportObserver>,
    connection_id: u64,
    peer: SocketAddr,
    state: Option<Arc<AtomicU8>>,
}
impl Trace {
    fn state(&self) -> State {
        match self
            .state
            .as_ref()
            .map_or(0, |state| state.load(Ordering::Relaxed))
        {
            1 => State::Compatibility,
            2 => State::VipOrContext,
            3 => State::Context,
            4 => State::SecureInitial,
            5 => State::SecurePassword,
            6 => State::VipValidation,
            7 => State::ProofResponse,
            8 => State::AccountDecision,
            9 => State::AuthenticationAcknowledged,
            10 => State::QueueQueryComplete,
            11 => State::Failed,
            _ => State::New,
        }
    }
    fn event(&self, outcome: TransportOutcome) {
        if let Some(observer) = &self.observer {
            observer.record(TransportEvent {
                connection_id: self.connection_id,
                peer: self.peer,
                state: self.state(),
                outcome,
            });
        }
    }
    fn phase(&self, state: State) {
        let code = match state {
            State::New => 0,
            State::Compatibility => 1,
            State::VipOrContext => 2,
            State::Context => 3,
            State::SecureInitial => 4,
            State::SecurePassword => 5,
            State::VipValidation => 6,
            State::ProofResponse => 7,
            State::AccountDecision => 8,
            State::AuthenticationAcknowledged => 9,
            State::QueueQueryComplete => 10,
            State::Failed => 11,
        };
        if let Some(current) = &self.state
            && current.swap(code, Ordering::Relaxed) != code
        {
            self.event(TransportOutcome::Phase);
        }
    }
}
struct TraceGuard {
    trace: Trace,
    finished: bool,
}
impl Drop for TraceGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.trace.event(TransportOutcome::Cancelled);
        }
    }
}
#[derive(Debug)]
enum TransportFailure {
    /// The whole handshake round outlived its deadline.
    HandshakeDeadline,
    ReadIdle,
    WriteTimeout,
    Truncated,
    Oversized,
    HostTimeout,
    HandoffClosed,
}
impl std::fmt::Display for TransportFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for TransportFailure {}
fn classify(error: &anyhow::Error) -> TransportOutcome {
    if let Some(denial) = error.downcast_ref::<Denial>() {
        return TransportOutcome::Denied(*denial);
    }
    if error.downcast_ref::<AccountRefused>().is_some() {
        return TransportOutcome::Denied(Denial::AccountRejected);
    }
    if let Some(failure) = error.downcast_ref::<TransportFailure>() {
        return match failure {
            TransportFailure::HandshakeDeadline => TransportOutcome::HandshakeDeadline,
            TransportFailure::ReadIdle => TransportOutcome::ReadIdleTimeout,
            TransportFailure::WriteTimeout => TransportOutcome::WriteTimeout,
            TransportFailure::Truncated => TransportOutcome::FrameTruncated,
            TransportFailure::Oversized => TransportOutcome::FrameTooLarge,
            TransportFailure::HostTimeout => TransportOutcome::HostTimeout,
            TransportFailure::HandoffClosed => TransportOutcome::HandoffClosed,
        };
    }
    error
        .chain()
        .find_map(|source| {
            source
                .downcast_ref::<io::Error>()
                .map(|e| TransportOutcome::Io(e.kind()))
        })
        .unwrap_or(TransportOutcome::Failed)
}
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinSet,
    time::{Instant, sleep, timeout, timeout_at},
};

// Target HandleAccept waits three seconds between queue/status handshakes;
// its repeat compatibility wait defaults to 10 * 120 seconds. The count and
// absolute lease are explicit resource policies for this bounded server.
const QUEUE_REPEAT_DELAY: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
struct QueuePolicy {
    delay: Duration,
    lease: Duration,
    rounds: usize,
}
fn queue_policy(limits: TransportLimits) -> QueuePolicy {
    QueuePolicy {
        delay: QUEUE_REPEAT_DELAY,
        lease: limits.queue_status,
        rounds: limits.queue_rounds,
    }
}

/// The future must not perform blocking database or simulation work on an I/O
/// thread. The host owns its bounded worker queues and cancellation policy.
pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;
pub struct VipRequest {
    pub username: String,
    pub was_unicode: bool,
    pub raw_username: Option<Vec<u8>>,
    pub expected: [u8; 20],
}
/// A host must explicitly reject unsupported byte-locale VIP comparisons. The
/// account callback returns a genuine authoritative reply, or None to deny.
pub struct Authenticated<S> {
    pub reply: Graph,
    pub session: S,
}
/// A live socket and its admission permit are inseparable. Splitting this
/// wrapper with Tokio retains it until both halves have been dropped.
pub struct Connection {
    stream: TcpStream,
    _permit: OwnedSemaphorePermit,
}
impl AsyncRead for Connection {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_read(cx, buf)
    }
}
impl AsyncWrite for Connection {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, buf)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write_vectored(cx, bufs)
    }
}
/// Ownership of the socket's connection permit remains with `Connection`.
pub struct Established<S> {
    stream: Connection,
    cipher: SessionCipher,
    session: S,
    peer: SocketAddr,
}
impl<S> Established<S> {
    pub fn stream_mut(&mut self) -> &mut Connection {
        &mut self.stream
    }
    pub fn cipher(&self) -> &SessionCipher {
        &self.cipher
    }
    pub fn session(&self) -> &S {
        &self.session
    }
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }
    pub fn into_parts(self) -> (Connection, SessionCipher, S, SocketAddr) {
        (self.stream, self.cipher, self.session, self.peer)
    }
}
#[cfg(test)]
pub(crate) fn test_established<S>(
    stream: TcpStream,
    cipher: SessionCipher,
    session: S,
    permit: OwnedSemaphorePermit,
) -> io::Result<Established<S>> {
    let peer = stream.peer_addr()?;
    Ok(Established {
        stream: Connection {
            stream,
            _permit: permit,
        },
        cipher,
        session,
        peer,
    })
}
pub trait HandshakeHost: Send + Sync + 'static {
    type Session: Send + 'static;
    /// Snapshot the host's actual login census and authentication policy for
    /// each connection. The default supports hosts with fixed settings.
    fn settings(&self, base: &Settings) -> Result<Settings> {
        Ok(base.clone())
    }
    /// Whether a connection may start a handshake at all, asked before a byte is
    /// sent to it. The default admits every one.
    fn admits(&self, _local: SocketAddr, _peer: SocketAddr) -> HostFuture<'_, bool> {
        Box::pin(std::future::ready(Ok(true)))
    }
    fn verify_vip(&self, peer: SocketAddr, request: VipRequest) -> HostFuture<'_, bool>;
    /// A login, or the refusal the client is told.
    fn authenticate(
        &self,
        peer: SocketAddr,
        request: AccountRequest,
    ) -> HostFuture<'_, std::result::Result<Authenticated<Self::Session>, AccountRefusal>>;
}
#[derive(Clone, Copy, Debug)]
pub struct TransportLimits {
    pub max_connections: usize,
    pub max_frame_bytes: usize,
    pub idle_timeout: Duration,
    pub handshake_timeout: Duration,
    pub host_timeout: Duration,
    /// Queue-position rounds one connection may make, and how long it may keep asking.
    pub queue_rounds: usize,
    pub queue_status: Duration,
    /// Refusal notices being written at once.
    pub refusals_in_flight: usize,
}
impl TransportLimits {
    fn validate(self) -> Result<()> {
        ensure!(
            self.max_connections > 0,
            "invalid connection cap"
        );
        ensure!(
            self.max_frame_bytes > 0
                && self.queue_rounds > 0
                && self.refusals_in_flight > 0
                && !self.queue_status.is_zero(),
            "invalid handshake limits"
        );
        ensure!(
            !self.idle_timeout.is_zero()
                && !self.handshake_timeout.is_zero()
                && !self.host_timeout.is_zero(),
            "timeouts must be positive"
        );
        Ok(())
    }
}
async fn read_exact_idle<R: AsyncRead + Unpin>(
    stream: &mut R,
    buf: &mut [u8],
    idle: Duration,
    allow_clean_eof: bool,
) -> Result<bool> {
    let mut offset = 0;
    while offset < buf.len() {
        let n = timeout(idle, stream.read(&mut buf[offset..]))
            .await
            .map_err(|_| TransportFailure::ReadIdle)??;
        if n == 0 {
            if offset == 0 && allow_clean_eof {
                return Ok(false);
            }
            return Err(TransportFailure::Truncated.into());
        }
        offset += n;
    }
    Ok(true)
}
pub(crate) async fn read_frame<R: AsyncRead + Unpin>(
    stream: &mut R,
    max: usize,
    idle: Duration,
) -> Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    if !read_exact_idle(stream, &mut header, idle, true).await? {
        return Ok(None);
    }
    read_frame_payload(stream, header, max, idle)
        .await
        .map(Some)
}

/// Continue a frame whose first header byte has already arrived. The caller
/// starts its whole-frame deadline at that byte, separately from quiet waiting.
pub(crate) async fn read_frame_after_first<R: AsyncRead + Unpin>(
    stream: &mut R,
    first: u8,
    max: usize,
    idle: Duration,
) -> Result<Vec<u8>> {
    let mut header = [0u8; 4];
    header[0] = first;
    read_exact_idle(stream, &mut header[1..], idle, false).await?;
    read_frame_payload(stream, header, max, idle).await
}
async fn read_frame_payload<R: AsyncRead + Unpin>(
    stream: &mut R,
    header: [u8; 4],
    max: usize,
    idle: Duration,
) -> Result<Vec<u8>> {
    let length = u32::from_le_bytes(header) as usize;
    // Validate before allocation, including fragmented header delivery.
    if length > max {
        return Err(TransportFailure::Oversized.into());
    }
    let mut payload = vec![0; length];
    read_exact_idle(stream, &mut payload, idle, false).await?;
    Ok(payload)
}
async fn send_body(stream: &mut TcpStream, body: &[u8], limits: TransportLimits) -> Result<()> {
    // The engine has already encrypted SessionEncrypted bodies. Frame only.
    write_frame(stream, body, limits.max_frame_bytes, limits.idle_timeout).await
}
pub(crate) async fn write_frame<W: AsyncWrite + Unpin>(
    stream: &mut W,
    body: &[u8],
    max: usize,
    deadline: Duration,
) -> Result<()> {
    if body.len() > max {
        return Err(TransportFailure::Oversized.into());
    }
    let header = u32::try_from(body.len())?.to_le_bytes();
    let total = body
        .len()
        .checked_add(header.len())
        .ok_or_else(|| anyhow!("frame length overflow"))?;
    timeout(deadline, async {
        let mut sent = 0usize;
        while sent < total {
            // Scatter/gather keeps the header and payload in one socket write
            // without copying the encrypted body on an async runtime thread.
            let buffers = if sent < header.len() {
                [io::IoSlice::new(&header[sent..]), io::IoSlice::new(body)]
            } else {
                [
                    io::IoSlice::new(&body[sent - header.len()..]),
                    io::IoSlice::new(&[]),
                ]
            };
            let written = stream.write_vectored(&buffers).await?;
            if written == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero));
            }
            sent = sent
                .checked_add(written)
                .filter(|n| *n <= total)
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
        }
        Ok::<_, io::Error>(())
    })
    .await
    .map_err(|_| TransportFailure::WriteTimeout)??;
    Ok(())
}
type PendingHandoff<S> = (S, mpsc::OwnedPermit<Established<S>>);
enum Round<S> {
    Queue,
    Eof,
    Authenticated(PendingHandoff<S>),
}
async fn apply_actions<H: HandshakeHost>(
    stream: &mut TcpStream,
    handshake: &mut GpsHandshake<'_>,
    actions: Vec<Action>,
    host: &H,
    handoff: &mpsc::Sender<Established<H::Session>>,
    limits: TransportLimits,
    trace: &Trace,
) -> Result<Option<PendingHandoff<H::Session>>> {
    for action in actions {
        match action {
            Action::Send { body, .. } => send_body(stream, &body, limits).await?,
            Action::VerifyVip {
                username,
                was_unicode,
                raw_username,
                expected,
            } => {
                let request = VipRequest {
                    username,
                    was_unicode,
                    raw_username,
                    expected,
                };
                let valid = timeout(limits.host_timeout, host.verify_vip(trace.peer, request))
                    .await
                    .map_err(|_| TransportFailure::HostTimeout)??;
                handshake.complete_vip_validation(valid)?;
                trace.phase(handshake.state());
            }
            Action::Authenticate(request) => {
                let reply = timeout(limits.host_timeout, host.authenticate(trace.peer, request))
                    .await
                    .map_err(|_| TransportFailure::HostTimeout)??;
                if let Ok(authenticated) = reply {
                    // Reserve capacity before sending a success ACK. Backpressure
                    // remains inside the overall handshake deadline.
                    let slot = handoff
                        .clone()
                        .reserve_owned()
                        .await
                        .map_err(|_| TransportFailure::HandoffClosed)?;
                    let action = handshake
                        .finish_account(authenticated.reply)
                        .map_err(|e| handshake.denial().map(anyhow::Error::new).unwrap_or(e))?;
                    trace.phase(handshake.state());
                    if let Action::Send { body, .. } = action {
                        send_body(stream, &body, limits).await?;
                        return Ok(Some((authenticated.session, slot)));
                    } else {
                        bail!("unexpected account acknowledgement")
                    }
                } else if let Err(refusal) = reply {
                    handshake.reject_account()?;
                    return Err(AccountRefused(refusal).into());
                }
            }
        }
    }
    Ok(None)
}

pub struct GpsTransportConfig {
    pub identity: Arc<NetworkIdentity>,
    pub table: Arc<Vec<Vec<u8>>>,
    pub settings: Settings,
    pub limits: TransportLimits,
}
struct ConnectionContext<H: HandshakeHost> {
    config: Arc<GpsTransportConfig>,
    host: Arc<H>,
    handoff: mpsc::Sender<Established<H::Session>>,
    trace: Trace,
}
async fn connection<H: HandshakeHost>(
    stream: TcpStream,
    peer: SocketAddr,
    permit: OwnedSemaphorePermit,
    ctx: ConnectionContext<H>,
) -> Result<TransportOutcome> {
    let limits = ctx.config.limits;
    let admitted = timeout(limits.host_timeout, ctx.host.admits(stream.local_addr()?, peer))
        .await
        .map_err(|_| TransportFailure::HostTimeout)??;
    if !admitted {
        return Ok(TransportOutcome::ProgramRefused);
    }
    connection_with_policy(stream, peer, permit, ctx, queue_policy(limits)).await
}
async fn connection_with_policy<H: HandshakeHost>(
    mut stream: TcpStream,
    peer: SocketAddr,
    permit: OwnedSemaphorePermit,
    ctx: ConnectionContext<H>,
    policy: QueuePolicy,
) -> Result<TransportOutcome> {
    // Interactive RPC chains must not wait for Nagle/delayed ACK aggregation.
    // Large replies already use bounded vectored frame writes below.
    stream.set_nodelay(true)?;
    let config = &ctx.config;
    let limits = config.limits;
    let mut queue_rounds = 0usize;
    let mut status_deadline = None;
    loop {
        if let Some(deadline) = status_deadline {
            // The pause between queue rounds; a client that hangs up meanwhile
            // (the login screen moving on to log in) frees its slot at once.
            let pause = timeout_at(deadline, sleep(policy.delay));
            tokio::pin!(pause);
            let mut probe = [0u8; 1];
            let paused = tokio::select! {
                paused = &mut pause => paused,
                peeked = stream.peek(&mut probe) => match peeked {
                    Ok(0) | Err(_) => return Ok(TransportOutcome::CleanEof),
                    Ok(_) => pause.await,
                },
            };
            if paused.is_err() {
                return Ok(TransportOutcome::HandshakeDeadline);
            }
        }
        let settings = ctx.host.settings(&config.settings)?;
        let mut handshake = GpsHandshake::new(&config.identity, &config.table, settings)?;
        let round = if let Some(deadline) = status_deadline {
            // A repeated Authenticate() starts by waiting for a fresh server
            // greeting. Wait for the first compatibility byte under the status
            // lease, then impose the ordinary whole-round and frame deadlines.
            let first_byte = timeout_at(deadline, async {
                send_greeting(&mut stream, &mut handshake, &ctx, limits).await?;
                let mut byte = [0u8; 1];
                let n = stream.read(&mut byte).await?;
                Ok::<_, anyhow::Error>((n != 0).then_some(byte[0]))
            })
            .await
            .unwrap_or_else(|_| Err(TransportFailure::HandshakeDeadline.into()));
            match first_byte {
                Ok(Some(first_byte)) => timeout(
                    limits.handshake_timeout,
                    handshake_round(&mut stream, &mut handshake, &ctx, limits, Some(first_byte)),
                )
                .await
                .unwrap_or_else(|_| Err(TransportFailure::HandshakeDeadline.into())),
                Ok(None) => return Ok(TransportOutcome::CleanEof),
                Err(error) => Err(error),
            }
        } else {
            timeout(limits.handshake_timeout, async {
                send_greeting(&mut stream, &mut handshake, &ctx, limits).await?;
                handshake_round(&mut stream, &mut handshake, &ctx, limits, None).await
            })
            .await
            .unwrap_or_else(|_| Err(TransportFailure::HandshakeDeadline.into()))
        };
        let round = match round {
            Ok(round) => round,
            Err(error) => {
                refuse(&mut stream, &handshake, &error, limits).await;
                if matches!(
                    error.downcast_ref::<TransportFailure>(),
                    Some(TransportFailure::HandshakeDeadline)
                ) {
                    return Ok(TransportOutcome::HandshakeDeadline);
                }
                return Err(error);
            }
        };
        match round {
            Round::Eof => return Ok(TransportOutcome::CleanEof),
            Round::Queue => {
                queue_rounds += 1;
                if queue_rounds >= policy.rounds {
                    return Ok(TransportOutcome::QueueComplete);
                }
                if status_deadline.is_none() {
                    status_deadline = Some(Instant::now() + policy.lease);
                }
            }
            Round::Authenticated((session, slot)) => {
                let cipher = handshake.into_session_cipher()?;
                let established = Established {
                    stream: Connection {
                        stream,
                        _permit: permit,
                    },
                    cipher,
                    session,
                    peer,
                };
                slot.send(established);
                return Ok(TransportOutcome::Established);
            }
        }
    }
}

/// The client's own message for why its connection ends during the handshake.
fn refusal(handshake: &GpsHandshake<'_>, error: &anyhow::Error) -> Option<TransportClosed> {
    if let Some(AccountRefused(refusal)) = error.downcast_ref::<AccountRefused>() {
        return Some(TransportClosed::refused(*refusal));
    }
    if let Some(denial) = error.downcast_ref::<Denial>() {
        return TransportClosed::denied(*denial);
    }
    if let Some(failure) = error.downcast_ref::<TransportFailure>() {
        return match failure {
            TransportFailure::HandshakeDeadline | TransportFailure::ReadIdle => handshake.stalled(),
            TransportFailure::Oversized => Some(TransportClosed::corrupt()),
            TransportFailure::HostTimeout | TransportFailure::HandoffClosed => {
                Some(TransportClosed::server_failure())
            }
            // The connection itself failed: nothing more reaches the client.
            TransportFailure::WriteTimeout | TransportFailure::Truncated => None,
        };
    }
    if error.chain().any(|cause| cause.downcast_ref::<io::Error>().is_some()) {
        return None;
    }
    Some(handshake.failed())
}
/// Tell the client why its connection ends, best effort: it may already be gone.
async fn refuse(
    stream: &mut TcpStream,
    handshake: &GpsHandshake<'_>,
    error: &anyhow::Error,
    limits: TransportLimits,
) {
    let Some(close) = refusal(handshake, error) else {
        return;
    };
    // A packet this server could not read is worth seeing: the client only says
    // "Handshake corrupt". The cause names fields and kinds, never their values.
    if close.code.is_none() && close.reason == TransportClosed::corrupt().reason {
        eprintln!("handshake refused as corrupt: {error:#}");
    }
    let Ok(clock) = crucysian_domain::clock::filetime_now() else {
        return;
    };
    if let Ok(frame) = handshake.closed_frame(&close, clock) {
        let _ = send_body(stream, &frame, limits).await;
    }
    close_gracefully(stream).await;
}
/// How long a refused client may take to read its closed packet and hang up.
const CLOSE_DRAIN: Duration = Duration::from_secs(2);
/// Refusals at accept that may wait for their client at once; beyond that the
/// packet is still written, but the socket closes without waiting.
/// Send FIN and discard what the client still sends until it hangs up: closing with
/// unread bytes would reset the connection, and the reset discards the closed packet.
async fn close_gracefully(stream: &mut TcpStream) {
    let _ = stream.shutdown().await;
    let mut sink = [0u8; 512];
    let _ = timeout(CLOSE_DRAIN, async {
        while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
    })
    .await;
}

async fn send_greeting<H: HandshakeHost>(
    stream: &mut TcpStream,
    handshake: &mut GpsHandshake<'_>,
    ctx: &ConnectionContext<H>,
    limits: TransportLimits,
) -> Result<()> {
    let first = handshake.start()?;
    ctx.trace.phase(handshake.state());
    ensure!(
        apply_actions(
            stream,
            handshake,
            vec![first],
            ctx.host.as_ref(),
            &ctx.handoff,
            limits,
            &ctx.trace
        )
        .await?
        .is_none(),
        "unexpected initial authentication"
    );
    Ok(())
}

async fn handshake_round<H: HandshakeHost>(
    stream: &mut TcpStream,
    handshake: &mut GpsHandshake<'_>,
    ctx: &ConnectionContext<H>,
    limits: TransportLimits,
    mut first_byte: Option<u8>,
) -> Result<Round<H::Session>> {
    loop {
        if handshake.state() == State::QueueQueryComplete {
            return Ok(Round::Queue);
        }
        let body = if let Some(first) = first_byte.take() {
            Some(
                read_frame_after_first(stream, first, limits.max_frame_bytes, limits.idle_timeout)
                    .await?,
            )
        } else {
            read_frame(stream, limits.max_frame_bytes, limits.idle_timeout).await?
        };
        let Some(body) = body else {
            return Ok(Round::Eof);
        };
        let actions = handshake
            .receive(&body)
            .map_err(|e| handshake.denial().map(anyhow::Error::new).unwrap_or(e))?;
        ctx.trace.phase(handshake.state());
        if let Some(authenticated) = apply_actions(
            stream,
            handshake,
            actions,
            ctx.host.as_ref(),
            &ctx.handoff,
            limits,
            &ctx.trace,
        )
        .await?
        {
            return Ok(Round::Authenticated(authenticated));
        }
    }
}
/// Run a bounded listener until the shutdown watch becomes true or its sender
/// is dropped. Shutdown cancels all in-flight connections and waits for them.
/// Handed-off sessions are thereafter the receiver's shutdown responsibility.
/// This does not install a game session, start the server, or launch a client.
pub async fn serve<H: HandshakeHost>(
    listener: TcpListener,
    config: Arc<GpsTransportConfig>,
    host: Arc<H>,
    handoff: mpsc::Sender<Established<H::Session>>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    serve_inner(listener, config, host, handoff, shutdown, None).await
}

/// Run the same listener while emitting bounded metadata-only events. The
/// receiver's consumer must handle formatting and disk I/O away from this task.
pub async fn serve_with_observer<H: HandshakeHost>(
    listener: TcpListener,
    config: Arc<GpsTransportConfig>,
    host: Arc<H>,
    handoff: mpsc::Sender<Established<H::Session>>,
    shutdown: watch::Receiver<bool>,
    observer: TransportObserver,
) -> Result<()> {
    serve_inner(listener, config, host, handoff, shutdown, Some(observer)).await
}
/// `Proxy full (limit=N)` to a connection the server has no slot for. One non-blocking
/// write: a flood of refused connections never holds the accept loop.
fn refuse_full<H: HandshakeHost>(stream: &TcpStream, config: &GpsTransportConfig, host: &H) {
    let Ok(settings) = host.settings(&config.settings) else {
        return;
    };
    let Ok(clock) = crucysian_domain::clock::filetime_now() else {
        return;
    };
    let close = TransportClosed::full(config.limits.max_connections);
    if let Ok(packet) =
        crate::gps::transport_closed(&close, settings.logged_on_users as usize, clock)
        && let Ok(frame) = crucysian_protocol::encode_frame(&packet, config.limits.max_frame_bytes)
    {
        let _ = stream.try_write(&frame);
    }
}
async fn serve_inner<H: HandshakeHost>(
    listener: TcpListener,
    config: Arc<GpsTransportConfig>,
    host: Arc<H>,
    handoff: mpsc::Sender<Established<H::Session>>,
    mut shutdown: watch::Receiver<bool>,
    observer: Option<TransportObserver>,
) -> Result<()> {
    let limits = config.limits;
    limits.validate()?;
    // Reject invalid static handshake state before exposing a running listener.
    GpsHandshake::new(
        &config.identity,
        &config.table,
        host.settings(&config.settings)?,
    )?;
    let permits = Arc::new(Semaphore::new(limits.max_connections));
    let draining = Arc::new(Semaphore::new(limits.refusals_in_flight));
    let mut tasks = JoinSet::new();
    let mut accept_error = None;
    let mut next_id = 1u64;
    loop {
        while tasks.try_join_next().is_some() {}
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown.changed() => { if changed.is_err() || *shutdown.borrow() { break; } }
            joined = tasks.join_next(), if !tasks.is_empty() => { let _ = joined; }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(connection) => connection,
                    Err(error) => { accept_error = Some(error); break; }
                };
                let Some(next) = next_id.checked_add(1) else {
                    drop(stream); accept_error = Some(io::Error::other("connection identity exhausted")); break;
                };
                let state = observer.as_ref().map(|_| Arc::new(AtomicU8::new(0)));
                let trace = Trace { observer: observer.clone(), connection_id: next_id, peer, state };
                next_id = next;
                trace.event(TransportOutcome::Accepted);
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    trace.event(TransportOutcome::CapacityRejected);
                    refuse_full(&stream, &config, host.as_ref());
                    // Wait for the client to read it, within a fixed budget.
                    if let Ok(slot) = draining.clone().try_acquire_owned() {
                        tasks.spawn(async move {
                            let mut stream = stream;
                            close_gracefully(&mut stream).await;
                            drop(slot);
                        });
                    }
                    continue;
                };
                let ctx = ConnectionContext { config: config.clone(), host: host.clone(), handoff: handoff.clone(), trace: trace.clone() };
                // Construct before spawning so an unpolled task canceled at
                // shutdown still reports the terminal cancellation.
                let guard = TraceGuard { trace, finished: false };
                tasks.spawn(async move {
                    let mut guard = guard;
                    let outcome = match connection(stream, peer, permit, ctx).await {
                        Ok(outcome) => outcome,
                        Err(error) => classify(&error),
                    };
                    guard.trace.event(outcome);
                    guard.finished = true;
                });
            }
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    match accept_error {
        Some(error) => Err(error.into()),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gps::{GlobalConfig, PasswordMode, UpdateInfo, crypto_hash_bytes};
    use crucysian_protocol::{Limits, Value, decode, encode_frame, resolve_bytes};
    use rsa::{
        BigUint, RsaPrivateKey,
        pkcs8::{EncodePrivateKey, LineEnding},
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::time::sleep;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    fn unhex(s: &str) -> Vec<u8> {
        s.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|v| u8::from_str_radix(std::str::from_utf8(v).unwrap(), 16).unwrap())
            .collect()
    }
    fn identity_fixture() -> (Arc<NetworkIdentity>, Vec<u8>) {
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
        let path = std::env::temp_dir().join(format!(
            "crucysian-transport-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, key.to_pkcs8_pem(LineEnding::LF).unwrap().as_bytes()).unwrap();
        let identity = Arc::new(NetworkIdentity::load(&path).unwrap());
        std::fs::remove_file(path).unwrap();
        (
            identity,
            unhex(fixture["session_simpleblob"].as_str().unwrap()),
        )
    }
    fn settings() -> Settings {
        Settings {
            logged_on_users: 0,
            queue_position: 1,
            proxy_node_id: 1,
            update_info: UpdateInfo::Unavailable,
            password_mode: PasswordMode::LegacyHashV0,
            global_config: GlobalConfig::Unavailable,
            version_proof: crate::gps::VersionProof::ReadOnly,
        }
    }
    fn limits() -> TransportLimits {
        TransportLimits {
            max_connections: 1,
            max_frame_bytes: 65536,
            idle_timeout: Duration::from_secs(2),
            handshake_timeout: Duration::from_secs(5),
            host_timeout: Duration::from_secs(1),
            queue_rounds: 8,
            queue_status: Duration::from_secs(1200),
            refusals_in_flight: 64,
        }
    }
    fn reply() -> Graph {
        // Synthetic host account data for the transport contract only.
        Graph {
            nodes: vec![
                Value::Dict(vec![(1, 2), (3, 4), (5, 6), (7, 8), (9, 10)]),
                Value::Bytes(b"live_updates".to_vec()),
                Value::List(vec![]),
                Value::Bytes(b"client_hash".to_vec()),
                Value::None,
                Value::Bytes(b"sessionID".to_vec()),
                Value::Int(3),
                Value::Bytes(b"user_clientid".to_vec()),
                Value::Int(4),
                Value::Bytes(b"session_init".to_vec()),
                Value::Dict(vec![(11, 12)]),
                Value::Bytes(b"userid".to_vec()),
                Value::Int(5),
            ],
            root: 0,
        }
    }
    /// The plain closed packet a refused client receives, then the close itself:
    /// its reason and reason code.
    async fn refused(client: &mut TcpStream) -> (String, Option<String>) {
        let frame = read_frame(client, 65536, Duration::from_secs(2))
            .await
            .unwrap()
            .expect("closed packet");
        let g = decode(&frame, Limits::default()).unwrap();
        let Value::Reduce { data, .. } = &g.nodes[g.root] else {
            panic!("closed packet is not a reduce")
        };
        let Value::Tuple(parts) = &g.nodes[*data] else {
            panic!("closed packet reduce data")
        };
        assert_eq!(
            g.nodes[parts[0]],
            Value::Global(b"exceptions.GPSTransportClosed".to_vec())
        );
        let Value::Dict(state) = &g.nodes[parts[2]] else {
            panic!("closed packet state")
        };
        let field = |name: &[u8]| {
            state
                .iter()
                .find(|(key, _)| g.nodes[*key] == Value::Bytes(name.to_vec()))
                .map(|(_, value)| g.nodes[*value].clone())
                .expect("closed packet field")
        };
        let Value::Bytes(reason) = field(b"reason") else {
            panic!("closed packet reason")
        };
        let code = match field(b"reasonCode") {
            Value::Bytes(code) => Some(String::from_utf8(code).unwrap()),
            _ => None,
        };
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(1), client.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        (String::from_utf8(reason).unwrap(), code)
    }
    struct TestHost;
    impl HandshakeHost for TestHost {
        type Session = u64;
        fn verify_vip(&self, _: SocketAddr, _: VipRequest) -> HostFuture<'_, bool> {
            Box::pin(async { Ok(false) })
        }
        fn authenticate(
            &self,
            _: SocketAddr,
            _: AccountRequest,
        ) -> HostFuture<'_, std::result::Result<Authenticated<u64>, AccountRefusal>> {
            Box::pin(async {
                Ok(Ok(Authenticated {
                    reply: reply(),
                    session: 5,
                }))
            })
        }
    }
    fn bytes(x: &[u8]) -> Vec<u8> {
        match x.len() {
            0 => vec![14],
            1 => vec![15, x[0]],
            n => {
                assert!(n < 255);
                let mut v = vec![19, n as u8];
                v.extend_from_slice(x);
                v
            }
        }
    }
    fn int(x: i32) -> Vec<u8> {
        let mut v = vec![4];
        v.extend_from_slice(&x.to_le_bytes());
        v
    }
    fn tuple(xs: Vec<Vec<u8>>) -> Vec<u8> {
        let mut v = match xs.len() {
            1 => vec![37],
            2 => vec![44],
            n => vec![20, n as u8],
        };
        for x in xs {
            v.extend(x);
        }
        v
    }
    fn dict(xs: Vec<(&str, Vec<u8>)>) -> Vec<u8> {
        let mut v = vec![22, xs.len() as u8];
        for (name, x) in xs {
            v.extend(x);
            v.extend(bytes(name.as_bytes()));
        }
        v
    }
    fn packet(x: Vec<u8>) -> Vec<u8> {
        let mut v = vec![0x7e, 0, 0, 0, 0];
        v.extend(x);
        v
    }
    fn version() -> Vec<u8> {
        let mut v = vec![10];
        v.extend_from_slice(&7.31f64.to_le_bytes());
        v
    }
    fn compatibility() -> Vec<u8> {
        packet(tuple(vec![
            int(170472),
            int(320),
            int(0),
            version(),
            int(360229),
            bytes(b"EVE-EVE-TRANQUILITY@ccp"),
        ]))
    }
    fn credentials_for(username: Vec<u8>) -> Vec<u8> {
        packet(tuple(vec![
            bytes(&[0x44; 64]),
            dict(vec![
                ("macho_version", int(320)),
                ("boot_version", version()),
                ("boot_build", int(360229)),
                ("boot_codename", bytes(b"EVE-EVE-TRANQUILITY")),
                ("boot_region", bytes(b"ccp")),
                ("user_name", username),
                ("user_password", vec![1]),
                ("user_password_hash", bytes(&[0x27; 20])),
                ("user_languageid", bytes(b"EN")),
                ("user_affiliateid", int(0)),
            ]),
        ]))
    }
    fn field_id(graph: &Graph, dict: usize, name: &[u8], table: &[Vec<u8>]) -> usize {
        let Value::Dict(fields) = &graph.nodes[dict] else {
            panic!("dictionary expected")
        };
        fields
            .iter()
            .find_map(|(key, value)| {
                (resolve_bytes(graph, *key, table).ok() == Some(name)).then_some(*value)
            })
            .expect("field missing")
    }
    fn integer(graph: &Graph, node: usize) -> i64 {
        match graph.nodes[node] {
            Value::Int(n) => n,
            _ => panic!("integer expected"),
        }
    }
    struct LoginWire<'a> {
        cipher: &'a SessionCipher,
        table: &'a [Vec<u8>],
        key_version: &'a [u8; 20],
        blob: &'a [u8],
    }
    async fn drive_encrypted_login(
        client: &mut TcpStream,
        wire: LoginWire<'_>,
        username: Vec<u8>,
        vip: Option<[u8; 20]>,
        proxy_node: i64,
        expected_users: i64,
    ) -> Graph {
        let LoginWire {
            cipher,
            table,
            key_version,
            blob,
        } = wire;
        let hello = read_frame(client, 65536, Duration::from_secs(5))
            .await
            .unwrap()
            .unwrap();
        let hello = decode(&hello, Limits::default()).unwrap();
        let Value::Tuple(fields) = &hello.nodes[hello.root] else {
            panic!("hello tuple")
        };
        assert_eq!(integer(&hello, fields[2]), expected_users);
        let context = packet(tuple(vec![
            bytes(key_version),
            dict(vec![("crypting_sessionkey", bytes(blob))]),
        ]));
        let mut both = encode_frame(&compatibility(), 65536).unwrap();
        if let Some(vip) = vip {
            both.extend(
                encode_frame(
                    &packet(tuple(vec![vec![1], bytes(b"VK"), bytes(&vip)])),
                    65536,
                )
                .unwrap(),
            );
        }
        both.extend(encode_frame(&context, 65536).unwrap());
        client.write_all(&both).await.unwrap();
        read_frame(client, 65536, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        client
            .write_all(
                &encode_frame(&cipher.encrypt(&credentials_for(username)).unwrap(), 65536).unwrap(),
            )
            .await
            .unwrap();
        let mode = read_frame(client, 65536, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        let mode = decode(&cipher.decrypt(&mode).unwrap(), Limits::default()).unwrap();
        assert_eq!(integer(&mode, mode.root), 0);
        let challenge = read_frame(client, 65536, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        let challenge = decode(&cipher.decrypt(&challenge).unwrap(), Limits::default()).unwrap();
        let Value::Tuple(parts) = &challenge.nodes[challenge.root] else {
            panic!("challenge tuple")
        };
        assert_eq!(
            integer(
                &challenge,
                field_id(&challenge, parts[3], b"proxy_nodeid", table)
            ),
            proxy_node
        );
        let hash =
            crypto_hash_bytes(resolve_bytes(&challenge, parts[0], table).unwrap(), table).unwrap();
        let proof = packet(tuple(vec![bytes(&hash), bytes(b""), int(320)]));
        let mut both = encode_frame(&cipher.encrypt(&proof).unwrap(), 65536).unwrap();
        both.extend(encode_frame(b"next-game-frame", 65536).unwrap());
        client.write_all(&both).await.unwrap();
        let ack = read_frame(client, 65536, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        decode(&cipher.decrypt(&ack).unwrap(), Limits::default()).unwrap()
    }
    async fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (client, server)
    }
    async fn drive_queue_check(client: &mut TcpStream) {
        let greeting = read_frame(client, 65536, Duration::from_secs(5))
            .await
            .unwrap()
            .unwrap();
        let graph = decode(&greeting, Limits::default()).unwrap();
        assert!(matches!(graph.nodes[graph.root], Value::Tuple(_)));
        let mut request = encode_frame(&compatibility(), 65536).unwrap();
        request.extend(encode_frame(&packet(tuple(vec![vec![1], bytes(b"QC")])), 65536).unwrap());
        client.write_all(&request).await.unwrap();
        let response = read_frame(client, 65536, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        let graph = decode(&response, Limits::default()).unwrap();
        assert_eq!(integer(&graph, graph.root), 1);
    }
    #[tokio::test]
    async fn queue_lease_and_round_cap_release_connection_permits() {
        for max_rounds in [1usize, 2] {
            let (mut client, server) = pair().await;
            let peer = server.peer_addr().unwrap();
            let permits = Arc::new(Semaphore::new(1));
            let permit = permits.clone().try_acquire_owned().unwrap();
            let (handoff, _rx) = mpsc::channel(1);
            let (identity, _) = identity_fixture();
            let table = Arc::new(
                (0..195)
                    .map(|i| format!("entry-{i}").into_bytes())
                    .collect(),
            );
            let ctx = ConnectionContext {
                config: Arc::new(GpsTransportConfig {
                    identity,
                    table,
                    settings: settings(),
                    limits: limits(),
                }),
                host: Arc::new(TestHost),
                handoff,
                trace: Trace {
                    observer: None,
                    connection_id: 1,
                    peer,
                    state: None,
                },
            };
            let task = tokio::spawn(connection_with_policy(
                server,
                peer,
                permit,
                ctx,
                QueuePolicy {
                    delay: Duration::from_millis(20),
                    lease: Duration::from_millis(150),
                    rounds: max_rounds,
                },
            ));
            drive_queue_check(&mut client).await;
            if max_rounds == 2 {
                let _greeting = read_frame(&mut client, 65536, Duration::from_secs(1))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    task.await.unwrap().unwrap(),
                    TransportOutcome::HandshakeDeadline
                );
                // The client never came back for its next status round.
                let (_, code) = refused(&mut client).await;
                assert_eq!(
                    code.as_deref(),
                    Some("HANDSHAKE_TIMEOUT_CLIENTCOMPATIBILITYHANDSHAKE")
                );
            } else {
                assert_eq!(
                    task.await.unwrap().unwrap(),
                    TransportOutcome::QueueComplete
                );
                let mut byte = [0];
                assert_eq!(client.read(&mut byte).await.unwrap(), 0);
            }
            assert_eq!(permits.available_permits(), 1);
        }
    }
    #[tokio::test]
    async fn shutdown_cancels_a_cached_queue_socket() {
        let (identity, _) = identity_fixture();
        let table = Arc::new(
            (0..195)
                .map(|i| format!("entry-{i}").into_bytes())
                .collect(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (handoff, _rx) = mpsc::channel(1);
        let (stop, shutdown) = watch::channel(false);
        let config = Arc::new(GpsTransportConfig {
            identity,
            table,
            settings: settings(),
            limits: limits(),
        });
        let task = tokio::spawn(serve(
            listener,
            config,
            Arc::new(TestHost),
            handoff,
            shutdown,
        ));
        let mut client = TcpStream::connect(address).await.unwrap();
        drive_queue_check(&mut client).await;
        stop.send(true).unwrap();
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(1), client.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
    #[tokio::test]
    async fn partial_repeated_compatibility_frame_has_a_handshake_deadline() {
        let (mut client, server) = pair().await;
        let peer = server.peer_addr().unwrap();
        let permits = Arc::new(Semaphore::new(1));
        let permit = permits.clone().try_acquire_owned().unwrap();
        let (handoff, _rx) = mpsc::channel(1);
        let (identity, _) = identity_fixture();
        let table = Arc::new(
            (0..195)
                .map(|i| format!("entry-{i}").into_bytes())
                .collect(),
        );
        let mut bounded = limits();
        bounded.idle_timeout = Duration::from_secs(1);
        bounded.handshake_timeout = Duration::from_millis(150);
        let ctx = ConnectionContext {
            config: Arc::new(GpsTransportConfig {
                identity,
                table,
                settings: settings(),
                limits: bounded,
            }),
            host: Arc::new(TestHost),
            handoff,
            trace: Trace {
                observer: None,
                connection_id: 1,
                peer,
                state: None,
            },
        };
        let task = tokio::spawn(connection_with_policy(
            server,
            peer,
            permit,
            ctx,
            QueuePolicy {
                delay: Duration::from_millis(20),
                lease: Duration::from_secs(2),
                rounds: 2,
            },
        ));
        drive_queue_check(&mut client).await;
        read_frame(&mut client, 65536, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        client.write_all(&[8]).await.unwrap();
        // Told why, then the client hangs up as a real one does.
        let (_, code) = refused(&mut client).await;
        assert_eq!(
            code.as_deref(),
            Some("HANDSHAKE_TIMEOUT_CLIENTCOMPATIBILITYHANDSHAKE")
        );
        drop(client);
        assert_eq!(
            timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            TransportOutcome::HandshakeDeadline
        );
        assert_eq!(permits.available_permits(), 1);
    }
    #[tokio::test]
    async fn observer_classifies_denial_and_drops_bounded_events_without_blocking() {
        let (observer, mut events) = TransportObserver::channel(3).unwrap();
        assert!(TransportObserver::channel(0).is_err());
        let (identity, _) = identity_fixture();
        let table = Arc::new(
            (0..195)
                .map(|i| format!("entry-{i}").into_bytes())
                .collect(),
        );
        let config = Arc::new(GpsTransportConfig {
            identity,
            table,
            settings: settings(),
            limits: limits(),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (handoff, _sessions) = mpsc::channel(1);
        let (stop, shutdown) = watch::channel(false);
        let worker = tokio::spawn(serve_with_observer(
            listener,
            config,
            Arc::new(TestHost),
            handoff,
            shutdown,
            observer.clone(),
        ));
        let mut client = TcpStream::connect(address).await.unwrap();
        let expected_peer = client.local_addr().unwrap();
        read_frame(&mut client, 65536, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        client
            .write_all(&encode_frame(b"PRIVATE-INVALID-FRAME", 65536).unwrap())
            .await
            .unwrap();
        assert_eq!(refused(&mut client).await, ("Handshake corrupt".into(), None));
        let accepted = events.recv().await.unwrap();
        let phase = events.recv().await.unwrap();
        let denied = events.recv().await.unwrap();
        assert_eq!(accepted.peer, expected_peer);
        assert_eq!(accepted.outcome, TransportOutcome::Accepted);
        assert_eq!(phase.state, State::Compatibility);
        assert_eq!(phase.outcome, TransportOutcome::Phase);
        assert_eq!(denied.connection_id, accepted.connection_id);
        assert_eq!(denied.state, State::Compatibility);
        assert_eq!(
            denied.outcome,
            TransportOutcome::Denied(Denial::MalformedPacket)
        );
        assert!(
            !denied
                .to_json()
                .to_string()
                .contains("PRIVATE-INVALID-FRAME")
        );

        // With the consumer paused, a complete failed connection fills the
        // channel. Another accepted connection still receives its greeting.
        let mut second = TcpStream::connect(address).await.unwrap();
        read_frame(&mut second, 65536, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        second
            .write_all(&encode_frame(b"bad", 65536).unwrap())
            .await
            .unwrap();
        assert_eq!(refused(&mut second).await, ("Handshake corrupt".into(), None));
        drop(second);
        let mut third = TcpStream::connect(address).await.unwrap();
        assert!(
            read_frame(&mut third, 65536, Duration::from_secs(1))
                .await
                .unwrap()
                .is_some()
        );
        assert!(observer.dropped() >= 2);
        stop.send(true).unwrap();
        timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn fragmented_and_coalesced_frames_and_size_limits() {
        let (mut client, mut server) = pair().await;
        let a = encode_frame(b"first", 100).unwrap();
        let b = encode_frame(b"second", 100).unwrap();
        client.write_all(&a[..2]).await.unwrap();
        let mut rest = a[2..].to_vec();
        rest.extend_from_slice(&b);
        client.write_all(&rest).await.unwrap();
        assert_eq!(
            read_frame(&mut server, 100, Duration::from_secs(1))
                .await
                .unwrap()
                .unwrap(),
            b"first"
        );
        assert_eq!(
            read_frame(&mut server, 100, Duration::from_secs(1))
                .await
                .unwrap()
                .unwrap(),
            b"second"
        );
        client.write_all(&u32::MAX.to_le_bytes()).await.unwrap();
        assert!(
            read_frame(&mut server, 100, Duration::from_secs(1))
                .await
                .is_err()
        );
    }
    #[tokio::test]
    async fn idle_partial_frame_and_shutdown_close_connections() {
        let (mut client, mut server) = pair().await;
        client.write_all(&[4]).await.unwrap();
        assert!(
            read_frame(&mut server, 100, Duration::from_millis(30))
                .await
                .is_err()
        );
        let (identity, _) = identity_fixture();
        let table = Arc::new(
            (0..195)
                .map(|i| format!("entry-{i}").into_bytes())
                .collect(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let (stop, shutdown) = watch::channel(false);
        let config = Arc::new(GpsTransportConfig {
            identity,
            table,
            settings: settings(),
            limits: limits(),
        });
        let task = tokio::spawn(serve(listener, config, Arc::new(TestHost), tx, shutdown));
        let mut first = TcpStream::connect(addr).await.unwrap();
        read_frame(&mut first, 65536, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        let mut excess = TcpStream::connect(addr).await.unwrap();
        let (_, code) = refused(&mut excess).await;
        assert_eq!(code.as_deref(), Some("ACL_PROXYFULL"));
        stop.send(true).unwrap();
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let mut byte = [0];
        assert_eq!(
            timeout(Duration::from_secs(1), first.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
    /// A host that lets nothing connect.
    struct ClosedHost;
    impl HandshakeHost for ClosedHost {
        type Session = u64;
        fn admits(&self, _: SocketAddr, _: SocketAddr) -> HostFuture<'_, bool> {
            Box::pin(async { Ok(false) })
        }
        fn verify_vip(&self, _: SocketAddr, _: VipRequest) -> HostFuture<'_, bool> {
            Box::pin(async { Ok(false) })
        }
        fn authenticate(
            &self,
            _: SocketAddr,
            _: AccountRequest,
        ) -> HostFuture<'_, std::result::Result<Authenticated<u64>, AccountRefusal>> {
            Box::pin(async { Ok(Err(AccountRefusal::BadCredentials)) })
        }
    }
    #[tokio::test]
    async fn a_connection_the_host_does_not_admit_is_closed_without_a_byte() {
        let (mut client, server) = pair().await;
        let peer = server.peer_addr().unwrap();
        let permits = Arc::new(Semaphore::new(1));
        let permit = permits.clone().try_acquire_owned().unwrap();
        let (handoff, _rx) = mpsc::channel(1);
        let (identity, _) = identity_fixture();
        let ctx = ConnectionContext {
            config: Arc::new(GpsTransportConfig {
                identity,
                table: Arc::new(Vec::new()),
                settings: settings(),
                limits: limits(),
            }),
            host: Arc::new(ClosedHost),
            handoff,
            trace: Trace {
                observer: None,
                connection_id: 1,
                peer,
                state: None,
            },
        };
        assert_eq!(
            connection(server, peer, permit, ctx).await.unwrap(),
            TransportOutcome::ProgramRefused
        );
        let mut byte = [0];
        assert_eq!(client.read(&mut byte).await.unwrap(), 0);
        assert_eq!(permits.available_permits(), 1);
    }
    #[tokio::test]
    async fn encrypted_ack_handoff_preserves_buffered_frame_and_connection_permit() {
        let (identity, blob) = identity_fixture();
        let table = Arc::new(
            (0..195)
                .map(|i| format!("entry-{i}").into_bytes())
                .collect::<Vec<_>>(),
        );
        let cipher = identity.unwrap_session(&blob).unwrap();
        let key_version = crypto_hash_bytes(&identity.public_key_blob().unwrap(), &table).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        let (stop, shutdown) = watch::channel(false);
        let config = Arc::new(GpsTransportConfig {
            identity,
            table: table.clone(),
            settings: settings(),
            limits: limits(),
        });
        let task = tokio::spawn(serve(listener, config, Arc::new(TestHost), tx, shutdown));
        let mut client = TcpStream::connect(addr).await.unwrap();
        let _ack = drive_encrypted_login(
            &mut client,
            LoginWire {
                cipher: &cipher,
                table: &table,
                key_version: &key_version,
                blob: &blob,
            },
            bytes(b"Pilot"),
            None,
            1,
            0,
        )
        .await;
        let established = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*established.session(), 5);
        let (mut connection, _cipher, session, _peer) = established.into_parts();
        assert_eq!(session, 5);
        assert_eq!(
            read_frame(&mut connection, 65536, Duration::from_secs(1))
                .await
                .unwrap()
                .unwrap(),
            b"next-game-frame"
        );
        let mut excess = TcpStream::connect(addr).await.unwrap();
        let (_, code) = refused(&mut excess).await;
        assert_eq!(code.as_deref(), Some("ACL_PROXYFULL"));
        drop(connection);
        let mut next = TcpStream::connect(addr).await.unwrap();
        read_frame(&mut next, 65536, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        stop.send(true).unwrap();
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    #[cfg(feature = "publish")]
    #[tokio::test]
    async fn real_account_login_over_encrypted_tcp_hands_off_persisted_identity() {
        use crate::{
            account_service::{AccountLimits, AccountPolicy, AccountService},
            bulk_publication::tests::fixture_with_empty,
            gps::crypto_hash_casefold_unicode,
            login::{LoginHost, LoginRegistry},
        };
        use crucysian_domain::roles::development_game_master;
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("authority.sqlite");
        let (storage, _, _, _, proof) = fixture_with_empty(temp.path()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service = AccountService::new(
            storage.clone(),
            AccountPolicy::Development,
            address,
            AccountLimits {
                workers: 2,
                queue_capacity: 4,
            },
        )
        .unwrap();
        let registry = LoginRegistry::new(2, 42).unwrap();
        let (identity, blob) = identity_fixture();
        let table = Arc::new(
            (0..195)
                .map(|i| format!("entry-{i}").into_bytes())
                .collect::<Vec<_>>(),
        );
        let cipher = identity.unwrap_session(&blob).unwrap();
        let second_cipher = identity.unwrap_session(&blob).unwrap();
        let key_version = crypto_hash_bytes(&identity.public_key_blob().unwrap(), &table).unwrap();
        let host = Arc::new(LoginHost::new(
            service.handle(),
            registry.clone(),
            table.clone(),
            None,
        ));
        let mut transport_limits = limits();
        transport_limits.max_connections = 2;
        let config = Arc::new(GpsTransportConfig {
            identity,
            table: table.clone(),
            settings: settings(),
            limits: transport_limits,
        });
        let (handoff, mut sessions) = mpsc::channel(2);
        let (stop, shutdown) = watch::channel(false);
        let task = tokio::spawn(serve(listener, config, host.clone(), handoff, shutdown));
        let mut client = TcpStream::connect(address).await.unwrap();
        // Both status queries and the subsequent real encrypted login use the
        // exact same socket, including the target's delayed repeat greeting.
        drive_queue_check(&mut client).await;
        drive_queue_check(&mut client).await;
        let mut username = vec![46, 5];
        username.extend_from_slice(b"Pilot");
        let ack = drive_encrypted_login(
            &mut client,
            LoginWire {
                cipher: &cipher,
                table: &table,
                key_version: &key_version,
                blob: &blob,
            },
            username,
            Some(crypto_hash_casefold_unicode("Pilot").unwrap()),
            42,
            0,
        )
        .await;
        let mut established = timeout(Duration::from_secs(1), sessions.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(registry.active().unwrap(), 1);
        assert_eq!(host.settings(&settings()).unwrap().logged_on_users, 1);
        let session = established.session();
        let session_id = integer(&ack, field_id(&ack, ack.root, b"sessionID", &table)) as u64;
        let client_id = integer(&ack, field_id(&ack, ack.root, b"user_clientid", &table)) as u64;
        let initial = field_id(&ack, ack.root, b"session_init", &table);
        let user_id = integer(&ack, field_id(&ack, initial, b"userid", &table)) as u64;
        let roles = integer(&ack, field_id(&ack, initial, b"role", &table)) as u64;
        assert_eq!(session_id, session.session_id());
        assert_eq!(client_id, session.client_id());
        assert_eq!(client_id, 10_000_000_042);
        assert_eq!(client_id % 10_000_000_000, 42);
        assert_eq!(roles, development_game_master().bits());
        assert_eq!(roles, session.roles().bits());
        assert_eq!(user_id, session.account().id);
        assert_eq!(session.account().username, "Pilot");
        assert_eq!(session.language(), "EN");
        assert_eq!(
            integer(&ack, field_id(&ack, initial, b"sessionType", &table)),
            5
        );
        assert!(matches!(
            ack.nodes[field_id(&ack, initial, b"charid", &table)],
            Value::None
        ));
        let lookup = storage.clone();
        let keyring = crucysian_storage::PepperKeyring::generate().unwrap();
        tokio::task::spawn_blocking(move || {
            let account = lookup.lookup_account("Pilot".into()).unwrap().unwrap();
            assert_eq!(account.id, user_id);
            assert!(
                !lookup
                    .verify_password("Pilot".into(), "anything".into(), &keyring)
                    .unwrap()
            );
            assert!(
                !lookup
                    .verify_password("Pilot".into(), "another password".into(), &keyring)
                    .unwrap()
            );
        })
        .await
        .unwrap();
        assert_eq!(
            read_frame(established.stream_mut(), 65536, Duration::from_secs(1))
                .await
                .unwrap()
                .unwrap(),
            b"next-game-frame"
        );
        // A second GPS-authenticated connection, for another account (one account
        // holds one connection), has its own session; chunk-set ownership is per session.
        let mut second_client = TcpStream::connect(address).await.unwrap();
        let mut second_username = vec![46, 6];
        second_username.extend_from_slice(b"Second");
        let second_ack = drive_encrypted_login(
            &mut second_client,
            LoginWire {
                cipher: &second_cipher,
                table: &table,
                key_version: &key_version,
                blob: &blob,
            },
            second_username,
            Some(crypto_hash_casefold_unicode("Second").unwrap()),
            42,
            1,
        )
        .await;
        let second_session_id = integer(
            &second_ack,
            field_id(&second_ack, second_ack.root, b"sessionID", &table),
        ) as u64;
        let second_client_id = integer(
            &second_ack,
            field_id(&second_ack, second_ack.root, b"user_clientid", &table),
        ) as u64;
        let mut second_established = timeout(Duration::from_secs(1), sessions.recv())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            integer(
                &second_ack,
                field_id(&second_ack, second_ack.root, b"sessionID", &table)
            ) as u64,
            session_id
        );
        let second_user_id = second_established.session().account().id;
        assert_ne!(second_user_id, user_id);
        assert_eq!(
            read_frame(
                second_established.stream_mut(),
                65536,
                Duration::from_secs(1)
            )
            .await
            .unwrap()
            .unwrap(),
            b"next-game-frame"
        );
        assert_eq!(registry.active().unwrap(), 2);
        use crate::{
            blocking_work::BlockingWork,
            bulk_service::{BulkBaseline, BulkService},
            bulk_transfer::{BulkTransfers, TransferLimits},
            character_selection::CharacterSelectionHandler,
            dispatch::{DispatchLimits, Dispatcher},
            service_registry::{
                MethodRegistration, RegistryLimits, ServiceRegistration, ServiceRegistry,
            },
            session::{self, SessionLimits},
        };
        use crucysian_domain::roles::ROLE_LOGIN;
        use crucysian_protocol::{
            encode_legacy,
            macho::{Address, Body, Packet},
            rpc::{build_service_request_payload, decode_service_response},
        };
        let work = BlockingWork::new(2).unwrap();
        let baseline = Arc::new(BulkBaseline::prepare_owned(Arc::new(proof)).unwrap());
        let transfers = BulkTransfers::prepare(
            Arc::clone(&baseline),
            work.clone(),
            TransferLimits {
                decode_bytes: 4 * 1024 * 1024,
                cached_sources: 1,
                active_sets: 4,
                waiters: 8,
                expiry: Duration::from_secs(30),
                fragment: Limits::default(),
            },
        )
        .unwrap();
        let bulk = Arc::new(
            BulkService::new(
                Arc::clone(&baseline),
                table.as_ref().clone().into(),
                work.clone(),
            )
            .unwrap()
            .with_transfers(Arc::clone(&transfers))
            .unwrap(),
        );
        let writer = storage.clone();
        work.submit(move || writer.create_character(424242, user_id, "First Pilot".into()))
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let handler = Arc::new(
            CharacterSelectionHandler::new(
                storage.clone(),
                work.clone(),
                table.as_ref().clone().into(),
            )
            .unwrap(),
        );
        let services = Arc::new(
            ServiceRegistry::new(
                1,
                vec![
                    ServiceRegistration {
                        name: "charUnboundMgr".into(),
                        route: None,
                        methods: vec![MethodRegistration {
                            name: "GetCharactersToSelect".into(),
                            roles: ROLE_LOGIN,
                            implementation_revision: [1; 32],
                            handler,
                        }],
                    },
                    bulk.registration(None, ROLE_LOGIN, [2; 32]),
                ],
                RegistryLimits {
                    services: 2,
                    methods_per_service: 5,
                    total_methods: 6,
                    identifier_bytes: 64,
                    route_bytes: 64,
                },
            )
            .unwrap(),
        );
        let dispatcher = Dispatcher::new(
            services,
            table.clone(),
            work.clone(),
            42,
            DispatchLimits {
                max_inflight: 2,
                max_frame_bytes: 65536,
                handler_deadline: Duration::from_secs(2),
                graph: Limits::default(),
                request: Limits::default(),
            },
        )
        .unwrap();
        let (_session_stop, session_shutdown) = watch::channel(false);
        let running = tokio::spawn(session::run_with_initial_notification(
            established,
            dispatcher.clone(),
            work.clone(),
            SessionLimits {
                first_byte_timeout: Some(Duration::from_secs(12)),
                max_encrypted_frame_bytes: 65536,
                notice_batch: 1,
                notice_batch_bytes: 65_536,
                read_idle_timeout: Duration::from_secs(10),
                frame_timeout: Duration::from_secs(12),
                write_timeout: Duration::from_secs(2),
                work_timeout: Duration::from_secs(2),
            },
            session_shutdown.clone(),
            42,
        ));
        let second_running = tokio::spawn(session::run_with_initial_notification(
            second_established,
            dispatcher.clone(),
            work,
            SessionLimits {
                first_byte_timeout: Some(Duration::from_secs(12)),
                max_encrypted_frame_bytes: 65536,
                notice_batch: 1,
                notice_batch_bytes: 65_536,
                read_idle_timeout: Duration::from_secs(10),
                frame_timeout: Duration::from_secs(12),
                write_timeout: Duration::from_secs(2),
                work_timeout: Duration::from_secs(2),
            },
            session_shutdown,
            42,
        ));
        // Coalesce two real service calls behind the authenticated handoff.
        // The session must return database rows in request/call-ID order.
        let make_rpc = |cipher: &SessionCipher,
                        service: &[u8],
                        method: &[u8],
                        args: Vec<Value>,
                        call_id: i64| {
            let mut graph = Graph {
                root: 0,
                nodes: vec![
                    Value::None,
                    Value::Int(0),
                    Value::Int(call_id),
                    Value::Bytes(service.to_vec()),
                    Value::Int(42),
                    Value::Bytes(method.to_vec()),
                    Value::Tuple(vec![]),
                    Value::Bytes(b"machoVersion".to_vec()),
                    Value::Int(1),
                    Value::Dict(vec![(7, 8)]),
                ],
            };
            let mut arg_ids = Vec::new();
            for arg in args {
                arg_ids.push(graph.nodes.len());
                graph.nodes.push(arg);
            }
            graph.nodes[6] = Value::Tuple(arg_ids);
            let payload =
                build_service_request_payload(&graph, 5, 6, Some(9), &table, Limits::default())
                    .unwrap();
            graph.nodes.extend(payload.nodes);
            graph.root = Packet {
                source: Address::Client {
                    client_id: 1,
                    call_id: 2,
                    service: 0,
                },
                destination: Address::Node {
                    node_id: 4,
                    service: 3,
                    call_id: 0,
                },
                user_id: 0,
                body: Body::CallRequest {
                    payload: Some(payload.root),
                },
                oob: 0,
                context_key: 0,
            }
            .append(&mut graph, &table, Limits::default())
            .unwrap();
            let encrypted = cipher
                .encrypt(&encode_legacy(&graph, Limits::default()).unwrap())
                .unwrap();
            encode_frame(&encrypted, 65536).unwrap()
        };
        let mut wire = make_rpc(&cipher, b"bulkMgr", b"NotImplemented", vec![], 98);
        for call_id in [99, 100] {
            wire.extend(make_rpc(
                &cipher,
                b"charUnboundMgr",
                b"GetCharactersToSelect",
                vec![],
                call_id,
            ));
        }
        client.write_all(&wire).await.unwrap();
        async fn check_initial(
            client: &mut TcpStream,
            cipher: &SessionCipher,
            table: &[Vec<u8>],
            sid: u64,
            client_id: u64,
            user_id: u64,
        ) {
            let encrypted = timeout(
                Duration::from_secs(3),
                read_frame(client, 65536, Duration::from_secs(2)),
            )
            .await
            .unwrap()
            .unwrap()
            .unwrap();
            let graph = decode(&cipher.decrypt(&encrypted).unwrap(), Limits::default()).unwrap();
            let packet = Packet::view(&graph, graph.root, table).unwrap();
            let Address::Node { node_id, .. } = packet.source else {
                panic!("initial source")
            };
            assert_eq!(graph.nodes[node_id], Value::Int(42));
            let Address::Client {
                client_id: destination,
                call_id,
                ..
            } = packet.destination
            else {
                panic!("initial destination")
            };
            assert_eq!(integer(&graph, destination) as u64, client_id);
            assert_eq!(graph.nodes[call_id], Value::None);
            assert_eq!(integer(&graph, packet.user_id) as u64, user_id);
            let Body::SessionChange {
                sid: actual_sid,
                change,
                nodes_of_interest,
            } = packet.body
            else {
                panic!("expected command 16 before RPC responses")
            };
            assert_eq!(integer(&graph, actual_sid) as u64, sid);
            assert!(matches!(&graph.nodes[change], Value::Tuple(items) if items.len() == 2));
            assert!(
                matches!(&graph.nodes[nodes_of_interest.unwrap()], Value::List(nodes) if nodes.is_empty())
            );
        }
        // GPS ACKs were consumed above. Even when calls are already queued, the
        // authenticated notification is the first encrypted post-ACK frame.
        check_initial(&mut client, &cipher, &table, session_id, client_id, user_id).await;
        check_initial(
            &mut second_client,
            &second_cipher,
            &table,
            second_session_id,
            second_client_id,
            second_user_id,
        )
        .await;
        let encrypted = timeout(
            Duration::from_secs(3),
            read_frame(&mut client, 65536, Duration::from_secs(2)),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        let error = decode(&cipher.decrypt(&encrypted).unwrap(), Limits::default()).unwrap();
        let packet = Packet::view(&error, error.root, &table).unwrap();
        let Address::Client { call_id, .. } = packet.destination else {
            panic!("error destination")
        };
        assert_eq!(error.nodes[call_id], Value::Int(98));
        let Body::ErrorResponse {
            original_command,
            code,
            payload,
        } = packet.body
        else {
            panic!("wrapped error")
        };
        assert_eq!(error.nodes[original_command], Value::Int(6));
        assert_eq!(error.nodes[code], Value::Int(2));
        let Value::Tuple(items) = &error.nodes[payload] else {
            panic!("wrapped error tuple")
        };
        assert_eq!(items.len(), 1);
        let Value::Bytes(exception) = &error.nodes[items[0]] else {
            panic!("sanitized exception")
        };
        let exception = decode(exception, Limits::default()).unwrap();
        assert!(matches!(
            exception.nodes[exception.root],
            Value::Reduce { .. }
        ));
        for expected in [99, 100] {
            let encrypted = timeout(
                Duration::from_secs(3),
                read_frame(&mut client, 65536, Duration::from_secs(2)),
            )
            .await
            .unwrap()
            .unwrap()
            .unwrap();
            let response = decode(&cipher.decrypt(&encrypted).unwrap(), Limits::default()).unwrap();
            let packet = Packet::view(&response, response.root, &table).unwrap();
            let Address::Client { call_id, .. } = packet.destination else {
                panic!("client destination")
            };
            assert_eq!(response.nodes[call_id], Value::Int(expected));
            let Body::CallResponse { payload } = packet.body else {
                panic!("call response")
            };
            let rows =
                decode_service_response(&response, payload, &table, Limits::default()).unwrap();
            let Value::NewObj { list, .. } = &rows.nodes[rows.root] else {
                panic!("character rowset")
            };
            assert_eq!(list.len(), 1);
            let (_, cells) = crucysian_protocol::dbrow_cells(&rows, list[0]).unwrap();
            assert_eq!(cells[0], crucysian_protocol::DbCell::Signed(424242));
        }
        async fn bulk_response(
            client: &mut TcpStream,
            cipher: &SessionCipher,
            table: &[Vec<u8>],
            expected: i64,
        ) -> Graph {
            let encrypted = timeout(
                Duration::from_secs(3),
                read_frame(client, 65536, Duration::from_secs(2)),
            )
            .await
            .unwrap()
            .unwrap()
            .unwrap();
            let response = decode(&cipher.decrypt(&encrypted).unwrap(), Limits::default()).unwrap();
            let packet = Packet::view(&response, response.root, table).unwrap();
            let Address::Client { call_id, .. } = packet.destination else {
                panic!("client destination")
            };
            assert_eq!(response.nodes[call_id], Value::Int(expected));
            let Body::CallResponse { payload } = packet.body else {
                panic!("bulk response")
            };
            decode_service_response(&response, payload, table, Limits::default()).unwrap()
        }
        fn check_fragment(graph: &Graph, fields: &[usize]) -> (i64, usize) {
            let Value::Dict(changed) = &graph.nodes[fields[0]] else {
                panic!("changes dictionary")
            };
            assert_eq!(changed.len(), 1);
            let id = integer(graph, changed[0].0);
            let Value::NewObj { data, list, dict } = &graph.nodes[changed[0].1] else {
                panic!("native rowset")
            };
            assert!(dict.is_empty());
            let Value::Tuple(constructor) = &graph.nodes[*data] else {
                panic!("rowset constructor")
            };
            assert_eq!(constructor.len(), 2);
            let Value::Dict(header) = &graph.nodes[constructor[1]] else {
                panic!("rowset header")
            };
            assert_eq!(header.len(), 1);
            assert!(matches!(&graph.nodes[header[0].0], Value::Bytes(name) if name == b"header"));
            for row in list {
                let (columns, cells) = crucysian_protocol::dbrow_cells(graph, *row).unwrap();
                assert_eq!(columns.len(), 1);
                assert!(
                    matches!(&graph.nodes[columns[0].name], Value::Bytes(name) if name == b"value")
                );
                let filename = format!("{id}.cache2");
                let source_index = crucysian_domain::compatibility::EXPECTED_CACHE_FILENAMES
                    .iter()
                    .position(|name| *name == filename)
                    .unwrap();
                assert_eq!(
                    cells[0],
                    crucysian_protocol::DbCell::Signed((source_index % 100) as i64)
                );
            }
            let Value::List(ending) = &graph.nodes[fields[1]] else {
                panic!("completion list")
            };
            assert_eq!(ending.len(), 1);
            assert_eq!(integer(graph, ending[0]), id);
            (id, list.len())
        }
        client
            .write_all(&make_rpc(
                &cipher,
                b"bulkMgr",
                b"GetFullFiles",
                vec![Value::None],
                101,
            ))
            .await
            .unwrap();
        let first = bulk_response(&mut client, &cipher, &table, 101).await;
        let Value::Tuple(first_fields) = &first.nodes[first.root] else {
            panic!("first chunk tuple")
        };
        assert_eq!(first_fields.len(), 5);
        assert_eq!(integer(&first, first_fields[2]), 83);
        let set_id = integer(&first, first_fields[3]);
        assert_eq!(first.nodes[first_fields[4]], Value::Bool(false));
        let (first_bulk, first_rows) = check_fragment(&first, first_fields);

        // The other authenticated session has the same account but cannot
        // consume this connection's transfer set. That fails its call with an
        // error reply and leaves its connection up.
        second_client
            .write_all(&make_rpc(
                &second_cipher,
                b"bulkMgr",
                b"GetFullFilesChunk",
                vec![Value::Int(set_id), Value::Int(1)],
                201,
            ))
            .await
            .unwrap();
        assert!(
            read_frame(&mut second_client, 65536, Duration::from_secs(3))
                .await
                .unwrap()
                .is_some()
        );
        second_client.shutdown().await.unwrap();
        timeout(Duration::from_secs(3), second_running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        client
            .write_all(&make_rpc(
                &cipher,
                b"bulkMgr",
                b"GetFullFilesChunk",
                vec![Value::Int(set_id), Value::Int(1)],
                102,
            ))
            .await
            .unwrap();
        let second = bulk_response(&mut client, &cipher, &table, 102).await;
        let Value::Tuple(second_fields) = &second.nodes[second.root] else {
            panic!("second chunk tuple")
        };
        assert_eq!(second_fields.len(), 2);
        let (second_bulk, second_rows) = check_fragment(&second, second_fields);
        assert!(second_bulk > first_bulk);
        assert!(first_rows + second_rows > 0);
        client.shutdown().await.unwrap();
        timeout(Duration::from_secs(3), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        dispatcher.shutdown(Duration::from_secs(2)).await.unwrap();
        drop(dispatcher);
        drop(transfers);
        drop(baseline);
        assert_eq!(registry.active().unwrap(), 0);
        stop.send(true).unwrap();
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        service.shutdown().await.unwrap();
        tokio::task::spawn_blocking(move || storage.shutdown())
            .await
            .unwrap()
            .unwrap();
        // A new one-account fixture contains the exact disabled marker after
        // checkpoint, and the public verifier above confirms its semantics.
        let database = std::fs::read(db_path).unwrap();
        assert!(
            database
                .windows(b"!crucysian-development-only".len())
                .any(|w| w == b"!crucysian-development-only")
        );
    }
    #[tokio::test]
    async fn overall_deadline_stops_slow_fragment_trickle() {
        let (identity, _) = identity_fixture();
        let table = Arc::new(
            (0..195)
                .map(|i| format!("entry-{i}").into_bytes())
                .collect(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let (stop, shutdown) = watch::channel(false);
        let mut deadlines = limits();
        deadlines.idle_timeout = Duration::from_millis(200);
        deadlines.handshake_timeout = Duration::from_millis(300);
        let config = Arc::new(GpsTransportConfig {
            identity,
            table,
            settings: settings(),
            limits: deadlines,
        });
        let task = tokio::spawn(serve(listener, config, Arc::new(TestHost), tx, shutdown));
        let mut client = TcpStream::connect(addr).await.unwrap();
        read_frame(&mut client, 65536, Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        for byte in [8, 0, 0] {
            client.write_all(&[byte]).await.unwrap();
            sleep(Duration::from_millis(80)).await;
        }
        let (_, code) = refused(&mut client).await;
        assert_eq!(
            code.as_deref(),
            Some("HANDSHAKE_TIMEOUT_CLIENTCOMPATIBILITYHANDSHAKE")
        );
        stop.send(true).unwrap();
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

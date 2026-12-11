//! Sequential encrypted RPC sessions after account-backed GPS authentication.
//! Initial account changes are explicit; startup data and gameplay use services.
use crate::gps::TransportClosed;
use crate::outbound::CloseCause;
use crate::{
    blocking_work::BlockingWork,
    dispatch::{Dispatcher, OutboundFrames, PreparedResponse},
    login::LoginSession,
    transport::{Established, read_frame_after_first, write_frame},
};
use anyhow::{Context, Result, anyhow, ensure};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::watch,
    time::timeout,
};

/// Below this, encrypting a frame on the session's own thread beats handing it over.
const INLINE_CRYPT_BYTES: usize = 2 * 1024;
/// At this size a reply takes long enough to encrypt that it queues with other big
/// ones rather than competing with everyone's normal traffic for cores.
const HEAVY_CRYPT_BYTES: usize = 64 * 1024;
const MAX_REPLY_FRAME_BYTES: usize = 32 * 1024 * 1024 + 8;

async fn first_frame_byte<R: AsyncRead + Unpin>(
    stream: &mut R,
    first: &mut [u8; 1],
    deadline: Option<Duration>,
) -> Result<usize> {
    let read = if let Some(deadline) = deadline {
        timeout(deadline, stream.read(first))
            .await
            .map_err(|_| anyhow!("session first-byte deadline"))?
    } else {
        stream.read(first).await
    };
    match read {
        // A quitting client resets its socket instead of closing it. Between frames
        // that is the client leaving, not a failed session.
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ) =>
        {
            Ok(0)
        }
        read => read.context(SessionOperation::EncryptedRead),
    }
}

/// Publish one notification and every small one already waiting behind it (up to
/// the batch limits), encrypted one by one and written in one socket write.
async fn publish_notifications<W: AsyncWrite + Unpin>(
    stream: &mut W,
    first: crate::outbound::OutboundMessage,
    receiver: &crate::outbound::OutboundReceiver,
    cipher: Arc<crate::crypto::SessionCipher>,
    work: &BlockingWork,
    limits: SessionLimits,
) -> Result<()> {
    if first.size_estimate() > INLINE_CRYPT_BYTES || limits.notice_batch <= 1 {
        return publish_notification(stream, first, cipher, work, limits).await;
    }
    let graph_limits = crucysian_protocol::Limits {
        bytes: limits.max_encrypted_frame_bytes.saturating_sub(8),
        ..Default::default()
    };
    let connection = crate::capture::key(&cipher);
    let mut out = Vec::new();
    let mut sent = Vec::new();
    let mut next = Some(first);
    while let Some(message) = next.take() {
        if message.size_estimate() > INLINE_CRYPT_BYTES {
            // A big one waits for its own (worker) path after this batch.
            next = Some(message);
            break;
        }
        if message.is_live() {
            let plain = message.encode(graph_limits)?;
            crate::capture::record(connection, true, &plain);
            let encrypted = cipher.encrypt(&plain)?;
            ensure!(
                encrypted.len() <= limits.max_encrypted_frame_bytes,
                "notification frame exceeds the limit"
            );
            out.extend_from_slice(&u32::try_from(encrypted.len())?.to_le_bytes());
            out.extend_from_slice(&encrypted);
            sent.push(message);
        }
        if sent.len() >= limits.notice_batch || out.len() >= limits.notice_batch_bytes {
            break;
        }
        next = receiver.try_take();
    }
    if !out.is_empty() {
        timeout(limits.write_timeout, stream.write_all(&out))
            .await
            .map_err(|_| anyhow!("notification write deadline"))?
            .context(SessionOperation::ReplyWrite)?;
        for message in sent {
            message.written();
        }
    }
    if let Some(message) = next {
        publish_notification(stream, message, cipher, work, limits).await?;
    }
    Ok(())
}

async fn publish_notification<W: AsyncWrite + Unpin>(
    stream: &mut W,
    message: crate::outbound::OutboundMessage,
    cipher: Arc<crate::crypto::SessionCipher>,
    work: &BlockingWork,
    limits: SessionLimits,
) -> Result<()> {
    let message_size = message.size_estimate();
    let graph_limits = crucysian_protocol::Limits {
        bytes: limits.max_encrypted_frame_bytes.saturating_sub(8),
        ..Default::default()
    };
    let connection = crate::capture::key(&cipher);
    let prepare = move || -> Result<_> {
        if !message.is_live() {
            return Ok(None);
        }
        let plain = message.encode(graph_limits)?;
        crate::capture::record(connection, true, &plain);
        let encrypted = cipher.encrypt(&plain)?;
        Ok(Some((message, encrypted)))
    };
    // Almost every notification is a few hundred bytes, and handing one to another
    // thread costs more than encoding it. A big one still goes to a worker, which
    // retains both admission and queue memory after caller cancellation.
    let prepared = if message_size <= INLINE_CRYPT_BYTES {
        prepare()?
    } else {
        let job = work.submit_when_available(prepare);
        timeout(limits.work_timeout, async move { anyhow::Ok(job.await?.await??) })
            .await
            .map_err(|_| anyhow!("notification preparation deadline"))??
    };
    if let Some((message, encrypted)) = prepared
        && message.is_live()
    {
        write_frame(
            stream,
            &encrypted,
            limits.max_encrypted_frame_bytes,
            limits.write_timeout,
        )
        .await
        .context(SessionOperation::ReplyWrite)?;
        message.written();
    }
    Ok(())
}

async fn read_native_plain_after_first<R: AsyncRead + Unpin>(
    stream: &mut R,
    first: u8,
    cipher: Arc<crate::crypto::SessionCipher>,
    work: &BlockingWork,
    limits: SessionLimits,
    owner: Option<(
        Arc<crate::outbound::OutboundHub>,
        crate::outbound::OutboundIdentity,
    )>,
) -> Result<Option<Vec<u8>>> {
    let encrypted = timeout(
        limits.frame_timeout,
        read_frame_after_first(
            stream,
            first,
            limits.max_encrypted_frame_bytes,
            limits.read_idle_timeout,
        ),
    )
    .await
    .map_err(|_| anyhow!("session frame deadline"))?
    .context(SessionOperation::EncryptedRead)?;
    let small = encrypted.len() <= INLINE_CRYPT_BYTES;
    let connection = crate::capture::key(&cipher);
    let open = move || -> Result<_> {
        let plain = cipher.decrypt(&encrypted)?;
        crate::capture::record(connection, false, &plain);
        if let Some((hub, identity)) = owner
            && hub.accept_client_response(identity, &plain)?
        {
            return Ok(None);
        }
        Ok(Some(plain))
    };
    if small {
        return open().context(SessionOperation::Decrypt);
    }
    timeout(
        limits.work_timeout,
        work.submit(open).context(SessionOperation::Decrypt)?,
    )
    .await
    .map_err(|_| anyhow!("session decryption deadline"))?
    .context(SessionOperation::Decrypt)?
    .context(SessionOperation::Decrypt)
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SessionOperation {
    InitialNotification,
    InitialWrite,
    DispatchInitialization,
    EncryptedRead,
    Decrypt,
    Dispatch,
    EncryptReply,
    ReplyWrite,
}
impl std::fmt::Display for SessionOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InitialNotification => "initial notification preparation",
            Self::InitialWrite => "initial notification write",
            Self::DispatchInitialization => "Macho dispatch initialization",
            Self::EncryptedRead => "encrypted Macho read",
            Self::Decrypt => "encrypted Macho decryption",
            Self::Dispatch => "Macho dispatch",
            Self::EncryptReply => "Macho reply encryption",
            Self::ReplyWrite => "Macho reply write",
        })
    }
}

/// The fixed part of a session failure: operation name and typed error code.
pub(crate) fn session_failure_summary(error: &anyhow::Error) -> String {
    let operation = error.downcast_ref::<SessionOperation>();
    let reason = if let Some(error) = error.downcast_ref::<crate::dispatch::DispatchError>() {
        format!("dispatch/{error:?}")
    } else if let Some(error) = error.downcast_ref::<crate::blocking_work::BlockingWorkError>() {
        format!("worker/{error:?}")
    } else if let Some(error) = error.downcast_ref::<std::io::Error>() {
        format!(
            "io/{:?}/{}",
            error.kind(),
            error.raw_os_error().unwrap_or(0)
        )
    } else {
        "internal failure".into()
    };
    match operation {
        Some(operation) => format!("{operation}: {reason}"),
        None => format!("session: {reason}"),
    }
}
/// The whole cause chain for the server console, on one line and bounded, so a
/// failure names its real cause without flooding the log with a payload.
pub(crate) fn session_failure_cause(error: &anyhow::Error) -> String {
    const LIMIT: usize = 1024;
    let mut cause: String = format!("{error:#}")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(LIMIT + 1)
        .collect();
    if cause.chars().count() > LIMIT {
        cause = cause.chars().take(LIMIT).collect::<String>() + "...";
    }
    cause
}

async fn write_prepared<W: AsyncWrite + Unpin>(
    stream: &mut W,
    encrypted: &OutboundFrames,
    prepared: PreparedResponse,
    limits: SessionLimits,
) -> Result<()> {
    // One deadline covers the entire publication, including a possible initial
    // session change. No later request is read until both frames have committed.
    // A very large reply gets a second per megabyte for the client to take it in.
    let bytes = encrypted.iter().map(<[u8]>::len).sum::<usize>();
    let playback = match encrypted {
        OutboundFrames::Transition { before: Some(event), .. } => event.playback,
        _ => Duration::ZERO,
    };
    let deadline = limits.write_timeout + Duration::from_secs((bytes / (1024 * 1024)) as u64);
    timeout(deadline + playback, async {
        for (index, frame) in encrypted.iter().enumerate() {
            write_frame(stream, frame, limits.max_encrypted_frame_bytes.max(MAX_REPLY_FRAME_BYTES), deadline).await?;
            if index == 0 && !playback.is_zero() {
                tokio::time::sleep(playback).await;
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|_| anyhow!("publication write deadline"))
    .and_then(|value| value)
    .context(SessionOperation::ReplyWrite)?;
    prepared.commit();
    Ok(())
}

async fn encrypt_prepared<F>(
    work: &BlockingWork,
    mut prepared: PreparedResponse,
    encrypt: F,
) -> Result<(OutboundFrames, PreparedResponse)>
where
    F: FnOnce(OutboundFrames) -> Result<OutboundFrames> + Send + 'static,
{
    let reply = prepared.take_frames();
    let bytes = reply.iter().map(<[u8]>::len).sum::<usize>();
    if bytes <= INLINE_CRYPT_BYTES {
        return Ok((encrypt(reply)?, prepared));
    }
    let job = move || -> Result<_> { Ok((encrypt(reply)?, prepared)) };
    if bytes >= HEAVY_CRYPT_BYTES {
        work.submit_heavy(job).await?.await?
    } else {
        work.submit_when_available(job).await?.await?
    }
}

async fn dispatch_nested<S: AsyncWrite + Unpin>(
    stream: &mut S,
    receiver: &mut crate::outbound::OutboundReceiver,
    dispatcher: &mut crate::dispatch::ConnectionDispatcher,
    plain: Vec<u8>,
    cipher: Arc<crate::crypto::SessionCipher>,
    work: &BlockingWork,
    limits: SessionLimits,
) -> Result<()> {
    let preparation = dispatcher.prepare(plain);
    tokio::pin!(preparation);
    let prepared = loop {
        tokio::select! {
            biased;
            result=&mut preparation=>break result.context(SessionOperation::Dispatch)?,
            message=receiver.recv()=>{
                let Some(message)=message? else {return Err(anyhow::Error::from(receiver.closed()));};
                publish_notifications(stream,message,receiver,Arc::clone(&cipher),work,limits).await?;
            }
        }
    };
    if !prepared.requires_write() {
        prepared.commit();
        return Ok(());
    }
    send_prepared(stream, prepared, &cipher, work, limits).await
}
/// Encrypt a prepared reply and write it. The blocking encryption job owns the
/// reply reservation: if the session is cancelled, it stays charged until
/// encryption really finishes and the abandoned job result drops.
async fn send_prepared<W: AsyncWrite + Unpin>(
    stream: &mut W,
    prepared: PreparedResponse,
    cipher: &Arc<crate::crypto::SessionCipher>,
    work: &BlockingWork,
    limits: SessionLimits,
) -> Result<()> {
    let outgoing = Arc::clone(cipher);
    let connection = crate::capture::key(cipher);
    let (encrypted, prepared) = timeout(
        limits.work_timeout,
        encrypt_prepared(work, prepared, move |frames| {
            frames.encrypt_with(|frame| {
                crate::capture::record(connection, true, frame);
                outgoing.encrypt(frame)
            })
        }),
    )
    .await
    .map_err(|_| anyhow!("session encryption deadline"))
    .and_then(|value| value)
    .context(SessionOperation::EncryptReply)?;
    write_prepared(stream, &encrypted, prepared, limits).await
}

#[derive(Clone, Copy)]
pub struct SessionLimits {
    pub max_encrypted_frame_bytes: usize,
    /// Waiting notifications written together in one socket write, and their bytes.
    pub notice_batch: usize,
    pub notice_batch_bytes: usize,
    /// Quiet waiting before any frame byte. None requires a bounded owner
    /// lifetime/shutdown policy; the host supplies that lifetime.
    pub first_byte_timeout: Option<Duration>,
    /// Maximum lack of progress after a frame has started.
    pub read_idle_timeout: Duration,
    pub frame_timeout: Duration,
    pub write_timeout: Duration,
    pub work_timeout: Duration,
}
impl SessionLimits {
    fn validate(self) -> Result<()> {
        ensure!(
            (8..=8 * 1024 * 1024 + 8).contains(&self.max_encrypted_frame_bytes),
            "invalid session frame limit"
        );
        if let Some(value) = self.first_byte_timeout {
            ensure!(
                !value.is_zero() && value <= Duration::from_secs(300),
                "invalid first-byte deadline"
            );
        }
        for value in [
            self.read_idle_timeout,
            self.frame_timeout,
            self.write_timeout,
            self.work_timeout,
        ] {
            ensure!(
                !value.is_zero() && value <= Duration::from_secs(300),
                "invalid session deadline"
            );
        }
        Ok(())
    }
}

/// Own one authenticated connection until EOF, shutdown or a terminal error.
/// The next request is read only after the preceding response has been written.
/// Closing a socket does not cancel durable work already admitted by dispatch.
pub async fn run(
    established: Established<LoginSession>,
    dispatcher: Arc<Dispatcher>,
    work: BlockingWork,
    limits: SessionLimits,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    run_inner(established, dispatcher, work, limits, shutdown, None).await
}

/// Send the authenticated account change after the already-written GPS ACK,
/// before accepting service requests. This does not select a character.
pub async fn run_with_initial_notification(
    established: Established<LoginSession>,
    dispatcher: Arc<Dispatcher>,
    work: BlockingWork,
    limits: SessionLimits,
    shutdown: watch::Receiver<bool>,
    proxy_node_id: u64,
) -> Result<()> {
    run_inner(
        established,
        dispatcher,
        work,
        limits,
        shutdown,
        Some(proxy_node_id),
    )
    .await
}

async fn run_inner(
    established: Established<LoginSession>,
    dispatcher: Arc<Dispatcher>,
    work: BlockingWork,
    limits: SessionLimits,
    mut shutdown: watch::Receiver<bool>,
    initial_proxy_node: Option<u64>,
) -> Result<()> {
    limits.validate()?;
    let (mut stream, cipher, session, _) = established.into_parts();
    let cipher = Arc::new(cipher);
    // An enforced subscription ends the session when its game time runs out.
    let game_time_end = session
        .subscription_enforced()
        .then(|| session.account_profile().and_then(|profile| profile.expires_filetime))
        .flatten();
    let game_time = async move {
        let Some(end) = game_time_end else {
            return std::future::pending().await;
        };
        let now = crucysian_domain::clock::filetime_now().unwrap_or(end);
        tokio::time::sleep(Duration::from_nanos(
            end.saturating_sub(now).saturating_mul(FILETIME_TICK_NANOS),
        ))
        .await;
    };
    let frames = async {
        let (session, initial) = if let Some(proxy) = initial_proxy_node {
            let outgoing = Arc::clone(&cipher);
            timeout(
                limits.work_timeout,
                work.submit(move || -> Result<_> {
                    let plain = crate::initial_session::notification(
                        &session,
                        proxy,
                        crucysian_protocol::Limits {
                            bytes: 4096,
                            nodes: 128,
                            depth: 16,
                            container_items: 64,
                            shared: 128,
                        },
                    )?;
                    crate::capture::record(crate::capture::key(&outgoing), true, &plain);
                    Ok((session, Some(outgoing.encrypt(&plain)?)))
                })
                .context(SessionOperation::InitialNotification)?,
            )
            .await
            .map_err(|_| anyhow!("initial session notification deadline"))
            .and_then(|value| value.map_err(Into::into))
            .and_then(|value| value)
            .context(SessionOperation::InitialNotification)?
        } else {
            (session, None)
        };
        let mut outbound = session.outbound_receiver()?;
        let mut sequence = dispatcher
            .connection(session)
            .context(SessionOperation::DispatchInitialization)?;
        if let Some(initial) = initial {
            write_frame(
                &mut stream,
                &initial,
                limits.max_encrypted_frame_bytes,
                limits.write_timeout,
            )
            .await
            .context(SessionOperation::InitialWrite)?;
        }
        let mut deferred: Option<Vec<u8>> = None;
        // Held replies waiting for their answers (`PreparedResponse::take_held`).
        let mut held: tokio::task::JoinSet<Result<PreparedResponse, crate::dispatch::DispatchError>> =
            tokio::task::JoinSet::new();
        loop {
            sequence.login_session().ensure_selected_chat().await?;
            let plain = if let Some(plain) = deferred.take() {
                plain
            } else {
                let mut first = [0u8; 1];
                let count = if let Some(receiver) = &mut outbound {
                    let changes = receiver.context_changes();
                    let losses = receiver.combat_losses();
                    tokio::select! {
                        message=receiver.recv()=>{
                            let Some(message)=message? else {return Err(anyhow::Error::from(receiver.closed()));};
                            publish_notifications(&mut stream,message,&receiver,Arc::clone(&cipher),&work,limits).await?;
                            continue;
                        }
                        Some(answer)=held.join_next(),if !held.is_empty()=>{
                            let prepared=answer.map_err(|_| anyhow!("held reply stopped"))?.context(SessionOperation::Dispatch)?;
                            send_prepared(&mut stream,prepared,&cipher,&work,limits).await?;
                            continue;
                        }
                        _=losses.ready()=>{
                            if let Some(loss) = losses.take() {
                                let transition = loss.apply(sequence.login_session());
                                tokio::pin!(transition);
                                let outcome = loop {
                                    tokio::select! {
                                        biased;
                                        outcome=&mut transition=>break outcome,
                                        message=receiver.recv()=>{
                                            let Some(message)=message? else {return Err(anyhow::Error::from(receiver.closed()));};
                                            publish_notifications(&mut stream,message,&receiver,Arc::clone(&cipher),&work,limits).await?;
                                        }
                                    }
                                };
                                match outcome {
                                    Ok(Some(mut reply)) => {
                                        // The old ballpark sees its terminal update before the new
                                        // ship or station becomes the session's context.
                                        let change = reply.session_change.take().context("combat session change missing")?;
                                        let boundary = crucysian_protocol::Limits {bytes:limits.max_encrypted_frame_bytes.saturating_sub(8),..Default::default()};
                                        let change = crucysian_protocol::encode_legacy(&change, boundary)?;
                                        for frame in reply.pre_response.into_iter().chain(std::iter::once(change)) {
                                            crate::capture::record(crate::capture::key(&cipher),true,&frame);
                                            let encrypted = cipher.encrypt(&frame)?;
                                            write_frame(&mut stream,&encrypted,limits.max_encrypted_frame_bytes,limits.write_timeout).await.context(SessionOperation::ReplyWrite)?;
                                        }
                                        reply.commit.take().context("combat publication missing")?.commit();
                                    }
                                    Ok(None) => {}
                                    Err(error) => eprintln!("combat transition for session {} will retry: {error:#}", sequence.login_session().session_id()),
                                }
                            }
                            continue;
                        }
                        _=changes.ready()=>{
                            // Someone else changed this pilot's membership. This is the
                            // session's idle point, so it lands in order with its traffic.
                            // The change seals only once this session's queue drains, and
                            // this loop is what drains it: keep publishing while it waits.
                            if let Some(membership)=dispatcher.membership() {
                                let change=membership.external_change(sequence.login_session(),changes.take());
                                tokio::pin!(change);
                                let outcome=loop {
                                    tokio::select! {
                                        biased;
                                        outcome=&mut change=>break outcome?,
                                        message=receiver.recv()=>{
                                            let Some(message)=message? else {return Err(anyhow::Error::from(receiver.closed()));};
                                            publish_notifications(&mut stream,message,&receiver,Arc::clone(&cipher),&work,limits).await?;
                                        }
                                    }
                                };
                                match outcome {
                                    Some(crate::corporation_transition_service::ExternalChange::Apply(frame,commit))=>{
                                        if let Some(frame)=frame {
                                            let plain=crucysian_protocol::encode_legacy(&frame,crucysian_protocol::Limits{bytes:limits.max_encrypted_frame_bytes.saturating_sub(8),..Default::default()})?;
                                            crate::capture::record(crate::capture::key(&cipher),true,&plain);
                                            let encrypted=cipher.encrypt(&plain)?;
                                            write_frame(&mut stream,&encrypted,limits.max_encrypted_frame_bytes,limits.write_timeout).await.context(SessionOperation::ReplyWrite)?;
                                        }
                                        commit.commit();
                                    }
                                    Some(crate::corporation_transition_service::ExternalChange::Retry(pending))=>{
                                        eprintln!("membership change for session {} waited 10 s to seal; retrying at the next idle point",sequence.login_session().session_id());
                                        changes.restore(pending);
                                    }
                                    None=>{}
                                }
                            }
                            continue;
                        }
                        count=first_frame_byte(&mut stream,&mut first,limits.first_byte_timeout)=>count?,
                    }
                } else {
                    first_frame_byte(&mut stream, &mut first, limits.first_byte_timeout).await?
                };
                if count == 0 {
                    return Ok(());
                }
                let owner = outbound
                    .as_ref()
                    .and_then(|receiver| receiver.response_owner());
                let Some(plain) = read_native_plain_after_first(
                    &mut stream,
                    first[0],
                    Arc::clone(&cipher),
                    &work,
                    limits,
                    owner,
                )
                .await?
                else {
                    continue;
                };
                plain
            };
            let prepared = {
                // Ordinary calls stay sequenced. An explicitly declared human
                // callback permits a single serial nested lane only while this
                // exact selection has a written inbound invite pending.
                let reentrant = sequence.reentrant_state();
                let mut nested = sequence.reentrant_connection();
                let preparation = sequence.prepare(plain);
                tokio::pin!(preparation);
                loop {
                    if let Some(receiver) = &mut outbound {
                        let changed = reentrant.changed();
                        tokio::pin!(changed);
                        let may_read =
                            nested.is_some() && reentrant.is_active() && deferred.is_none();
                        let mut first = [0u8; 1];
                        tokio::select! {
                            biased;
                            result = &mut preparation => break result.context(SessionOperation::Dispatch)?,
                            _=&mut changed=>{},
                            message = receiver.recv() => {
                                let Some(message) = message? else {
                                    return Err(anyhow::Error::from(receiver.closed()));
                                };
                                publish_notifications(&mut stream, message, receiver, Arc::clone(&cipher), &work, limits).await?;
                            }
                            count=first_frame_byte(&mut stream,&mut first,limits.first_byte_timeout),if may_read=>{
                                if count?==0 {return Ok(());}
                                let owner=receiver.response_owner();
                                if let Some(incoming)=read_native_plain_after_first(&mut stream,first[0],Arc::clone(&cipher),&work,limits,owner).await? {
                                    if reentrant.is_active() && receiver.has_pending_invite() {
                                        dispatch_nested(&mut stream,receiver,nested.as_mut().expect("reentrant enabled"),incoming,Arc::clone(&cipher),&work,limits).await?;
                                    } else {
                                        deferred=Some(incoming);
                                    }
                                }
                            }
                        }
                    } else {
                        break preparation.await.context(SessionOperation::Dispatch)?;
                    }
                }
            };
            let mut prepared = prepared;
            // A held reply (a lock in progress): this call is done for now; its
            // answer is written when it completes, while other calls go on.
            if let Some(answer) = prepared.take_held() {
                prepared.commit();
                held.spawn(answer);
                continue;
            }
            if !prepared.requires_write() {
                prepared.commit();
                continue;
            }
            send_prepared(&mut stream, prepared, &cipher, &work, limits).await?;
        }
    };
    let stop = async {
        loop {
            if *shutdown.borrow() || shutdown.changed().await.is_err() {
                return;
            }
        }
    };
    let ended = tokio::select! {
        biased;
        () = stop => End::Stopped,
        () = game_time => End::GameTimeExpired,
        result = frames => End::Frames(result),
    };
    let now = crucysian_domain::clock::filetime_now()?;
    let (close, notice, logged_on_users, result) = match ended {
        End::Stopped => (TransportClosed::shutting_down(now), None, 0, Ok(())),
        End::GameTimeExpired => (TransportClosed::game_time_expired(), None, 0, Ok(())),
        // The client closed its connection.
        End::Frames(Ok(())) => return Ok(()),
        End::Frames(Err(error)) => {
            let closed = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<crate::outbound::OutboundClosed>())
                .map(|closed| (closed.cause, closed.notice.clone(), closed.logged_on_users));
            match closed {
                Some((CloseCause::Displaced, _, users)) => {
                    (TransportClosed::usurped(), None, users, Ok(()))
                }
                Some((cause @ (CloseCause::Banned | CloseCause::Deactivated), notice, users)) => (
                    TransportClosed::access_revoked(cause == CloseCause::Banned),
                    notice,
                    users,
                    Ok(()),
                ),
                Some((CloseCause::SubscriptionChanged, _, users)) => {
                    (TransportClosed::subscription_changed(), None, users, Ok(()))
                }
                Some((CloseCause::Failed, _, users)) => {
                    (TransportClosed::unhandled(), None, users, Err(error))
                }
                // The connection itself failed: nothing more reaches the client.
                None if error
                    .chain()
                    .any(|cause| cause.downcast_ref::<std::io::Error>().is_some()) =>
                {
                    return Err(error);
                }
                None => (TransportClosed::unhandled(), None, 0, Err(error)),
            }
        }
    };
    // As on TQ: a ban or deactivation is announced, then closed after a pause
    // (`disconnectUnauthorizedUsersDelayInterval`, 00112:2232-2240).
    if let Some(notice) = notice {
        let notice = cipher.encrypt(&notice)?;
        if write_frame(&mut stream, &notice, limits.max_encrypted_frame_bytes, limits.write_timeout)
            .await
            .is_ok()
        {
            tokio::time::sleep(ACCESS_NOTICE_DELAY).await;
        }
    }
    // Every server-side end sends the client one closed packet; it reboots to its login
    // screen. Best effort: the client may already be gone.
    let packet = cipher.encrypt(&crate::gps::transport_closed(&close, logged_on_users, now)?)?;
    let _ = write_frame(
        &mut stream,
        &packet,
        limits.max_encrypted_frame_bytes,
        limits.write_timeout,
    )
    .await;
    result
}
/// How a session ended.
enum End {
    /// The server is shutting down.
    Stopped,
    GameTimeExpired,
    Frames(Result<()>),
}
/// The pause between a ban or deactivation notice and the close.
const ACCESS_NOTICE_DELAY: Duration = Duration::from_secs(15);
/// One FILETIME tick is 100 ns.
const FILETIME_TICK_NANOS: u64 = 100;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[test]
    fn failure_summary_names_phase_and_code_and_bounds_the_cause() {
        let error = anyhow::Error::new(crate::dispatch::DispatchError::InvalidRequest {
            stage: crate::dispatch::RequestStage::Marshal,
            reason: crate::dispatch::RequestReason::Protocol(crucysian_protocol::Error::Header),
        })
        .context(SessionOperation::Dispatch);
        assert_eq!(
            session_failure_summary(&error),
            "Macho dispatch: dispatch/InvalidRequest { stage: Marshal, reason: Protocol(Header) }"
        );
        let error = anyhow!("long cause {}\n", "x".repeat(100_000))
            .context(SessionOperation::Decrypt);
        assert_eq!(
            session_failure_summary(&error),
            "encrypted Macho decryption: internal failure"
        );
        let cause = session_failure_cause(&error);
        assert!(cause.starts_with("encrypted Macho decryption: long cause "));
        assert!(cause.ends_with("...") && cause.chars().count() == 1027 && !cause.contains('\n'));
        let error = anyhow::Error::new(std::io::Error::other("reset"))
            .context(SessionOperation::EncryptedRead);
        assert_eq!(
            session_failure_summary(&error),
            "encrypted Macho read: io/Other/0"
        );
    }
    #[tokio::test]
    async fn a_client_reset_between_frames_is_a_clean_end() {
        struct Reset;
        impl tokio::io::AsyncRead for Reset {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Err(std::io::ErrorKind::ConnectionReset.into()))
            }
        }
        let mut first = [0u8; 1];
        assert_eq!(first_frame_byte(&mut Reset, &mut first, None).await.unwrap(), 0);
    }
    use crate::{
        account_service::{AccountLimits, AccountPolicy, AccountService},
        crypto::{NetworkIdentity, SessionCipher},
        dispatch::DispatchLimits,
        gps::{AccountRequest, PasswordEvidence},
        login::{LoginHost, LoginRegistry},
        service_registry::{
            HandlerFuture, MethodRegistration, RegistryLimits, ReplyBody, ReplyCommit, ReplyFuture,
            ServiceHandler, ServiceRegistration, ServiceRegistry, ServiceReply,
        },
        transport::{HandshakeHost, read_frame, test_established},
    };
    use crucysian_domain::roles::ROLE_LOGIN;
    use crucysian_protocol::{
        Graph, Limits, Value, encode_frame, encode_legacy,
        macho::{Address, Body, Packet},
        rpc::{ServiceRequest, build_service_request_payload},
    };
    use crucysian_storage::Storage;
    use rsa::{
        BigUint, RsaPrivateKey,
        pkcs8::{EncodePrivateKey, LineEnding},
    };
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{Notify, Semaphore},
        task::JoinHandle,
    };
    use zeroize::Zeroizing;

    struct TestHandler {
        calls: AtomicUsize,
        started: Notify,
        release: Option<Arc<Semaphore>>,
        committed: Arc<AtomicUsize>,
        aborted: Arc<AtomicUsize>,
        transition: AtomicU8,
        notifications: std::sync::Mutex<Option<PendingNotifications>>,
    }
    struct PendingNotifications {
        hub: Arc<crate::outbound::OutboundHub>,
        selected: crate::outbound::SelectedIdentity,
        reply_gate: Arc<Semaphore>,
    }
    struct TestCommit {
        committed: Arc<AtomicUsize>,
        aborted: Arc<AtomicUsize>,
        finished: bool,
    }
    impl ReplyCommit for TestCommit {
        fn commit(mut self: Box<Self>) {
            self.finished = true;
            self.committed.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl Drop for TestCommit {
        fn drop(&mut self) {
            if !self.finished {
                self.aborted.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
    impl ServiceHandler for TestHandler {
        fn call<'a>(
            &'a self,
            _: &'a LoginSession,
            request: &'a ServiceRequest,
        ) -> HandlerFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.started.notify_waiters();
                if let Some(release) = &self.release {
                    release.acquire().await?.forget();
                }
                // `Big` answers with more than the inline limit, so its reply is
                // encrypted on a worker rather than on the session's own thread.
                let big = crucysian_protocol::resolve_bytes(request.graph(), request.method(), &[])
                    .is_ok_and(|method| method == b"Big");
                Ok(Arc::new(Graph {
                    root: 0,
                    nodes: vec![if big {
                        // Just over the inline limit, well inside the 4 KiB test frame.
                        Value::Bytes(vec![7; INLINE_CRYPT_BYTES + 256])
                    } else {
                        Value::Int(42)
                    }],
                }))
            })
        }
        fn call_reply<'a>(
            &'a self,
            session: &'a LoginSession,
            request: &'a ServiceRequest,
        ) -> ReplyFuture<'a> {
            Box::pin(async move {
                let graph = self.call(session, request).await?;
                let pending_notifications = { self.notifications.lock().unwrap().take() };
                if let Some(pending) = pending_notifications {
                    for value in [1, 2] {
                        let event = Arc::new(crate::outbound::SelectedEvent {
                            name: "OnAdminSkillChange",
                            arguments: Arc::new(Graph {
                                root: 1,
                                nodes: vec![Value::Int(value), Value::Tuple(vec![0])],
                            }),
                        });
                        let (publication, written) = pending.hub.try_reserve_selected_ack(
                            session.outbound_identity(),
                            pending.selected,
                            &[event],
                        )?;
                        publication.commit();
                        anyhow::ensure!(
                            timeout(Duration::from_secs(1), written).await??,
                            "notification was not written"
                        );
                    }
                    pending.reply_gate.acquire().await?.forget();
                }
                let commit = Box::new(TestCommit {
                    committed: Arc::clone(&self.committed),
                    aborted: Arc::clone(&self.aborted),
                    finished: false,
                });
                if self.transition.load(Ordering::SeqCst) != 0 {
                    let mut notification = Graph {
                        root: 0,
                        nodes: vec![
                            Value::None,
                            Value::Int(session.proxy_node_id() as i64),
                            Value::Int(session.client_id() as i64),
                            Value::Int(session.account().id as i64),
                            Value::Int(session.session_id() as i64),
                            Value::Int(0),
                            Value::Dict(vec![]),
                            Value::Tuple(vec![5, 6]),
                        ],
                    };
                    notification.root = Packet {
                        source: Address::Node {
                            node_id: 1,
                            service: 0,
                            call_id: 0,
                        },
                        destination: Address::Client {
                            client_id: 2,
                            service: 0,
                            call_id: 0,
                        },
                        user_id: 3,
                        body: Body::SessionChange {
                            sid: 4,
                            change: 7,
                            nodes_of_interest: None,
                        },
                        oob: 0,
                        context_key: 0,
                    }
                    .append(&mut notification, &[], Limits::default())?;
                    if self.transition.load(Ordering::SeqCst) == 2 {
                        notification.nodes[3] = Value::Int(session.account().id as i64 + 1);
                    }
                    return Ok(ServiceReply::session_transition(
                        graph,
                        Arc::new(notification),
                        commit,
                    ));
                }
                Ok(ServiceReply {
                    body: ReplyBody::Graph(graph),
                    session_change: None,
                    pre_session_change: None,
                    pre_response: Vec::new(),
                    commit: Some(commit),
                    _hold: None,
                    object_references: Vec::new(),
                })
            })
        }
    }
    pub(crate) fn cipher_pair(dir: &std::path::Path) -> (SessionCipher, SessionCipher) {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/cryptoapi-disposable.json")).unwrap();
        let unhex = |name: &str| {
            fixture[name]
                .as_str()
                .unwrap()
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|v| u8::from_str_radix(std::str::from_utf8(v).unwrap(), 16).unwrap())
                .collect::<Vec<_>>()
        };
        let blob = unhex("private_blob");
        let size = u32::from_le_bytes(blob[12..16].try_into().unwrap()) as usize / 8;
        let n = BigUint::from_bytes_le(&blob[20..20 + size]);
        let e = BigUint::from(u32::from_le_bytes(blob[16..20].try_into().unwrap()));
        let p = BigUint::from_bytes_le(&blob[20 + size..20 + size + size / 2]);
        let q = BigUint::from_bytes_le(&blob[20 + size + size / 2..20 + 2 * size]);
        let d = BigUint::from_bytes_le(&blob[20 + size * 7 / 2..20 + size * 9 / 2]);
        let key = RsaPrivateKey::from_components(n, e, d, vec![p, q]).unwrap();
        let path = dir.join("disposable.pem");
        std::fs::write(&path, key.to_pkcs8_pem(LineEnding::LF).unwrap().as_bytes()).unwrap();
        let identity = NetworkIdentity::load(&path).unwrap();
        let blob = unhex("session_simpleblob");
        (
            identity.unwrap_session(&blob).unwrap(),
            identity.unwrap_session(&blob).unwrap(),
        )
    }
    fn table() -> Arc<Vec<Vec<u8>>> {
        Arc::new((0..195).map(|i| format!("test-{i}").into_bytes()).collect())
    }
    fn frame() -> Vec<u8> {
        frame_method(b"Run")
    }
    fn frame_method(method: &[u8]) -> Vec<u8> {
        frame_method_id(method, 1)
    }
    fn frame_method_id(method: &[u8], call_id: i64) -> Vec<u8> {
        let mut graph = Graph {
            root: 0,
            nodes: vec![
                Value::None,
                Value::Int(0),
                Value::Int(call_id),
                Value::Int(1),
                Value::Bytes(b"machoNet".to_vec()),
                Value::Bytes(method.to_vec()),
                Value::Tuple(vec![]),
            ],
        };
        let payload =
            build_service_request_payload(&graph, 5, 6, None, &[], Limits::default()).unwrap();
        graph.nodes.extend(payload.nodes);
        graph.root = Packet {
            source: Address::Client {
                client_id: 1,
                call_id: 2,
                service: 0,
            },
            destination: Address::Node {
                node_id: 3,
                service: 4,
                call_id: 0,
            },
            user_id: 0,
            body: Body::CallRequest {
                payload: Some(payload.root),
            },
            oob: 0,
            context_key: 0,
        }
        .append(&mut graph, &[], Limits::default())
        .unwrap();
        encode_legacy(&graph, Limits::default()).unwrap()
    }
    struct Fixture {
        _dir: tempfile::TempDir,
        storage: Storage,
        accounts: AccountService,
        registry: LoginRegistry,
        client: TcpStream,
        established: Option<Established<LoginSession>>,
        cipher: SessionCipher,
        permit: Arc<Semaphore>,
        handler: Arc<TestHandler>,
        dispatcher: Arc<Dispatcher>,
        work: BlockingWork,
        _notification_marker: Option<Arc<crate::chat::ChatSelectionMarker>>,
    }
    impl Fixture {
        async fn new(block: bool) -> Self {
            Self::new_inner(block, false).await
        }
        async fn new_inner(block: bool, notifications: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let storage = Storage::open(dir.path().join("authority.sqlite"), 4).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let accounts = AccountService::new(
                storage.clone(),
                AccountPolicy::Development,
                address,
                AccountLimits {
                    workers: 1,
                    queue_capacity: 2,
                },
            )
            .unwrap();
            let registry = LoginRegistry::new(2, 1).unwrap();
            let hub = notifications.then(|| {
                crate::outbound::OutboundHub::new(1, 2, Arc::from([]), Limits::default()).unwrap()
            });
            if let Some(hub) = &hub {
                registry.install_outbound(Arc::clone(hub)).unwrap();
            }
            let host = LoginHost::new(accounts.handle(), registry.clone(), table(), None);
            let login = host
                .authenticate(
                    address,
                    AccountRequest {
                        username: "pilot".into(),
                        was_unicode: true,
                        raw_username: None,
                        password: PasswordEvidence::Plaintext(Zeroizing::new("pass".into())),
                        language: "EN".into(),
                        affiliate_id: 0,
                    },
                )
                .await
                .unwrap()
                .unwrap()
                .session;
            let selected = crate::outbound::SelectedIdentity {
                character_id: 90_000_001,
                context_revision: 1,
            };
            let marker = hub
                .as_ref()
                .map(|_| crate::chat::ChatSelectionMarker::test_new());
            if let Some(marker) = &marker {
                login
                    .test_bind_outbound_selection(selected, marker)
                    .unwrap();
            }
            let client = TcpStream::connect(address).await.unwrap();
            let (server, _) = listener.accept().await.unwrap();
            let permit = Arc::new(Semaphore::new(1));
            let owned = permit.clone().try_acquire_owned().unwrap();
            let (server_cipher, cipher) = cipher_pair(dir.path());
            let established = test_established(server, server_cipher, login, owned).unwrap();
            let handler = Arc::new(TestHandler {
                calls: AtomicUsize::new(0),
                started: Notify::new(),
                release: block.then(|| Arc::new(Semaphore::new(0))),
                committed: Arc::new(AtomicUsize::new(0)),
                aborted: Arc::new(AtomicUsize::new(0)),
                transition: AtomicU8::new(0),
                notifications: std::sync::Mutex::new(hub.map(|hub| PendingNotifications {
                    hub,
                    selected,
                    reply_gate: Arc::new(Semaphore::new(0)),
                })),
            });
            let service = ServiceRegistration {
                name: "machoNet".into(),
                route: None,
                methods: ["Run", "Big"]
                    .into_iter()
                    .map(|name| MethodRegistration {
                        name: name.into(),
                        roles: ROLE_LOGIN,
                        implementation_revision: [1; 32],
                        handler: handler.clone(),
                    })
                    .collect(),
            };
            let services = Arc::new(
                ServiceRegistry::new(
                    1,
                    vec![service],
                    RegistryLimits {
                        services: 1,
                        methods_per_service: 2,
                        total_methods: 2,
                        identifier_bytes: 64,
                        route_bytes: 64,
                    },
                )
                .unwrap(),
            );
            let work = BlockingWork::new(2).unwrap();
            let dispatcher = Dispatcher::new(
                services,
                table(),
                work.clone(),
                1,
                DispatchLimits {
                    max_inflight: 1,
                    max_frame_bytes: 4096,
                    handler_deadline: Duration::from_secs(2),
                    graph: Limits::default(),
                    request: Limits::default(),
                },
            )
            .unwrap();
            Self {
                _dir: dir,
                storage,
                accounts,
                registry,
                client,
                established: Some(established),
                cipher,
                permit,
                handler,
                dispatcher,
                work,
                _notification_marker: marker,
            }
        }
        fn start(
            &mut self,
            shutdown: watch::Receiver<bool>,
            limits: SessionLimits,
        ) -> JoinHandle<Result<()>> {
            tokio::spawn(run(
                self.established.take().unwrap(),
                self.dispatcher.clone(),
                self.work.clone(),
                limits,
                shutdown,
            ))
        }
        async fn cleanup(self) {
            drop(self.client);
            self.dispatcher
                .shutdown(Duration::from_secs(2))
                .await
                .unwrap();
            self.accounts.shutdown().await.unwrap();
            tokio::task::spawn_blocking(move || self.storage.shutdown())
                .await
                .unwrap()
                .unwrap();
        }
    }
    fn test_limits() -> SessionLimits {
        SessionLimits {
            first_byte_timeout: Some(Duration::from_secs(3)),
            max_encrypted_frame_bytes: 4096,
            notice_batch: 1,
            notice_batch_bytes: 65_536,
            read_idle_timeout: Duration::from_secs(2),
            frame_timeout: Duration::from_secs(3),
            write_timeout: Duration::from_secs(1),
            work_timeout: Duration::from_secs(1),
        }
    }
    /// The session ended: at most its one closed packet arrives, then the close.
    async fn closed(client: &mut TcpStream) {
        if let Ok(Some(_closed_packet)) = read_frame(client, 65536, Duration::from_secs(2)).await {
            let mut bytes = [0; 1];
            let result = timeout(Duration::from_secs(2), client.read(&mut bytes))
                .await
                .unwrap();
            assert!(matches!(result, Ok(0) | Err(_)));
        }
    }

    #[tokio::test]
    async fn pending_rpc_waits_for_real_notification_writes_without_reading_next_rpc() -> Result<()>
    {
        let mut f = Fixture::new_inner(false, true).await;
        let gate = Arc::clone(
            &f.handler
                .notifications
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .reply_gate,
        );
        let (stop, rx) = watch::channel(false);
        let run = f.start(rx, test_limits());
        // Pipeline a second request. It must not enter its handler while the
        // first is awaiting its two real notification writes and reply gate.
        for _ in 0..2 {
            let request = f.cipher.encrypt(&frame())?;
            f.client.write_all(&encode_frame(&request, 4096)?).await?;
        }
        for expected in [1, 2] {
            let encrypted = timeout(
                Duration::from_secs(2),
                read_frame(&mut f.client, 65536, Duration::from_secs(2)),
            )
            .await??
            .context("missing pending-RPC notification")?;
            assert_eq!(
                super::notification_tests::sequence(&f.cipher.decrypt(&encrypted)?)?,
                expected
            );
        }
        assert_eq!(f.handler.calls.load(Ordering::SeqCst), 1);
        assert_eq!(f.handler.committed.load(Ordering::SeqCst), 0);
        gate.add_permits(1);
        for _ in 0..2 {
            let encrypted = read_frame(&mut f.client, 4096, Duration::from_secs(2))
                .await?
                .context("missing ordered RPC reply")?;
            let graph =
                crucysian_protocol::decode(&f.cipher.decrypt(&encrypted)?, Limits::default())?;
            let packet = Packet::view(&graph, graph.root, &[])?;
            let Body::CallResponse { payload } = packet.body else {
                anyhow::bail!("expected RPC after both notifications");
            };
            let response = crucysian_protocol::rpc::decode_service_response(
                &graph,
                payload,
                &[],
                Limits::default(),
            )?;
            assert_eq!(response.nodes[response.root], Value::Int(42));
        }
        assert_eq!(f.handler.calls.load(Ordering::SeqCst), 2);
        stop.send(true)?;
        run.await??;
        f.cleanup().await;
        Ok(())
    }

    #[tokio::test]
    async fn encrypted_client_call_uses_ordered_writer_and_matches_reply() -> Result<()> {
        use crate::outbound::client_calls::{ClientMethod, Response};
        use crucysian_protocol::rpc::build_service_response_payload;
        let mut f = Fixture::new_inner(false, true).await;
        let pending = f.handler.notifications.lock().unwrap().take().unwrap();
        let (stop, rx) = watch::channel(false);
        let run = f.start(rx, test_limits());
        let (ticket, publication) = pending
            .hub
            .prepare_client_call(
                pending.selected.character_id,
                ClientMethod::ChatInvite,
                Graph {
                    root: 0,
                    nodes: vec![Value::Tuple(vec![])],
                },
                Some(17),
                &f.work,
            )
            .await?;
        let identity = ticket.identity();
        publication.commit();
        let encrypted_call = timeout(
            Duration::from_secs(2),
            read_frame(&mut f.client, 4096, Duration::from_secs(2)),
        )
        .await??
        .context("missing client call")?;
        let wire = f.cipher.decrypt(&encrypted_call)?;
        let graph = crucysian_protocol::decode(&wire, Limits::default())?;
        assert!(matches!(
            Packet::view(&graph, graph.root, &[])?.body,
            Body::CallRequest { .. }
        ));
        let mut response = Graph {
            root: 0,
            nodes: vec![
                Value::None,
                Value::Int(identity.client as i64),
                Value::Bytes(b"LSC".to_vec()),
                Value::Int(identity.proxy as i64),
                Value::Int(identity.call_id as i64),
                Value::Int(identity.account as i64),
            ],
        };
        let payload = build_service_response_payload(&response, 0, Limits::default())?;
        let payload_root = payload.root;
        response.nodes.extend(payload.nodes);
        response.root = Packet {
            source: Address::Client {
                client_id: 1,
                call_id: 0,
                service: 2,
            },
            destination: Address::Node {
                node_id: 3,
                service: 0,
                call_id: 4,
            },
            user_id: 5,
            body: Body::CallResponse {
                payload: payload_root,
            },
            oob: 0,
            context_key: 0,
        }
        .append(&mut response, &[], Limits::default())?;
        let encrypted = f
            .cipher
            .encrypt(&encode_legacy(&response, Limits::default())?)?;
        f.client.write_all(&encode_frame(&encrypted, 4096)?).await?;
        assert!(matches!(
            ticket.wait(Duration::from_secs(2)).await?,
            Response::Value(_)
        ));
        let request = f.cipher.encrypt(&frame())?;
        f.client.write_all(&encode_frame(&request, 4096)?).await?;
        let _ = timeout(
            Duration::from_secs(2),
            read_frame(&mut f.client, 4096, Duration::from_secs(2)),
        )
        .await??
        .context("missing subsequent reply")?;
        assert_eq!(f.handler.calls.load(Ordering::SeqCst), 1);
        stop.send(true)?;
        run.await??;
        f.cleanup().await;
        Ok(())
    }

    #[tokio::test]
    async fn waiting_invite_allows_serial_nested_client_rpc_before_callback() -> Result<()> {
        use crate::outbound::client_calls::{ClientMethod, Response};
        use crucysian_protocol::rpc::build_service_response_payload;
        struct CallbackHandler {
            hub: Arc<crate::outbound::OutboundHub>,
            work: BlockingWork,
            character: u64,
        }
        impl ServiceHandler for CallbackHandler {
            fn permits_reentrant_requests(&self, method: &str) -> bool {
                method == "Invite"
            }
            fn call<'a>(
                &'a self,
                _: &'a LoginSession,
                request: &'a ServiceRequest,
            ) -> HandlerFuture<'a> {
                Box::pin(async move {
                    let method =
                        crucysian_protocol::resolve_bytes(request.graph(), request.method(), &[])?;
                    if method == b"Invite" {
                        let (ticket, publication) = self
                            .hub
                            .prepare_client_call(
                                self.character,
                                ClientMethod::ChatInvite,
                                Graph {
                                    root: 0,
                                    nodes: vec![Value::Tuple(vec![])],
                                },
                                Some(17),
                                &self.work,
                            )
                            .await?;
                        publication.commit();
                        anyhow::ensure!(
                            matches!(
                                ticket.wait(Duration::from_secs(2)).await?,
                                Response::Value(_)
                            ),
                            "callback rejected"
                        );
                        Ok(Arc::new(Graph {
                            root: 0,
                            nodes: vec![Value::Int(101)],
                        }))
                    } else {
                        Ok(Arc::new(Graph {
                            root: 0,
                            nodes: vec![Value::Int(42)],
                        }))
                    }
                })
            }
        }
        let mut f = Fixture::new_inner(false, true).await;
        let pending = f.handler.notifications.lock().unwrap().take().unwrap();
        let handler = Arc::new(CallbackHandler {
            hub: pending.hub,
            work: f.work.clone(),
            character: pending.selected.character_id,
        });
        let methods = ["Invite", "Run"]
            .into_iter()
            .map(|name| MethodRegistration {
                name: name.into(),
                roles: ROLE_LOGIN,
                implementation_revision: [1; 32],
                handler: handler.clone(),
            })
            .collect();
        let registry = Arc::new(ServiceRegistry::new(
            1,
            vec![ServiceRegistration {
                name: "machoNet".into(),
                route: None,
                methods,
            }],
            RegistryLimits {
                services: 1,
                methods_per_service: 2,
                total_methods: 2,
                identifier_bytes: 64,
                route_bytes: 64,
            },
        )?);
        f.dispatcher = Dispatcher::new(
            registry,
            table(),
            f.work.clone(),
            1,
            DispatchLimits {
                max_inflight: 1,
                max_frame_bytes: 4096,
                handler_deadline: Duration::from_secs(2),
                graph: Limits::default(),
                request: Limits::default(),
            },
        )?;
        f.dispatcher.enable_client_calls()?;
        let (stop, rx) = watch::channel(false);
        let run = f.start(rx, test_limits());
        let outer = f.cipher.encrypt(&frame_method_id(b"Invite", 1))?;
        f.client.write_all(&encode_frame(&outer, 4096)?).await?;
        let encrypted_call = timeout(
            Duration::from_secs(2),
            read_frame(&mut f.client, 4096, Duration::from_secs(2)),
        )
        .await??
        .context("missing nested client call")?;
        let graph =
            crucysian_protocol::decode(&f.cipher.decrypt(&encrypted_call)?, Limits::default())?;
        let call = Packet::view(&graph, graph.root, &[])?;
        let Address::Node {
            node_id, call_id, ..
        } = call.source
        else {
            anyhow::bail!("unexpected callback source");
        };
        let Address::Client { client_id, .. } = call.destination else {
            anyhow::bail!("unexpected callback destination");
        };
        let node = graph.nodes[node_id].clone();
        let call_id = graph.nodes[call_id].clone();
        let client = graph.nodes[client_id].clone();
        let account = graph.nodes[call.user_id].clone();
        let nested = f.cipher.encrypt(&frame_method_id(b"Run", 2))?;
        f.client.write_all(&encode_frame(&nested, 4096)?).await?;
        let nested_reply = timeout(
            Duration::from_secs(2),
            read_frame(&mut f.client, 4096, Duration::from_secs(2)),
        )
        .await??
        .context("missing nested RPC reply")?;
        let graph =
            crucysian_protocol::decode(&f.cipher.decrypt(&nested_reply)?, Limits::default())?;
        let Body::CallResponse { payload } = Packet::view(&graph, graph.root, &[])?.body else {
            anyhow::bail!("nested call did not return");
        };
        let result = crucysian_protocol::rpc::decode_service_response(
            &graph,
            payload,
            &[],
            Limits::default(),
        )?;
        assert_eq!(result.nodes[result.root], Value::Int(42));
        let mut response = Graph {
            root: 0,
            nodes: vec![
                Value::None,
                client,
                Value::Bytes(b"LSC".to_vec()),
                node,
                call_id,
                account,
            ],
        };
        let payload = build_service_response_payload(&response, 0, Limits::default())?;
        let payload_root = payload.root;
        response.nodes.extend(payload.nodes);
        response.root = Packet {
            source: Address::Client {
                client_id: 1,
                call_id: 0,
                service: 2,
            },
            destination: Address::Node {
                node_id: 3,
                service: 0,
                call_id: 4,
            },
            user_id: 5,
            body: Body::CallResponse {
                payload: payload_root,
            },
            oob: 0,
            context_key: 0,
        }
        .append(&mut response, &[], Limits::default())?;
        let encrypted = f
            .cipher
            .encrypt(&encode_legacy(&response, Limits::default())?)?;
        f.client.write_all(&encode_frame(&encrypted, 4096)?).await?;
        let outer_reply = timeout(
            Duration::from_secs(2),
            read_frame(&mut f.client, 4096, Duration::from_secs(2)),
        )
        .await??
        .context("missing outer RPC reply")?;
        let graph =
            crucysian_protocol::decode(&f.cipher.decrypt(&outer_reply)?, Limits::default())?;
        let Body::CallResponse { payload } = Packet::view(&graph, graph.root, &[])?.body else {
            anyhow::bail!("outer call did not return");
        };
        let result = crucysian_protocol::rpc::decode_service_response(
            &graph,
            payload,
            &[],
            Limits::default(),
        )?;
        assert_eq!(result.nodes[result.root], Value::Int(101));
        stop.send(true)?;
        run.await??;
        f.cleanup().await;
        Ok(())
    }

    #[tokio::test]
    async fn encrypted_transition_precedes_rpc_and_rejects_another_accounts_notification()
    -> Result<()> {
        let mut f = Fixture::new(false).await;
        f.handler.transition.store(1, Ordering::SeqCst);
        let (stop, rx) = watch::channel(false);
        let run = f.start(rx, test_limits());
        let request = f.cipher.encrypt(&frame())?;
        f.client.write_all(&encode_frame(&request, 4096)?).await?;
        let mut replies = Vec::new();
        for _ in 0..2 {
            let encrypted = read_frame(&mut f.client, 4096, Duration::from_secs(2))
                .await?
                .ok_or_else(|| anyhow!("missing ordered publication"))?;
            replies.push(crucysian_protocol::decode(
                &f.cipher.decrypt(&encrypted)?,
                Limits::default(),
            )?);
        }
        assert!(matches!(
            Packet::view(&replies[0], replies[0].root, &[])?.body,
            Body::SessionChange { .. }
        ));
        let Body::CallResponse { payload } = Packet::view(&replies[1], replies[1].root, &[])?.body
        else {
            anyhow::bail!("RPC response did not follow session change")
        };
        let value = crucysian_protocol::rpc::decode_service_response(
            &replies[1],
            payload,
            &[],
            Limits::default(),
        )?;
        assert_eq!(value.nodes[value.root], Value::Int(42));
        stop.send(true)?;
        run.await??;
        assert_eq!(f.handler.committed.load(Ordering::SeqCst), 1);
        assert_eq!(f.handler.aborted.load(Ordering::SeqCst), 0);
        f.cleanup().await;

        let mut f = Fixture::new(false).await;
        f.handler.transition.store(2, Ordering::SeqCst);
        let (_stop, rx) = watch::channel(false);
        let run = f.start(rx, test_limits());
        let request = f.cipher.encrypt(&frame())?;
        f.client.write_all(&encode_frame(&request, 4096)?).await?;
        closed(&mut f.client).await;
        assert!(run.await?.is_err());
        assert_eq!(f.handler.committed.load(Ordering::SeqCst), 0);
        assert_eq!(f.handler.aborted.load(Ordering::SeqCst), 1);
        f.cleanup().await;
        Ok(())
    }

    #[tokio::test]
    async fn partial_second_frame_aborts_the_entire_publication() -> Result<()> {
        use std::{
            pin::Pin,
            task::{Context, Poll},
        };
        struct FailAfter {
            remaining: usize,
        }
        impl AsyncWrite for FailAfter {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
                bytes: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                if self.remaining == 0 {
                    return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
                }
                let count = bytes.len().min(self.remaining);
                self.remaining -= count;
                Poll::Ready(Ok(count))
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        let mut f = Fixture::new(false).await;
        let (connection, _cipher, login, _) = f.established.take().unwrap().into_parts();
        let mut seq = f.dispatcher.connection(login)?;
        let prepared = seq.prepare(frame()).await?;
        let frames = OutboundFrames::Transition {
            before: None,
            notification: vec![1, 2, 3],
            events: Vec::new(),
            response: vec![4, 5, 6],
        };
        // The first frame and half of the second frame's header reach the peer.
        let mut output = FailAfter {
            remaining: 4 + 3 + 2,
        };
        assert!(
            write_prepared(&mut output, &frames, prepared, test_limits())
                .await
                .is_err()
        );
        assert_eq!(f.handler.committed.load(Ordering::SeqCst), 0);
        assert_eq!(f.handler.aborted.load(Ordering::SeqCst), 1);
        assert!(matches!(
            seq.prepare(frame()).await,
            Err(crate::dispatch::DispatchError::Closed)
        ));
        drop(seq);
        drop(connection);
        f.cleanup().await;
        Ok(())
    }

    #[tokio::test]
    async fn response_commits_after_complete_write_and_aborts_on_write_error() {
        let mut f = Fixture::new(false).await;
        let (connection, _cipher, login, _) = f.established.take().unwrap().into_parts();
        let mut seq = f.dispatcher.connection(login).unwrap();
        let prepared = seq.prepare(frame()).await.unwrap();
        assert_eq!(f.handler.committed.load(Ordering::SeqCst), 0);
        write_prepared(
            &mut tokio::io::sink(),
            &OutboundFrames::One(vec![1, 2, 3]),
            prepared,
            test_limits(),
        )
        .await
        .unwrap();
        assert_eq!(f.handler.committed.load(Ordering::SeqCst), 1);
        let prepared = seq.prepare(frame()).await.unwrap();
        let (mut stream, peer) = tokio::io::duplex(8);
        drop(peer);
        assert!(
            write_prepared(
                &mut stream,
                &OutboundFrames::One(vec![1, 2, 3]),
                prepared,
                test_limits()
            )
            .await
            .is_err()
        );
        assert_eq!(f.handler.committed.load(Ordering::SeqCst), 1);
        assert_eq!(f.handler.aborted.load(Ordering::SeqCst), 1);
        assert!(matches!(
            seq.prepare(frame()).await,
            Err(crate::dispatch::DispatchError::Closed)
        ));
        drop(seq);
        drop(connection);
        f.cleanup().await;
    }

    #[tokio::test]
    async fn a_displaced_session_gets_the_usurped_close_packet_and_ends() -> Result<()> {
        let mut f = Fixture::new_inner(false, true).await;
        let (_stop, rx) = watch::channel(false);
        let run = f.start(rx, test_limits());
        let hub = f.handler.notifications.lock().unwrap().as_ref().unwrap().hub.clone();
        let account: i64 = rusqlite::Connection::open(f._dir.path().join("authority.sqlite"))?
            .query_row("SELECT id FROM accounts WHERE username='pilot'", [], |r| r.get(0))?;
        // Let the session loop take its queue (a displacement before that is
        // answered the same way, from the start-up path).
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!run.is_finished(), "ended before displacement");
        hub.displace_account(account as u64);
        let Some(encrypted) = read_frame(&mut f.client, 4096, Duration::from_secs(2)).await? else {
            anyhow::bail!("closed packet missing; session ended with {:?}", run.await?);
        };
        let plain = f.cipher.decrypt(&encrypted)?;
        // An uncompressed marshal stream, raised by the client as it is read.
        assert_eq!(plain[0], 0x7e);
        let g = crucysian_protocol::decode(&plain, Limits::default())?;
        let Value::Reduce { data, .. } = &g.nodes[g.root] else { anyhow::bail!("not a reduce") };
        let Value::Tuple(reduce) = &g.nodes[*data] else { anyhow::bail!("reduce data") };
        let reason = b"The user's connection has been usurped on the proxy".to_vec();
        assert_eq!(g.nodes[reduce[0]], Value::Global(b"exceptions.GPSTransportClosed".to_vec()));
        let Value::Tuple(args) = &g.nodes[reduce[1]] else { anyhow::bail!("args") };
        assert_eq!(args.iter().map(|a| g.nodes[*a].clone()).collect::<Vec<_>>(), vec![Value::Bytes(reason.clone())]);
        let Value::Dict(state) = &g.nodes[reduce[2]] else { anyhow::bail!("state") };
        let field = |name: &[u8]| {
            state
                .iter()
                .find(|(k, _)| g.nodes[*k] == Value::Bytes(name.to_vec()))
                .map(|(_, v)| g.nodes[*v].clone())
        };
        assert_eq!(field(b"reason"), Some(Value::Bytes(reason)));
        assert_eq!(field(b"reasonCode"), Some(Value::None));
        assert_eq!(field(b"reasonArgs"), Some(Value::Dict(Vec::new())));
        assert_eq!(field(b"origin"), Some(Value::Bytes(b"proxy".to_vec())));
        assert_eq!(field(b"build"), Some(Value::Int(360229)));
        // A displacement is a normal end of the session, and the socket closes.
        run.await??;
        assert!(read_frame(&mut f.client, 4096, Duration::from_secs(2)).await?.is_none());
        f.cleanup().await;
        Ok(())
    }

    #[tokio::test]
    async fn encrypted_release_notification_sends_no_ack_before_next_rpc() -> Result<()> {
        let mut f = Fixture::new(false).await;
        let (stop, rx) = watch::channel(false);
        let run = f.start(rx, test_limits());
        let limits = Limits::default();
        let table = table();
        let mut graph = Graph {
            root: 0,
            nodes: vec![Value::None, Value::Int(0), Value::Int(1)],
        };
        let payload = crucysian_protocol::object_refs::build_release_payload(
            &graph,
            &[],
            None,
            &table,
            limits,
            64,
        )?;
        graph.nodes.extend(payload.nodes);
        graph.root = Packet {
            source: Address::Client {
                client_id: 1,
                call_id: 0,
                service: 0,
            },
            destination: Address::Node {
                node_id: 2,
                service: 0,
                call_id: 0,
            },
            user_id: 0,
            body: Body::Notification {
                payload: Some(payload.root),
            },
            oob: 0,
            context_key: 0,
        }
        .append(&mut graph, &table, limits)?;
        for plain in [encode_legacy(&graph, limits)?, frame()] {
            let encrypted = f.cipher.encrypt(&plain)?;
            f.client.write_all(&encode_frame(&encrypted, 4096)?).await?;
        }
        let encrypted = read_frame(&mut f.client, 4096, Duration::from_secs(2))
            .await?
            .ok_or_else(|| anyhow!("response missing"))?;
        let outer = crucysian_protocol::decode(&f.cipher.decrypt(&encrypted)?, limits)?;
        let packet = Packet::view(&outer, outer.root, &table)?;
        let Body::CallResponse { payload } = packet.body else {
            anyhow::bail!("unexpected notification acknowledgment")
        };
        let response =
            crucysian_protocol::rpc::decode_service_response(&outer, payload, &table, limits)?;
        assert_eq!(response.nodes[response.root], Value::Int(42));
        assert_eq!(f.handler.calls.load(Ordering::SeqCst), 1);
        stop.send(true)?;
        run.await??;
        f.cleanup().await;
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_partial_write_aborts_and_closes_sequencer() {
        let mut f = Fixture::new(false).await;
        let (connection, _cipher, login, _) = f.established.take().unwrap().into_parts();
        let mut seq = f.dispatcher.connection(login).unwrap();
        let prepared = seq.prepare(frame()).await.unwrap();
        let (mut stream, _peer) = tokio::io::duplex(1);
        assert!(
            timeout(
                Duration::from_millis(30),
                write_prepared(
                    &mut stream,
                    &OutboundFrames::One(vec![1, 2, 3]),
                    prepared,
                    test_limits()
                )
            )
            .await
            .is_err()
        );
        assert_eq!(f.handler.committed.load(Ordering::SeqCst), 0);
        assert_eq!(f.handler.aborted.load(Ordering::SeqCst), 1);
        assert!(matches!(
            seq.prepare(frame()).await,
            Err(crate::dispatch::DispatchError::Closed)
        ));
        drop(seq);
        drop(connection);
        f.cleanup().await;
    }
    #[tokio::test]
    async fn outstanding_reply_keeps_authenticated_session_until_dropped() {
        let mut f = Fixture::new(false).await;
        let (connection, _cipher, login, _) = f.established.take().unwrap().into_parts();
        let mut seq = f.dispatcher.connection(login).unwrap();
        let prepared = seq.prepare(frame()).await.unwrap();
        drop(seq);
        assert_eq!(f.registry.active().unwrap(), 1);
        drop(prepared);
        assert_eq!(f.registry.active().unwrap(), 0);
        assert_eq!(f.handler.aborted.load(Ordering::SeqCst), 1);
        drop(connection);
        f.cleanup().await;
    }
    #[tokio::test]
    async fn cancelled_encryption_keeps_reply_admitted_until_worker_finishes() {
        let mut f = Fixture::new(false).await;
        let (connection, _cipher, login, _) = f.established.take().unwrap().into_parts();
        let mut seq = f.dispatcher.connection(login).unwrap();
        let prepared = seq.prepare(frame_method(b"Big")).await.unwrap();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let mut job = Box::pin(encrypt_prepared(&f.work, prepared, move |_| {
            let _ = started.send(());
            held.recv().unwrap();
            Ok(OutboundFrames::One(vec![1]))
        }));
        tokio::select! {
            _ = &mut job => panic!("encryption unexpectedly finished"),
            result = ready => result.unwrap(),
        }
        drop(job);
        drop(seq);
        assert_eq!(f.registry.active().unwrap(), 1);
        assert!(
            f.dispatcher
                .shutdown(Duration::from_millis(20))
                .await
                .is_err()
        );
        release.send(()).unwrap();
        f.dispatcher.shutdown(Duration::from_secs(2)).await.unwrap();
        assert_eq!(f.registry.active().unwrap(), 0);
        assert_eq!(f.handler.aborted.load(Ordering::SeqCst), 1);
        assert_eq!(f.handler.committed.load(Ordering::SeqCst), 0);
        drop(connection);
        f.cleanup().await;
    }
    #[tokio::test]
    async fn preexisting_shutdown_takes_priority_over_ready_input() {
        let mut f = Fixture::new(false).await;
        let body = f.cipher.encrypt(&frame()).unwrap();
        f.client
            .write_all(&encode_frame(&body, 4096).unwrap())
            .await
            .unwrap();
        let (_stop, rx) = watch::channel(true);
        f.start(rx, test_limits()).await.unwrap().unwrap();
        assert_eq!(f.handler.calls.load(Ordering::SeqCst), 0);
        assert_eq!(f.work.in_flight(), 0);
        assert_eq!(f.permit.available_permits(), 1);
        assert_eq!(f.registry.active().unwrap(), 0);
        closed(&mut f.client).await;
        f.cleanup().await;
    }
    #[tokio::test]
    async fn shutdown_closes_partial_header_and_releases_connection() {
        let mut f = Fixture::new(false).await;
        let (stop, rx) = watch::channel(false);
        let run = f.start(rx, test_limits());
        f.client.write_all(&[8, 0]).await.unwrap();
        stop.send(true).unwrap();
        timeout(Duration::from_secs(1), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(f.permit.available_permits(), 1);
        assert_eq!(f.registry.active().unwrap(), 0);
        closed(&mut f.client).await;
        f.cleanup().await;
    }
    #[tokio::test]
    async fn oversized_truncated_and_invalid_ciphertext_close_the_session() {
        for wire in [
            vec![1, 16, 0, 0],
            vec![8, 0, 0, 0, 1, 2, 3],
            vec![7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        ] {
            let mut f = Fixture::new(false).await;
            let (_stop, rx) = watch::channel(false);
            let run = f.start(rx, test_limits());
            f.client.write_all(&wire).await.unwrap();
            f.client.shutdown().await.unwrap();
            assert!(
                timeout(Duration::from_secs(2), run)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_err()
            );
            assert_eq!(f.handler.calls.load(Ordering::SeqCst), 0);
            assert_eq!(f.permit.available_permits(), 1);
            assert_eq!(f.registry.active().unwrap(), 0);
            f.cleanup().await;
        }
    }
    fn ping_frame() -> Vec<u8> {
        let limits = Limits::default();
        let mut graph = Graph {
            root: 0,
            nodes: vec![
                Value::None,
                Value::Int(0),
                Value::Int(9),
                Value::Int(123),
                Value::Int(124),
                Value::Bytes(b"client::start".to_vec()),
                Value::Tuple(vec![3, 4, 5]),
                Value::List(vec![6]),
            ],
        };
        graph.root = Packet {
            source: Address::Client {
                client_id: 1,
                call_id: 2,
                service: 0,
            },
            destination: Address::Any {
                service: 0,
                call_id: 0,
            },
            user_id: 0,
            body: Body::PingRequest { times: 7 },
            oob: 0,
            context_key: 0,
        }
        .append(&mut graph, &[], limits)
        .unwrap();
        encode_legacy(&graph, limits).unwrap()
    }
    #[tokio::test]
    async fn quiet_wait_precedes_frame_deadlines_and_real_ping_then_rpc_remains_ordered()
    -> Result<()> {
        let mut f = Fixture::new(false).await;
        let expected_client = f.established.as_ref().unwrap().session().client_id();
        let (stop, rx) = watch::channel(false);
        let limits = SessionLimits {
            first_byte_timeout: None,
            read_idle_timeout: Duration::from_millis(80),
            frame_timeout: Duration::from_millis(120),
            ..test_limits()
        };
        let run = f.start(rx, limits);
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(!run.is_finished(), "quiet time is not a partial frame");
        let before = crate::clock::filetime_now()?;
        let encrypted = f.cipher.encrypt(&ping_frame())?;
        f.client.write_all(&encode_frame(&encrypted, 4096)?).await?;
        let encrypted = read_frame(&mut f.client, 4096, Duration::from_secs(2))
            .await?
            .unwrap();
        let after = crate::clock::filetime_now()?;
        let graph = crucysian_protocol::decode(&f.cipher.decrypt(&encrypted)?, Limits::default())?;
        let packet = Packet::view(&graph, graph.root, &table())?;
        assert!(matches!(packet.source, Address::Any { .. }));
        let Address::Client {
            client_id, call_id, ..
        } = packet.destination
        else {
            panic!("Ping destination")
        };
        assert_eq!(graph.nodes[client_id], Value::Int(expected_client as i64));
        assert_eq!(graph.nodes[call_id], Value::Int(9));
        let Body::PingResponse { times } = packet.body else {
            panic!("Ping response")
        };
        let Value::List(entries) = &graph.nodes[times] else {
            panic!("Ping trace")
        };
        assert_eq!(entries.len(), 5);
        for (index, label) in [
            b"client::start".as_slice(),
            b"proxy::handle_message",
            b"proxy::writing",
            b"proxy::handle_message",
            b"proxy::turnaround",
        ]
        .iter()
        .enumerate()
        {
            let Value::Tuple(fields) = &graph.nodes[entries[index]] else {
                panic!("Ping tuple")
            };
            assert_eq!(
                crucysian_protocol::resolve_bytes(&graph, fields[2], &table())?,
                *label
            );
            if index == 0 {
                assert_eq!(graph.nodes[fields[0]], Value::Int(123));
                assert_eq!(graph.nodes[fields[1]], Value::Int(124));
            } else {
                for field in &fields[..2] {
                    let Value::Int(clock) = graph.nodes[*field] else {
                        panic!("Ping clock")
                    };
                    assert!((before..=after).contains(&(clock as u64)));
                }
            }
        }
        assert_eq!(f.handler.calls.load(Ordering::SeqCst), 0);
        let encrypted = f.cipher.encrypt(&frame())?;
        f.client.write_all(&encode_frame(&encrypted, 4096)?).await?;
        let encrypted = read_frame(&mut f.client, 4096, Duration::from_secs(2))
            .await?
            .unwrap();
        let graph = crucysian_protocol::decode(&f.cipher.decrypt(&encrypted)?, Limits::default())?;
        assert!(matches!(
            Packet::view(&graph, graph.root, &table())?.body,
            Body::CallResponse { .. }
        ));
        assert_eq!(f.handler.calls.load(Ordering::SeqCst), 1);
        stop.send(true)?;
        timeout(Duration::from_secs(1), run).await???;
        assert_eq!(f.registry.active()?, 0);
        f.cleanup().await;
        Ok(())
    }
    #[tokio::test]
    async fn quiet_wait_does_not_relax_partial_header_progress_guard() -> Result<()> {
        let mut f = Fixture::new(false).await;
        let (_stop, rx) = watch::channel(false);
        let run = f.start(
            rx,
            SessionLimits {
                first_byte_timeout: None,
                read_idle_timeout: Duration::from_millis(50),
                frame_timeout: Duration::from_millis(200),
                ..test_limits()
            },
        );
        tokio::time::sleep(Duration::from_millis(220)).await;
        assert!(!run.is_finished());
        f.client.write_all(&[8]).await?;
        assert!(timeout(Duration::from_secs(1), run).await??.is_err());
        assert_eq!(f.handler.calls.load(Ordering::SeqCst), 0);
        f.cleanup().await;
        Ok(())
    }
    #[tokio::test]
    async fn absolute_frame_deadline_is_not_extended_by_trickled_bytes() {
        let mut f = Fixture::new(false).await;
        let (_stop, rx) = watch::channel(false);
        let limits = SessionLimits {
            frame_timeout: Duration::from_millis(500),
            read_idle_timeout: Duration::from_secs(2),
            ..test_limits()
        };
        let run = f.start(rx, limits);
        f.client.write_all(&[8]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        f.client.write_all(&[0]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        f.client.write_all(&[0]).await.unwrap();
        let error = timeout(Duration::from_secs(3), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(format!("{error:#}").contains("session frame deadline"));
        assert_eq!(f.handler.calls.load(Ordering::SeqCst), 0);
        assert_eq!(f.permit.available_permits(), 1);
        f.cleanup().await;
    }
    #[tokio::test]
    async fn shutdown_during_handler_keeps_admitted_work_and_session_until_settled() {
        let mut f = Fixture::new(true).await;
        let (stop, rx) = watch::channel(false);
        let run = f.start(rx, test_limits());
        let body = f.cipher.encrypt(&frame()).unwrap();
        f.client
            .write_all(&encode_frame(&body, 4096).unwrap())
            .await
            .unwrap();
        timeout(Duration::from_secs(1), async {
            loop {
                let notified = f.handler.started.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if f.handler.calls.load(Ordering::SeqCst) > 0 {
                    break;
                }
                notified.await;
            }
        })
        .await
        .unwrap();
        stop.send(true).unwrap();
        timeout(Duration::from_secs(1), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(f.permit.available_permits(), 1);
        assert_eq!(f.registry.active().unwrap(), 1);
        closed(&mut f.client).await;
        assert!(
            f.dispatcher
                .shutdown(Duration::from_millis(20))
                .await
                .is_err()
        );
        f.handler.release.as_ref().unwrap().add_permits(1);
        f.dispatcher.shutdown(Duration::from_secs(2)).await.unwrap();
        assert_eq!(f.registry.active().unwrap(), 0);
        f.cleanup().await;
    }
}

#[cfg(test)]
#[path = "session_notification_tests.rs"]
mod notification_tests;

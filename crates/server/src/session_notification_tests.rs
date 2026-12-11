//! Loopback coverage for selected notification write receipts.
use super::{SessionLimits, publish_notification};
use crate::{
    blocking_work::BlockingWork,
    chat::ChatSelectionMarker,
    outbound::{OutboundHub, OutboundIdentity, SelectedEvent, SelectedIdentity, WriteReceipt},
    transport::read_frame,
};
use anyhow::Result;
use crucysian_protocol::{
    Graph, Limits, Value, decode,
    macho::{Body, Packet},
};
use std::{
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio::{
    io::AsyncWrite,
    net::{TcpListener, TcpStream},
    sync::{Notify, oneshot},
    time::timeout,
};

struct Gate {
    open: AtomicBool,
    waiting: Notify,
    waker: Mutex<Option<Waker>>,
}
struct GatedSocket {
    socket: TcpStream,
    gate: Arc<Gate>,
}
impl AsyncWrite for GatedSocket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if !self.gate.open.load(Ordering::Acquire) {
            *self.gate.waker.lock().unwrap() = Some(cx.waker().clone());
            self.gate.waiting.notify_one();
            if !self.gate.open.load(Ordering::Acquire) {
                return Poll::Pending;
            }
        }
        Pin::new(&mut self.socket).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}
fn event(sequence: i64) -> Arc<SelectedEvent> {
    Arc::new(SelectedEvent {
        name: "OnAdminSkillChange",
        arguments: Arc::new(Graph {
            root: 1,
            nodes: vec![Value::Int(sequence), Value::Tuple(vec![0])],
        }),
    })
}
pub(super) fn sequence(bytes: &[u8]) -> Result<i64> {
    let graph = decode(bytes, Limits::default())?;
    let packet = Packet::view(&graph, graph.root, &[])?;
    let Body::Notification {
        payload: Some(payload),
    } = packet.body
    else {
        anyhow::bail!("not a notification")
    };
    let Value::Tuple(envelope) = &graph.nodes[payload] else {
        anyhow::bail!("missing envelope")
    };
    let Value::Stream(inner) = &graph.nodes[envelope[1]] else {
        anyhow::bail!("missing stream")
    };
    let graph = decode(inner, Limits::default())?;
    let Value::Tuple(service) = &graph.nodes[graph.root] else {
        anyhow::bail!("missing service")
    };
    let Value::Tuple(broadcast) = &graph.nodes[service[1]] else {
        anyhow::bail!("missing broadcast")
    };
    let Value::Tuple(args) = &graph.nodes[broadcast[1]] else {
        anyhow::bail!("missing arguments")
    };
    let Value::Int(value) = graph.nodes[args[0]] else {
        anyhow::bail!("missing sequence")
    };
    Ok(value)
}
#[tokio::test]
async fn final_socket_write_completes_receipt_and_revocation_aborts_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (server_cipher, client_cipher) = super::tests::cipher_pair(dir.path());
    let hub = OutboundHub::new(42, 1, Arc::from([]), Limits::default())?;
    let identity = OutboundIdentity {
        session_id: 1,
        client_id: 10_000_000_042,
        account_id: 1,
    };
    let selected = SelectedIdentity {
        character_id: 90_000_001,
        context_revision: 1,
    };
    let session = hub.register(identity)?;
    let mut receiver = session.take_receiver()?;
    let marker = ChatSelectionMarker::test_new();
    session.bind_chat(
        selected.character_id,
        selected.context_revision,
        Arc::downgrade(&marker),
    )?;
    let (tx, mut rx) = oneshot::channel();
    let publication = hub.try_reserve_selected_with_receipt(
        identity,
        selected,
        &[event(1), event(2)],
        WriteReceipt::new(move |ok| {
            let _ = tx.send(ok);
        }),
    )?;
    publication.commit();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut client = TcpStream::connect(listener.local_addr()?).await?;
    let (socket, _) = listener.accept().await?;
    let gate = Arc::new(Gate {
        open: AtomicBool::new(true),
        waiting: Notify::new(),
        waker: Mutex::new(None),
    });
    let mut writer = GatedSocket {
        socket,
        gate: Arc::clone(&gate),
    };
    let work = BlockingWork::new(2)?;
    let limits = SessionLimits {
        first_byte_timeout: None,
        max_encrypted_frame_bytes: 65536,
        notice_batch: 1,
        notice_batch_bytes: 65_536,
        read_idle_timeout: Duration::from_secs(2),
        frame_timeout: Duration::from_secs(2),
        write_timeout: Duration::from_secs(2),
        work_timeout: Duration::from_secs(2),
    };
    let cipher = Arc::new(server_cipher);
    publish_notification(
        &mut writer,
        receiver.recv().await?.unwrap(),
        Arc::clone(&cipher),
        &work,
        limits,
    )
    .await?;
    let first = read_frame(&mut client, 65536, Duration::from_secs(2))
        .await?
        .unwrap();
    assert_eq!(sequence(&client_cipher.decrypt(&first)?)?, 1);
    assert!(matches!(
        rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    gate.open.store(false, Ordering::Release);
    let message = receiver.recv().await?.unwrap();
    let task = tokio::spawn(async move {
        let result =
            publish_notification(&mut writer, message, Arc::clone(&cipher), &work, limits).await;
        (result, writer, cipher, work)
    });
    timeout(Duration::from_secs(2), gate.waiting.notified()).await?;
    assert!(matches!(
        rx.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    gate.open.store(true, Ordering::Release);
    if let Some(waker) = gate.waker.lock().unwrap().take() {
        waker.wake();
    }
    let (result, mut writer, cipher, work) = task.await?;
    result?;
    let second = read_frame(&mut client, 65536, Duration::from_secs(2))
        .await?
        .unwrap();
    assert_eq!(sequence(&client_cipher.decrypt(&second)?)?, 2);
    assert!(rx.await?);
    let (tx, rx) = oneshot::channel();
    hub.try_reserve_selected_with_receipt(
        identity,
        selected,
        &[event(3)],
        WriteReceipt::new(move |ok| {
            let _ = tx.send(ok);
        }),
    )?
    .commit();
    marker.test_revoke();
    // Revocation discards the queued entry and reports failure, not success.
    assert!(
        timeout(Duration::from_millis(50), receiver.recv())
            .await
            .is_err()
    );
    assert!(!rx.await?);
    let replacement = ChatSelectionMarker::test_new();
    let selected = SelectedIdentity {
        context_revision: 2,
        ..selected
    };
    session.bind_chat(
        selected.character_id,
        selected.context_revision,
        Arc::downgrade(&replacement),
    )?;
    let (tx, rx) = oneshot::channel();
    hub.try_reserve_selected_with_receipt(
        identity,
        selected,
        &[event(4)],
        WriteReceipt::new(move |ok| {
            let _ = tx.send(ok);
        }),
    )?
    .commit();
    gate.open.store(false, Ordering::Release);
    let short = SessionLimits {
        write_timeout: Duration::from_millis(50),
        ..limits
    };
    assert!(
        publish_notification(
            &mut writer,
            receiver.recv().await?.unwrap(),
            cipher,
            &work,
            short
        )
        .await
        .is_err()
    );
    assert!(!rx.await?);
    Ok(())
}

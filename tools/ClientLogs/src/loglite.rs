//! Windows LogLite wire layout, observed in CCP EveLogLite revision
//! 037b5c106a6cd56a0d3b41b5829ad51b70567d22 (src/logmodel.cpp).
use std::{
    io::{self, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener, TcpStream},
    time::{Duration, Instant},
};

const PORT: u16 = 3273;
const PACKET: usize = 344;
const MAX_MESSAGE: usize = 128 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Frame {
    pub pid: u32,
    pub connection: u64,
    pub unix_ms: u64,
    pub severity: u32,
    pub module: [u8; 32],
    pub channel: [u8; 32],
    pub message: Vec<u8>,
    pub truncated: bool,
}

impl Frame {
    fn append(&mut self, text: &[u8]) {
        let text = super::field(text);
        let remaining = MAX_MESSAGE - self.message.len();
        self.truncated |= text.len() > remaining;
        self.message
            .extend_from_slice(&text[..text.len().min(remaining)]);
    }
}

struct Client {
    version: u32,
    pid: u32,
}

struct Decoder {
    connection: u64,
    client: Option<Client>,
    pending: [u8; PACKET],
    used: usize,
    long: Option<Frame>,
}

impl Decoder {
    fn new(connection: u64) -> Self {
        Self {
            connection,
            client: None,
            pending: [0; PACKET],
            used: 0,
            long: None,
        }
    }

    fn push(&mut self, mut input: &[u8], emit: &mut impl FnMut(Frame)) -> bool {
        if self.used != 0 {
            let size = input.len().min(PACKET - self.used);
            self.pending[self.used..self.used + size].copy_from_slice(&input[..size]);
            self.used += size;
            if self.used < PACKET {
                return true;
            }
            let packet = self.pending;
            self.used = 0;
            if !self.packet(&packet, emit) {
                return false;
            }
            input = &input[size..];
        }
        let mut packets = input.chunks_exact(PACKET);
        for packet in &mut packets {
            if !self.packet(packet, emit) {
                return false;
            }
        }
        let tail = packets.remainder();
        self.pending[..tail.len()].copy_from_slice(tail);
        self.used = tail.len();
        true
    }

    fn packet(&mut self, packet: &[u8], emit: &mut impl FnMut(Frame)) -> bool {
        let kind = super::number(&packet[..4]);
        let body = &packet[8..];
        let Some(client) = &self.client else {
            let version = super::number(&body[..4]);
            let pid = u64::from_le_bytes(body[8..16].try_into().unwrap());
            if kind != 0 || !matches!(version, 1 | 2) || pid == 0 || pid > u32::MAX as u64 {
                return false;
            }
            self.client = Some(Client {
                version,
                pid: pid as u32,
            });
            return true;
        };
        let text = &body[76..332];
        match (kind, self.long.as_mut()) {
            (1 | 2, None) => {
                let time = u64::from_le_bytes(body[..8].try_into().unwrap());
                let mut frame = Frame {
                    pid: client.pid,
                    connection: self.connection,
                    unix_ms: if client.version == 1 {
                        time.saturating_mul(1000)
                    } else {
                        time
                    },
                    severity: super::number(&body[8..12]),
                    module: body[12..44].try_into().unwrap(),
                    channel: body[44..76].try_into().unwrap(),
                    message: Vec::new(),
                    truncated: false,
                };
                frame.append(text);
                if kind == 1 {
                    emit(frame);
                } else {
                    self.long = Some(frame);
                }
            }
            (1 | 3 | 4, Some(frame)) => {
                frame.append(text);
                if kind != 3 {
                    emit(self.long.take().unwrap());
                }
            }
            _ => return false,
        }
        true
    }

    fn incomplete(&self) -> bool {
        self.client.is_none() || self.used != 0 || self.long.is_some()
    }
}

struct Peer {
    socket: TcpStream,
    connected_at: Instant,
    decoder: Decoder,
}

#[derive(Default)]
pub struct Receiver {
    listeners: [Option<TcpListener>; 2],
    peers: Vec<Peer>,
    next_connection: u64,
}

impl Receiver {
    pub fn bind_missing(&mut self) -> Option<String> {
        let mut failure = None;
        let addresses = [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ];
        for (listener, address) in self.listeners.iter_mut().zip(addresses) {
            if listener.is_none() {
                match TcpListener::bind((address, PORT)).and_then(|socket| {
                    socket.set_nonblocking(true)?;
                    Ok(socket)
                }) {
                    Ok(socket) => *listener = Some(socket),
                    Err(error) => {
                        if failure.is_none() {
                            failure = Some(format!("LogLite TCP {address}:{PORT}: {error}"));
                        }
                    }
                }
            }
        }
        if self.listeners.iter().all(Option::is_none) || self.listeners[0].is_none() {
            failure
        } else {
            None
        }
    }

    pub fn connected(&self) -> usize {
        self.peers
            .iter()
            .filter(|peer| peer.decoder.client.is_some())
            .count()
    }

    /// Poll each socket in bounded turns. Idle sockets get one nonblocking
    /// read, and a busy socket cannot starve the shared-memory drain.
    pub fn poll(&mut self, mut emit: impl FnMut(Frame)) -> (bool, u64) {
        let mut busy = false;
        for listener in self.listeners.iter_mut().flatten() {
            for index in 0..64 {
                let (socket, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(_) => break,
                };
                if socket.set_nonblocking(true).is_ok() {
                    self.next_connection += 1;
                    self.peers.push(Peer {
                        socket,
                        connected_at: Instant::now(),
                        decoder: Decoder::new(self.next_connection),
                    });
                }
                busy |= index == 63;
            }
        }
        let mut malformed = 0;
        let mut buffer = [0; PACKET * 64];
        self.peers.retain_mut(|peer| {
            for _ in 0..4 {
                match peer.socket.read(&mut buffer) {
                    Ok(0) => {
                        malformed += u64::from(peer.decoder.incomplete());
                        return false;
                    }
                    Ok(count) => {
                        if !peer.decoder.push(&buffer[..count], &mut emit) {
                            malformed += 1;
                            return false;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        let timed_out = peer.decoder.client.is_none()
                            && peer.connected_at.elapsed() >= HANDSHAKE_TIMEOUT;
                        malformed += u64::from(timed_out);
                        return !timed_out;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        malformed += u64::from(peer.decoder.incomplete());
                        return false;
                    }
                }
            }
            busy = true;
            true
        });
        (busy, malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connect(pid: u32, version: u32) -> [u8; PACKET] {
        let mut packet = [0; PACKET];
        packet[8..12].copy_from_slice(&version.to_le_bytes());
        packet[16..20].copy_from_slice(&pid.to_le_bytes());
        packet
    }

    fn message(kind: u32, text: &[u8]) -> [u8; PACKET] {
        let mut packet = [0; PACKET];
        packet[..4].copy_from_slice(&kind.to_le_bytes());
        packet[8..16].copy_from_slice(&123u64.to_le_bytes());
        packet[84..84 + text.len()].copy_from_slice(text);
        packet
    }

    #[test]
    fn tcp_chunks_and_interleaved_clients_preserve_logical_events() {
        let mut one = Decoder::new(1);
        let mut two = Decoder::new(2);
        let mut frames = Vec::new();
        let mut emit = |frame| frames.push(frame);
        for part in connect(42, 1).chunks(11) {
            assert!(one.push(part, &mut emit));
        }
        assert!(two.push(&connect(43, 2), &mut emit));
        assert!(one.push(&message(2, b"first \xc3"), &mut emit));
        assert!(two.push(&message(1, b"second"), &mut emit));
        assert!(one.push(&message(4, b"\xa9"), &mut emit));
        assert_eq!(frames.len(), 2);
        assert_eq!(
            (frames[0].connection, frames[0].pid, frames[0].unix_ms),
            (2, 43, 123)
        );
        assert_eq!(
            (frames[1].connection, frames[1].pid, frames[1].unix_ms),
            (1, 42, 123_000)
        );
        assert_eq!(frames[0].message, b"second");
        assert_eq!(frames[1].message, "first é".as_bytes());
    }
}

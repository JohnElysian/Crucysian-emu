//! Test aid: drives the GPS handshake the way a broken or slow client would, and
//! prints the closed packet the server answers with. The real client is the
//! acceptance authority for what it shows; this proves what the server sends for
//! the conditions a stock client cannot produce.
//!
//!   gps_probe <mode> [--server 127.0.0.1:26000]
//!   modes: protocol | version | build | release | region | key | corrupt
//!          | stall | secure-stall | flood <connections> <seconds>
use anyhow::{Context, Result, bail};
use crucysian_protocol::{Graph, Limits, Value, decode, decode_frame, encode_frame, encode_legacy};
use std::{
    io::{Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

const BIRTHDAY: i64 = 170472;
const MACHO: i64 = 320;
const BOOT_VERSION: f64 = 7.31;
const BUILD: i64 = 360229;
const RELEASE: &str = "EVE-EVE-TRANQUILITY@ccp";
const MAX_FRAME: usize = 65_536;
/// Longer than any server handshake wait, so a stall always ends in its packet.
const READ_WAIT: Duration = Duration::from_secs(60);
/// How often a flood connection sends one more byte of a frame that never ends.
const TRICKLE: Duration = Duration::from_secs(5);
/// The length a flood connection announces: longer than it will ever send.
const HELD_FRAME: usize = 60_000;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let server = args
        .iter()
        .position(|a| a == "--server")
        .and_then(|i| args.get(i + 1).cloned())
        .unwrap_or_else(|| "127.0.0.1:26000".into());
    let mode = args.first().map(String::as_str).unwrap_or("");
    match mode {
        "protocol" => compatibility(&server, MACHO + 1, BOOT_VERSION, BUILD, RELEASE),
        "version" => compatibility(&server, MACHO, BOOT_VERSION + 1.0, BUILD, RELEASE),
        "build" => compatibility(&server, MACHO, BOOT_VERSION, BUILD - 1, RELEASE),
        "release" => compatibility(&server, MACHO, BOOT_VERSION, BUILD, "EVE-EVE-OTHER@ccp"),
        "region" => compatibility(&server, MACHO, BOOT_VERSION, BUILD, "EVE-EVE-TRANQUILITY@other"),
        "key" => {
            let mut stream = connect(&server)?;
            send(&mut stream, &compatibility_tuple(MACHO, BOOT_VERSION, BUILD, RELEASE)?)?;
            // A crypto context naming a public key the server does not have.
            let g = Graph {
                root: 2,
                nodes: vec![Value::Bytes(vec![0x5a; 20]), Value::Dict(Vec::new()), Value::Tuple(vec![0, 1])],
            };
            send(&mut stream, &encode_legacy(&g, Limits::default())?)?;
            report(&mut stream)
        }
        "corrupt" => {
            let mut stream = connect(&server)?;
            send(&mut stream, b"not a marshal stream")?;
            report(&mut stream)
        }
        "stall" => {
            let mut stream = connect(&server)?;
            report(&mut stream)
        }
        "secure-stall" => {
            let mut stream = connect(&server)?;
            send(&mut stream, &compatibility_tuple(MACHO, BOOT_VERSION, BUILD, RELEASE)?)?;
            report(&mut stream)
        }
        "flood" => {
            let count: usize = args.get(1).context("connection count")?.parse()?;
            let seconds: u64 = args.get(2).context("seconds to hold")?.parse()?;
            flood(&server, count, Duration::from_secs(seconds))
        }
        _ => bail!(
            "usage: gps_probe <protocol|version|build|release|region|key|corrupt|stall|secure-stall|flood N SECONDS> [--server host:port]"
        ),
    }
}

fn connect(server: &str) -> Result<TcpStream> {
    let mut stream = TcpStream::connect(server).with_context(|| format!("connect {server}"))?;
    stream.set_read_timeout(Some(READ_WAIT))?;
    // The server speaks first: its version tuple.
    read_frame(&mut stream)?.context("server sent no greeting")?;
    Ok(stream)
}
fn compatibility(server: &str, macho: i64, version: f64, build: i64, release: &str) -> Result<()> {
    let mut stream = connect(server)?;
    send(&mut stream, &compatibility_tuple(macho, version, build, release)?)?;
    report(&mut stream)
}
/// The client's `(170472, macho.version, 0, boot.version, boot.build, 'codename@region')`.
fn compatibility_tuple(macho: i64, version: f64, build: i64, release: &str) -> Result<Vec<u8>> {
    let g = Graph {
        root: 6,
        nodes: vec![
            Value::Int(BIRTHDAY),
            Value::Int(macho),
            Value::Int(0),
            Value::Float(version),
            Value::Int(build),
            Value::Bytes(release.as_bytes().to_vec()),
            Value::Tuple(vec![0, 1, 2, 3, 4, 5]),
        ],
    };
    Ok(encode_legacy(&g, Limits::default())?)
}
fn send(stream: &mut TcpStream, body: &[u8]) -> Result<()> {
    stream.write_all(&encode_frame(body, MAX_FRAME)?)?;
    Ok(())
}
fn read_frame(stream: &mut TcpStream) -> Result<Option<Vec<u8>>> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some((body, _)) = decode_frame(&buffer, MAX_FRAME)? {
            return Ok(Some(body.to_vec()));
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..n]);
    }
}
/// Print the server's closed packet (reason, code, arguments) and confirm the close.
fn report(stream: &mut TcpStream) -> Result<()> {
    let started = Instant::now();
    let Some(packet) = read_frame(stream)? else {
        bail!("the server closed the connection without a closed packet");
    };
    println!("after {:.1} s: {}", started.elapsed().as_secs_f64(), describe(&packet)?);
    let mut byte = [0u8; 1];
    match stream.read(&mut byte) {
        Ok(0) => println!("then the server closed the connection"),
        Ok(_) => println!("then more data (unexpected)"),
        Err(error) => println!("then {error}"),
    }
    Ok(())
}
fn describe(packet: &[u8]) -> Result<String> {
    let g = decode(packet, Limits::default())?;
    let Some(Value::Reduce { data, .. }) = g.nodes.get(g.root) else {
        bail!("not a closed packet: {:?}", g.nodes.get(g.root));
    };
    let Some(Value::Tuple(parts)) = g.nodes.get(*data) else {
        bail!("closed packet without reduce data");
    };
    let class = match g.nodes.get(parts[0]) {
        Some(Value::Global(name)) => String::from_utf8_lossy(name).into_owned(),
        other => format!("{other:?}"),
    };
    let Some(Value::Dict(state)) = parts.get(2).and_then(|id| g.nodes.get(*id)) else {
        bail!("closed packet without state");
    };
    let field = |name: &str| {
        state
            .iter()
            .find(|(key, _)| matches!(g.nodes.get(*key), Some(Value::Bytes(k)) if k == name.as_bytes()))
            .map(|(_, value)| render(&g, *value))
            .unwrap_or_else(|| "(missing)".into())
    };
    Ok(format!(
        "{class} reasonCode={} reason={} reasonArgs={}",
        field("reasonCode"),
        field("reason"),
        field("reasonArgs")
    ))
}
fn render(g: &Graph, id: usize) -> String {
    match g.nodes.get(id) {
        Some(Value::Bytes(text)) => format!("{:?}", String::from_utf8_lossy(text)),
        Some(Value::Unicode(text)) => format!("{text:?}"),
        Some(Value::None) => "None".into(),
        Some(Value::Int(n)) => n.to_string(),
        Some(Value::Tuple(items)) => format!(
            "({})",
            items.iter().map(|i| render(g, *i)).collect::<Vec<_>>().join(", ")
        ),
        Some(Value::Dict(items)) => format!(
            "{{{}}}",
            items
                .iter()
                .map(|(k, v)| format!("{}: {}", render(g, *k), render(g, *v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => format!("{other:?}"),
    }
}
/// Fill every server connection slot with handshakes that never finish (a long frame
/// announced, then sent one byte every few seconds, so neither the read-idle timer nor
/// the frame itself ends them early), show what the next connection is told, and hold
/// the slots so a real client can be tried meanwhile.
fn flood(server: &str, count: usize, hold: Duration) -> Result<()> {
    let mut held = Vec::with_capacity(count);
    for opened in 0..count {
        match connect(server) {
            Ok(mut stream) => {
                let _ = stream.write_all(&(HELD_FRAME as u32).to_le_bytes());
                held.push(stream);
            }
            Err(error) => {
                println!("connection {opened}: {error:#}");
                break;
            }
        }
    }
    println!("holding {} connections", held.len());
    let mut extra = TcpStream::connect(server)?;
    extra.set_read_timeout(Some(READ_WAIT))?;
    match read_frame(&mut extra)? {
        Some(packet) => println!("next connection: {}", describe(&packet).unwrap_or_else(|e| format!("greeting ({e})"))),
        None => println!("next connection: closed without a packet"),
    }
    let end = Instant::now() + hold;
    while Instant::now() < end {
        for stream in &mut held {
            let _ = stream.write_all(&[0]);
        }
        std::thread::sleep(TRICKLE.min(end.saturating_duration_since(Instant::now())));
    }
    println!("released {} connections", held.len());
    Ok(())
}

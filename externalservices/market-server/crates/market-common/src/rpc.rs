//! Continuum's framed market RPC, shared by the child service and game host.
use anyhow::{Context, Result, anyhow, ensure};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use ring::hmac;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{io::{Read, Write}, net::SocketAddr, sync::{Arc, Mutex}, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::Semaphore,
};

const FRAME_MAGIC: &[u8; 4] = b"MRP2";
const FRAME_HEADER_LEN: usize = 9;
const FRAME_FLAG_GZIP: u8 = 0x01;
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const AUTHENTICATION_LABEL: &[u8] = b"crucysian-market-rpc-v1\0";
const CONNECTION_LIMIT: usize = 16;
const REQUEST_DEADLINE: Duration = Duration::from_secs(4);

pub struct Client {
    address: SocketAddr,
    secret: Arc<[u8]>,
    idle: Mutex<Vec<TcpStream>>,
    slots: Semaphore,
}
impl Client {
    pub fn new(address: SocketAddr, secret: Arc<[u8]>) -> Self {
        Self { address, secret, idle: Mutex::new(Vec::new()), slots: Semaphore::new(CONNECTION_LIMIT) }
    }

    pub async fn query<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T> {
        tokio::time::timeout(REQUEST_DEADLINE, self.request(method, params))
            .await.context("Market server did not answer")?
    }

    async fn request<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T> {
        let _slot = self.slots.acquire().await?;
        let idle = self.idle.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let mut stream = match idle {
            Some(stream) => stream,
            None => {
                let stream = TcpStream::connect(self.address).await?;
                stream.set_nodelay(true)?;
                stream
            }
        };
        let authentication: String = authentication_tag(&self.secret, method, &params)?
            .into_iter().map(|byte| format!("{byte:02x}")).collect();
        let frame = serde_json::to_vec(&json!({
            "id": 1, "method": method, "params": params, "authentication": authentication,
        }))?;
        write_frame_with_threshold(&mut stream, frame, usize::MAX).await?;
        let frame = read_frame(&mut stream).await?.context("Market server disconnected")?;
        let response: Value = serde_json::from_str(&frame)?;
        ensure!(response["id"] == 1, "Market reply has a different request ID");
        self.idle.lock().unwrap_or_else(|e| e.into_inner()).push(stream);
        ensure!(response["ok"] == true, "{}", response["error"].as_str().unwrap_or("Market request failed"));
        Ok(serde_json::from_value(response["result"].clone())?)
    }
}

pub async fn read_frame<R>(reader: &mut R) -> Result<Option<String>>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; FRAME_HEADER_LEN];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    }

    if &header[0..4] != FRAME_MAGIC {
        return Err(anyhow!("invalid market RPC frame magic"));
    }

    let flags = header[4];
    anyhow::ensure!(flags & !FRAME_FLAG_GZIP == 0, "unknown market RPC flags");
    let length = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(anyhow!("market RPC frame too large: {length} bytes"));
    }

    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await?;

    let decoded = if flags & FRAME_FLAG_GZIP != 0 {
        let decoder = GzDecoder::new(body.as_slice());
        let mut output = Vec::new();
        decoder.take(MAX_FRAME_BYTES as u64 + 1).read_to_end(&mut output)?;
        anyhow::ensure!(output.len() <= MAX_FRAME_BYTES, "uncompressed market RPC frame too large");
        output
    } else {
        body
    };

    Ok(Some(
        String::from_utf8(decoded).context("market RPC frame was not valid UTF-8 JSON")?,
    ))
}

pub async fn write_frame_with_threshold<W>(
    writer: &mut W,
    payload: Vec<u8>,
    compression_threshold: usize,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let (flags, body) = if payload.len() >= compression_threshold {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&payload)?;
        let compressed = encoder.finish()?;
        if compressed.len() < payload.len() {
            (FRAME_FLAG_GZIP, compressed)
        } else {
            (0, payload)
        }
    } else {
        (0, payload)
    };

    if body.len() > MAX_FRAME_BYTES {
        return Err(anyhow!(
            "market RPC response frame too large: {} bytes",
            body.len()
        ));
    }

    let mut header = [0u8; FRAME_HEADER_LEN];
    header[0..4].copy_from_slice(FRAME_MAGIC);
    header[4] = flags;
    header[5..9].copy_from_slice(&(body.len() as u32).to_be_bytes());
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + body.len());
    frame.extend_from_slice(&header);
    frame.extend_from_slice(&body);
    writer.write_all(&frame).await?;
    Ok(())
}

fn authentication_message(method: &str, params: &Value) -> Result<Vec<u8>> {
    let canonical = serde_json::to_vec(params)?;
    let mut message = Vec::with_capacity(
        AUTHENTICATION_LABEL.len() + method.len() + 1 + canonical.len(),
    );
    message.extend_from_slice(AUTHENTICATION_LABEL);
    message.extend_from_slice(method.as_bytes());
    message.push(0);
    message.extend_from_slice(&canonical);
    Ok(message)
}

pub fn authentication_tag(secret: &[u8], method: &str, params: &Value) -> Result<[u8; 32]> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let tag = hmac::sign(&key, &authentication_message(method, params)?);
    Ok(tag.as_ref().try_into().expect("HMAC-SHA256 tag length"))
}

pub fn authenticate(secret: &[u8], method: &str, params: &Value, presented: &str) -> Result<()> {
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let encoded = presented.as_bytes();
    if encoded.len() != 64 {
        return Err(anyhow!("market RPC authentication failed"));
    }
    let mut presented = [0_u8; 32];
    for (index, pair) in encoded.chunks_exact(2).enumerate() {
        presented[index] = nibble(pair[0])
            .zip(nibble(pair[1]))
            .map(|(high, low)| high << 4 | low)
            .ok_or_else(|| anyhow!("market RPC authentication failed"))?;
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    hmac::verify(&key, &authentication_message(method, params)?, &presented)
        .map_err(|_| anyhow!("market RPC authentication failed"))
}

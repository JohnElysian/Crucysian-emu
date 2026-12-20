//! Exercise the native per-packet zlib envelope on large gameplay
//! messages. Record counts and durations without retaining any packet.
use crate::crypto::SessionCipher;
use anyhow::Result;
use flate2::{Compress, Compression, FlushCompress, Status};
use std::{
    cell::RefCell,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

const MIN_BYTES: usize = 1024;
thread_local! {
    static PACKER: RefCell<Compress> = RefCell::new(Compress::new(Compression::fast(), true));
}

fn compress(frame: &[u8]) -> Option<Vec<u8>> {
    if frame.len() < MIN_BYTES || !matches!(frame.first(), Some(0x7d | 0x7e)) {
        return None;
    }
    // One independent zlib stream per packet. Never expand the wire
    // buffer or carry a dictionary from a previous packet or connection.
    PACKER.with_borrow_mut(|encoder| {
        encoder.reset();
        let mut bytes = Vec::with_capacity(frame.len() - 64);
        let status = encoder
            .compress_vec(frame, &mut bytes, FlushCompress::Finish)
            .ok()?;
        (status == Status::StreamEnd
            && encoder.total_in() == frame.len() as u64
            && bytes.len() + 64 <= frame.len())
        .then_some(bytes)
    })
}

struct Volume([AtomicU64; 5]);
impl Volume {
    const fn new() -> Self {
        Self([const { AtomicU64::new(0) }; 5])
    }
    fn record(&self, raw: usize, sent: usize, pack_ns: u64, encrypt_ns: u64) {
        for (counter, value) in self
            .0
            .iter()
            .zip([1, raw as u64, sent as u64, pack_ns, encrypt_ns])
        {
            counter.fetch_add(value, Relaxed);
        }
    }
    fn take(&self) -> [u64; 5] {
        self.0.each_ref().map(|c| c.swap(0, Relaxed))
    }
}
static LARGE: Volume = Volume::new();
static SMALL: Volume = Volume::new();
pub fn report() {
    eprintln!("pack small={:?} large={:?}", SMALL.take(), LARGE.take());
}
pub(super) fn encode(cipher: &SessionCipher, frame: &[u8]) -> Result<Vec<u8>> {
    let start = Instant::now();
    let packed = compress(frame);
    let middle = Instant::now();
    let message = cipher.encrypt(packed.as_deref().unwrap_or(frame))?;
    let end = Instant::now();
    let volume = if frame.len() < MIN_BYTES {
        &SMALL
    } else {
        &LARGE
    };
    volume.record(
        frame.len(),
        message.len(),
        (middle - start).as_nanos() as u64,
        (end - middle).as_nanos() as u64,
    );
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_repeated_messages_unpack_independently_but_tiny_and_other_envelopes_pass_through() {
        assert!(compress(&[0x7e; MIN_BYTES - 1]).is_none());
        assert!(compress(&[0x78; MIN_BYTES]).is_none());
        for n in [500_000, 1600, 1024, 15_000] {
            let mut data = vec![0x7e; n];
            data[2] = n as u8;
            let packed = compress(&data).unwrap();
            assert!(packed.len() < data.len());
            assert_eq!(crucysian_protocol::unpack_macho(&packed, n).unwrap(), data);
            assert!(crucysian_protocol::unpack_macho(&packed, n - 1).is_err());
        }
    }
}

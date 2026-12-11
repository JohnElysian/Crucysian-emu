//! The original feed lines of the current session, in RAM only. Full pages
//! are deflated (JSON lines shrink several times), the open page stays
//! plain. Lines are needed only for details, export and live inspection;
//! the list and search never touch them, so millions of records stay cheap.
use std::sync::{Arc, Mutex};

pub const PAGE_LINES: usize = 256;
/// Fast deflate level: pages are sealed on the UI thread under live load.
const DEFLATE_LEVEL: u8 = 1;

pub struct SealedPage {
    data: Vec<u8>,
    ends: Vec<u32>,
    /// Feed sequence of each line (kept per page: no session-long index
    /// to regrow and copy).
    seqs: Box<[u64]>,
}

impl SealedPage {
    fn seal(lines: &[Box<str>], seqs: &[u64]) -> Self {
        let mut plain = Vec::with_capacity(lines.iter().map(|l| l.len()).sum());
        let mut ends = Vec::with_capacity(lines.len());
        for line in lines {
            plain.extend_from_slice(line.as_bytes());
            ends.push(plain.len() as u32);
        }
        Self { data: miniz_oxide::deflate::compress_to_vec(&plain, DEFLATE_LEVEL), ends, seqs: seqs.into() }
    }

    fn unpack(&self) -> Vec<u8> {
        miniz_oxide::inflate::decompress_to_vec(&self.data).unwrap_or_default()
    }

    fn line<'a>(&self, plain: &'a [u8], index: usize) -> &'a str {
        let start = if index == 0 { 0 } else { self.ends[index - 1] as usize };
        let end = self.ends[index] as usize;
        std::str::from_utf8(plain.get(start..end).unwrap_or_default()).unwrap_or_default()
    }
}

#[derive(Default)]
pub struct RawLog {
    pub session: String,
    /// Clear view's sequence boundary, honoured by live inspection.
    pub cleared: u64,
    sealed: Vec<Arc<SealedPage>>,
    open: Vec<Box<str>>,
    open_seqs: Vec<u64>,
    cache: Option<(usize, Arc<Vec<u8>>)>,
}

pub type SharedRaw = Arc<Mutex<RawLog>>;

impl RawLog {
    pub fn reset(&mut self, session: &str) {
        *self = Self { session: session.to_owned(), ..Self::default() };
    }

    pub fn len(&self) -> usize {
        self.sealed.len() * PAGE_LINES + self.open.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Appends a line; returns its record id.
    pub fn push(&mut self, seq: u64, line: String) -> u32 {
        let id = self.len() as u32;
        self.open_seqs.push(seq);
        self.open.push(line.into_boxed_str());
        if self.open.len() == PAGE_LINES {
            self.sealed.push(Arc::new(SealedPage::seal(&self.open, &self.open_seqs)));
            self.open.clear();
            self.open_seqs.clear();
        }
        id
    }

    pub fn seq(&self, id: usize) -> u64 {
        let (page, index) = (id / PAGE_LINES, id % PAGE_LINES);
        match self.sealed.get(page) {
            Some(sealed) => sealed.seqs[index],
            None => self.open_seqs[index],
        }
    }

    /// First record id whose sequence is greater than `seq`.
    pub fn first_after(&self, seq: u64) -> usize {
        let page = self.sealed.partition_point(|p| p.seqs.last().is_some_and(|&last| last <= seq));
        match self.sealed.get(page) {
            Some(sealed) => page * PAGE_LINES + sealed.seqs.partition_point(|&s| s <= seq),
            None => page * PAGE_LINES + self.open_seqs.partition_point(|&s| s <= seq),
        }
    }

    pub fn line(&mut self, id: usize) -> String {
        let (page, index) = (id / PAGE_LINES, id % PAGE_LINES);
        if page == self.sealed.len() {
            return self.open.get(index).map_or_else(String::new, |l| l.to_string());
        }
        let plain = match &self.cache {
            Some((cached, plain)) if *cached == page => Arc::clone(plain),
            _ => {
                let plain = Arc::new(self.sealed[page].unpack());
                self.cache = Some((page, Arc::clone(&plain)));
                plain
            }
        };
        self.sealed[page].line(&plain, index).to_owned()
    }

    /// Immutable view for work off the UI thread (export).
    pub fn snapshot(&self) -> RawSnapshot {
        RawSnapshot { sealed: self.sealed.clone(), open: self.open.clone(), first_record: self.first_after(self.cleared) }
    }
}

pub struct RawSnapshot {
    sealed: Vec<Arc<SealedPage>>,
    open: Vec<Box<str>>,
    first_record: usize,
}

impl RawSnapshot {
    /// Exports every captured record since Clear, independent of view filters.
    pub fn write_all(&self, out: &mut Vec<u8>) -> usize {
        let end = self.sealed.len() * PAGE_LINES + self.open.len();
        self.append_lines(self.first_record..end, out);
        end - self.first_record
    }

    /// Appends the lines for `ids` (ascending) to `out`, one per line.
    pub fn write_lines(&self, ids: &[u32], out: &mut Vec<u8>) {
        self.append_lines(ids.iter().map(|&id| id as usize), out);
    }

    fn append_lines(&self, ids: impl IntoIterator<Item = usize>, out: &mut Vec<u8>) {
        let mut page_cache: Option<(usize, Vec<u8>)> = None;
        for id in ids {
            let (page, index) = (id / PAGE_LINES, id % PAGE_LINES);
            if page == self.sealed.len() {
                if let Some(line) = self.open.get(index) {
                    out.extend_from_slice(line.as_bytes());
                    out.push(b'\n');
                }
                continue;
            }
            let Some(sealed) = self.sealed.get(page) else { continue };
            if page_cache.as_ref().map(|c| c.0) != Some(page) {
                page_cache = Some((page, sealed.unpack()));
            }
            if let Some((_, plain)) = &page_cache {
                out.extend_from_slice(sealed.line(plain, index).as_bytes());
                out.push(b'\n');
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_and_open_pages_return_the_original_lines() {
        let mut raw = RawLog::default();
        for seq in 1..=(PAGE_LINES as u64 * 2 + 10) {
            raw.push(seq, format!("{{\"seq\":{seq},\"message\":\"caf\u{e9} {seq}\"}}"));
        }
        assert_eq!(raw.line(0), "{\"seq\":1,\"message\":\"caf\u{e9} 1\"}");
        assert_eq!(raw.line(PAGE_LINES * 2 + 3), format!("{{\"seq\":{},\"message\":\"caf\u{e9} {}\"}}", PAGE_LINES * 2 + 4, PAGE_LINES * 2 + 4));
        assert_eq!(raw.first_after(PAGE_LINES as u64), PAGE_LINES);
        let mut out = Vec::new();
        raw.snapshot().write_lines(&[1, PAGE_LINES as u32 + 1, PAGE_LINES as u32 * 2 + 1], &mut out);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 3);
        assert!(text.starts_with("{\"seq\":2,"));
    }

    #[test]
    fn export_uses_a_stable_snapshot_and_clear_boundary_across_pages() {
        let mut raw = RawLog::default();
        for seq in 1..=PAGE_LINES as u64 + 3 {
            raw.push(seq, format!("{{\"seq\":{seq},\"message\":\"caf\u{e9} \u{1f680}\"}}"));
        }
        raw.cleared = PAGE_LINES as u64 - 1;
        let snapshot = raw.snapshot();
        raw.push(PAGE_LINES as u64 + 4, "later".into());
        raw.cleared = PAGE_LINES as u64 + 4;
        let mut out = Vec::new();
        assert_eq!(snapshot.write_all(&mut out), 4);
        let lines: Vec<_> = String::from_utf8(out).unwrap().lines().map(str::to_owned).collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], format!("{{\"seq\":{},\"message\":\"caf\u{e9} \u{1f680}\"}}", PAGE_LINES));
        assert_eq!(lines[3], format!("{{\"seq\":{},\"message\":\"caf\u{e9} \u{1f680}\"}}", PAGE_LINES + 3));
    }
}

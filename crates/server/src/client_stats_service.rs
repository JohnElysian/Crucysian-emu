//! Target clientStatsSvc reports, retained locally before acknowledging receipt.
//! This diagnostic journal is separate from gameplay authority and has no RPC
//! read endpoint or external forwarding. All file I/O uses bounded worker work.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Limits, NodeId, Value, encode_legacy, rpc::ServiceRequest};
use crucysian_storage::Storage;
use rsa::rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

pub const CLIENT_STATS_METHODS: &[&str] = &["SubmitStats"];
pub const MAX_REPORT_BYTES: usize = 64 * 1024;
const MAX_JOURNAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PAGE_REPORTS: usize = 64;

/// Lossless signed magnitude, including positive values above i64::MAX. The
/// source's ping sentinel is -1; measured diagnostic values are not censored.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatInteger {
    pub negative: bool,
    pub magnitude: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientStatsHeader {
    pub version: u8,
    pub state_mask: u64,
    pub build: Option<u32>,
    pub platform: u8,
    pub content_type: u8,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientStatsReport {
    pub journal_version: u8,
    pub sequence: u64,
    pub account_id: u64,
    pub session_id: u64,
    pub client_id: u64,
    pub received_filetime: u64,
    pub header: ClientStatsHeader,
    pub entries: BTreeMap<u16, BTreeMap<u8, StatInteger>>,
}
/// A cursor is a byte boundary returned by this journal, not a client argument.
pub struct ClientStatsPage {
    pub reports: Vec<ClientStatsReport>,
    pub next_cursor: u64,
    pub at_end: bool,
}
struct Journal {
    // Windows handles deny directory rename/deletion and concurrent file writes
    // for this journal's entire lifetime. No existing journal is reopened.
    _directories: Vec<File>,
    file: File,
    path: PathBuf,
    committed_bytes: u64,
    sequence: u64,
    failed: bool,
}
pub struct ClientStatsService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    journal: Arc<Mutex<Journal>>,
    reply: Arc<Graph>,
}
impl ClientStatsService {
    /// Preparation runs before network admission. `journal_directory` must be
    /// the local diagnostic parent's `client-stats` child, never client-supplied.
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        journal_directory: &Path,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "client statistics marshal table mismatch"
        );
        let reply = Graph {
            root: 0,
            nodes: vec![Value::None],
        };
        encode_legacy(&reply, limits)?;
        Ok(Self {
            storage,
            work,
            strings,
            journal: Arc::new(Mutex::new(Journal::create(journal_directory)?)),
            reply: Arc::new(reply),
        })
    }

    pub fn journal_path(&self) -> Result<PathBuf> {
        Ok(self
            .journal
            .lock()
            .map_err(|_| anyhow::anyhow!("client statistics journal unavailable"))?
            .path
            .clone())
    }

    /// Explicit local developer access only. Call on an admitted worker; no UI,
    /// socket or simulation thread should perform these bounded file reads.
    /// This returns the complete report; there is no account-filtering endpoint.
    pub fn read_page(&self, cursor: u64, maximum: usize) -> Result<ClientStatsPage> {
        ensure!(
            (1..=MAX_PAGE_REPORTS).contains(&maximum),
            "client statistics page bound"
        );
        self.journal
            .lock()
            .map_err(|_| anyhow::anyhow!("client statistics journal unavailable"))?
            .read_page(cursor, maximum)
    }
}
impl ServiceHandler for ClientStatsService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage)
                    && session.account().id > 0
                    && session.peer().ip().is_loopback(),
                "client statistics loopback account authority mismatch"
            );
            let (header, entries) = parse(request, &self.strings)?;
            let mut report = ClientStatsReport {
                journal_version: 1,
                sequence: 0,
                account_id: session.account().id,
                session_id: session.session_id(),
                client_id: session.client_id(),
                received_filetime: 0,
                header,
                entries,
            };
            let journal = Arc::clone(&self.journal);
            self.work
                .submit(move || -> Result<()> {
                    report.received_filetime = crucysian_domain::clock::filetime_now()?;
                    journal
                        .lock()
                        .map_err(|_| anyhow::anyhow!("client statistics journal unavailable"))?
                        .append(report)
                })?
                .await??;
            // The target ignores the result and discards its previous samples.
            // Only a completed durable append is entitled to this None reply.
            Ok(Arc::clone(&self.reply))
        })
    }
}

type Samples = BTreeMap<u16, BTreeMap<u8, StatInteger>>;
fn parse(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<(ClientStatsHeader, Samples)> {
    let graph = request.graph();
    ensure!(
        crate::bulk_service::ascii(graph, request.method(), strings)? == b"SubmitStats",
        "unsupported client statistics method"
    );
    if let Some(kwargs) = request.kwargs() {
        ensure!(
            matches!(graph.nodes.get(kwargs),Some(Value::Dict(v)) if v.is_empty()),
            "client statistics take no keyword arguments"
        );
    }
    let args = tuple(graph, request.args(), 1)?;
    let data = tuple(graph, args[0], 2)?;
    let header = tuple(graph, data[0], 5)?;
    ensure!(
        unsigned(graph, header[0])? == 2,
        "client statistics version"
    );
    let build = match graph.nodes.get(header[2]) {
        Some(Value::None) => None,
        _ => {
            let build = u32::try_from(unsigned(graph, header[2])?)?;
            ensure!(build == 360229, "client statistics target build");
            Some(build)
        }
    };
    let platform = u8::try_from(unsigned(graph, header[3])?)?;
    ensure!(matches!(platform, 1 | 2), "client statistics platform");
    ensure!(
        unsigned(graph, header[4])? == 2,
        "client statistics content"
    );
    let header = ClientStatsHeader {
        version: 2,
        state_mask: unsigned(graph, header[1])?,
        build,
        platform,
        content_type: 2,
    };
    let Some(Value::Dict(states)) = graph.nodes.get(data[1]) else {
        bail!("client statistics states must be a dictionary")
    };
    ensure!(states.len() <= 12, "client statistics state count");
    let mut entries = BTreeMap::new();
    for &(key, value) in states {
        let state = u16::try_from(unsigned(graph, key)?)?;
        ensure!(
            state.is_power_of_two() && state <= 2048,
            "client statistics state identifier"
        );
        let Some(Value::Dict(values)) = graph.nodes.get(value) else {
            bail!("client statistics metrics must be a dictionary")
        };
        ensure!(values.len() <= 7, "client statistics metric count");
        let mut metrics = BTreeMap::new();
        for &(key, value) in values {
            let metric = u8::try_from(unsigned(graph, key)?)?;
            ensure!(metric <= 6, "client statistics metric identifier");
            ensure!(
                metrics.insert(metric, integer(graph, value)?).is_none(),
                "duplicate client statistics metric"
            );
        }
        ensure!(
            entries.insert(state, metrics).is_none(),
            "duplicate client statistics state"
        );
    }
    // SampleStats adds state values (not OR); repeated states and desync-only
    // entries mean that no equality/subset relation to the dictionary is valid.
    Ok((header, entries))
}
fn tuple(graph: &Graph, node: NodeId, length: usize) -> Result<&[NodeId]> {
    match graph.nodes.get(node) {
        Some(Value::Tuple(values)) if values.len() == length => Ok(values),
        _ => bail!("client statistics tuple shape"),
    }
}
fn unsigned(graph: &Graph, node: NodeId) -> Result<u64> {
    let integer = integer(graph, node)?;
    ensure!(!integer.negative, "negative client statistics identifier");
    Ok(integer.magnitude)
}
fn integer(graph: &Graph, node: NodeId) -> Result<StatInteger> {
    let value = match graph.nodes.get(node) {
        Some(Value::Int(value)) => i128::from(*value),
        Some(Value::Long(bytes)) => {
            ensure!(bytes.len() <= 9, "client statistics integer width");
            let mut value = 0i128;
            for (shift, byte) in bytes.iter().enumerate() {
                value |= i128::from(*byte) << (shift * 8);
            }
            if bytes.last().is_some_and(|byte| byte & 0x80 != 0) {
                value -= 1i128 << (bytes.len() * 8);
            }
            value
        }
        _ => bail!("client statistics value must be an integer"),
    };
    Ok(StatInteger {
        negative: value < 0,
        magnitude: u64::try_from(value.unsigned_abs())
            .context("client statistics integer magnitude")?,
    })
}

impl Journal {
    fn create(directory: &Path) -> Result<Self> {
        ensure!(
            directory
                .file_name()
                .is_some_and(|name| name == "client-stats")
                && !directory
                    .components()
                    .any(|c| matches!(c, Component::CurDir | Component::ParentDir)),
            "client statistics directory must be a diagnostic child without traversal"
        );
        let directory = std::path::absolute(directory)?;
        let parent = directory.parent().context("client statistics parent")?;
        let mut directories = Vec::new();
        for ancestor in parent.ancestors().collect::<Vec<_>>().into_iter().rev() {
            directories.push(open_directory(ancestor)?);
        }
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("create client statistics directory"),
        }
        directories.push(open_directory(&directory)?);
        let mut random = [0u8; 16];
        OsRng
            .try_fill_bytes(&mut random)
            .map_err(|_| anyhow::anyhow!("client statistics randomness unavailable"))?;
        let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = directory.join(format!("reports-{suffix}.ndjson"));
        let mut options = OpenOptions::new();
        options.read(true).append(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1); // FILE_SHARE_READ, deny other writers/deletion
        }
        let file = options
            .open(&path)
            .context("create client statistics journal")?;
        ensure!(file.metadata()?.is_file(), "client statistics journal type");
        file.sync_all()?;
        Ok(Self {
            _directories: directories,
            file,
            path,
            committed_bytes: 0,
            sequence: 0,
            failed: false,
        })
    }
    fn append(&mut self, mut report: ClientStatsReport) -> Result<()> {
        ensure!(!self.failed, "client statistics journal requires recovery");
        ensure!(
            self.file.metadata()?.len() == self.committed_bytes,
            "client statistics journal length changed"
        );
        let sequence = self
            .sequence
            .checked_add(1)
            .context("client statistics sequence")?;
        report.sequence = sequence;
        let mut bytes = serde_json::to_vec(&report)?;
        bytes.push(b'\n');
        ensure!(
            bytes.len() <= MAX_REPORT_BYTES,
            "client statistics report size"
        );
        let end = self
            .committed_bytes
            .checked_add(u64::try_from(bytes.len())?)
            .context("client statistics journal size")?;
        ensure!(
            end <= MAX_JOURNAL_BYTES,
            "client statistics journal is full"
        );
        // An interrupted/failed append is never acknowledged or followed by
        // another write. Preserve it for explicit recovery; never truncate data.
        self.failed = true;
        self.file.write_all(&bytes)?;
        // Handed to the operating system before the reply, so a server crash
        // loses nothing; no disk sync per report (the server-wide durability
        // policy: a power cut may lose the last few seconds, never consistency).
        self.file.flush()?;
        self.committed_bytes = end;
        self.sequence = sequence;
        self.failed = false;
        Ok(())
    }
    fn read_page(&mut self, cursor: u64, maximum: usize) -> Result<ClientStatsPage> {
        ensure!(cursor <= self.committed_bytes, "client statistics cursor");
        if cursor > 0 {
            self.file.seek(SeekFrom::Start(cursor - 1))?;
            let mut previous = [0u8; 1];
            self.file.read_exact(&mut previous)?;
            ensure!(previous[0] == b'\n', "client statistics cursor boundary");
        }
        self.file.seek(SeekFrom::Start(cursor))?;
        let remaining = self.committed_bytes - cursor;
        let mut reader = BufReader::new((&mut self.file).take(remaining));
        let mut reports = Vec::with_capacity(maximum);
        let mut next_cursor = cursor;
        while reports.len() < maximum && next_cursor < self.committed_bytes {
            let mut line = Vec::new();
            (&mut reader)
                .take(MAX_REPORT_BYTES as u64 + 1)
                .read_until(b'\n', &mut line)?;
            ensure!(
                line.len() <= MAX_REPORT_BYTES && line.last() == Some(&b'\n'),
                "client statistics journal record boundary"
            );
            next_cursor += u64::try_from(line.len())?;
            reports.push(serde_json::from_slice(&line)?);
        }
        Ok(ClientStatsPage {
            reports,
            next_cursor,
            at_end: next_cursor == self.committed_bytes,
        })
    }
}

fn open_directory(path: &Path) -> Result<File> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "client statistics ancestor is not an ordinary directory"
    );
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        ensure!(
            metadata.file_attributes() & 0x400 == 0,
            "client statistics ancestor reparse point"
        );
        options
            .custom_flags(0x0200_0000 | 0x0020_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
            .share_mode(1 | 2); // share read/write but hold against rename/delete
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_dir(), "client statistics directory handle type");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            metadata.file_attributes() & 0x400 == 0,
            "client statistics opened reparse point"
        );
    }
    Ok(file)
}

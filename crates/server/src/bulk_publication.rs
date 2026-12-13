//! Bind native bulk serialization sources to one verified SQLite generation.
//! This blocking audit runs before publication of a derived response cache,
//! never on network or simulation threads. It does not implement a bulk RPC.
use anyhow::{Context, Result, anyhow, ensure};
use crucysian_cache::native_bulk::{
    NativeLoadLimits, NativeMemoryLimits, NativeRowset, NormalizedCell,
};
use crucysian_domain::compatibility::{EXPECTED_CACHE_SET_SHA256, cache_set_sha256};
use crucysian_protocol::Limits;
use crucysian_storage::{
    Error as StorageError, PublishedStatic, Storage,
    static_snapshot::{SnapshotLimits, SnapshotTable, StaticSnapshot},
};
use crucysian_tools::client_profile::{BloodlineConstants, ClientProfile};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Read,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

/// What the server says when the database holds no universe yet.
pub const UNIVERSE_NOT_BUILT: &str = "The universe isn't built yet. Open Setup.bat.";

#[derive(Clone)]
struct VerifiedSource {
    id: u64,
    sha256: String,
    rows: u64,
    bytes: u64,
}
/// Source identity recorded by the complete authority comparison.
#[derive(Debug, Clone, Copy)]
pub struct BulkSourceReceipt<'a> {
    pub id: u64,
    pub sha256: &'a str,
    pub rows: u64,
    pub bytes: u64,
}
/// Only a successful complete ordered comparison can construct this token.
/// A transfer must still hold a publication lease for its entire lifetime.
/// Checking `ensure_current` alone does not prevent a later publication change.
pub struct VerifiedBulkPublication {
    generation: u64,
    manifest_sha256: String,
    sources: Vec<VerifiedSource>,
    rows: u64,
    elapsed_ms: u128,
    storage: Storage,
    client: PathBuf,
    profile: Arc<ClientProfile>,
    strings: Vec<Vec<u8>>,
}

/// A map comparison tied to the exact storage authority and publication. Its
/// lease prevents publication replacement until it is consumed or dropped.
/// The private fields prevent callers from substituting an unchecked snapshot.
pub(crate) struct VerifiedMapSnapshot {
    storage: Storage,
    client: PathBuf,
    snapshot: StaticSnapshot,
    guard: crucysian_storage::static_lease::StaticPublicationGuard,
}

pub(crate) fn verify_map_snapshot(
    storage: &Storage,
    client: &Path,
    generation: u64,
    manifest_sha256: &str,
) -> Result<VerifiedMapSnapshot> {
    let guard = storage.lease_static_publication(generation, manifest_sha256)?;
    let snapshot = storage.open_static_snapshot(generation, manifest_sha256, snapshot_limits())?;
    compare_map_authority(&snapshot, &client.join("bulkdata/mapbulk.db"))?;
    Ok(VerifiedMapSnapshot {
        storage: storage.clone(),
        client: client.to_owned(),
        snapshot,
        guard,
    })
}

#[cfg(all(test, feature = "publish"))]
mod map_identity_tests {
    use super::*;

    #[test]
    fn map_identity_rejects_other_authority_or_stale_metadata() -> Result<()> {
        let first = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        let (storage, client, _bundle, _manifest, proof) = super::tests::fixture(first.path())?;
        let (other, _other_client, _bundle2, _manifest2, other_proof) =
            super::tests::fixture(second.path())?;
        let generation = proof.generation();
        let hash = proof.manifest_sha256();
        check_map_identity(&storage, &client, generation, hash, &proof)?;
        assert!(check_map_identity(&other, &client, generation, hash, &proof).is_err());
        assert!(check_map_identity(&storage, &client, generation + 1, hash, &proof).is_err());
        assert!(
            check_map_identity(&storage, &client, generation, &"0".repeat(64), &proof).is_err()
        );
        assert!(
            check_map_identity(&storage, &client.join("other"), generation, hash, &proof).is_err()
        );
        drop(proof);
        drop(other_proof);
        storage.shutdown()?;
        other.shutdown()?;
        Ok(())
    }
}

impl VerifiedMapSnapshot {
    pub(crate) fn consume(self, proof: &VerifiedBulkPublication) -> Result<StaticSnapshot> {
        check_map_identity(
            &self.storage,
            &self.client,
            self.guard.generation(),
            self.guard.manifest_sha256(),
            proof,
        )?;
        Ok(self.snapshot)
    }
}

fn check_map_identity(
    storage: &Storage,
    client: &Path,
    generation: u64,
    manifest: &str,
    proof: &VerifiedBulkPublication,
) -> Result<()> {
    ensure!(
        storage.same_authority(&proof.storage)
            && generation == proof.generation
            && manifest == proof.manifest_sha256
            && client == proof.client,
        "verified map does not belong to this bulk proof"
    );
    Ok(())
}
impl VerifiedBulkPublication {
    /// The bloodline constants of the client this publication was built from.
    pub(crate) fn bloodline_constants(&self) -> &BloodlineConstants {
        &self.profile.bloodline_constants
    }
    pub(crate) fn uses_storage(&self, storage: &Storage) -> bool {
        self.storage.same_authority(storage)
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn manifest_sha256(&self) -> &str {
        &self.manifest_sha256
    }
    /// Short, preparation-only snapshot after comparing both original map
    /// tables cell-for-cell in native row order. Retain the publication guard
    /// while deriving responses and drop this read transaction before serving.
    pub(crate) fn open_verified_map_snapshot(&self) -> Result<StaticSnapshot> {
        verify_map_snapshot(
            &self.storage,
            &self.client,
            self.generation,
            &self.manifest_sha256,
        )?
        .consume(self)
    }
    /// Prevent static replacement on the exact authority used by this proof.
    /// This guard owns no SQLite read transaction and must be dropped before
    /// explicitly shutting down that authority.
    pub fn lease_publication(
        &self,
    ) -> Result<crucysian_storage::static_lease::StaticPublicationGuard> {
        Ok(self
            .storage
            .lease_static_publication(self.generation, &self.manifest_sha256)?)
    }
    pub fn source_receipts(&self) -> impl ExactSizeIterator<Item = BulkSourceReceipt<'_>> {
        self.sources.iter().map(|s| BulkSourceReceipt {
            id: s.id,
            sha256: &s.sha256,
            rows: s.rows,
            bytes: s.bytes,
        })
    }
    /// Read only the version file next to this proof's verified client sources.
    /// Blocking; the caller records a digest and decodes the captured bytes.
    pub fn read_installed_version(&self) -> Result<Vec<u8>> {
        const MAX: u64 = 64 * 1024;
        let mut file = File::open(self.client.join("bulkdata/version"))?;
        let before = file.metadata()?;
        ensure!(
            before.is_file() && before.len() <= MAX,
            "invalid bulk version file"
        );
        let mut bytes = Vec::new();
        (&mut file).take(MAX + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX
                && before.len() == bytes.len() as u64
                && file.metadata()?.len() == before.len(),
            "bulk version file changed or exceeds limit"
        );
        Ok(bytes)
    }
    pub fn report(&self) -> Value {
        json!({"generation":self.generation,"manifest_sha256":self.manifest_sha256,
            "tables":self.sources.len(),"rows":self.rows,"elapsed_ms":self.elapsed_ms,
            "cache_set_sha256":EXPECTED_CACHE_SET_SHA256,"ordered_typed_comparison":true,
            "native_client_interoperability_verified":false,"holds_publication_lease":false,
            "sources":self.sources.iter().map(|s| json!({"bulk_id":s.id,"sha256":s.sha256,"rows":s.rows,"bytes":s.bytes})).collect::<Vec<_>>()})
    }
    /// Check identity at one instant. This is not an atomic lease and does not
    /// authorize a transfer to continue through a later publication change.
    pub fn ensure_current(&self) -> Result<()> {
        let current = self
            .storage
            .published_static()?
            .context("static publication unavailable")?;
        ensure!(
            current.generation == self.generation
                && current.manifest_sha256 == self.manifest_sha256,
            "static publication changed after native cache verification"
        );
        Ok(())
    }

    /// Pin the verified generation on the original authority. Blocking: call
    /// on a preparation worker. This pins reads, but does not stop a later
    /// publication; the host must enforce its quiescent-publication policy.
    pub fn open_transfer_lease(&self) -> Result<BulkTransferLease> {
        let snapshot = self.storage.open_static_snapshot(
            self.generation,
            &self.manifest_sha256,
            snapshot_limits(),
        )?;
        Ok(BulkTransferLease {
            snapshot,
            client: self.client.clone(),
            strings: self.strings.clone(),
            sources: self.sources.clone(),
            loaded: None,
        })
    }

    /// Load and compare one source under a short snapshot. The caller must
    /// retain this proof's publication guard while using the returned graph.
    pub(crate) fn load_verified_source(&self, id: u64, budget: usize) -> Result<NativeRowset> {
        let source = self
            .sources
            .iter()
            .find(|s| s.id == id)
            .context("bulk ID was not verified")?;
        let snapshot = self.storage.open_static_snapshot(
            self.generation,
            &self.manifest_sha256,
            snapshot_limits(),
        )?;
        let table = snapshot
            .tables()
            .iter()
            .find(|t| t.receipt.path == format!("bulkdata/{id}.cache2"))
            .context("verified bulk receipt missing")?;
        ensure!(
            table.receipt.sha256 == source.sha256
                && table.receipt.bytes == source.bytes
                && table.rows == source.rows,
            "pinned bulk receipt changed"
        );
        load_and_compare_budget(&snapshot, table, &self.client, &self.strings, id, budget)
    }
}

/// One pinned SQLite read transaction and at most one immutable native graph.
/// Drop the lease before requesting a checkpoint or storage shutdown. No RPC
/// semantics are implied; all methods here are blocking preparation work.
pub struct BulkTransferLease {
    snapshot: StaticSnapshot,
    client: PathBuf,
    strings: Vec<Vec<u8>>,
    sources: Vec<VerifiedSource>,
    loaded: Option<(u64, NativeRowset)>,
}

impl BulkTransferLease {
    pub fn generation(&self) -> u64 {
        self.snapshot.publication().generation
    }
    /// Recheck all verified source hashes before accepting a baseline. This
    /// detects changes since audit; quiescent source/publication policy is still
    /// required because separate files cannot be read atomically as a group.
    pub fn verify_source_files(&self) -> Result<()> {
        for source in &self.sources {
            let file = File::open(self.client.join(format!("bulkdata/{}.cache2", source.id)))?;
            let metadata = file.metadata()?;
            ensure!(
                metadata.is_file()
                    && metadata.len() == source.bytes
                    && source.bytes <= native_limits().max_source_bytes as u64,
                "native bulk source size changed"
            );
            let mut limited = file.take(source.bytes + 1);
            let mut hash = Sha256::new();
            let mut bytes = 0u64;
            let mut chunk = [0u8; 65536];
            loop {
                let n = limited.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                hash.update(&chunk[..n]);
                bytes += n as u64;
            }
            ensure!(
                bytes == source.bytes
                    && base16ct::lower::encode_string(&hash.finalize()) == source.sha256,
                "native bulk source hash changed"
            );
        }
        Ok(())
    }

    /// Encode a bounded fragment. The graph stays private, so callers cannot
    /// retain old graph references when switching sources within this lease.
    pub fn encode_fragment(
        &mut self,
        id: u64,
        range: Range<usize>,
        max_rows: usize,
        limits: Limits,
    ) -> Result<Vec<u8>> {
        let ceiling = native_limits();
        ensure!(
            max_rows <= ceiling.max_rows
                && limits.bytes > 0
                && limits.bytes <= ceiling.decode.bytes
                && limits.nodes > 0
                && limits.nodes <= ceiling.decode.nodes
                && limits.depth > 0
                && limits.depth <= ceiling.decode.depth
                && limits.container_items > 0
                && limits.container_items <= ceiling.decode.container_items
                && limits.shared <= ceiling.decode.shared,
            "invalid fragment limits"
        );
        let source = self
            .sources
            .iter()
            .find(|s| s.id == id)
            .context("bulk ID was not verified")?;
        let count = range
            .end
            .checked_sub(range.start)
            .context("invalid row range")?;
        ensure!(
            range.end as u64 <= source.rows
                && count <= max_rows
                && count <= limits.container_items
                && count <= limits.nodes,
            "fragment range exceeds row or output limits"
        );
        if !self
            .loaded
            .as_ref()
            .is_some_and(|(loaded_id, _)| *loaded_id == id)
        {
            // Release the previous graph before loading the next one.
            self.loaded = None;
            let table = self
                .snapshot
                .tables()
                .iter()
                .find(|t| t.receipt.path == format!("bulkdata/{id}.cache2"))
                .context("verified bulk receipt missing from pinned snapshot")?;
            ensure!(
                table.receipt.sha256 == source.sha256
                    && table.receipt.bytes == source.bytes
                    && table.rows == source.rows,
                "pinned bulk receipt changed"
            );
            let native = load_and_compare(&self.snapshot, table, &self.client, &self.strings, id)?;
            self.loaded = Some((id, native));
        }
        let native = &self.loaded.as_ref().expect("loaded above").1;
        native.fragment(range, max_rows)?.encode(limits)
    }
}

fn snapshot_limits() -> SnapshotLimits {
    SnapshotLimits {
        rows_per_table: 2_000_000,
        ..SnapshotLimits::default()
    }
}
fn native_limits() -> NativeLoadLimits {
    NativeLoadLimits {
        max_source_bytes: 32 * 1024 * 1024,
        decode: Limits {
            bytes: 32 * 1024 * 1024,
            nodes: 5_000_000,
            depth: 128,
            container_items: 2_000_000,
            shared: 2_000_000,
        },
        max_rows: 2_000_000,
    }
}

/// This universe's client profile, checked against its static publication.
pub fn load_client_profile(published: &PublishedStatic, path: &Path) -> Result<Arc<ClientProfile>> {
    Ok(Arc::new(ClientProfile::load(
        path,
        published.generation,
        &published.manifest_sha256,
        &published.string_table_sha256()?,
    )?))
}

/// Ignored tests' client profile: `CRUCYSIAN_TEST_PROFILE` names the
/// client-profile.json the universe builder wrote for the database under test.
#[cfg(test)]
pub(crate) fn test_profile_path() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("CRUCYSIAN_TEST_PROFILE").context("CRUCYSIAN_TEST_PROFILE is not set")?,
    ))
}
#[cfg(test)]
pub(crate) fn test_client_profile(storage: &Storage) -> Result<Arc<ClientProfile>> {
    let published = storage.published_static()?.context(UNIVERSE_NOT_BUILT)?;
    load_client_profile(&published, &test_profile_path()?)
}

pub fn verify_native_bulk(
    storage: &Storage,
    client: &Path,
    profile: Arc<ClientProfile>,
) -> Result<VerifiedBulkPublication> {
    let started = Instant::now();
    let client = client.canonicalize()?;
    let publication = storage
        .published_static()?
        .context("static publication unavailable")?;
    profile
        .check_publication(
            publication.generation,
            &publication.manifest_sha256,
            &publication.string_table_sha256()?,
        )
        .context("the client profile belongs to another publication")?;
    let snapshot = storage.open_static_snapshot(
        publication.generation,
        &publication.manifest_sha256,
        snapshot_limits(),
    )?;
    let tables = snapshot
        .tables()
        .iter()
        .filter(|table| table.receipt.path.ends_with(".cache2"))
        .collect::<Vec<_>>();
    let names = tables
        .iter()
        .map(|table| {
            Path::new(&table.receipt.path)
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| anyhow!("invalid published cache filename"))
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        cache_set_sha256(names) == EXPECTED_CACHE_SET_SHA256,
        "published native cache set differs from target"
    );
    let strings = profile.marshal_table();
    let mut sources = Vec::with_capacity(tables.len());
    let mut total_rows = 0u64;
    for table in tables {
        let relative = Path::new(&table.receipt.path);
        let id = relative
            .file_stem()
            .and_then(|s| s.to_str())
            .context("missing published bulk ID")?
            .parse::<u64>()?;
        ensure!(
            table.receipt.path == format!("bulkdata/{id}.cache2"),
            "unexpected published bulk path"
        );
        let native = load_and_compare(&snapshot, table, &client, &strings, id)?;
        drop(native);
        total_rows = total_rows
            .checked_add(table.rows)
            .context("bulk row count overflow")?;
        sources.push(VerifiedSource {
            id,
            sha256: table.receipt.sha256.clone(),
            rows: table.rows,
            bytes: table.receipt.bytes,
        });
    }
    // Drop the read transaction before a checkpoint/shutdown can be requested.
    drop(snapshot);
    let proof = VerifiedBulkPublication {
        generation: publication.generation,
        manifest_sha256: publication.manifest_sha256,
        sources,
        rows: total_rows,
        elapsed_ms: started.elapsed().as_millis(),
        storage: storage.clone(),
        client,
        profile,
        strings,
    };
    proof.ensure_current()?;
    Ok(proof)
}

fn load_and_compare(
    snapshot: &StaticSnapshot,
    table: &SnapshotTable,
    client: &Path,
    strings: &[Vec<u8>],
    id: u64,
) -> Result<NativeRowset> {
    load_and_compare_budget(snapshot, table, client, strings, id, usize::MAX)
}
fn load_and_compare_budget(
    snapshot: &StaticSnapshot,
    table: &SnapshotTable,
    client: &Path,
    strings: &[Vec<u8>],
    id: u64,
    budget: usize,
) -> Result<NativeRowset> {
    ensure!(
        table.receipt.path == format!("bulkdata/{id}.cache2"),
        "unexpected published bulk path"
    );
    let native = NativeRowset::load_with_budget(
        &client.join(&table.receipt.path),
        id,
        &table.receipt.sha256,
        strings,
        native_limits(),
        NativeMemoryLimits {
            decode_bytes: budget,
            columns: table.columns.len(),
            column_name_bytes: table
                .columns
                .iter()
                .map(|c| c.name.len())
                .max()
                .unwrap_or(0),
        },
    )
    .with_context(|| format!("native source validation failed for bulk {id}"))?;
    ensure!(
        native.source().bytes as u64 == table.receipt.bytes
            && native.source().rows as u64 == table.rows
            && native.source().string_table_sha256 == table.receipt.string_table_sha256,
        "native source receipt differs for bulk {id}"
    );
    ensure!(
        native.columns().len() == table.columns.len(),
        "native column count differs for bulk {id}"
    );
    for (column, expected) in native.columns().iter().zip(&table.columns) {
        ensure!(
            column.name == expected.name && Some(column.db_type) == expected.db_type,
            "native column descriptor differs for bulk {id}"
        );
    }
    let mut rows = native.normalized_rows()?;
    let mut native_error = None;
    let compared = snapshot.visit_rows(&table.source_name, |ordinal, actual| {
        let expected = match rows.next() {
            Some(Ok(row)) => row,
            Some(Err(error)) => {
                native_error = Some(error);
                return Err(StorageError::Invalid("native row normalization failed"));
            }
            None => return Err(StorageError::Invalid("published table has extra rows")),
        };
        if expected.ordinal as u64 != ordinal || expected.cells.len() != actual.len() {
            return Err(StorageError::Invalid(
                "published row ordinal or width differs",
            ));
        }
        for (column, expected) in expected.cells.iter().enumerate() {
            if !same_cell(*expected, actual.cell(column)?) {
                return Err(StorageError::Invalid(
                    "published typed cell differs from native source",
                ));
            }
        }
        Ok(())
    });
    if let Some(error) = native_error {
        return Err(error).with_context(|| format!("normalizing bulk {id}"));
    }
    compared.with_context(|| format!("ordered authority comparison failed for bulk {id}"))?;
    ensure!(
        rows.next().is_none(),
        "published table is missing rows from bulk {id}"
    );
    drop(rows);
    Ok(native)
}

fn same_cell(expected: NormalizedCell<'_>, actual: NormalizedCell<'_>) -> bool {
    match (expected, actual) {
        // SQLite can canonicalize negative zero. Equality must not certify a
        // source bit pattern that differs from the published authority.
        (NormalizedCell::Real(a), NormalizedCell::Real(b)) => a.to_bits() == b.to_bits(),
        (a, b) => a == b,
    }
}

fn map_digest(path: &Path, bytes: u64, expected: &str) -> Result<()> {
    ensure!(
        bytes > 0 && bytes <= 256 * 1024 * 1024,
        "invalid map source byte limit"
    );
    let mut file = File::open(path)?;
    ensure!(
        file.metadata()?.is_file() && file.metadata()?.len() == bytes,
        "map source size changed"
    );
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 65536];
    let mut seen = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        seen = seen
            .checked_add(n as u64)
            .context("map byte count overflow")?;
        ensure!(seen <= bytes, "map source grew while hashing");
        digest.update(&buffer[..n]);
    }
    ensure!(
        seen == bytes
            && file.metadata()?.len() == bytes
            && base16ct::lower::encode_string(&digest.finalize()) == expected,
        "map source digest changed"
    );
    Ok(())
}
fn quote_map(name: &str) -> Result<String> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "invalid map source identifier"
    );
    Ok(format!("\"{name}\""))
}
fn compare_map_authority(snapshot: &StaticSnapshot, path: &Path) -> Result<()> {
    use rusqlite::{Connection, OpenFlags};
    let names = ["npcStations", "celestials"];
    let tables = names
        .iter()
        .map(|name| {
            snapshot
                .tables()
                .iter()
                .find(|table| table.source_name == *name)
                .context("published map table missing")
        })
        .collect::<Result<Vec<_>>>()?;
    let receipt = &tables[0].receipt;
    ensure!(
        receipt.path == "bulkdata/mapbulk.db" && tables.iter().all(|t| t.receipt == *receipt),
        "map source receipts disagree"
    );
    map_digest(path, receipt.bytes, &receipt.sha256)?;
    let original = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    original.busy_timeout(std::time::Duration::from_secs(5))?;
    let journal: String = original.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    ensure!(
        journal.eq_ignore_ascii_case("delete"),
        "map source requires a quiescent rollback-journal database"
    );
    original.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; BEGIN")?;
    for table in tables {
        let kind: String = original.query_row(
            "SELECT type FROM sqlite_schema WHERE name=?1",
            [&table.source_name],
            |row| row.get(0),
        )?;
        ensure!(kind == "table", "map source is not a table");
        let metadata = original
            .prepare("SELECT name,type FROM pragma_table_info(?1)")?
            .query_map([&table.source_name], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            metadata.len() == table.columns.len(),
            "map source descriptor width differs from authority"
        );
        for ((name, kind), column) in metadata.iter().zip(&table.columns) {
            ensure!(
                name == &column.name && column.matches_declaration(kind)?,
                "map source descriptor differs from authority"
            );
        }
        // Reject a source that shadows the rowid alias; native map tables have
        // INTEGER PRIMARY KEY identities and otherwise ordinary visible columns.
        let rowid = ["rowid", "_rowid_", "oid"]
            .iter()
            .find(|alias| {
                !metadata
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(alias))
            })
            .context("map source shadows row order")?;
        let columns = table
            .columns
            .iter()
            .map(|c| quote_map(&c.name))
            .collect::<Result<Vec<_>>>()?
            .join(",");
        let mut statement = original.prepare(&format!(
            "SELECT {columns} FROM {} ORDER BY {}",
            quote_map(&table.source_name)?,
            quote_map(rowid)?
        ))?;
        let mut rows = statement.query([])?;
        let mut count = 0u64;
        snapshot.visit_rows(&table.source_name, |ordinal, actual| {
            let expected = rows
                .next()?
                .ok_or(StorageError::Invalid("published map has extra rows"))?;
            if ordinal != count || actual.len() != table.columns.len() {
                return Err(StorageError::Invalid("map row width or order differs"));
            }
            for i in 0..actual.len() {
                let expected = expected.get_ref(i)?;
                let size = match expected {
                    NormalizedCell::Blob(v) | NormalizedCell::Text(v) => v.len(),
                    _ => 8,
                };
                if size > 16 * 1024 * 1024 || !same_cell(expected, actual.cell(i)?) {
                    return Err(StorageError::Invalid("map source typed cell differs"));
                }
            }
            count += 1;
            Ok(())
        })?;
        ensure!(
            rows.next()?.is_none() && count == table.rows,
            "map source has extra rows"
        );
    }
    map_digest(path, receipt.bytes, &receipt.sha256)?;
    Ok(())
}

#[cfg(all(test, feature = "publish"))]
pub(crate) mod tests {
    use super::*;
    use crucysian_domain::compatibility::EXPECTED_CACHE_FILENAMES;
    use crucysian_protocol::{Graph, Value as Node, decode, encode_legacy};
    use rusqlite::Connection;
    use sha2::{Digest, Sha256};
    use std::fs;

    fn hash(bytes: &[u8]) -> String {
        base16ct::lower::encode_string(&Sha256::digest(bytes))
    }

    fn native_fixture(value: u8, empty: bool) -> Result<Vec<u8>> {
        let mut nodes = vec![
            Node::Global(b"blue.DBRowDescriptor".to_vec()),
            Node::Bytes(b"value".to_vec()),
            Node::Int(3),
            Node::Tuple(vec![1, 2]),
            Node::Tuple(vec![3]),
            Node::Tuple(vec![4]),
            Node::Tuple(vec![0, 5]),
            Node::Reduce {
                data: 6,
                list: vec![],
                dict: vec![],
            },
            Node::Global(b"dbutil.CRowset".to_vec()),
            Node::Tuple(vec![8]),
            Node::Bytes(b"header".to_vec()),
            Node::Dict(vec![(10, 7)]),
            Node::Tuple(vec![9, 11]),
            Node::DbRow {
                descriptor: 7,
                packed: vec![7, value],
                objects: vec![],
            },
            Node::NewObj {
                data: 12,
                list: vec![13],
                dict: vec![],
            },
        ];
        if empty {
            nodes.remove(13);
            if let Node::NewObj { list, .. } = &mut nodes[13] {
                list.clear();
            }
        }
        Ok(encode_legacy(
            &Graph {
                root: if empty { 13 } else { 14 },
                nodes,
            },
            Limits::default(),
        )?)
    }

    /// Synthetic native-format rows and an independently published SQLite
    /// authority; this fixture contains no client binaries or client data.
    pub(crate) fn fixture(
        root: &Path,
    ) -> Result<(Storage, PathBuf, PathBuf, Value, VerifiedBulkPublication)> {
        fixture_inner(root, false)
    }
    pub(crate) fn fixture_with_empty(
        root: &Path,
    ) -> Result<(Storage, PathBuf, PathBuf, Value, VerifiedBulkPublication)> {
        fixture_inner(root, true)
    }
    fn fixture_inner(
        root: &Path,
        empty_first: bool,
    ) -> Result<(Storage, PathBuf, PathBuf, Value, VerifiedBulkPublication)> {
        let client = root.join("client");
        let bundle = root.join("bundle");
        fs::create_dir_all(client.join("bin"))?;
        fs::create_dir_all(client.join("bulkdata"))?;
        fs::create_dir_all(&bundle)?;
        fs::write(client.join("bin/blue.dll"), b"fixture")?;
        fs::write(client.join("bulkdata/mapbulk.db"), b"map fixture")?;
        let version = Graph {
            root: 4,
            nodes: vec![
                Node::Bytes(b"changeID".to_vec()),
                Node::Int(42),
                Node::Bytes(b"branch".to_vec()),
                Node::Int(3),
                Node::Dict(vec![(0, 1), (2, 3)]),
            ],
        };
        fs::write(
            client.join("bulkdata/version"),
            encode_legacy(&version, Limits::default())?,
        )?;
        let strings: Vec<Vec<u8>> = (0..195)
            .map(|i| format!("entry-{i}").into_bytes())
            .collect();
        let mut sh = Sha256::new();
        for s in &strings {
            sh.update((s.len() as u64).to_le_bytes());
            sh.update(s);
        }
        let string_hash = base16ct::lower::encode_string(&sh.finalize());
        let mut sources = vec![json!({"path":"bulkdata/mapbulk.db", "bytes":11,
            "sha256":hash(b"map fixture"), "table":null, "rows":null, "columns":[], "error":null})];
        let mut verified = Vec::new();
        let conn = Connection::open(bundle.join("static.sqlite"))?;
        conn.execute_batch("CREATE TABLE npcStations(id INTEGER); CREATE TABLE celestials(id INTEGER); INSERT INTO npcStations VALUES(1); INSERT INTO celestials VALUES(2);")?;
        for (i, name) in EXPECTED_CACHE_FILENAMES.iter().enumerate() {
            let id: u64 = name.trim_end_matches(".cache2").parse()?;
            let empty = empty_first && i == 0;
            let data = native_fixture((i % 100) as u8, empty)?;
            let sha256 = hash(&data);
            fs::write(client.join("bulkdata").join(name), &data)?;
            conn.execute_batch(&format!("CREATE TABLE cache_{id}(value INTEGER);"))?;
            if !empty {
                conn.execute_batch(&format!("INSERT INTO cache_{id} VALUES({});", i % 100))?;
            }
            sources.push(json!({"path":format!("bulkdata/{name}"), "bytes":data.len(), "sha256":sha256,
                "table":format!("cache_{id}"), "rows":usize::from(!empty), "columns":[{"name":"value", "db_type":3}], "error":null}));
            verified.push(VerifiedSource {
                id,
                sha256,
                rows: u64::from(!empty),
                bytes: data.len() as u64,
            });
        }
        drop(conn);
        let mut h = Sha256::new();
        h.update(b"crucysian-static-v1\0");
        h.update(string_hash.as_bytes());
        for source in &sources {
            let path = source["path"].as_str().unwrap();
            h.update((path.len() as u64).to_le_bytes());
            h.update(path.as_bytes());
            h.update(source["sha256"].as_str().unwrap().as_bytes());
        }
        let manifest = json!({"format_version":1,"build":360229,"complete":true,
            "sqlite_sha256":hash(&fs::read(bundle.join("static.sqlite"))?),
            "blue_sha256":hash(b"fixture"),"generation_sha256":base16ct::lower::encode_string(&h.finalize()),
            "string_table_sha256":string_hash,"mapping_verified":true,"cache_set_verified":true,
            "cache_set_sha256":EXPECTED_CACHE_SET_SHA256,"sources":sources,
            "map_tables":[{"name":"npcStations","rows":1},{"name":"celestials","rows":1}]});
        fs::write(
            bundle.join("static-inventory.json"),
            serde_json::to_vec(&manifest)?,
        )?;
        let storage = Storage::open(root.join("authority.sqlite"), 2)?;
        let publication = storage.publish_static_database(&client, &bundle, 0, 1)?;
        let profile = Arc::new(ClientProfile {
            format: crucysian_tools::client_profile::CLIENT_PROFILE_FORMAT,
            build: crucysian_domain::compatibility::TARGET_BUILD,
            version: "fixture".into(),
            codename: "fixture".into(),
            region: "fixture".into(),
            crypto_pack: crucysian_domain::compatibility::TARGET_CRYPTO_PACK.into(),
            static_generation: 1,
            static_manifest_sha256: publication.manifest_sha256.clone(),
            marshal_strings: strings
                .iter()
                .map(|s| String::from_utf8(s.clone()))
                .collect::<Result<_, _>>()?,
            bloodline_constants: BloodlineConstants::new(
                vec![(1, 1373)],
                hash(b"fixture"),
                hash(b"fixture"),
                hash(b"fixture"),
                hash(b"fixture"),
            ),
        });
        let proof = VerifiedBulkPublication {
            generation: 1,
            manifest_sha256: publication.manifest_sha256,
            sources: verified,
            rows: if empty_first { 82 } else { 83 },
            elapsed_ms: 0,
            storage: storage.clone(),
            client: client.clone(),
            profile,
            strings,
        };
        Ok((storage, client, bundle, manifest, proof))
    }

    #[test]
    fn lease_pins_authority_schema_and_rows_and_rejects_changed_sources() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (storage, client, bundle, mut manifest, proof) = fixture(dir.path())?;
        let first = proof.sources[0].id;
        let second = proof.sources[1].id;
        // A separate database with the same receipt must not be substituted for
        // the authority captured by the proof.
        let other = Storage::open(dir.path().join("other.sqlite"), 2)?;
        let other_receipt = other.publish_static_database(&client, &bundle, 0, 1)?;
        assert_eq!(other_receipt.manifest_sha256, proof.manifest_sha256);
        let mut lease = proof.open_transfer_lease()?;
        lease.verify_source_files()?;
        let error = lease
            .encode_fragment(first, 0..1, 0, Limits::default())
            .unwrap_err();
        assert!(error.to_string().contains("fragment range exceeds"));
        assert!(
            lease.loaded.is_none(),
            "reject before loading or copying a graph"
        );
        let original = lease.encode_fragment(first, 0..1, 1, Limits::default())?;
        assert!(decode(&original, Limits::default()).is_ok());
        let first_path = client.join(format!("bulkdata/{first}.cache2"));
        let original_source = fs::read(&first_path)?;
        fs::write(&first_path, b"changed")?;
        assert!(lease.verify_source_files().is_err());
        // A cached graph remains the already-verified immutable source even if
        // the file later changes. It is rechecked before the next load.
        assert_eq!(
            lease.encode_fragment(first, 0..1, 1, Limits::default())?,
            original
        );
        fs::write(&first_path, original_source)?;
        assert!(
            lease
                .encode_fragment(first, 0..2, 1, Limits::default())
                .is_err()
        );
        assert!(
            lease
                .encode_fragment(u64::MAX, 0..1, 1, Limits::default())
                .is_err()
        );
        assert!(
            lease
                .encode_fragment(
                    first,
                    0..1,
                    1,
                    Limits {
                        bytes: 10,
                        ..Limits::default()
                    }
                )
                .is_err()
        );

        // Publish a new schema and different cell after the old read was pinned.
        let db = bundle.join("static.sqlite");
        let conn = Connection::open(&db)?;
        conn.execute_batch(&format!("ALTER TABLE cache_{second} ADD COLUMN extra INTEGER; UPDATE cache_{second} SET value=999,extra=1;"))?;
        drop(conn);
        let receipt = manifest["sources"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|s| s["table"].as_str() == Some(format!("cache_{second}").as_str()))
            .unwrap();
        receipt["columns"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"extra","db_type":3}));
        manifest["sqlite_sha256"] = json!(hash(&fs::read(&db)?));
        fs::write(
            bundle.join("static-inventory.json"),
            serde_json::to_vec(&manifest)?,
        )?;
        storage.publish_static_database(&client, &bundle, 1, 2)?;
        assert_eq!(other.published_static()?.unwrap().generation, 1);
        assert!(proof.open_transfer_lease().is_err());
        assert_eq!(lease.generation(), 1);
        // This comparison would fail against the new schema and values.
        let second_bytes = lease.encode_fragment(second, 0..1, 1, Limits::default())?;
        assert!(decode(&second_bytes, Limits::default()).is_ok());
        fs::write(client.join(format!("bulkdata/{first}.cache2")), b"changed")?;
        assert!(
            lease
                .encode_fragment(first, 0..1, 1, Limits::default())
                .is_err()
        );
        drop(lease);
        drop(proof);
        storage.shutdown()?;
        other.shutdown()?;
        Ok(())
    }

    #[test]
    fn original_map_comparison_checks_hash_cells_and_extra_rows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (storage, client, bundle, mut manifest, mut proof) = fixture(dir.path())?;
        let path = client.join("bulkdata/mapbulk.db");
        // This replaces only an owned 11-byte synthetic placeholder, never a
        // user client. The intentionally different INT spelling must normalize.
        fs::remove_file(&path)?;
        let original = Connection::open(&path)?;
        original.execute_batch("CREATE TABLE npcStations(id INT); CREATE TABLE celestials(id INTEGER); INSERT INTO npcStations VALUES(1); INSERT INTO celestials VALUES(2);")?;
        drop(original);
        let publish = |manifest: &mut Value,
                       proof: &mut VerifiedBulkPublication,
                       generation: u64|
         -> Result<()> {
            let bytes = fs::read(&path)?;
            manifest["sources"][0]["bytes"] = json!(bytes.len());
            manifest["sources"][0]["sha256"] = json!(hash(&bytes));
            let mut digest = Sha256::new();
            digest.update(b"crucysian-static-v1\0");
            digest.update(manifest["string_table_sha256"].as_str().unwrap().as_bytes());
            for source in manifest["sources"].as_array().unwrap() {
                let name = source["path"].as_str().unwrap();
                digest.update((name.len() as u64).to_le_bytes());
                digest.update(name.as_bytes());
                digest.update(source["sha256"].as_str().unwrap().as_bytes());
            }
            manifest["generation_sha256"] =
                json!(base16ct::lower::encode_string(&digest.finalize()));
            fs::write(
                bundle.join("static-inventory.json"),
                serde_json::to_vec(manifest)?,
            )?;
            let published =
                storage.publish_static_database(&client, &bundle, generation - 1, generation)?;
            proof.generation = generation;
            proof.manifest_sha256 = published.manifest_sha256;
            Ok(())
        };
        publish(&mut manifest, &mut proof, 2)?;
        drop(proof.open_verified_map_snapshot()?);
        let original_bytes = fs::read(&path)?;
        fs::write(&path, b"changed owned map")?;
        assert!(proof.open_verified_map_snapshot().is_err());
        fs::write(&path, original_bytes)?;
        let original = Connection::open(&path)?;
        original.execute("UPDATE celestials SET id=3", [])?;
        drop(original);
        // The source receipt is now valid, but the publication still has 2.
        publish(&mut manifest, &mut proof, 3)?;
        assert!(proof.open_verified_map_snapshot().is_err());
        let original = Connection::open(&path)?;
        original.execute_batch("UPDATE celestials SET id=2; INSERT INTO celestials VALUES(3)")?;
        drop(original);
        publish(&mut manifest, &mut proof, 4)?;
        assert!(proof.open_verified_map_snapshot().is_err());
        drop(proof);
        storage.shutdown()?;
        Ok(())
    }
}

#[cfg(test)]
mod cell_tests {
    use super::*;

    #[test]
    fn typed_comparison_preserves_float_bits_and_storage_classes() {
        assert!(!same_cell(
            NormalizedCell::Real(-0.0),
            NormalizedCell::Real(0.0)
        ));
        assert!(same_cell(
            NormalizedCell::Real(-0.0),
            NormalizedCell::Real(-0.0)
        ));
        assert!(!same_cell(
            NormalizedCell::Integer(1),
            NormalizedCell::Real(1.0)
        ));
        assert!(!same_cell(
            NormalizedCell::Text(b"a"),
            NormalizedCell::Blob(b"a")
        ));
        assert!(same_cell(NormalizedCell::Null, NormalizedCell::Null));
    }
}

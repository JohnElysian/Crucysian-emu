//! Read-only generation-pinned static publication snapshots.
//! All operations here block and must run outside async and simulation threads.
use super::{Error, PublishedStatic, Result, Shared, Storage, static_import};
use rusqlite::{Connection, OpenFlags, Row, types::ValueRef};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};

#[derive(Debug, Clone, Copy)]
pub struct SnapshotLimits {
    pub tables: usize,
    pub columns: usize,
    pub rows_per_table: u64,
    pub cell_bytes: usize,
    pub row_bytes: usize,
}
impl Default for SnapshotLimits {
    fn default() -> Self {
        Self {
            tables: 85,
            columns: 256,
            rows_per_table: 1_000_000_000,
            cell_bytes: 16 * 1024 * 1024,
            row_bytes: 32 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceReceipt {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
    pub string_table_sha256: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotColumn {
    pub name: String,
    pub sqlite_type: String,
    /// Native DBTYPE exists for published cache tables; map tables use SQLite schema.
    pub db_type: Option<i64>,
}
impl SnapshotColumn {
    /// Use the publication's supported declaration normalization (including
    /// INT/INTEGER equivalence), without accepting unrelated SQLite affinities.
    pub fn matches_declaration(&self, declaration: &str) -> Result<bool> {
        Ok(static_import::normalized_type(&self.sqlite_type)?
            == static_import::normalized_type(declaration)?)
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotTable {
    pub source_name: String,
    pub rows: u64,
    pub receipt: SourceReceipt,
    pub columns: Vec<SnapshotColumn>,
    table_name: String,
    rowid_alias: &'static str,
}

/// A row borrowed only for the duration of the visitor call. Indexes refer to
/// `SnapshotTable::columns`; text/blob contents borrow SQLite's current row.
pub struct SnapshotRow<'a> {
    row: &'a Row<'a>,
    columns: usize,
}
impl SnapshotRow<'_> {
    pub fn len(&self) -> usize {
        self.columns
    }
    pub fn is_empty(&self) -> bool {
        self.columns == 0
    }
    pub fn cell(&self, index: usize) -> Result<ValueRef<'_>> {
        if index >= self.columns {
            return Err(Error::Invalid("static column index"));
        }
        Ok(self.row.get_ref(index)?)
    }
}

/// One SQLite read transaction pins the receipt, schema and rows to a single
/// WAL generation. Drop snapshots before requesting a full checkpoint/shutdown.
pub struct StaticSnapshot {
    conn: Connection,
    publication: PublishedStatic,
    tables: Vec<SnapshotTable>,
    limits: SnapshotLimits,
    // Prevent implicit final-handle shutdown while this reader exists. An
    // explicit Storage::shutdown still stops the writer and releases its lock;
    // drop readers before explicit shutdown or a full checkpoint.
    _owner: Arc<Shared>,
}

impl Storage {
    pub fn open_static_snapshot(
        &self,
        expected_generation: u64,
        expected_manifest_sha256: &str,
        limits: SnapshotLimits,
    ) -> Result<StaticSnapshot> {
        if expected_generation == 0
            || expected_manifest_sha256.len() != 64
            || !expected_manifest_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Error::Invalid("invalid expected static identity"));
        }
        if limits.tables == 0
            || limits.columns == 0
            || limits.cell_bytes == 0
            || limits.row_bytes == 0
        {
            return Err(Error::Invalid("invalid static snapshot limits"));
        }
        // Serialize opening against shutdown until the read transaction is pinned.
        let state = self
            .shared
            .lifecycle
            .lock()
            .map_err(|_| Error::WorkerStopped)?;
        if state.sender.is_none() {
            return Err(Error::WorkerStopped);
        }
        let conn =
            Connection::open_with_flags(&self.shared.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; BEGIN")?;
        let publication = static_import::read_published(&conn)?.ok_or(Error::NotFound)?;
        if publication.generation != expected_generation
            || publication.manifest_sha256 != expected_manifest_sha256
        {
            return Err(Error::Conflict("static publication changed"));
        }
        let current: i64 = conn.prepare_cached("SELECT generation FROM static_generation WHERE singleton=1")?.query_row([],
            |r| r.get(0),
        )?;
        if u64::try_from(current).ok() != Some(publication.generation) {
            return Err(Error::Integrity(
                "static generation receipt mismatch".into(),
            ));
        }
        if publication.manifest_json.len() > 8 * 1024 * 1024
            || base16ct::lower::encode_string(&Sha256::digest(publication.manifest_json.as_bytes()))
                != publication.manifest_sha256
        {
            return Err(Error::Integrity("static manifest digest mismatch".into()));
        }
        let manifest: static_import::Manifest = serde_json::from_str(&publication.manifest_json)?;
        static_import::validate_snapshot_manifest(&manifest)?;
        if manifest.sqlite_sha256 != publication.sqlite_sha256
            || publication.tables.len() > limits.tables
        {
            return Err(Error::Integrity(
                "static publication metadata mismatch".into(),
            ));
        }
        let mut tables = Vec::with_capacity(publication.tables.len());
        for registered in &publication.tables {
            if !static_import::valid_table(&registered.source_name)
                || registered.table_name != format!("static_{}", registered.source_name)
                || registered.rows > limits.rows_per_table
            {
                return Err(Error::Integrity("invalid static table registry".into()));
            }
            let source = manifest
                .sources
                .iter()
                .find(|source| source.table.as_deref() == Some(registered.source_name.as_str()))
                .or_else(|| {
                    manifest
                        .map_tables
                        .iter()
                        .any(|map| map.name == registered.source_name)
                        .then(|| {
                            manifest
                                .sources
                                .iter()
                                .find(|source| source.path == "bulkdata/mapbulk.db")
                        })
                        .flatten()
                })
                .ok_or_else(|| Error::Integrity("static table receipt missing".into()))?;
            let expected_rows = source
                .rows
                .or_else(|| {
                    manifest
                        .map_tables
                        .iter()
                        .find(|map| map.name == registered.source_name)
                        .map(|map| map.rows)
                })
                .ok_or_else(|| Error::Integrity("static table row receipt missing".into()))?;
            if expected_rows != registered.rows {
                return Err(Error::Integrity("static row receipt mismatch".into()));
            }
            let mut statement =
                conn.prepare_cached("SELECT name,type,hidden FROM pragma_table_xinfo(?1) ORDER BY cid")?;
            let mut rows = statement.query([&registered.table_name])?;
            let mut columns = Vec::new();
            while let Some(row) = rows.next()? {
                let name: String = row.get(0)?;
                let declaration: String = row.get(1)?;
                let hidden: i64 = row.get(2)?;
                if hidden != 0 || columns.len() >= limits.columns {
                    return Err(Error::Invalid("invalid static columns"));
                }
                static_import::quote(&name)?;
                let sqlite_type = static_import::normalized_type(&declaration)?.to_owned();
                let db_type = if source.table.is_some() {
                    let original = source
                        .columns
                        .get(columns.len())
                        .ok_or(Error::Invalid("static column count mismatch"))?;
                    if original.name != name
                        || static_import::sql_type(original.db_type)? != sqlite_type
                    {
                        return Err(Error::Invalid("static column receipt mismatch"));
                    }
                    Some(original.db_type)
                } else {
                    None
                };
                columns.push(SnapshotColumn {
                    name,
                    sqlite_type,
                    db_type,
                });
            }
            if columns.is_empty()
                || (source.table.is_some() && columns.len() != source.columns.len())
            {
                return Err(Error::Invalid("static column count mismatch"));
            }
            let names = columns
                .iter()
                .map(|column| column.name.clone())
                .collect::<Vec<_>>();
            let rowid_alias = static_import::rowid_alias(&conn, &registered.table_name, &names)?;
            tables.push(SnapshotTable {
                source_name: registered.source_name.clone(),
                rows: registered.rows,
                receipt: SourceReceipt {
                    path: source.path.clone(),
                    sha256: source.sha256.clone(),
                    bytes: source.bytes,
                    string_table_sha256: manifest.string_table_sha256.clone(),
                },
                columns,
                table_name: registered.table_name.clone(),
                rowid_alias,
            });
        }
        if tables.len() != manifest.sources.len() + manifest.map_tables.len() - 1 {
            return Err(Error::Integrity("incomplete static registry".into()));
        }
        drop(state);
        Ok(StaticSnapshot {
            conn,
            publication,
            tables,
            limits,
            _owner: Arc::clone(&self.shared),
        })
    }
}
impl StaticSnapshot {
    pub fn publication(&self) -> &PublishedStatic {
        &self.publication
    }
    pub fn tables(&self) -> &[SnapshotTable] {
        &self.tables
    }
    /// Visit rows in ascending unshadowed rowid order. The callback must not
    /// publish side effects until the method returns successfully: a later row
    /// or final receipt count can still reveal corruption.
    pub fn visit_rows<F>(&self, source_name: &str, mut visit: F) -> Result<()>
    where
        F: FnMut(u64, SnapshotRow<'_>) -> Result<()>,
    {
        let table = self
            .tables
            .iter()
            .find(|table| table.source_name == source_name)
            .ok_or(Error::NotFound)?;
        let names = table
            .columns
            .iter()
            .map(|column| static_import::quote(&column.name))
            .collect::<Result<Vec<_>>>()?
            .join(",");
        let sql = format!(
            "SELECT {names} FROM {} ORDER BY {}",
            static_import::quote(&table.table_name)?,
            static_import::quote(table.rowid_alias)?
        );
        let mut statement = self.conn.prepare(&sql)?;
        let mut rows = statement.query([])?;
        let mut ordinal = 0u64;
        while let Some(row) = rows.next()? {
            if ordinal >= table.rows || ordinal >= self.limits.rows_per_table {
                return Err(Error::Integrity("static row count exceeds receipt".into()));
            }
            let mut row_bytes = 0usize;
            for i in 0..table.columns.len() {
                let cell = row.get_ref(i)?;
                let size = match cell {
                    ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes.len(),
                    _ => 8,
                };
                if size > self.limits.cell_bytes {
                    return Err(Error::Invalid("static cell exceeds snapshot limit"));
                }
                row_bytes = row_bytes
                    .checked_add(size)
                    .ok_or(Error::Invalid("static row exceeds snapshot limit"))?;
                if row_bytes > self.limits.row_bytes {
                    return Err(Error::Invalid("static row exceeds snapshot limit"));
                }
            }
            visit(
                ordinal,
                SnapshotRow {
                    row,
                    columns: table.columns.len(),
                },
            )?;
            ordinal += 1;
        }
        if ordinal != table.rows {
            return Err(Error::Integrity(
                "static row count differs from receipt".into(),
            ));
        }
        Ok(())
    }
}

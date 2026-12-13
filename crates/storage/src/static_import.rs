//! The published universe's static data as stored: its manifest, the registry of
//! published tables, and the checks every reader of them shares.
use super::*;
use crucysian_domain::compatibility::{
    EXPECTED_CACHE_SET_SHA256, TARGET_BUILD, cache_set_sha256, is_sha256_hex,
};
use rusqlite::Transaction;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

pub(super) const MAX_MANIFEST: u64 = 8 * 1024 * 1024;
pub(super) const MAX_COLUMNS: usize = 256;
#[derive(Deserialize)]
pub(super) struct Manifest {
    pub(super) format_version: u32,
    pub(super) build: u32,
    pub(super) complete: bool,
    pub(super) sqlite_sha256: String,
    pub(super) blue_sha256: String,
    pub(super) generation_sha256: String,
    pub(super) string_table_sha256: String,
    pub(super) mapping_verified: bool,
    // Missing fields identify older stored receipts. Explicit null is not absence.
    #[serde(default, deserialize_with = "present_value")]
    pub(super) cache_set_sha256: Option<String>,
    #[serde(default, deserialize_with = "present_value")]
    pub(super) cache_set_verified: Option<bool>,
    pub(super) sources: Vec<Source>,
    pub(super) map_tables: Vec<MapTable>,
}
fn present_value<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}
#[derive(Deserialize)]
pub(super) struct Source {
    pub(super) path: String,
    pub(super) bytes: u64,
    pub(super) sha256: String,
    pub(super) table: Option<String>,
    pub(super) rows: Option<u64>,
    pub(super) columns: Vec<Column>,
    pub(super) error: Option<String>,
}
#[derive(Deserialize)]
pub(super) struct Column {
    pub(super) name: String,
    pub(super) db_type: i64,
}
#[derive(Deserialize)]
pub(super) struct MapTable {
    pub(super) name: String,
    pub(super) rows: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedTable {
    pub source_name: String,
    pub table_name: String,
    pub rows: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedStatic {
    pub generation: u64,
    pub sqlite_sha256: String,
    pub manifest_sha256: String,
    pub manifest_json: String,
    pub tables: Vec<PublishedTable>,
}
impl PublishedStatic {
    /// The marshal string table digest the stored manifest records.
    pub fn string_table_sha256(&self) -> Result<String> {
        let manifest: Manifest = serde_json::from_str(&self.manifest_json)?;
        Ok(manifest.string_table_sha256)
    }
}
pub(super) fn quote(name: &str) -> Result<String> {
    if name.is_empty() || name.len() > 256 || name.contains('\0') {
        return Err(Error::Invalid("invalid SQLite identifier"));
    }
    Ok(format!("\"{}\"", name.replace('"', "\"\"")))
}
pub(super) fn sql_type(db_type: i64) -> Result<&'static str> {
    match db_type {
        4 | 5 => Ok("REAL"),
        128 => Ok("BLOB"),
        129 | 130 => Ok("TEXT"),
        2 | 3 | 6 | 11 | 16 | 17 | 18 | 19 | 20 | 21 | 64 => Ok("INTEGER"),
        _ => Err(Error::Invalid("unsupported DBRow type")),
    }
}
pub(super) fn normalized_type(t: &str) -> Result<&'static str> {
    match t.trim().to_ascii_uppercase().as_str() {
        "INTEGER" | "INT" => Ok("INTEGER"),
        "REAL" => Ok("REAL"),
        "TEXT" => Ok("TEXT"),
        "BLOB" => Ok("BLOB"),
        _ => Err(Error::Invalid("unsupported source column declaration")),
    }
}
pub(super) fn valid_table(name: &str) -> bool {
    name == "npcStations"
        || name == "celestials"
        || name.strip_prefix("cache_").is_some_and(|id| {
            !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
        })
}
/// Return an unshadowed SQLite rowid alias only for an ordinary rowid table.
pub(super) fn rowid_alias(
    conn: &Connection,
    table: &str,
    names: &[String],
) -> Result<&'static str> {
    let metadata: Option<(String, i64)> = conn
        .prepare_cached("SELECT type,wr FROM pragma_table_list WHERE schema='main' AND name=?1")?
        .query_row([table], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    if !matches!(metadata, Some((ref kind, 0)) if kind == "table") {
        return Err(Error::Invalid(
            "static table is not an ordinary rowid table",
        ));
    }
    ["rowid", "_rowid_", "oid"]
        .into_iter()
        .find(|candidate| {
            !names
                .iter()
                .any(|name| name.eq_ignore_ascii_case(candidate))
        })
        .ok_or(Error::Invalid("all rowid aliases are shadowed"))
}
/// Older already-published receipts omitted both redundant set fields. All
/// source, schema, generation and independently recomputed filename checks stay
/// identical to those used for new publications.
pub(super) fn validate_snapshot_manifest(m: &Manifest) -> Result<()> {
    validate_manifest_with_legacy_receipt(m, true)
}
pub(super) fn validate_manifest_with_legacy_receipt(
    m: &Manifest,
    allow_legacy: bool,
) -> Result<()> {
    let cache_set_fields_valid = match (&m.cache_set_sha256, m.cache_set_verified) {
        (Some(hash), Some(true)) => hash == EXPECTED_CACHE_SET_SHA256,
        (None, None) => allow_legacy,
        _ => false,
    };
    if m.format_version != 1
        || m.build != TARGET_BUILD
        || !m.complete
        || !m.mapping_verified
        || !cache_set_fields_valid
        || !is_sha256_hex(&m.sqlite_sha256)
        || !is_sha256_hex(&m.blue_sha256)
        || !is_sha256_hex(&m.string_table_sha256)
        || !is_sha256_hex(&m.generation_sha256)
    {
        return Err(Error::Invalid("incomplete or unsupported static manifest"));
    }
    if m.sources.len() != 84 || m.map_tables.len() != 2 {
        return Err(Error::Invalid(
            "expected 83 cache receipts and one map receipt",
        ));
    }
    let mut paths = HashSet::new();
    let mut tables = HashSet::new();
    let mut cache_names = Vec::new();
    let mut cache_count = 0;
    let mut maps = 0;
    for s in &m.sources {
        if !is_sha256_hex(&s.sha256) || s.error.is_some() || !paths.insert(&s.path) {
            return Err(Error::Invalid("invalid or duplicate source receipt"));
        }
        let name = s
            .path
            .strip_prefix("bulkdata/")
            .ok_or(Error::Invalid("invalid source receipt path"))?;
        if name == "mapbulk.db" {
            maps += 1;
            if s.table.is_some() || s.rows.is_some() || !s.columns.is_empty() {
                return Err(Error::Invalid("invalid map receipt"));
            }
            continue;
        }
        let id = name
            .strip_suffix(".cache2")
            .filter(|id| !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit()))
            .ok_or(Error::Invalid("invalid cache receipt path"))?;
        cache_names.push(name);
        let table = format!("cache_{id}");
        if s.table.as_deref() != Some(&table)
            || s.rows.is_none()
            || s.columns.is_empty()
            || s.columns.len() > MAX_COLUMNS
            || !tables.insert(table)
        {
            return Err(Error::Invalid("invalid cache table receipt"));
        }
        let mut cols = HashSet::new();
        for c in &s.columns {
            quote(&c.name)?;
            sql_type(c.db_type)?;
            if !cols.insert(c.name.to_ascii_lowercase()) {
                return Err(Error::Invalid("duplicate source column"));
            }
        }
        cache_count += 1;
    }
    let mut generation = Sha256::new();
    generation.update(b"crucysian-static-v1\0");
    generation.update(m.string_table_sha256.as_bytes());
    for source in &m.sources {
        generation.update((source.path.len() as u64).to_le_bytes());
        generation.update(source.path.as_bytes());
        generation.update(source.sha256.as_bytes());
    }
    if base16ct::lower::encode_string(&generation.finalize()) != m.generation_sha256 {
        return Err(Error::Invalid("static source generation digest mismatch"));
    }
    if cache_count != 83 || maps != 1 || cache_set_sha256(cache_names) != EXPECTED_CACHE_SET_SHA256
    {
        return Err(Error::Invalid("incomplete cache receipts"));
    }
    let map_names: HashSet<&str> = m.map_tables.iter().map(|x| x.name.as_str()).collect();
    if map_names != HashSet::from(["npcStations", "celestials"]) {
        return Err(Error::Invalid("invalid map table receipts"));
    }
    Ok(())
}
/// Drops only tables recorded in our registry, never tables discovered by a wildcard.
pub(super) fn clear_published_tables(tx: &Transaction<'_>) -> Result<()> {
    // The guard refers to old static tables. Dropping it within this
    // transaction is safe: publication installs its replacement before commit.
    tx.execute_batch("DROP TRIGGER IF EXISTS protect_static_world_ids")?;
    let names = {
        let mut q = tx.prepare_cached("SELECT table_name FROM static_table_registry")?;
        let rows = q.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for name in names {
        let original = name
            .strip_prefix("static_")
            .filter(|v| valid_table(v))
            .ok_or(Error::Integrity(
                "invalid static table registry entry".into(),
            ))?;
        let _ = original;
        tx.execute(&format!("DROP TABLE {}", quote(&name)?), [])?;
    }
    tx.prepare_cached("DELETE FROM static_table_registry")?
        .execute([])?;
    tx.prepare_cached("DELETE FROM static_publication")?
        .execute([])?;
    Ok(())
}
pub(super) fn read_published(c: &Connection) -> Result<Option<PublishedStatic>> {
    let row: Option<(i64, String, String, Option<String>)> = c.prepare_cached("SELECT generation,sqlite_sha256,manifest_sha256,CASE WHEN length(CAST(manifest_json AS BLOB))<=?1 THEN manifest_json END FROM static_publication WHERE singleton=1")?.query_row([MAX_MANIFEST as i64], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))
    ).optional()?;
    let Some((generation, sqlite_sha256, manifest_sha256, manifest_json)) = row else {
        return Ok(None);
    };
    let manifest_json = manifest_json.ok_or(Error::Invalid("static manifest too large"))?;
    let generation = u64::try_from(generation)
        .map_err(|_| Error::Integrity("invalid static generation".into()))?;
    let mut q = c.prepare_cached(
        "SELECT source_name,table_name,row_count FROM static_table_registry ORDER BY source_name",
    )?;
    let mut rows = q.query([])?;
    let mut tables = Vec::new();
    while let Some(row) = rows.next()? {
        if tables.len() >= 4096 {
            return Err(Error::Invalid("too many static registry entries"));
        }
        let count: i64 = row.get(2)?;
        tables.push(PublishedTable {
            source_name: row.get(0)?,
            table_name: row.get(1)?,
            rows: u64::try_from(count)
                .map_err(|_| Error::Integrity("invalid static row count".into()))?,
        });
    }
    Ok(Some(PublishedStatic {
        generation,
        sqlite_sha256,
        manifest_sha256,
        manifest_json,
        tables,
    }))
}
impl Storage {
    /// Return persisted source receipt and table counts for the active published generation.
    pub fn published_static(&self) -> Result<Option<PublishedStatic>> {
        self.call(|c| read_published(c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_without_rowid_and_fully_shadowed_aliases() -> Result<()> {
        let c = Connection::open_in_memory()?;
        c.execute_batch("CREATE TABLE shadow(rowid INTEGER, _rowid_ INTEGER, oid INTEGER); CREATE TABLE nonrow(id INTEGER PRIMARY KEY) WITHOUT ROWID; CREATE TABLE onealias(rowid INTEGER, payload TEXT);")?;
        assert!(
            rowid_alias(
                &c,
                "shadow",
                &["rowid".into(), "_rowid_".into(), "oid".into()]
            )
            .is_err()
        );
        assert!(rowid_alias(&c, "nonrow", &["id".into()]).is_err());
        assert_eq!(
            rowid_alias(&c, "onealias", &["rowid".into(), "payload".into()])?,
            "_rowid_"
        );
        Ok(())
    }
}

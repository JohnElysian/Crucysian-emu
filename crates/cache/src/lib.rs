//! The client's own bulk caches (`bulkdata/*.cache2`): bounded decoding, CRowset
//! validation and the normalized SQLite values a published universe holds.
pub mod native_bulk;

use anyhow::{Context, Result, anyhow, bail};
use crucysian_protocol::{DbCell, DbColumn, Graph, Limits, Value, decode_with_budget};
use rusqlite::types::ValueRef;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, fs, io::Read, path::Path};

/// Most columns one rowset may declare.
const MAX_COLUMNS: usize = 256;

/// Lowercase hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    base16ct::lower::encode_string(&Sha256::digest(bytes))
}

#[derive(Serialize)]
pub struct StaticColumn {
    pub name: String,
    pub db_type: i64,
}

fn text_node(g: &Graph, id: usize, strings: &[String]) -> Result<String> {
    match g.nodes.get(id) {
        Some(Value::Bytes(b)) => Ok(std::str::from_utf8(b)?.to_owned()),
        Some(Value::Unicode(s)) => Ok(s.clone()),
        Some(Value::UnicodeUnits(_)) => {
            bail!("unpaired UTF-16 cannot represent a SQLite column name")
        }
        Some(Value::StringTable(i)) => strings
            .get(
                (*i as usize)
                    .checked_sub(1)
                    .ok_or_else(|| anyhow!("zero string-table index"))?,
            )
            .cloned()
            .ok_or_else(|| anyhow!("unknown string-table index {i}")),
        _ => bail!("not a string graph node"),
    }
}

/// One borrowed SQLite value, normalized exactly as a published universe stores it.
pub fn normalized_cell<'a>(
    g: &'a Graph,
    c: &DbCell,
    db_type: i64,
    strings: &'a [String],
) -> Result<ValueRef<'a>> {
    Ok(match c {
        DbCell::Null => ValueRef::Null,
        DbCell::Boolean(b) => ValueRef::Integer(i64::from(*b)),
        DbCell::Signed(i) | DbCell::Currency(i) => ValueRef::Integer(*i),
        DbCell::Unsigned(u) => {
            ValueRef::Integer(i64::try_from(*u).context("unsigned integer exceeds SQLite range")?)
        }
        DbCell::Float32(x) => {
            if !x.is_finite() {
                bail!("nonfinite float")
            };
            ValueRef::Real(*x as f64)
        }
        DbCell::Float64(x) => {
            if !x.is_finite() {
                bail!("nonfinite float")
            };
            ValueRef::Real(*x)
        }
        DbCell::Object(i) => match g.nodes.get(*i) {
            Some(Value::None) => ValueRef::Null,
            Some(Value::Bytes(b)) if db_type == 128 => ValueRef::Blob(b),
            Some(Value::Bytes(b)) if std::str::from_utf8(b).is_ok() => ValueRef::Text(b),
            Some(Value::Bytes(b)) => ValueRef::Blob(b),
            Some(Value::Unicode(s)) => ValueRef::Text(s.as_bytes()),
            Some(Value::UnicodeUnits(_)) => bail!("unpaired UTF-16 cannot represent SQLite text"),
            Some(Value::StringTable(index)) => {
                let i = (*index as usize)
                    .checked_sub(1)
                    .ok_or_else(|| anyhow!("zero string-table index"))?;
                let value = strings
                    .get(i)
                    .ok_or_else(|| anyhow!("unknown string-table index {index}"))?;
                ValueRef::Text(value.as_bytes())
            }
            Some(Value::Int(n)) => ValueRef::Integer(*n),
            Some(Value::Bool(v)) => ValueRef::Integer(i64::from(*v)),
            Some(other) => bail!("unsupported object cell {other:?}"),
            None => bail!("invalid object node"),
        },
    })
}

/// The marshal string table's digest: each entry's byte length (little-endian u64),
/// then its bytes, in table order.
pub fn string_table_hash(strings: &[String]) -> String {
    let mut h = Sha256::new();
    for value in strings {
        h.update((value.len() as u64).to_le_bytes());
        h.update(value.as_bytes());
    }
    base16ct::lower::encode_string(&h.finalize())
}

pub fn decode_cache_with_limits(
    path: &Path,
    max_source_bytes: usize,
    limits: Limits,
    expected_sha256: Option<&str>,
) -> Result<(usize, String, Graph)> {
    decode_cache_with_budget(path, max_source_bytes, limits, expected_sha256, usize::MAX)
}

/// Read one bounded cache file, check its hash when one is expected, and decode it.
/// Returns the byte count, the file's SHA-256 and the decoded graph.
pub fn decode_cache_with_budget(
    path: &Path,
    max_source_bytes: usize,
    limits: Limits,
    expected_sha256: Option<&str>,
    allocation_budget: usize,
) -> Result<(usize, String, Graph)> {
    let file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > max_source_bytes as u64 {
        bail!("bulk source is not a regular bounded file")
    }
    let mut blob = Vec::new();
    file.take(max_source_bytes as u64 + 1)
        .read_to_end(&mut blob)?;
    if blob.len() > max_source_bytes {
        bail!("bulk source exceeds byte limit")
    }
    let digest = sha256_hex(&blob);
    if expected_sha256.is_some_and(|expected| expected != digest) {
        bail!("bulk source hash mismatch")
    }
    let size = blob.len();
    let graph = decode_with_budget(&blob, limits, allocation_budget)?;
    Ok((size, digest, graph))
}

/// Validate the common CRowset root and return borrowed row IDs in source order.
pub fn validate_rowset<'a>(
    graph: &'a Graph,
    strings: &[String],
) -> Result<(usize, &'a [usize], usize)> {
    let (data, row_ids) = match graph.nodes.get(graph.root) {
        Some(Value::NewObj { data, list, dict }) if dict.is_empty() => (*data, list),
        _ => bail!("cache root is not the expected CRowset"),
    };
    let args = match graph.nodes.get(data) {
        Some(Value::Tuple(v)) if v.len() == 2 => v,
        _ => bail!("invalid CRowset arguments"),
    };
    let class = match graph.nodes.get(args[0]) {
        Some(Value::Tuple(v)) if v.len() == 1 => v[0],
        _ => bail!("invalid CRowset class"),
    };
    if !matches!(graph.nodes.get(class),Some(Value::Global(v)) if v==b"dbutil.CRowset") {
        bail!("unknown rowset class")
    }
    let header = match graph.nodes.get(args[1]) {
        Some(Value::Dict(v)) if v.len() == 1 => v,
        _ => bail!("invalid CRowset header"),
    };
    if text_node(graph, header[0].0, strings)? != "header" {
        bail!("missing CRowset header")
    }
    let descriptor = header[0].1;
    let all_rows = graph
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(i, v)| matches!(v, Value::DbRow { .. }).then_some(i));
    if !all_rows.eq(row_ids.iter().copied()) {
        bail!("rowset graph contains unexpected rows")
    }
    for row in row_ids {
        if !matches!(graph.nodes.get(*row),Some(Value::DbRow{descriptor:d,..}) if *d==descriptor) {
            bail!("row descriptor differs from header")
        }
    }
    Ok((data, row_ids, descriptor))
}

/// Name and type every column of a rowset descriptor; names are unique ignoring case.
pub fn validate_columns(
    graph: &Graph,
    schema: Vec<DbColumn>,
    strings: &[String],
) -> Result<Vec<StaticColumn>> {
    if schema.len() > MAX_COLUMNS {
        bail!("bulk schema exceeds column limit")
    }
    let mut seen = HashSet::new();
    let mut columns = Vec::new();
    for c in schema {
        let name = text_node(graph, c.name, strings)?;
        if name.is_empty() || !seen.insert(name.to_lowercase()) {
            bail!("empty or duplicate column name")
        };
        columns.push(StaticColumn {
            name,
            db_type: c.db_type,
        });
    }
    Ok(columns)
}

//! Immutable, hash-pinned native bulk rowsets for offline preparation.
//!
//! A matching source receipt is not proof that a SQLite publication contains
//! equivalent rows or preserves their order. The caller must establish that
//! separately before using these fragments as a response cache.
use crate::{
    StaticColumn, decode_cache_with_budget, normalized_cell, string_table_hash, validate_columns,
    validate_rowset,
};
use anyhow::{Result, bail, ensure};
use crucysian_protocol::{DbRowDecoder, Graph, Limits, NodeId, Value, encode_legacy_overlay};
pub use rusqlite::types::ValueRef as NormalizedCell;
use std::{ops::Range, path::Path, slice, sync::Arc};

/// Explicit offline budgets; hard ceilings prevent accidental unbounded reads.
#[derive(Clone, Copy, Debug)]
pub struct NativeLoadLimits {
    pub max_source_bytes: usize,
    pub decode: Limits,
    pub max_rows: usize,
}
#[derive(Clone, Copy)]
pub struct NativeMemoryLimits {
    pub decode_bytes: usize,
    pub columns: usize,
    pub column_name_bytes: usize,
}
impl NativeLoadLimits {
    fn validate(self) -> Result<()> {
        ensure!(
            (1..=32 * 1024 * 1024).contains(&self.max_source_bytes),
            "invalid native source byte budget"
        );
        ensure!(
            (1..=32 * 1024 * 1024).contains(&self.decode.bytes),
            "invalid decoded byte budget"
        );
        ensure!(
            (1..=5_000_000).contains(&self.decode.nodes),
            "invalid decoded node budget"
        );
        ensure!(
            (1..=128).contains(&self.decode.depth),
            "invalid decoded depth budget"
        );
        ensure!(
            (1..=2_000_000).contains(&self.decode.container_items),
            "invalid container budget"
        );
        ensure!(
            (1..=2_000_000).contains(&self.decode.shared),
            "invalid shared-object budget"
        );
        ensure!(self.max_rows <= 2_000_000, "invalid row budget");
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeSource {
    pub bulk_id: u64,
    pub path: String,
    pub bytes: usize,
    pub sha256: String,
    /// SHA-256 of the retained table using the static-manifest algorithm.
    pub string_table_sha256: String,
    pub rows: usize,
}
/// The graph is private and immutable; each fragment borrows it through an Arc.
pub struct NativeRowset {
    source: NativeSource,
    graph: Arc<Graph>,
    data: NodeId,
    descriptor: NodeId,
    strings: Vec<String>,
    columns: Vec<StaticColumn>,
}
impl NativeRowset {
    /// `strings` must be the target-verified 195-entry Blue marshal table.
    /// The expected SHA-256 must come from a separately verified receipt; this
    /// method does not verify a publication or connect it to SQLite contents.
    pub fn load(
        path: &Path,
        bulk_id: u64,
        expected_sha256: &str,
        strings: &[Vec<u8>],
        limits: NativeLoadLimits,
    ) -> Result<Self> {
        Self::load_inner(
            path,
            bulk_id,
            expected_sha256,
            strings,
            limits,
            NativeMemoryLimits {
                decode_bytes: usize::MAX,
                columns: usize::MAX,
                column_name_bytes: usize::MAX,
            },
        )
    }
    /// Bound allocations requested by the marshal decoder; source bytes,
    /// allocator bookkeeping and comparison scratch space are separate.
    pub fn load_with_budget(
        path: &Path,
        bulk_id: u64,
        expected_sha256: &str,
        strings: &[Vec<u8>],
        limits: NativeLoadLimits,
        memory: NativeMemoryLimits,
    ) -> Result<Self> {
        Self::load_inner(path, bulk_id, expected_sha256, strings, limits, memory)
    }
    fn load_inner(
        path: &Path,
        bulk_id: u64,
        expected_sha256: &str,
        strings: &[Vec<u8>],
        limits: NativeLoadLimits,
        memory: NativeMemoryLimits,
    ) -> Result<Self> {
        let NativeMemoryLimits {
            decode_bytes: allocation_budget,
            columns: max_columns,
            column_name_bytes: max_name_bytes,
        } = memory;
        limits.validate()?;
        ensure!(bulk_id > 0 && bulk_id <= i64::MAX as u64, "invalid bulk ID");
        ensure!(
            path.file_name().and_then(|s| s.to_str()) == Some(format!("{bulk_id}.cache2").as_str()),
            "bulk ID does not match source filename"
        );
        ensure!(
            expected_sha256.len() == 64
                && expected_sha256
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
            "invalid source SHA-256"
        );
        ensure!(
            strings.len() == 195 && strings.iter().all(|s| !s.is_empty() && s.len() <= 256),
            "expected verified target string table"
        );
        let strings = strings
            .iter()
            .map(|s| Ok(std::str::from_utf8(s)?.to_owned()))
            .collect::<Result<Vec<_>>>()?;
        let string_table_sha256 = string_table_hash(&strings);
        let (bytes, sha256, graph) = decode_cache_with_budget(
            path,
            limits.max_source_bytes,
            limits.decode,
            Some(expected_sha256),
            allocation_budget,
        )?;
        let (data, rows, descriptor) = validate_rowset(&graph, &strings)?;
        ensure!(
            rows.len() <= limits.max_rows,
            "bulk row count exceeds limit"
        );
        let decoder = DbRowDecoder::new_with_max_columns(&graph, descriptor, max_columns)?;
        for column in decoder.columns() {
            let size = match graph.nodes.get(column.name) {
                Some(Value::Bytes(bytes)) => bytes.len(),
                Some(Value::StringTable(index)) => strings
                    .get((*index as usize).saturating_sub(1))
                    .map_or(usize::MAX, String::len),
                _ => usize::MAX,
            };
            ensure!(size <= max_name_bytes, "bulk column name exceeds limit");
        }
        let columns = validate_columns(&graph, decoder.columns().to_vec(), &strings)?;
        // Validate every row's packed layout now; no decoding or I/O is left
        // to a simulation tick or fragment request.
        for &row in rows {
            decoder.cells(row)?;
        }
        let count = rows.len();
        Ok(Self {
            source: NativeSource {
                bulk_id,
                path: format!("bulkdata/{bulk_id}.cache2"),
                bytes,
                sha256,
                string_table_sha256,
                rows: count,
            },
            graph: Arc::new(graph),
            data,
            descriptor,
            strings,
            columns,
        })
    }
    pub fn source(&self) -> &NativeSource {
        &self.source
    }
    pub fn columns(&self) -> &[StaticColumn] {
        &self.columns
    }
    /// Iterate the same normalized SQLite values used by static extraction,
    /// in original row order. Text/blob cells borrow this immutable rowset.
    /// The caller must compare all rows against one pinned SQLite snapshot;
    /// this method does not certify a publication.
    pub fn normalized_rows(&self) -> Result<NativeRows<'_>> {
        let rows = match &self.graph.nodes[self.graph.root] {
            Value::NewObj { list, .. } => list,
            _ => unreachable!("validated rowset"),
        };
        Ok(NativeRows {
            graph: &self.graph,
            decoder: DbRowDecoder::new(&self.graph, self.descriptor)?,
            rows: rows.iter(),
            columns: &self.columns,
            strings: &self.strings,
            next_ordinal: 0,
        })
    }
    /// Fragments are exactly the requested contiguous rows, never silently
    /// truncated. Empty is valid only for an actually empty source rowset.
    pub fn fragment(&self, range: Range<usize>, max_rows: usize) -> Result<RowsetFragment> {
        ensure!(
            range.start <= range.end && range.end <= self.source.rows,
            "invalid row range"
        );
        let count = range.end - range.start;
        ensure!(
            count <= max_rows && max_rows <= 2_000_000,
            "fragment row budget exceeded"
        );
        if count == 0 && self.source.rows != 0 {
            bail!("empty fragment of a nonempty rowset")
        }
        let rows = match &self.graph.nodes[self.graph.root] {
            Value::NewObj { list, .. } => list,
            _ => unreachable!("validated rowset"),
        };
        let extra = vec![Value::NewObj {
            data: self.data,
            list: rows[range.clone()].to_vec(),
            dict: vec![],
        }];
        let root = self.graph.nodes.len();
        Ok(RowsetFragment {
            base: Arc::clone(&self.graph),
            extra,
            root,
            range,
        })
    }
}
/// One normalized row. Text and blob data borrow the immutable source graph
/// or its retained marshal string table; scalar values are copied by value.
pub struct NativeRow<'a> {
    pub ordinal: usize,
    pub cells: Vec<NormalizedCell<'a>>,
}
pub struct NativeRows<'a> {
    graph: &'a Graph,
    decoder: DbRowDecoder<'a>,
    rows: slice::Iter<'a, NodeId>,
    columns: &'a [StaticColumn],
    strings: &'a [String],
    next_ordinal: usize,
}
impl<'a> Iterator for NativeRows<'a> {
    type Item = Result<NativeRow<'a>>;
    fn next(&mut self) -> Option<Self::Item> {
        let &row = self.rows.next()?;
        let ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        Some((|| {
            let cells = self.decoder.cells(row)?;
            ensure!(
                cells.len() == self.columns.len(),
                "row schema length differs"
            );
            let cells = cells
                .iter()
                .zip(self.columns)
                .map(|(cell, column)| {
                    normalized_cell(self.graph, cell, column.db_type, self.strings)
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(NativeRow { ordinal, cells })
        })())
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.rows.size_hint()
    }
}
impl ExactSizeIterator for NativeRows<'_> {}

/// A rowset overlay suitable for a single writer; the caller may append more
/// overlay nodes (for example a response dictionary) before encoding.
pub struct RowsetFragment {
    base: Arc<Graph>,
    extra: Vec<Value>,
    root: NodeId,
    range: Range<usize>,
}
/// A shareable read-only base arena. Its underlying `Arc<Graph>` is private so
/// dropping the original rowset cannot make the cached source mutable.
#[derive(Clone)]
pub struct RowsetBase(Arc<Graph>);
impl RowsetBase {
    pub fn graph(&self) -> &Graph {
        &self.0
    }
}
impl RowsetFragment {
    pub fn range(&self) -> Range<usize> {
        self.range.clone()
    }
    pub fn encode(&self, limits: Limits) -> Result<Vec<u8>> {
        Ok(encode_legacy_overlay(
            &self.base,
            &self.extra,
            self.root,
            limits,
        )?)
    }
    pub fn into_overlay(self) -> (RowsetBase, Vec<Value>, NodeId) {
        (RowsetBase(self.base), self.extra, self.root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{DbCell, dbrow_cells, decode, encode_legacy};
    use std::fs;
    fn budget() -> NativeLoadLimits {
        NativeLoadLimits {
            max_source_bytes: 1024 * 1024,
            decode: Limits::default(),
            max_rows: 100,
        }
    }
    fn strings() -> Vec<Vec<u8>> {
        (0..195)
            .map(|i| format!("entry-{i}").into_bytes())
            .collect()
    }
    fn fixture(rows: &[u8]) -> Graph {
        // One signed-int DBRow descriptor, wrapped in the target CRowset form.
        let mut nodes = vec![
            Value::Global(b"blue.DBRowDescriptor".to_vec()),
            Value::Bytes(b"value".to_vec()),
            Value::Int(3),
            Value::Tuple(vec![1, 2]),
            Value::Tuple(vec![3]),
            Value::Tuple(vec![4]),
            Value::Tuple(vec![0, 5]),
            Value::Reduce {
                data: 6,
                list: vec![],
                dict: vec![],
            },
            Value::Global(b"dbutil.CRowset".to_vec()),
            Value::Tuple(vec![8]),
            Value::Bytes(b"header".to_vec()),
            Value::Dict(vec![(10, 7)]),
            Value::Tuple(vec![9, 11]),
        ];
        let mut ids = Vec::new();
        for &value in rows {
            ids.push(nodes.len());
            nodes.push(Value::DbRow {
                descriptor: 7,
                packed: vec![7, value],
                objects: vec![],
            });
        }
        let root = nodes.len();
        nodes.push(Value::NewObj {
            data: 12,
            list: ids,
            dict: vec![],
        });
        Graph { root, nodes }
    }
    fn write_fixture(dir: &Path, rows: &[u8]) -> (std::path::PathBuf, String) {
        let path = dir.join("42.cache2");
        let data = encode_legacy(&fixture(rows), Limits::default()).unwrap();
        let digest = crate::sha256_hex(&data);
        fs::write(&path, data).unwrap();
        (path, digest)
    }
    #[test]
    fn fragments_preserve_descriptor_order_and_budgets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (path, digest) = write_fixture(dir.path(), &[42, 43, 44]);
        let view = NativeRowset::load(&path, 42, &digest, &strings(), budget())?;
        assert_eq!(view.source().rows, 3);
        assert_eq!(view.columns()[0].name, "value");
        let rows = view.normalized_rows()?.collect::<Result<Vec<_>>>()?;
        assert_eq!(
            rows.iter().map(|r| r.ordinal).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(
            rows.iter().map(|r| r.cells[0]).collect::<Vec<_>>(),
            [
                NormalizedCell::Integer(42),
                NormalizedCell::Integer(43),
                NormalizedCell::Integer(44)
            ]
        );
        let fragment = view.fragment(1..3, 2)?;
        assert_eq!(fragment.range(), 1..3);
        let (base, mut extra, rowset) = fragment.into_overlay();
        let second = view.fragment(0..1, 1)?;
        let (same, _, _) = second.into_overlay();
        assert!(Arc::ptr_eq(&base.0, &same.0));
        // A caller can embed the rowset in a response using one writer.
        let number = base.graph().nodes.len() + extra.len();
        extra.push(Value::Int(42));
        let root = base.graph().nodes.len() + extra.len();
        extra.push(Value::Dict(vec![(number, rowset)]));
        let wire = encode_legacy_overlay(base.graph(), &extra, root, Limits::default())?;
        let decoded = decode(&wire, Limits::default())?;
        let Value::Dict(dict) = &decoded.nodes[decoded.root] else {
            panic!("dictionary")
        };
        let Value::NewObj { data, list, .. } = &decoded.nodes[dict[0].1] else {
            panic!("rowset")
        };
        let Value::Tuple(args) = &decoded.nodes[*data] else {
            panic!("arguments")
        };
        let Value::Dict(header) = &decoded.nodes[args[1]] else {
            panic!("header")
        };
        for (row, expected) in list.iter().zip([43, 44]) {
            let Value::DbRow { descriptor, .. } = &decoded.nodes[*row] else {
                panic!("DBRow")
            };
            assert_eq!(*descriptor, header[0].1);
            assert_eq!(
                dbrow_cells(&decoded, *row)?.1,
                vec![DbCell::Signed(expected)]
            );
        }
        assert!(view.fragment(0..3, 2).is_err());
        assert!(view.fragment(4..5, 2).is_err());
        assert!(view.fragment(1..1, 1).is_err());
        assert!(view.fragment(Range { start: 2, end: 1 }, 1).is_err());
        let tiny = Limits {
            bytes: 10,
            ..Limits::default()
        };
        assert!(view.fragment(0..1, 1)?.encode(tiny).is_err());
        assert!(NativeRowset::load(&path, 43, &digest, &strings(), budget()).is_err());
        assert!(NativeRowset::load(&path, 42, &"0".repeat(64), &strings(), budget()).is_err());
        let mut restricted = budget();
        restricted.max_rows = 2;
        assert!(NativeRowset::load(&path, 42, &digest, &strings(), restricted).is_err());
        let mut restricted = budget();
        restricted.max_source_bytes = 1;
        assert!(NativeRowset::load(&path, 42, &digest, &strings(), restricted).is_err());
        let mut restricted = budget();
        restricted.decode.nodes = 1;
        assert!(NativeRowset::load(&path, 42, &digest, &strings(), restricted).is_err());
        Ok(())
    }
    #[test]
    fn corrupt_packed_row_and_mismatched_descriptor_fail_before_fragmenting() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("42.cache2");
        for descriptor_mismatch in [false, true] {
            let mut graph = fixture(&[42]);
            if descriptor_mismatch {
                let other = graph.nodes.len();
                graph.nodes.push(graph.nodes[7].clone());
                let Value::DbRow { descriptor, .. } = &mut graph.nodes[13] else {
                    panic!("row")
                };
                *descriptor = other;
            } else {
                let Value::DbRow { packed, .. } = &mut graph.nodes[13] else {
                    panic!("row")
                };
                *packed = vec![0xff];
            }
            let wire = encode_legacy(&graph, Limits::default())?;
            fs::write(&path, &wire)?;
            let digest = crate::sha256_hex(&wire);
            assert!(NativeRowset::load(&path, 42, &digest, &strings(), budget()).is_err());
        }
        Ok(())
    }
    #[test]
    fn empty_rowset_keeps_header_and_can_be_finished() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (path, digest) = write_fixture(dir.path(), &[]);
        let mut limits = budget();
        limits.max_rows = 0;
        let view = NativeRowset::load(&path, 42, &digest, &strings(), limits)?;
        assert_eq!(view.normalized_rows()?.count(), 0);
        let wire = view.fragment(0..0, 0)?.encode(Limits::default())?;
        let graph = decode(&wire, Limits::default())?;
        let Value::NewObj { data, list, .. } = &graph.nodes[graph.root] else {
            panic!("rowset")
        };
        assert!(list.is_empty());
        let Value::Tuple(args) = &graph.nodes[*data] else {
            panic!("arguments")
        };
        let Value::Dict(header) = &graph.nodes[args[1]] else {
            panic!("header")
        };
        assert_eq!(
            crucysian_protocol::dbrow_schema(&graph, header[0].1)?.len(),
            1
        );
        Ok(())
    }
    #[test]
    fn normalized_cells_match_sqlite_storage_classes_and_borrow_bytes() -> Result<()> {
        let text = b"hello".to_vec();
        let graph = Graph {
            root: 0,
            nodes: vec![
                Value::Bytes(text),
                Value::Bytes(vec![0xff]),
                Value::Unicode("caf\u{e9}".into()),
                Value::StringTable(1),
                Value::UnicodeUnits(vec![0xd800]),
                Value::Bool(true),
            ],
        };
        let strings = vec!["named".to_string()];
        let as_text = normalized_cell(&graph, &DbCell::Object(0), 129, &strings)?;
        let NormalizedCell::Text(text) = as_text else {
            panic!("text expected")
        };
        let Value::Bytes(original) = &graph.nodes[0] else {
            panic!("bytes expected")
        };
        assert_eq!(text, b"hello");
        assert_eq!(text.as_ptr(), original.as_ptr());
        assert_eq!(
            normalized_cell(&graph, &DbCell::Object(0), 128, &strings)?,
            NormalizedCell::Blob(b"hello")
        );
        assert_eq!(
            normalized_cell(&graph, &DbCell::Object(1), 129, &strings)?,
            NormalizedCell::Blob(&[0xff])
        );
        assert_eq!(
            normalized_cell(&graph, &DbCell::Object(2), 130, &strings)?,
            NormalizedCell::Text("caf\u{e9}".as_bytes())
        );
        assert_eq!(
            normalized_cell(&graph, &DbCell::Object(3), 129, &strings)?,
            NormalizedCell::Text(b"named")
        );
        assert!(normalized_cell(&graph, &DbCell::Object(4), 130, &strings).is_err());
        assert_eq!(
            normalized_cell(&graph, &DbCell::Object(5), 129, &strings)?,
            NormalizedCell::Integer(1)
        );
        assert_eq!(
            normalized_cell(&graph, &DbCell::Currency(-12345), 6, &strings)?,
            NormalizedCell::Integer(-12345)
        );
        assert_eq!(
            normalized_cell(&graph, &DbCell::Float32(1.5), 4, &strings)?,
            NormalizedCell::Real(1.5)
        );
        assert!(normalized_cell(&graph, &DbCell::Unsigned(u64::MAX), 21, &strings).is_err());
        assert!(normalized_cell(&graph, &DbCell::Float64(f64::NAN), 5, &strings).is_err());
        Ok(())
    }
}

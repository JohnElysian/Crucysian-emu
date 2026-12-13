//! Provisional Blue marshal and packet primitives, not protocol certification.
//! Format reference: carbonengine/blue Marshal.cpp at
//! 9a4004d446d492e0403dc12257b22bf6e5a1e886 (2014); validate against Crucible captures.
//! Values are an inert arena graph: no imports, constructors, callbacks or pickle execution.
pub mod destiny;
pub mod exceptions;
pub mod macho;
pub mod object_refs;
pub mod overlay;
pub mod rpc;
use flate2::{Decompress, FlushDecompress, Status};
use std::collections::{HashMap, HashSet};
use thiserror::Error;

#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum Error {
    #[error("truncated input")]
    Truncated,
    #[error("invalid marshal header or version")]
    Header,
    #[error("unsupported opcode {0:#x}")]
    Unsupported(u8),
    #[error("unsupported database column type {0}")]
    UnsupportedDbType(i64),
    #[error("invalid marshal data: {0}")]
    Invalid(&'static str),
    #[error("configured limit exceeded: {0}")]
    Limit(&'static str),
    #[error("invalid zlib stream")]
    Compression,
    #[error("trailing data")]
    Trailing,
}
pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub bytes: usize,
    pub nodes: usize,
    pub depth: usize,
    pub container_items: usize,
    pub shared: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: 8 * 1024 * 1024,
            nodes: 100_000,
            depth: 128,
            container_items: 100_000,
            shared: 100_000,
        }
    }
}
/// Graph indexes are local to the containing Graph.
pub type NodeId = usize;
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Bytes(Vec<u8>),
    Unicode(String),
    /// A Python-2 UCS-2 unicode string containing an unpaired surrogate.
    /// Valid UTF-16 remains Unicode(String); this form preserves raw code units.
    UnicodeUnits(Vec<u16>),
    /// One-based index into a caller-supplied Blue string table; not resolved here.
    StringTable(u8),
    /// Arbitrary-size Python long in little-endian signed two's complement.
    Long(Vec<u8>),
    Tuple(Vec<NodeId>),
    List(Vec<NodeId>),
    Dict(Vec<(NodeId, NodeId)>),
    /// Global names are bytes and are never resolved.
    Global(Vec<u8>),
    Instance {
        class: NodeId,
        state: NodeId,
    },
    Reduce {
        data: NodeId,
        list: Vec<NodeId>,
        dict: Vec<(NodeId, NodeId)>,
    },
    NewObj {
        data: NodeId,
        list: Vec<NodeId>,
        dict: Vec<(NodeId, NodeId)>,
    },
    /// The opaque contents of a Blue MarshalStream, which may itself contain a marshal stream.
    Stream(Vec<u8>),
    /// An inert Blue callback marker and its single serialized argument. No
    /// callback is invoked, resolved, or otherwise interpreted by this codec.
    Callback {
        data: NodeId,
    },
    /// Blue DBRow descriptor, packed fixed-width/null data, and object columns.
    DbRow {
        descriptor: NodeId,
        packed: Vec<u8>,
        objects: Vec<NodeId>,
    },
}
#[derive(Debug, Clone, PartialEq)]
pub struct Graph {
    pub root: NodeId,
    pub nodes: Vec<Value>,
}
/// Append a node and return its ID: the one way every builder adds to a graph.
pub fn push(graph: &mut Graph, value: Value) -> NodeId {
    let id = graph.nodes.len();
    graph.nodes.push(value);
    id
}

/// Borrowed node arena. Extra-node IDs begin at `base.len()`; no combined
/// arena is allocated and unreachable base nodes are never traversed.
#[derive(Clone, Copy)]
struct GraphView<'a> {
    base: &'a [Value],
    extra: &'a [Value],
}
impl<'a> GraphView<'a> {
    fn flat(nodes: &'a [Value]) -> Self {
        Self {
            base: nodes,
            extra: &[],
        }
    }
    fn get(self, id: NodeId) -> Option<&'a Value> {
        if id < self.base.len() {
            self.base.get(id)
        } else {
            self.extra.get(id.checked_sub(self.base.len())?)
        }
    }
}

/// Pack a provisional 32-bit little-endian byte-length prefix. No encryption is applied.
pub fn encode_frame(payload: &[u8], max: usize) -> Result<Vec<u8>> {
    if payload.len() > max || payload.len() > u32::MAX as usize {
        return Err(Error::Limit("frame"));
    }
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}
/// Decode one frame; None means more bytes are needed. The caller retains any remaining bytes.
pub fn decode_frame(input: &[u8], max: usize) -> Result<Option<(&[u8], usize)>> {
    if input.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_le_bytes(input[..4].try_into().map_err(|_| Error::Truncated)?) as usize;
    if len > max {
        return Err(Error::Limit("frame"));
    }
    let end = len.checked_add(4).ok_or(Error::Limit("frame"))?;
    if input.len() < end {
        return Ok(None);
    }
    Ok(Some((&input[4..end], end)))
}
/// Extract uncompressed marshal bytes. Crucible's Macho transport treats a payload beginning
/// with '}' or '~' as raw, otherwise as zlib; this never guesses that it is encrypted.
pub fn unpack_macho(payload: &[u8], max_output: usize) -> Result<Vec<u8>> {
    if payload.first().is_some_and(|x| *x == 0x7d || *x == 0x7e) {
        if payload.len() > max_output {
            return Err(Error::Limit("decompressed bytes"));
        }
        return Ok(payload.to_vec());
    }
    let mut decoder = Decompress::new(true);
    let mut out = Vec::new();
    let mut offset = 0;
    loop {
        let mut buf = [0u8; 8192];
        let before_in = decoder.total_in();
        let before_out = decoder.total_out();
        let status = decoder
            .decompress(&payload[offset..], &mut buf, FlushDecompress::None)
            .map_err(|_| Error::Compression)?;
        let consumed = (decoder.total_in() - before_in) as usize;
        let produced = (decoder.total_out() - before_out) as usize;
        offset += consumed;
        if produced > max_output.saturating_sub(out.len()) {
            return Err(Error::Limit("decompressed bytes"));
        }
        out.extend_from_slice(&buf[..produced]);
        if status == Status::StreamEnd {
            if offset != payload.len() {
                return Err(Error::Trailing);
            }
            return Ok(out);
        }
        if consumed == 0 && produced == 0 {
            return Err(Error::Compression);
        }
    }
}

/// Column names are graph nodes so symbolic string-table references remain unresolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbColumn {
    pub name: NodeId,
    pub db_type: i64,
}
#[derive(Debug, Clone, PartialEq)]
pub enum DbCell {
    Null,
    Boolean(bool),
    Signed(i64),
    Unsigned(u64),
    Float32(f32),
    Float64(f64),
    Currency(i64),
    Object(NodeId),
}

/// Resolve a byte string or one-based symbolic index using a caller-supplied string table.
/// The table must be obtained from the client or otherwise verified for the target build.
pub fn resolve_bytes<'a>(graph: &'a Graph, node: NodeId, table: &'a [Vec<u8>]) -> Result<&'a [u8]> {
    match graph.nodes.get(node) {
        Some(Value::Bytes(bytes)) => Ok(bytes),
        Some(Value::StringTable(index)) => table
            .get(
                usize::from(*index)
                    .checked_sub(1)
                    .ok_or(Error::Invalid("zero string table index"))?,
            )
            .map(Vec::as_slice)
            .ok_or(Error::Invalid("string table index out of range")),
        _ => Err(Error::Invalid("not a byte string")),
    }
}

fn descriptor_columns(
    nodes: GraphView<'_>,
    id: NodeId,
    max_columns: usize,
) -> Result<Vec<DbColumn>> {
    let columns = descriptor_column_nodes(nodes, id, max_columns)?;
    let mut result = Vec::with_capacity(columns.len());
    for &column in columns {
        result.push(descriptor_column(nodes, column)?);
    }
    Ok(result)
}

fn descriptor_column_nodes<'a>(
    nodes: GraphView<'a>,
    id: NodeId,
    max_columns: usize,
) -> Result<&'a [NodeId]> {
    let Some(Value::Reduce { data, .. }) = nodes.get(id) else {
        return Err(Error::Invalid("DBRow descriptor is not a reduce object"));
    };
    let Some(Value::Tuple(reduce)) = nodes.get(*data) else {
        return Err(Error::Invalid("DBRow descriptor reduce data"));
    };
    if reduce.len() < 2 {
        return Err(Error::Invalid("DBRow descriptor arguments"));
    }
    if !matches!(nodes.get(reduce[0]),Some(Value::Global(name)) if name == b"blue.DBRowDescriptor")
    {
        return Err(Error::Invalid("unrecognized DBRow descriptor"));
    }
    let Some(Value::Tuple(args)) = nodes.get(reduce[1]) else {
        return Err(Error::Invalid("DBRow descriptor arguments"));
    };
    if args.len() != 1 {
        return Err(Error::Invalid("DBRow descriptor argument count"));
    }
    let Some(Value::Tuple(columns)) = nodes.get(args[0]) else {
        return Err(Error::Invalid("DBRow columns"));
    };
    if columns.len() > max_columns {
        return Err(Error::Limit("container items"));
    }
    Ok(columns)
}

fn descriptor_column(nodes: GraphView<'_>, column: NodeId) -> Result<DbColumn> {
    let Some(Value::Tuple(pair)) = nodes.get(column) else {
        return Err(Error::Invalid("DBRow column"));
    };
    if !(2..=3).contains(&pair.len()) {
        return Err(Error::Invalid("DBRow column size"));
    }
    if !matches!(
        nodes.get(pair[0]),
        Some(Value::Bytes(_) | Value::StringTable(_))
    ) {
        return Err(Error::Invalid("DBRow column name"));
    }
    let Some(Value::Int(db_type)) = nodes.get(pair[1]) else {
        return Err(Error::Invalid("DBRow column type"));
    };
    db_width(*db_type)?;
    Ok(DbColumn {
        name: pair[0],
        db_type: *db_type,
    })
}
/// Recognize the inert blue.DBRowDescriptor reduce form and return its columns.
pub fn dbrow_schema(graph: &Graph, descriptor: NodeId) -> Result<Vec<DbColumn>> {
    descriptor_columns(GraphView::flat(&graph.nodes), descriptor, usize::MAX)
}
// The Win32 OLE DB values and DBRowDescriptor layout in the pinned official PyRowSet.cpp.
// Zero denotes a bit, and None denotes an object column.
fn db_width(t: i64) -> Result<Option<usize>> {
    match t {
        11 => Ok(Some(0)),
        16 | 17 => Ok(Some(1)),
        2 | 18 => Ok(Some(2)),
        3 | 19 | 4 => Ok(Some(4)),
        20 | 21 | 5 | 6 | 64 => Ok(Some(8)),
        128..=130 => Ok(None),
        _ => Err(Error::UnsupportedDbType(t)),
    }
}
/// Encode DBRow fixed bytes as Blue literal runs. The caller owns the column
/// layout and null bitmap; the packed allocation is checked before reserving it.
pub fn pack_dbrow_literals(raw: &[u8], max_packed_bytes: usize) -> Result<Vec<u8>> {
    let size = raw
        .len()
        .checked_add(raw.len().div_ceil(16))
        .ok_or(Error::Limit("DBRow packed bytes"))?;
    if size > max_packed_bytes {
        return Err(Error::Limit("DBRow packed bytes"));
    }
    let mut packed = Vec::with_capacity(size);
    for chunk in raw.chunks(16) {
        let first = chunk.len().min(8);
        let second = chunk.len() - first;
        let high = if second == 0 { 0 } else { (8 - second) << 4 };
        packed.push(((8 - first) | high) as u8);
        packed.extend_from_slice(chunk);
    }
    Ok(packed)
}

fn rle_unpack(input: &[u8], len: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    let mut pos = 0;
    while pos < input.len() && out.len() < len {
        let marker = input[pos];
        pos += 1;
        for (half, nibble) in [marker & 15, marker >> 4].into_iter().enumerate() {
            if out.len() == len {
                break;
            }
            if pos == input.len() && half == 1 {
                break; // source stops at end of packed data, leaving implicit zeros
            }
            if pos == input.len() && nibble < 8 {
                return Err(Error::Invalid("DBRow literal run"));
            }
            if nibble >= 8 {
                let n = (nibble - 8 + 1) as usize;
                if n > len - out.len() {
                    return Err(Error::Invalid("DBRow zero run"));
                }
                out.resize(out.len() + n, 0);
            } else {
                let n = (8 - nibble) as usize;
                if n > len - out.len() || n > input.len() - pos {
                    return Err(Error::Invalid("DBRow literal run"));
                }
                out.extend_from_slice(&input[pos..pos + n]);
                pos += n;
            }
        }
    }
    if pos != input.len() {
        return Err(Error::Invalid("DBRow trailing packed bytes"));
    }
    out.resize(len, 0);
    Ok(out)
}
/// A decoder tied to one validated descriptor in one borrowed graph. It prepares
/// the fixed-width/bit layout once and checks the descriptor identity on each row.
/// The graph cannot be mutated or replaced while this decoder is alive.
pub struct DbRowDecoder<'a> {
    graph: &'a Graph,
    descriptor: NodeId,
    columns: Vec<DbColumn>,
    offsets: Vec<usize>,
    null_start: usize,
    raw_size: usize,
    object_count: usize,
}

impl<'a> DbRowDecoder<'a> {
    pub fn new(graph: &'a Graph, descriptor: NodeId) -> Result<Self> {
        Self::new_with_max_columns(graph, descriptor, usize::MAX)
    }

    /// Check the descriptor width before allocating its column and layout vectors.
    pub fn new_with_max_columns(
        graph: &'a Graph,
        descriptor: NodeId,
        max_columns: usize,
    ) -> Result<Self> {
        let columns = descriptor_columns(GraphView::flat(&graph.nodes), descriptor, max_columns)?;
        let mut counts = [0usize; 5];
        let mut object_count = 0usize;
        for column in &columns {
            match db_width(column.db_type)? {
                None => object_count += 1,
                Some(0) => counts[0] += 1,
                Some(width) => counts[width.trailing_zeros() as usize + 1] += 1,
            }
        }
        let mut next = [0usize; 5];
        let mut bytes = 0usize;
        for i in (1..=4).rev() {
            next[i] = bytes;
            bytes = bytes
                .checked_add(
                    counts[i]
                        .checked_mul(1usize << (i - 1))
                        .ok_or(Error::Limit("DBRow layout"))?,
                )
                .ok_or(Error::Limit("DBRow layout"))?;
        }
        let bool_start = bytes.checked_mul(8).ok_or(Error::Limit("DBRow layout"))?;
        next[0] = bool_start;
        let null_start = bool_start
            .checked_add(counts[0])
            .ok_or(Error::Limit("DBRow layout"))?;
        let bits = null_start
            .checked_add(columns.len())
            .ok_or(Error::Limit("DBRow layout"))?;
        let raw_size = bits.checked_add(7).ok_or(Error::Limit("DBRow layout"))? / 8;
        let mut offsets = Vec::with_capacity(columns.len());
        let mut object_index = 0;
        for column in &columns {
            let off = match db_width(column.db_type)? {
                None => {
                    let off = object_index;
                    object_index += 1;
                    off
                }
                Some(0) => {
                    let off = next[0];
                    next[0] += 1;
                    off
                }
                Some(width) => {
                    let i = width.trailing_zeros() as usize + 1;
                    let off = next[i];
                    next[i] += width;
                    off
                }
            };
            offsets.push(off);
        }
        Ok(Self {
            graph,
            descriptor,
            columns,
            offsets,
            null_start,
            raw_size,
            object_count,
        })
    }

    pub fn columns(&self) -> &[DbColumn] {
        &self.columns
    }

    /// Decode a row belonging to this graph and validated descriptor.
    /// Currency remains an exact 1/10000 integer and object cells are graph IDs.
    pub fn cells(&self, row: NodeId) -> Result<Vec<DbCell>> {
        let Some(Value::DbRow {
            descriptor,
            packed,
            objects,
        }) = self.graph.nodes.get(row)
        else {
            return Err(Error::Invalid("not a DBRow"));
        };
        if *descriptor != self.descriptor {
            return Err(Error::Invalid("DBRow descriptor mismatch"));
        }
        if self.object_count != objects.len() {
            return Err(Error::Invalid("DBRow object count"));
        }
        let raw = rle_unpack(packed, self.raw_size)?;
        let bit = |n: usize| (raw[n / 8] & (1 << (n % 8))) != 0;
        let mut cells = Vec::with_capacity(self.columns.len());
        for (index, c) in self.columns.iter().enumerate() {
            let off = self.offsets[index];
            if bit(self.null_start + index) {
                cells.push(DbCell::Null);
                continue;
            }
            let cell = match c.db_type {
                11 => DbCell::Boolean(bit(off)),
                16 => DbCell::Signed(raw[off] as i8 as i64),
                17 => DbCell::Unsigned(raw[off] as u64),
                2 => DbCell::Signed(i16::from_le_bytes(
                    raw[off..off + 2].try_into().map_err(|_| Error::Truncated)?,
                ) as i64),
                18 => DbCell::Unsigned(u16::from_le_bytes(
                    raw[off..off + 2].try_into().map_err(|_| Error::Truncated)?,
                ) as u64),
                3 => DbCell::Signed(i32::from_le_bytes(
                    raw[off..off + 4].try_into().map_err(|_| Error::Truncated)?,
                ) as i64),
                19 => DbCell::Unsigned(u32::from_le_bytes(
                    raw[off..off + 4].try_into().map_err(|_| Error::Truncated)?,
                ) as u64),
                4 => DbCell::Float32(f32::from_le_bytes(
                    raw[off..off + 4].try_into().map_err(|_| Error::Truncated)?,
                )),
                20 => DbCell::Signed(i64::from_le_bytes(
                    raw[off..off + 8].try_into().map_err(|_| Error::Truncated)?,
                )),
                21 | 64 => DbCell::Unsigned(u64::from_le_bytes(
                    raw[off..off + 8].try_into().map_err(|_| Error::Truncated)?,
                )),
                5 => DbCell::Float64(f64::from_le_bytes(
                    raw[off..off + 8].try_into().map_err(|_| Error::Truncated)?,
                )),
                6 => DbCell::Currency(i64::from_le_bytes(
                    raw[off..off + 8].try_into().map_err(|_| Error::Truncated)?,
                )),
                128..=130 => DbCell::Object(objects[off]),
                _ => return Err(Error::UnsupportedDbType(c.db_type)),
            };
            cells.push(cell);
        }
        Ok(cells)
    }
}

/// Decode a DBRow using a one-shot graph-bound decoder. Repeated rows with the
/// same descriptor should use `DbRowDecoder` directly to reuse its layout.
pub fn dbrow_cells(graph: &Graph, row: NodeId) -> Result<(Vec<DbColumn>, Vec<DbCell>)> {
    let Some(Value::DbRow { descriptor, .. }) = graph.nodes.get(row) else {
        return Err(Error::Invalid("not a DBRow"));
    };
    let decoder = DbRowDecoder::new(graph, *descriptor)?;
    let cells = decoder.cells(row)?;
    Ok((decoder.columns, cells))
}

fn validate_reduce_data(nodes: GraphView<'_>, id: NodeId, newobj: bool) -> Result<()> {
    let Some(Value::Tuple(parts)) = nodes.get(id) else {
        return Err(Error::Invalid("reduce data must be a tuple"));
    };
    let args = if newobj {
        if !(1..=2).contains(&parts.len()) {
            return Err(Error::Invalid("newobj tuple size"));
        }
        parts[0]
    } else {
        if !(2..=3).contains(&parts.len()) {
            return Err(Error::Invalid("reduce tuple size"));
        }
        parts[1]
    };
    let Some(Value::Tuple(arguments)) = nodes.get(args) else {
        return Err(Error::Invalid("reduce arguments must be a tuple"));
    };
    if newobj && arguments.is_empty() {
        return Err(Error::Invalid("newobj missing class"));
    }
    Ok(())
}

struct AllocationBudget {
    used: usize,
    max: usize,
}
impl AllocationBudget {
    fn charge(&mut self, amount: usize) -> Result<()> {
        let next = self
            .used
            .checked_add(amount)
            .ok_or(Error::Limit("decode allocations"))?;
        if next > self.max {
            return Err(Error::Limit("decode allocations"));
        }
        self.used = next;
        Ok(())
    }
    fn release(&mut self, amount: usize) {
        self.used -= amount;
    }
}

// Charge the entire replacement allocation before a growth operation: the old
// buffer can coexist with the new one during reallocation. `try_reserve_exact`
// makes the requested capacity explicit; allocator bookkeeping and rounding
// are outside this budget. The actual exposed capacity is checked afterwards.
fn reserve_vec<T>(budget: &mut AllocationBudget, vec: &mut Vec<T>, needed: usize) -> Result<()> {
    if needed <= vec.capacity() {
        return Ok(());
    }
    let old = vec.capacity();
    let target = needed.max(old.saturating_mul(2)).max(4);
    let size = std::mem::size_of::<T>();
    let new_bytes = target
        .checked_mul(size)
        .ok_or(Error::Limit("decode allocations"))?;
    budget.charge(new_bytes)?;
    if vec.try_reserve_exact(target - vec.len()).is_err() {
        budget.release(new_bytes);
        return Err(Error::Limit("decode allocation failed"));
    }
    let actual = vec
        .capacity()
        .checked_mul(size)
        .ok_or(Error::Limit("decode allocations"))?;
    if actual > new_bytes {
        budget.charge(actual - new_bytes)?;
    }
    budget.release(
        old.checked_mul(size)
            .ok_or(Error::Limit("decode allocations"))?,
    );
    Ok(())
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    end: usize,
    limits: Limits,
    version: u8,
    mapping: Vec<usize>,
    shared: Vec<Option<NodeId>>,
    marked: usize,
    nodes: Vec<Value>,
    // Indexed by graph-local descriptor ID. usize::MAX means not cached.
    descriptor_object_counts: Vec<usize>,
    budget: AllocationBudget,
}
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(Error::Truncated)?;
        if end > self.end {
            return Err(Error::Truncated);
        }
        let b = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(b)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(
            self.take(4)?.try_into().map_err(|_| Error::Truncated)?,
        ))
    }
    fn size(&mut self) -> Result<usize> {
        let n = self.byte()?;
        if n < 255 {
            Ok(n as usize)
        } else {
            usize::try_from(self.i32()?).map_err(|_| Error::Invalid("negative size"))
        }
    }
    fn blob(&mut self) -> Result<Vec<u8>> {
        let n = self.size()?;
        if n > self.limits.bytes {
            return Err(Error::Limit("bytes"));
        }
        self.copy_bytes(n)
    }
    fn copy_bytes(&mut self, n: usize) -> Result<Vec<u8>> {
        let input = self.take(n)?;
        let mut result = Vec::new();
        reserve_vec(&mut self.budget, &mut result, n)?;
        result.extend_from_slice(input);
        Ok(result)
    }
    fn count(&mut self) -> Result<usize> {
        let n = self.size()?;
        if n > self.limits.container_items || n > self.end.saturating_sub(self.pos) {
            return Err(Error::Limit("container items"));
        }
        Ok(n)
    }
    fn node(&mut self, v: Value) -> Result<NodeId> {
        if self.nodes.len() >= self.limits.nodes {
            return Err(Error::Limit("nodes"));
        }
        let id = self.nodes.len();
        reserve_vec(&mut self.budget, &mut self.nodes, id + 1)?;
        self.nodes.push(v);
        Ok(id)
    }
    fn mark(&mut self, id: NodeId, pending: bool) -> Result<usize> {
        if self.marked >= self.limits.shared {
            return Err(Error::Limit("shared"));
        }
        let ix = if self.version == 0 {
            *self
                .mapping
                .get(self.marked)
                .ok_or(Error::Invalid("shared map overflow"))?
        } else {
            let needed = self.shared.len() + 1;
            reserve_vec(&mut self.budget, &mut self.shared, needed)?;
            self.shared.push(None);
            self.shared.len() - 1
        };
        if !pending {
            self.shared[ix] = Some(id);
        }
        self.marked += 1;
        Ok(ix)
    }
    fn seq(&mut self, n: usize, depth: usize) -> Result<Vec<NodeId>> {
        if n > self.limits.container_items {
            return Err(Error::Limit("container items"));
        }
        let mut v = Vec::new();
        reserve_vec(&mut self.budget, &mut v, n)?;
        for _ in 0..n {
            v.push(self.object(depth + 1)?);
        }
        Ok(v)
    }
    fn iter_list(&mut self, depth: usize) -> Result<Vec<NodeId>> {
        let mut out = Vec::new();
        while self.bytes.get(self.pos) != Some(&45) {
            if out.len() >= self.limits.container_items {
                return Err(Error::Limit("container items"));
            }
            let needed = out.len() + 1;
            reserve_vec(&mut self.budget, &mut out, needed)?;
            out.push(self.object(depth + 1)?);
        }
        self.pos += 1;
        Ok(out)
    }
    fn iter_dict(&mut self, depth: usize) -> Result<Vec<(NodeId, NodeId)>> {
        let mut out = Vec::new();
        while self.bytes.get(self.pos) != Some(&45) {
            if out.len() >= self.limits.container_items {
                return Err(Error::Limit("container items"));
            }
            let needed = out.len() + 1;
            reserve_vec(&mut self.budget, &mut out, needed)?;
            let key = self.object(depth + 1)?;
            let val = self.object(depth + 1)?;
            out.push((key, val));
        }
        self.pos += 1;
        Ok(out)
    }
    fn object(&mut self, depth: usize) -> Result<NodeId> {
        // A caller cannot raise the recursive parser/encoder beyond a safe stack bound.
        if depth > self.limits.depth || depth > 256 {
            return Err(Error::Limit("depth"));
        }
        let tag = self.byte()?;
        if tag & 0x80 != 0 {
            return Err(Error::Unsupported(tag));
        }
        let ty = tag & 0x3f;
        let share = tag & 0x40 != 0;
        // The C++ reader only marks these types. Reject flags it ignores to avoid map drift.
        if share && !matches!(ty, 2 | 19 | 20 | 21 | 22 | 23 | 34 | 35 | 37 | 39 | 44 | 47) {
            return Err(Error::Invalid("shared flag on unsupported type"));
        }
        if ty == 27 {
            let n = self.size()?;
            let ix = if self.version == 0 {
                n.checked_sub(1).ok_or(Error::Invalid("reference index"))?
            } else {
                n
            };
            return self
                .shared
                .get(ix)
                .and_then(|x| *x)
                .ok_or(Error::Invalid("unresolved reference"));
        }
        if ty == 28 {
            if depth != 0 {
                return Err(Error::Unsupported(28));
            }
            let expected = self.i32()? as u32;
            let mut a = 1u32;
            let mut b = 0u32;
            for &byte in &self.bytes[self.pos..] {
                a = (a + u32::from(byte)) % 65521;
                b = (b + a) % 65521;
            }
            if ((b << 16) | a) != expected {
                return Err(Error::Invalid("checksum mismatch"));
            }
            return self.object(depth + 1);
        }
        let id = self.node(Value::None)?;
        let slot = if share {
            Some(self.mark(id, matches!(ty, 23 | 34 | 35))?)
        } else {
            None
        };
        let v = match ty {
            1 => Value::None,
            31 => Value::Bool(true),
            32 => Value::Bool(false),
            3 => Value::Int(i64::from_le_bytes(
                self.take(8)?.try_into().map_err(|_| Error::Truncated)?,
            )),
            4 => Value::Int(self.i32()? as i64),
            5 => Value::Int(i16::from_le_bytes(
                self.take(2)?.try_into().map_err(|_| Error::Truncated)?,
            ) as i64),
            6 => Value::Int(self.byte()? as i8 as i64),
            7 => Value::Int(-1),
            8 => Value::Int(0),
            9 => Value::Int(1),
            10 => Value::Float(f64::from_le_bytes(
                self.take(8)?.try_into().map_err(|_| Error::Truncated)?,
            )),
            11 => Value::Float(0.0),
            13 | 19 => Value::Bytes(self.blob()?),
            14 => Value::Bytes(Vec::new()),
            15 => Value::Bytes(self.copy_bytes(1)?),
            16 => {
                let n = self.byte()? as usize;
                Value::Bytes(self.copy_bytes(n)?)
            }
            17 => {
                let index = self.byte()?;
                if index == 0 {
                    return Err(Error::Invalid("zero string table index"));
                }
                Value::StringTable(index)
            }
            18 | 41 => {
                let n = if ty == 41 { 1 } else { self.size()? };
                let size = n.checked_mul(2).ok_or(Error::Limit("unicode"))?;
                if size > self.limits.bytes {
                    return Err(Error::Limit("unicode"));
                }
                let raw = self.take(size)?;
                let words = || {
                    raw.as_chunks::<2>()
                        .0
                        .iter()
                        .map(|x| u16::from_le_bytes(*x))
                };
                if char::decode_utf16(words()).all(|c| c.is_ok()) {
                    // Three UTF-8 bytes per UTF-16 unit is a safe upper bound,
                    // including surrogate pairs (four bytes per two units).
                    let cap = n.checked_mul(3).ok_or(Error::Limit("decode allocations"))?;
                    let mut bytes = Vec::new();
                    reserve_vec(&mut self.budget, &mut bytes, cap)?;
                    for c in char::decode_utf16(words()) {
                        let mut buf = [0; 4];
                        bytes.extend_from_slice(
                            c.expect("validated above").encode_utf8(&mut buf).as_bytes(),
                        );
                    }
                    Value::Unicode(String::from_utf8(bytes).expect("UTF-8 encoded chars"))
                } else {
                    let mut units = Vec::new();
                    reserve_vec(&mut self.budget, &mut units, n)?;
                    units.extend(words());
                    Value::UnicodeUnits(units)
                }
            }
            40 => Value::Unicode(String::new()),
            46 => Value::Unicode(
                String::from_utf8(self.blob()?).map_err(|_| Error::Invalid("invalid UTF-8"))?,
            ),
            47 => Value::Long(self.blob()?),
            2 => Value::Global(self.blob()?),
            43 => Value::Stream(self.blob()?),
            25 => Value::Callback {
                data: self.object(depth + 1)?,
            },
            42 => {
                let descriptor = self.object(depth + 1)?;
                let count = match self.descriptor_object_counts.get(descriptor).copied() {
                    Some(n) if n != usize::MAX => n,
                    _ => {
                        let nodes = GraphView::flat(&self.nodes);
                        let columns = descriptor_column_nodes(
                            nodes,
                            descriptor,
                            self.limits.container_items,
                        )?;
                        let mut n = 0;
                        for &column in columns {
                            if matches!(descriptor_column(nodes, column)?.db_type, 128..=130) {
                                n += 1;
                            }
                        }
                        reserve_vec(
                            &mut self.budget,
                            &mut self.descriptor_object_counts,
                            descriptor + 1,
                        )?;
                        if self.descriptor_object_counts.len() <= descriptor {
                            self.descriptor_object_counts
                                .resize(descriptor + 1, usize::MAX);
                        }
                        self.descriptor_object_counts[descriptor] = n;
                        n
                    }
                };
                let packed = self.blob()?;
                let objects = self.seq(count, depth)?;
                Value::DbRow {
                    descriptor,
                    packed,
                    objects,
                }
            }
            20 | 21 | 36 | 37 | 38 | 39 | 44 => {
                let n = match ty {
                    36 | 38 => 0,
                    37 | 39 => 1,
                    44 => 2,
                    _ => self.count()?,
                };
                let vals = self.seq(n, depth)?;
                if matches!(ty, 20 | 36 | 37 | 44) {
                    if vals.contains(&id) {
                        return Err(Error::Invalid("self-referencing tuple"));
                    }
                    Value::Tuple(vals)
                } else {
                    Value::List(vals)
                }
            }
            22 => {
                let n = self.count()?;
                let mut pairs = Vec::new();
                reserve_vec(&mut self.budget, &mut pairs, n)?;
                for _ in 0..n {
                    let val = self.object(depth + 1)?;
                    let key = self.object(depth + 1)?;
                    pairs.push((key, val));
                }
                Value::Dict(pairs)
            }
            23 => {
                let class = self.object(depth + 1)?;
                if let Some(ix) = slot {
                    self.shared[ix] = Some(id);
                }
                let state = self.object(depth + 1)?;
                Value::Instance { class, state }
            }
            34 | 35 => {
                let data = self.object(depth + 1)?;
                validate_reduce_data(GraphView::flat(&self.nodes), data, ty == 35)?;
                if let Some(ix) = slot {
                    self.shared[ix] = Some(id);
                }
                let list = self.iter_list(depth)?;
                let dict = self.iter_dict(depth)?;
                if ty == 34 {
                    Value::Reduce { data, list, dict }
                } else {
                    Value::NewObj { data, list, dict }
                }
            }
            _ => return Err(Error::Unsupported(ty)),
        };
        self.nodes[id] = v;
        Ok(id)
    }
}
/// Decode exactly one v0 or v1 stream; references remain graph edges and cyclic lists are safe.
pub fn decode(input: &[u8], limits: Limits) -> Result<Graph> {
    decode_with_budget(input, limits, usize::MAX)
}

/// Decode with an aggregate allocation budget in bytes. Each decoder-owned
/// buffer and reallocation is charged before reservation, including temporary
/// shared-reference maps. The budget measures requested/exposed capacities;
/// allocator bookkeeping, allocator rounding and stack space are additional.
/// Callers must also budget the supplied input and the returned graph's lifetime.
pub fn decode_with_budget(
    input: &[u8],
    limits: Limits,
    max_allocated_bytes: usize,
) -> Result<Graph> {
    if input.len() > limits.bytes {
        return Err(Error::Limit("bytes"));
    }
    let mut r = Reader {
        bytes: input,
        pos: 0,
        end: input.len(),
        limits,
        version: 0,
        mapping: Vec::new(),
        shared: Vec::new(),
        marked: 0,
        nodes: Vec::new(),
        descriptor_object_counts: Vec::new(),
        budget: AllocationBudget {
            used: 0,
            max: max_allocated_bytes,
        },
    };
    match r.byte()? {
        0x7e => r.version = 0,
        0x7d => {
            r.version = r.byte()?;
            if r.version > 1 {
                return Err(Error::Header);
            }
        }
        _ => return Err(Error::Header),
    }
    if r.version == 0 {
        let count = usize::try_from(r.i32()?).map_err(|_| Error::Invalid("negative map size"))?;
        if count > limits.shared {
            return Err(Error::Limit("shared"));
        }
        let len = count.checked_mul(4).ok_or(Error::Limit("shared"))?;
        if len > r.end.saturating_sub(r.pos) {
            return Err(Error::Truncated);
        }
        r.end -= len;
        let mut seen = Vec::new();
        reserve_vec(&mut r.budget, &mut seen, count)?;
        seen.resize(count, false);
        reserve_vec(&mut r.budget, &mut r.mapping, count)?;
        for chunk in input[r.end..].as_chunks::<4>().0 {
            let n = i32::from_le_bytes(*chunk);
            let ix = usize::try_from(n)
                .ok()
                .and_then(|x| x.checked_sub(1))
                .filter(|&x| x < count)
                .ok_or(Error::Invalid("shared map index"))?;
            if seen[ix] {
                return Err(Error::Invalid("duplicate shared map index"));
            }
            seen[ix] = true;
            r.mapping.push(ix);
        }
        r.budget
            .release(seen.capacity() * std::mem::size_of::<bool>());
        drop(seen);
        reserve_vec(&mut r.budget, &mut r.shared, count)?;
        r.shared.resize(count, None);
    }
    let root = r.object(0)?;
    if r.pos != r.end {
        return Err(Error::Trailing);
    }
    if r.version == 0 && r.marked != r.mapping.len() {
        return Err(Error::Invalid("unused shared map"));
    }
    Ok(Graph {
        root,
        nodes: r.nodes,
    })
}
struct Writer<'a> {
    graph: GraphView<'a>,
    limits: Limits,
    out: Vec<u8>,
    refs: HashMap<NodeId, usize>,
    pending: HashSet<NodeId>,
    descriptor_object_counts: HashMap<NodeId, usize>,
    legacy: bool,
    count: usize,
}
impl Writer<'_> {
    fn bytes(&mut self, b: &[u8]) -> Result<()> {
        if b.len() > self.limits.bytes.saturating_sub(self.out.len()) {
            return Err(Error::Limit("bytes"));
        }
        self.out.extend_from_slice(b);
        Ok(())
    }
    fn byte(&mut self, b: u8) -> Result<()> {
        self.bytes(&[b])
    }
    fn size(&mut self, n: usize) -> Result<()> {
        if n < i32::MAX as usize + 1 {
            if n < 255 {
                self.byte(n as u8)
            } else {
                self.byte(255)?;
                self.bytes(&(n as i32).to_le_bytes())
            }
        } else {
            Err(Error::Limit("size"))
        }
    }
    fn blob(&mut self, data: &[u8]) -> Result<()> {
        self.size(data.len())?;
        self.bytes(data)
    }
    fn object(&mut self, id: NodeId, depth: usize) -> Result<()> {
        // A caller cannot raise the recursive parser/encoder beyond a safe stack bound.
        if depth > self.limits.depth || depth > 256 {
            return Err(Error::Limit("depth"));
        }
        self.count += 1;
        if self.count > self.limits.nodes {
            return Err(Error::Limit("nodes"));
        }
        let v = self
            .graph
            .get(id)
            .ok_or(Error::Invalid("graph node index"))?;
        let shareable = matches!(
            v,
            Value::Bytes(_)
                | Value::Long(_)
                | Value::Tuple(_)
                | Value::List(_)
                | Value::Dict(_)
                | Value::Global(_)
                | Value::Instance { .. }
                | Value::Reduce { .. }
                | Value::NewObj { .. }
        );
        if shareable {
            if let Some(&i) = self.refs.get(&id) {
                if self.pending.contains(&id) {
                    return Err(Error::Invalid("reference before object construction"));
                }
                self.byte(27)?;
                return self.size(if self.legacy { i + 1 } else { i });
            }
            if self.refs.len() >= self.limits.shared {
                return Err(Error::Limit("shared"));
            }
            self.refs.insert(id, self.refs.len());
            if matches!(
                v,
                Value::Instance { .. } | Value::Reduce { .. } | Value::NewObj { .. }
            ) {
                self.pending.insert(id);
            }
        }
        let flag = if shareable { 0x40 } else { 0 };
        match v {
            Value::None => self.byte(1),
            Value::Bool(b) => self.byte(if *b { 31 } else { 32 }),
            Value::Int(n) => {
                let (encoded, len) = marshal_int(*n);
                self.bytes(&encoded[..len])
            }
            Value::Float(n) => {
                self.byte(10)?;
                self.bytes(&n.to_le_bytes())
            }
            Value::Bytes(data) => {
                self.byte(19 | flag)?;
                self.blob(data)
            }
            Value::Unicode(s) => {
                self.byte(46)?;
                self.blob(s.as_bytes())
            }
            Value::UnicodeUnits(units) => {
                if units.len() > self.limits.bytes / 2 {
                    return Err(Error::Limit("unicode"));
                }
                match units.len() {
                    0 => self.byte(40),
                    1 => {
                        self.byte(41)?;
                        self.bytes(&units[0].to_le_bytes())
                    }
                    n => {
                        self.byte(18)?;
                        self.size(n)?;
                        for unit in units {
                            self.bytes(&unit.to_le_bytes())?;
                        }
                        Ok(())
                    }
                }
            }
            Value::StringTable(index) => {
                if *index == 0 {
                    return Err(Error::Invalid("zero string table index"));
                }
                self.bytes(&[17, *index])
            }
            Value::Long(data) => {
                self.byte(47 | flag)?;
                self.blob(data)
            }
            Value::Global(name) => {
                self.byte(2 | flag)?;
                self.blob(name)
            }
            Value::Stream(data) => {
                self.byte(43)?;
                self.blob(data)
            }
            Value::Callback { data } => {
                // The inspected 2014 reader does not enter callback results
                // in its shared table. Repeated nodes serialize independently, and
                // a direct or indirect callback-result cycle is unrepresentable.
                if !self.pending.insert(id) {
                    return Err(Error::Invalid("callback cycle before construction"));
                }
                self.byte(25)?;
                let result = self.object(*data, depth + 1);
                self.pending.remove(&id);
                result
            }
            Value::DbRow {
                descriptor,
                packed,
                objects,
            } => {
                let expected = match self.descriptor_object_counts.get(descriptor) {
                    Some(&count) => count,
                    None => {
                        let columns = descriptor_columns(
                            self.graph,
                            *descriptor,
                            self.limits.container_items,
                        )?;
                        let count = columns
                            .iter()
                            .filter(|c| matches!(c.db_type, 128..=130))
                            .count();
                        self.descriptor_object_counts.insert(*descriptor, count);
                        count
                    }
                };
                if expected != objects.len() {
                    return Err(Error::Invalid("DBRow object count"));
                }
                self.byte(42)?;
                self.object(*descriptor, depth + 1)?;
                self.blob(packed)?;
                for &object in objects {
                    self.object(object, depth + 1)?;
                }
                Ok(())
            }
            Value::Tuple(xs) | Value::List(xs) => {
                if xs.len() > self.limits.container_items {
                    return Err(Error::Limit("container items"));
                }
                if matches!(v, Value::Tuple(_)) && xs.contains(&id) {
                    return Err(Error::Invalid("self-referencing tuple"));
                }
                self.byte(if matches!(v, Value::Tuple(_)) {
                    20 | flag
                } else {
                    21 | flag
                })?;
                self.size(xs.len())?;
                for &x in xs {
                    self.object(x, depth + 1)?;
                }
                Ok(())
            }
            Value::Dict(pairs) => {
                if pairs.len() > self.limits.container_items {
                    return Err(Error::Limit("container items"));
                }
                self.byte(22 | flag)?;
                self.size(pairs.len())?;
                for &(k, val) in pairs {
                    self.object(val, depth + 1)?;
                    self.object(k, depth + 1)?;
                }
                Ok(())
            }
            Value::Instance { class, state } => {
                self.byte(23 | flag)?;
                self.object(*class, depth + 1)?;
                self.pending.remove(&id);
                self.object(*state, depth + 1)
            }
            Value::Reduce { data, list, dict } | Value::NewObj { data, list, dict } => {
                if list.len() > self.limits.container_items
                    || dict.len() > self.limits.container_items
                {
                    return Err(Error::Limit("container items"));
                }
                self.byte(if matches!(v, Value::Reduce { .. }) {
                    34 | flag
                } else {
                    35 | flag
                })?;
                validate_reduce_data(self.graph, *data, matches!(v, Value::NewObj { .. }))?;
                self.object(*data, depth + 1)?;
                self.pending.remove(&id);
                for &x in list {
                    self.object(x, depth + 1)?;
                }
                self.byte(45)?;
                for &(k, val) in dict {
                    self.object(k, depth + 1)?;
                    self.object(val, depth + 1)?;
                }
                self.byte(45)
            }
        }
    }
}
/// Encode a v1 stream without checksums. Graph cycles and aliases are emitted as shared references.
pub fn encode(graph: &Graph, limits: Limits) -> Result<Vec<u8>> {
    encode_internal(graph, limits, false)
}
/// An integer in its smallest marshal form (opcode and value), and how many bytes of
/// the buffer that is. Every integer the encoder writes goes through this.
pub fn marshal_int(n: i64) -> ([u8; 9], usize) {
    let mut out = [0u8; 9];
    let len = match n {
        -1 => {
            out[0] = 7;
            1
        }
        0 => {
            out[0] = 8;
            1
        }
        1 => {
            out[0] = 9;
            1
        }
        -128..=127 => {
            out[0] = 6;
            out[1] = n as i8 as u8;
            2
        }
        -32768..=32767 => {
            out[0] = 5;
            out[1..3].copy_from_slice(&(n as i16).to_le_bytes());
            3
        }
        -2147483648..=2147483647 => {
            out[0] = 4;
            out[1..5].copy_from_slice(&(n as i32).to_le_bytes());
            5
        }
        _ => {
            out[0] = 3;
            out[1..9].copy_from_slice(&n.to_le_bytes());
            9
        }
    };
    (out, len)
}
/// Native Blue v0 encoding of a single Python-2 byte string without any
/// sharing flags. Both the installed public key and its login hash use this.
pub fn encode_legacy_bytes(data: &[u8], table: &[Vec<u8>], max: usize) -> Result<Vec<u8>> {
    if data.len() > max || data.len() > i32::MAX as usize || table.len() > 255 {
        return Err(Error::Limit("legacy byte string"));
    }
    let mut out = vec![0x7e, 0, 0, 0, 0];
    match data {
        [] => out.push(14),
        [single] => out.extend_from_slice(&[15, *single]),
        _ => {
            if let Some(index) = table.iter().position(|entry| entry == data) {
                out.extend_from_slice(&[17, (index + 1) as u8]);
            } else {
                out.push(19);
                if data.len() < 255 {
                    out.push(data.len() as u8);
                } else {
                    out.push(255);
                    out.extend_from_slice(&(data.len() as i32).to_le_bytes());
                }
                out.extend_from_slice(data);
            }
        }
    }
    Ok(out)
}
/// Encode the older 0x7e format with a trailing, one-based shared-object map.
pub fn encode_legacy(graph: &Graph, limits: Limits) -> Result<Vec<u8>> {
    encode_internal(graph, limits, true)
}
/// Encode a legacy stream rooted at `root` using a borrowed overlay. Base IDs
/// are unchanged and additional IDs start at `base.nodes.len()`. Limits apply
/// to reachable visits and output, not the size of the unrelated base arena.
pub fn encode_legacy_overlay(
    base: &Graph,
    additional: &[Value],
    root: NodeId,
    limits: Limits,
) -> Result<Vec<u8>> {
    encode_view(
        GraphView {
            base: &base.nodes,
            extra: additional,
        },
        root,
        limits,
        true,
    )
}
fn encode_internal(graph: &Graph, limits: Limits, legacy: bool) -> Result<Vec<u8>> {
    if graph.nodes.len() > limits.nodes {
        return Err(Error::Limit("nodes"));
    }
    encode_view(GraphView::flat(&graph.nodes), graph.root, limits, legacy)
}
fn encode_view(
    graph: GraphView<'_>,
    root: NodeId,
    limits: Limits,
    legacy: bool,
) -> Result<Vec<u8>> {
    let mut w = Writer {
        graph,
        limits,
        out: Vec::new(),
        refs: HashMap::new(),
        pending: HashSet::new(),
        descriptor_object_counts: HashMap::new(),
        legacy,
        count: 0,
    };
    if legacy {
        w.bytes(&[0x7e, 0, 0, 0, 0])?;
    } else {
        w.bytes(&[0x7d, 1])?;
    }
    w.object(root, 0)?;
    if legacy {
        let count = i32::try_from(w.refs.len()).map_err(|_| Error::Limit("shared"))?;
        w.out[1..5].copy_from_slice(&count.to_le_bytes());
        for id in 1..=count {
            w.bytes(&id.to_le_bytes())?;
        }
    }
    Ok(w.out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dbrow_literal_runs_preserve_boundaries_and_check_allocation_limit() -> Result<()> {
        for len in [0, 1, 7, 8, 9, 15, 16, 17, 40, 256] {
            let raw = (0..len).map(|i| (i * 31) as u8).collect::<Vec<_>>();
            let packed = pack_dbrow_literals(&raw, 1024)?;
            assert_eq!(rle_unpack(&packed, raw.len())?, raw);
            if !packed.is_empty() {
                assert!(pack_dbrow_literals(&raw, packed.len() - 1).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn callback_marker_is_inert_and_never_registers_itself_as_shared() -> Result<()> {
        // Independent official reader grammar: legacy header, callback tag,
        // buffer tag, three raw bytes. No callable is looked up or invoked.
        let wire = [0x7e, 0, 0, 0, 0, 25, 13, 3, b'o', b'i', b'd'];
        let graph = decode(&wire, Limits::default())?;
        let Value::Callback { data } = graph.nodes[graph.root] else {
            panic!("callback")
        };
        assert_eq!(graph.nodes[data], Value::Bytes(b"oid".to_vec()));
        assert!(matches!(
            decode(&[0x7e, 0, 0, 0, 0, 25], Limits::default()),
            Err(Error::Truncated)
        ));
        assert!(matches!(
            decode(&[0x7e, 0, 0, 0, 0, 25 | 0x40, 8], Limits::default()),
            Err(Error::Invalid(_))
        ));
        // Callback itself is encoded twice rather than as a shared callback
        // result, while its child may still be a normal shared value.
        let repeated = Graph {
            root: 2,
            nodes: vec![
                Value::Bytes(b"id".to_vec()),
                Value::Callback { data: 0 },
                Value::List(vec![1, 1]),
            ],
        };
        let decoded = decode(
            &encode_legacy(&repeated, Limits::default())?,
            Limits::default(),
        )?;
        let Value::List(items) = &decoded.nodes[decoded.root] else {
            panic!("list")
        };
        assert_ne!(items[0], items[1]);
        let (Value::Callback { data: left }, Value::Callback { data: right }) =
            (&decoded.nodes[items[0]], &decoded.nodes[items[1]])
        else {
            panic!("callback children")
        };
        assert_eq!(left, right);
        Ok(())
    }

    #[test]
    fn callback_cycles_and_limits_follow_construction_order() -> Result<()> {
        let direct = Graph {
            root: 0,
            nodes: vec![Value::Callback { data: 0 }],
        };
        assert!(matches!(
            encode_legacy(&direct, Limits::default()),
            Err(Error::Invalid(_))
        ));
        let indirect = Graph {
            root: 0,
            nodes: vec![Value::Callback { data: 1 }, Value::List(vec![0])],
        };
        assert!(matches!(
            encode_legacy(&indirect, Limits::default()),
            Err(Error::Invalid(_))
        ));
        // A previously allocated enclosing list is referenceable from callback
        // data, exactly like any other shared value.
        let enclosing = Graph {
            root: 0,
            nodes: vec![Value::List(vec![1]), Value::Callback { data: 0 }],
        };
        let decoded = decode(
            &encode_legacy(&enclosing, Limits::default())?,
            Limits::default(),
        )?;
        let Value::List(items) = &decoded.nodes[decoded.root] else {
            panic!("list")
        };
        assert!(
            matches!(decoded.nodes[items[0]], Value::Callback { data } if data == decoded.root)
        );
        assert!(matches!(
            decode_with_budget(
                &[0x7e, 0, 0, 0, 0, 25, 13, 3, b'o', b'i', b'd'],
                Limits::default(),
                1
            ),
            Err(Error::Limit("decode allocations"))
        ));
        assert!(matches!(
            encode_legacy_overlay(
                &Graph {
                    root: 0,
                    nodes: vec![Value::None]
                },
                &[Value::Callback { data: 999 }],
                1,
                Limits::default()
            ),
            Err(Error::Invalid(_))
        ));
        Ok(())
    }

    #[test]
    fn aggregate_budget_rejects_nested_pending_container_reservations() {
        // Each list advertises 200 items. The input is long enough for each
        // count check, but nested lists make several allocations coexist before
        // any of them can be filled. Per-container limits alone allow this.
        let mut wire = vec![0x7d, 1];
        for _ in 0..20 {
            wire.extend_from_slice(&[21, 200]);
        }
        wire.extend_from_slice(&[0; 200]);
        assert!(matches!(
            decode_with_budget(&wire, Limits::default(), 4096),
            Err(Error::Limit("decode allocations"))
        ));
        assert!(matches!(
            decode_with_budget(&wire, Limits::default(), 1_000_000),
            Err(Error::Unsupported(0))
        ));
    }

    #[test]
    fn aggregate_budget_covers_reference_map_and_preserves_valid_values() -> Result<()> {
        let mut oversized_map = vec![0x7e];
        oversized_map.extend_from_slice(&500i32.to_le_bytes());
        oversized_map.push(8);
        for index in 1..=500i32 {
            oversized_map.extend_from_slice(&index.to_le_bytes());
        }
        assert!(matches!(
            decode_with_budget(&oversized_map, Limits::default(), 1024),
            Err(Error::Limit("decode allocations"))
        ));

        // A shared cyclic list, a UTF-16 scalar and an unpaired surrogate all
        // retain their exact semantics under a sufficiently large budget.
        for input in [
            &[0x7d, 1, 0x55, 1, 27, 0][..],
            &[0x7d, 1, 41, 0xac, 0x20][..],
            &[0x7d, 1, 41, 0x00, 0xd8][..],
        ] {
            assert_eq!(
                decode_with_budget(input, Limits::default(), 4096)?,
                decode(input, Limits::default())?
            );
        }
        Ok(())
    }
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    #[test]
    fn unpaired_ucs2_units_are_preserved_without_replacement() -> Result<()> {
        for (wire, expected) in [
            (vec![0x7e, 0, 0, 0, 0, 41, 0, 0xd8], vec![0xd800]),
            (
                vec![0x7e, 0, 0, 0, 0, 18, 2, 0, 0xd8, 0x41, 0],
                vec![0xd800, 0x0041],
            ),
        ] {
            let decoded = decode(&wire, Limits::default())?;
            assert_eq!(decoded.nodes[decoded.root], Value::UnicodeUnits(expected));
            let encoded = encode_legacy(&decoded, Limits::default())?;
            assert_eq!(decode(&encoded, Limits::default())?, decoded);
        }
        Ok(())
    }
    #[test]
    fn source_derived_primitive_and_dictionary_fixtures() -> Result<()> {
        // 2014 ReadObject: dictionary serializes value before key.
        let graph = decode(&[0x7e, 0, 0, 0, 0, 22, 1, 9, 15, b'a'], Limits::default())?;
        let Value::Dict(pairs) = &graph.nodes[graph.root] else {
            panic!("dictionary");
        };
        assert_eq!(graph.nodes[pairs[0].0], Value::Bytes(b"a".to_vec()));
        assert_eq!(graph.nodes[pairs[0].1], Value::Int(1));
        assert_eq!(
            decode(&[0x7d, 1, 5, 0x34, 0x12], Limits::default())?.nodes[0],
            Value::Int(0x1234)
        );
        assert_eq!(
            decode(&[0x7d, 1, 41, 0xac, 0x20], Limits::default())?.nodes[0],
            Value::Unicode("€".into())
        );
        assert_eq!(
            decode(&[0x7d, 0, 0, 0, 0, 0, 8], Limits::default())?.nodes[0],
            Value::Int(0)
        );
        assert_eq!(
            decode(&[0x7d, 1, 28, 9, 0, 9, 0, 8], Limits::default())?.nodes[0],
            Value::Int(0)
        );
        assert!(matches!(
            decode(&[0x7d, 1, 28, 8, 0, 9, 0, 8], Limits::default()),
            Err(Error::Invalid("checksum mismatch"))
        ));
        assert_eq!(
            decode(&[0x7d, 1, 17, 1], Limits::default())?.nodes[0],
            Value::StringTable(1)
        );
        // Adler-32 has its sign bit set; the C++ int comparison is bitwise.
        let mut signed_crc = vec![0x7d, 1, 28, 0x14, 0x64, 0xcf, 0xd6, 19, 100];
        signed_crc.extend_from_slice(&[255; 100]);
        assert_eq!(
            decode(&signed_crc, Limits::default())?.nodes[0],
            Value::Bytes(vec![255; 100])
        );
        // Version 0 checksum also includes the trailing shared-object map.
        let legacy_crc = [
            0x7e, 1, 0, 0, 0, 28, 0x74, 0x00, 0x62, 0x03, 0x55, 1, 27, 1, 1, 0, 0, 0,
        ];
        let cyclic = decode(&legacy_crc, Limits::default())?;
        assert_eq!(cyclic.nodes[cyclic.root], Value::List(vec![cyclic.root]));
        Ok(())
    }
    #[test]
    fn references_use_version_specific_numbering_and_preserve_cycles() -> Result<()> {
        let cyclic = decode(&[0x7d, 1, 0x55, 1, 27, 0], Limits::default())?;
        assert_eq!(cyclic.nodes[cyclic.root], Value::List(vec![cyclic.root]));
        let encoded = encode(&cyclic, Limits::default())?;
        assert_eq!(decode(&encoded, Limits::default())?, cyclic);
        let legacy = encode_legacy(&cyclic, Limits::default())?;
        assert_eq!(decode(&legacy, Limits::default())?, cyclic);
        // Map order is encounter order, values are one-based reference slots.
        let old = [
            0x7e, 2, 0, 0, 0, 21, 3, 0x55, 1, 8, 0x53, 1, b'x', 27, 2, 2, 0, 0, 0, 1, 0, 0, 0,
        ];
        let graph = decode(&old, Limits::default())?;
        let Value::List(items) = &graph.nodes[graph.root] else {
            panic!("list")
        };
        assert_eq!(items[0], items[2]);
        assert_ne!(items[0], items[1]);
        Ok(())
    }
    #[test]
    fn rejects_invalid_streams_and_enforces_bounds() {
        let l = Limits::default();
        assert!(matches!(
            decode(&[0x7e, 1, 0, 0, 0, 0x55, 1, 8, 0, 0, 0, 0], l),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            decode(&[0x7d, 1, 27, 0], l),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            decode(&[0x7d, 1, 13, 255, 255, 255, 255, 255], l),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(decode(&[0x7d, 1, 8, 8], l), Err(Error::Trailing)));
        assert!(matches!(
            decode(&[0x7d, 1, 26], l),
            Err(Error::Unsupported(26))
        ));
        let limit = Limits { depth: 1, ..l };
        assert!(matches!(
            decode(&[0x7d, 1, 39, 39, 8], limit),
            Err(Error::Limit("depth"))
        ));
        // An object under construction cannot be referred to from its own class/data.
        assert!(matches!(
            decode(&[0x7d, 1, 0x57, 27, 0, 1], l),
            Err(Error::Invalid(_))
        ));
    }
    #[test]
    fn inert_reduce_and_nested_stream_round_trip() -> Result<()> {
        // reduce, (global, empty tuple), empty list iterator, empty dict iterator
        let wire = [0x7d, 1, 34, 44, 2, 3, b'f', b'o', b'o', 36, 45, 45];
        let graph = decode(&wire, Limits::default())?;
        assert!(matches!(graph.nodes[graph.root], Value::Reduce { .. }));
        let encoded = encode(&graph, Limits::default())?;
        let actual = decode(&encoded, Limits::default())?;
        assert!(matches!(actual.nodes[actual.root], Value::Reduce { .. }));
        let nested = decode(&[0x7d, 1, 43, 3, 0x7d, 1, 8], Limits::default())?;
        assert_eq!(nested.nodes[nested.root], Value::Stream(vec![0x7d, 1, 8]));
        Ok(())
    }
    #[test]
    fn frames_and_bounded_zlib() -> Result<()> {
        let frame = encode_frame(b"abc", 10)?;
        assert!(decode_frame(&frame[..6], 10)?.is_none());
        assert_eq!(decode_frame(&frame, 10)?, Some((b"abc".as_slice(), 7)));
        assert!(matches!(
            decode_frame(&frame, 2),
            Err(Error::Limit("frame"))
        ));
        let mut e = ZlibEncoder::new(Vec::new(), Compression::default());
        e.write_all(&vec![0u8; 32_000])
            .map_err(|_| Error::Compression)?;
        let zipped = e.finish().map_err(|_| Error::Compression)?;
        assert_eq!(unpack_macho(&zipped, 32_000)?.len(), 32_000);
        assert!(matches!(
            unpack_macho(&zipped, 31_999),
            Err(Error::Limit("decompressed bytes"))
        ));
        assert!(unpack_macho(&zipped[..zipped.len() - 2], 32_000).is_err());
        let mut extra = zipped.clone();
        extra.push(0);
        assert!(matches!(unpack_macho(&extra, 32_000), Err(Error::Trailing)));
        Ok(())
    }
    #[test]
    fn dbrow_layout_fixedpoint_nulls_and_rle() -> Result<()> {
        // Source-derived DBRow layout: 8-byte fields, 4-byte fields, bool bits, null bits.
        // The packed stream is independently constructed from alternating zero/literal runs.
        let mut graph = Graph {
            root: 16,
            nodes: vec![
                Value::Global(b"blue.DBRowDescriptor".to_vec()),
                Value::Bytes(b"code".to_vec()),
                Value::Int(3),
                Value::Tuple(vec![1, 2]),
                Value::Bytes(b"flag".to_vec()),
                Value::Int(11),
                Value::Tuple(vec![4, 5]),
                Value::Bytes(b"text".to_vec()),
                Value::Int(130),
                Value::Tuple(vec![7, 8]),
                Value::Bytes(b"money".to_vec()),
                Value::Int(6),
                Value::Tuple(vec![10, 11]),
                Value::Tuple(vec![3, 6, 9, 12]),
                Value::Tuple(vec![13]),
                Value::Tuple(vec![0, 14]),
                Value::DbRow {
                    descriptor: 17,
                    packed: vec![0xd6, 0x39, 0x30, 0xa7, 0x2a, 0x07, 0x09],
                    objects: vec![18],
                },
                Value::Reduce {
                    data: 15,
                    list: vec![],
                    dict: vec![],
                },
                Value::None,
            ],
        };
        let (columns, cells) = dbrow_cells(&graph, 16)?;
        assert_eq!(columns.len(), 4);
        assert_eq!(
            cells,
            vec![
                DbCell::Signed(42),
                DbCell::Boolean(true),
                DbCell::Null,
                DbCell::Currency(12345)
            ]
        );
        let wrong_descriptor = graph.nodes.len();
        graph.nodes.push(Value::DbRow {
            descriptor: 18,
            packed: vec![0xd6, 0x39, 0x30, 0xa7, 0x2a, 0x07, 0x09],
            objects: vec![18],
        });
        let bad_packed = graph.nodes.len();
        graph.nodes.push(Value::DbRow {
            descriptor: 17,
            packed: vec![7],
            objects: vec![18],
        });
        let bad_objects = graph.nodes.len();
        graph.nodes.push(Value::DbRow {
            descriptor: 17,
            packed: vec![],
            objects: vec![],
        });
        let decoder = DbRowDecoder::new(&graph, 17)?;
        assert!(matches!(
            DbRowDecoder::new_with_max_columns(&graph, 17, 3),
            Err(Error::Limit("container items"))
        ));
        assert_eq!(
            DbRowDecoder::new_with_max_columns(&graph, 17, 4)?.columns(),
            columns
        );
        assert_eq!(decoder.columns(), columns);
        assert_eq!(decoder.cells(16)?, cells);
        assert!(matches!(
            decoder.cells(wrong_descriptor),
            Err(Error::Invalid("DBRow descriptor mismatch"))
        ));
        assert!(matches!(
            decoder.cells(bad_packed),
            Err(Error::Invalid("DBRow literal run"))
        ));
        assert!(matches!(
            decoder.cells(bad_objects),
            Err(Error::Invalid("DBRow object count"))
        ));
        assert!(matches!(
            decoder.cells(usize::MAX),
            Err(Error::Invalid("not a DBRow"))
        ));
        let wire = encode_legacy(&graph, Limits::default())?;
        let decoded = decode(&wire, Limits::default())?;
        assert_eq!(dbrow_cells(&decoded, decoded.root)?.1, cells);
        assert!(rle_unpack(&[7], 1).is_err());
        Ok(())
    }

    #[test]
    fn overlay_matches_compact_graph_and_preserves_cross_arena_cycles() -> Result<()> {
        let base = Graph {
            root: usize::MAX,
            nodes: vec![Value::List(vec![2]), Value::Bytes(b"hello".to_vec())],
        };
        let extra = vec![Value::List(vec![0]), Value::Tuple(vec![0, 2, 1, 1])];
        let compact = Graph {
            root: 3,
            nodes: vec![
                base.nodes[0].clone(),
                base.nodes[1].clone(),
                extra[0].clone(),
                extra[1].clone(),
            ],
        };
        let bytes = encode_legacy_overlay(&base, &extra, 3, Limits::default())?;
        assert_eq!(bytes, encode_legacy(&compact, Limits::default())?);
        let decoded = decode(&bytes, Limits::default())?;
        let Value::Tuple(items) = &decoded.nodes[decoded.root] else {
            panic!("tuple")
        };
        assert_eq!(items[2], items[3]);
        let Value::List(a) = &decoded.nodes[items[0]] else {
            panic!("list")
        };
        assert_eq!(a[0], items[1]);
        let Value::List(b) = &decoded.nodes[items[1]] else {
            panic!("list")
        };
        assert_eq!(b[0], items[0]);
        assert_eq!(base.root, usize::MAX);
        assert_eq!(base.nodes[0], Value::List(vec![2]));
        Ok(())
    }

    #[test]
    fn overlay_ignores_large_unreachable_arena_but_flat_encoder_does_not() -> Result<()> {
        let mut nodes = vec![Value::None; 100_000];
        nodes[91_337] = Value::Bytes(b"small".to_vec());
        let base = Graph {
            root: usize::MAX,
            nodes,
        };
        let extra = [Value::Tuple(vec![91_337, 91_337])];
        let limits = Limits {
            nodes: 4,
            shared: 2,
            bytes: 64,
            depth: 3,
            container_items: 2,
        };
        assert!(matches!(
            encode_legacy(&base, limits),
            Err(Error::Limit("nodes"))
        ));
        let wire = encode_legacy_overlay(&base, &extra, base.nodes.len(), limits)?;
        let decoded = decode(&wire, limits)?;
        let Value::Tuple(items) = &decoded.nodes[decoded.root] else {
            panic!("tuple")
        };
        assert_eq!(items[0], items[1]);
        assert_eq!(decoded.nodes[items[0]], Value::Bytes(b"small".to_vec()));
        Ok(())
    }

    #[test]
    fn overlay_validates_cross_references_limits_and_construction_cycles() {
        let base = Graph {
            root: 0,
            nodes: vec![Value::None],
        };
        let limits = Limits::default();
        assert!(matches!(
            encode_legacy_overlay(&base, &[Value::Tuple(vec![2])], 1, limits),
            Err(Error::Invalid("graph node index"))
        ));
        assert!(matches!(
            encode_legacy_overlay(
                &base,
                &[Value::Tuple(vec![0, 0])],
                1,
                Limits {
                    container_items: 1,
                    ..limits
                }
            ),
            Err(Error::Limit("container items"))
        ));
        assert!(matches!(
            encode_legacy_overlay(
                &base,
                &[Value::Tuple(vec![0, 0])],
                1,
                Limits { nodes: 2, ..limits }
            ),
            Err(Error::Limit("nodes"))
        ));
        assert!(matches!(
            encode_legacy_overlay(
                &base,
                &[Value::Bytes(vec![1; 32])],
                1,
                Limits {
                    bytes: 10,
                    ..limits
                }
            ),
            Err(Error::Limit("bytes"))
        ));
        assert!(matches!(
            encode_legacy_overlay(
                &base,
                &[Value::Tuple(vec![0])],
                1,
                Limits {
                    shared: 0,
                    ..limits
                }
            ),
            Err(Error::Limit("shared"))
        ));
        assert!(matches!(
            encode_legacy_overlay(
                &base,
                &[Value::Tuple(vec![2]), Value::Tuple(vec![0])],
                1,
                Limits { depth: 1, ..limits }
            ),
            Err(Error::Limit("depth"))
        ));
        assert!(matches!(
            encode_legacy_overlay(&base, &[Value::Instance { class: 1, state: 0 }], 1, limits),
            Err(Error::Invalid("reference before object construction"))
        ));
    }

    #[test]
    fn overlay_dbrow_descriptor_can_span_both_arenas() -> Result<()> {
        // Descriptor and payload reuse base nodes; row and descriptor arguments
        // are in the overlay. This also exercises reduce validation via GraphView.
        let base = Graph {
            root: 0,
            nodes: vec![
                Value::Global(b"blue.DBRowDescriptor".to_vec()),
                Value::Bytes(b"value".to_vec()),
                Value::Int(3),
            ],
        };
        let extra = vec![
            Value::Tuple(vec![1, 2]),
            Value::Tuple(vec![3]),
            Value::Tuple(vec![4]),
            Value::Tuple(vec![0, 5]),
            Value::Reduce {
                data: 6,
                list: vec![],
                dict: vec![],
            },
            Value::DbRow {
                descriptor: 7,
                packed: vec![0x07, 42],
                objects: vec![],
            },
        ];
        let mut nodes = base.nodes.clone();
        nodes.extend(extra.clone());
        let compact = Graph { root: 8, nodes };
        let bytes = encode_legacy_overlay(&base, &extra, 8, Limits::default())?;
        assert_eq!(bytes, encode_legacy(&compact, Limits::default())?);
        let decoded = decode(&bytes, Limits::default())?;
        assert_eq!(
            dbrow_cells(&decoded, decoded.root)?.1,
            vec![DbCell::Signed(42)]
        );
        let mut rows = extra.clone();
        rows.push(Value::DbRow {
            descriptor: 7,
            packed: vec![0x07, 43],
            objects: vec![],
        });
        rows.push(Value::Tuple(vec![8, 9]));
        let repeated = encode_legacy_overlay(&base, &rows, 10, Limits::default())?;
        let repeated = decode(&repeated, Limits::default())?;
        let Value::Tuple(row_ids) = &repeated.nodes[repeated.root] else {
            panic!("rows")
        };
        assert_eq!(
            dbrow_cells(&repeated, row_ids[0])?.1,
            vec![DbCell::Signed(42)]
        );
        assert_eq!(
            dbrow_cells(&repeated, row_ids[1])?.1,
            vec![DbCell::Signed(43)]
        );
        assert!(matches!(
            encode_legacy_overlay(
                &base,
                &extra,
                8,
                Limits {
                    container_items: 0,
                    ..Limits::default()
                }
            ),
            Err(Error::Limit("container items"))
        ));
        Ok(())
    }
}

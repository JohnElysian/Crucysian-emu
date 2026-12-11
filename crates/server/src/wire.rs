//! Plain values in and out of the client's marshal graph, so a service method reads
//! its arguments and builds its reply in a few lines.
use anyhow::{Context, Result, bail, ensure};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy, pack_dbrow_literals, resolve_bytes,
};
use std::{collections::BTreeSet, sync::Arc};

/// Text as the client sent it, in any script. Unicode arrives as is; a lone
/// surrogate (half an emoji, say) becomes U+FFFD, since stored text is UTF-8;
/// byte strings are cp1252, the client's default encoding. The one decoder for
/// every text a player types: names, chat, mail, notes, labels, searches.
pub fn client_text(graph: &Graph, node: NodeId, strings: &[Vec<u8>]) -> Result<String> {
    Ok(match graph.nodes.get(node) {
        Some(Value::Unicode(text)) => text.clone(),
        Some(Value::UnicodeUnits(units)) => String::from_utf16_lossy(units),
        Some(Value::Bytes(_) | Value::StringTable(_)) => {
            crucysian_domain::text::cp1252_text(resolve_bytes(graph, node, strings)?)
        }
        _ => bail!("expected text"),
    })
}

const DEPTH: usize = 16;

/// An argument the client sent.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum In {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    List(Vec<In>),
    Dict(Vec<(In, In)>),
    /// Anything else. Nothing in the client sends one where a method reads it.
    Other,
}
impl In {
    fn read(graph: &Graph, node: NodeId, strings: &[Vec<u8>], depth: usize) -> Result<Self> {
        ensure!(depth < DEPTH, "argument nesting");
        let value = graph.nodes.get(node).context("argument node")?;
        let list = |items: &[NodeId]| -> Result<Vec<In>> {
            items
                .iter()
                .map(|item| Self::read(graph, *item, strings, depth + 1))
                .collect()
        };
        Ok(match value {
            Value::None => Self::None,
            Value::Bool(value) => Self::Bool(*value),
            Value::Int(value) => Self::Int(*value),
            Value::Long(_) => Self::Int(crate::bulk_service::integer(value)?),
            Value::Float(value) => Self::Float(*value),
            Value::Unicode(_) | Value::UnicodeUnits(_) | Value::Bytes(_) | Value::StringTable(_) => {
                Self::Text(client_text(graph, node, strings)?)
            }
            Value::Tuple(items) | Value::List(items) => Self::List(list(items)?),
            Value::Dict(pairs) => Self::Dict(
                pairs
                    .iter()
                    .map(|(key, value)| {
                        Ok((
                            Self::read(graph, *key, strings, depth + 1)?,
                            Self::read(graph, *value, strings, depth + 1)?,
                        ))
                    })
                    .collect::<Result<_>>()?,
            ),
            // util.KeyVal and its kin arrive as an instance over their attributes.
            Value::Instance { state, .. } => Self::read(graph, *state, strings, depth + 1)?,
            // A python set arrives as a reduce over (class, (items,)).
            Value::Reduce { data, .. } => {
                let Some(Value::Tuple(parts)) = graph.nodes.get(*data) else {
                    return Ok(Self::Other);
                };
                match (
                    parts.first().and_then(|n| graph.nodes.get(*n)),
                    parts.get(1),
                ) {
                    (Some(Value::Global(name)), Some(args))
                        if name.ends_with(b"set") || name.ends_with(b"KeyVal") =>
                    {
                        match Self::read(graph, *args, strings, depth + 1)? {
                            Self::List(mut args) if args.len() == 1 => args.remove(0),
                            other => other,
                        }
                    }
                    _ => Self::Other,
                }
            }
            _ => Self::Other,
        })
    }
    pub(crate) fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            Self::Bool(value) => Some(i64::from(*value)),
            Self::Float(value)
                if value.is_finite()
                    && value.fract() == 0.0
                    && *value >= i64::MIN as f64
                    && *value < 9_223_372_036_854_775_808.0 =>
            {
                Some(*value as i64)
            }
            _ => None,
        }
    }
    pub(crate) fn as_float(&self) -> Option<f64> {
        match self {
            Self::Float(value) => Some(*value),
            Self::Int(value) => Some(*value as f64),
            _ => None,
        }
    }
    /// ISK on the wire is a decimal-valued Python number. Never turn a malformed
    /// or fractional quote into a free/default contract, or saturate an overflow.
    pub(crate) fn isk_minor(&self) -> Result<i64> {
        match self {
            Self::Int(value) if *value >= 0 => {
                value.checked_mul(100).context("ISK amount overflow")
            }
            Self::Float(value) if value.is_finite() && *value >= 0.0 => {
                let cents = (*value * 100.0).round();
                ensure!(cents < 9_223_372_036_854_775_808.0, "ISK amount overflow");
                Ok(cents as i64)
            }
            _ => bail!("invalid ISK amount"),
        }
    }
    pub(crate) fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
    pub(crate) fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
    /// A named attribute of a dict or instance argument.
    pub(crate) fn field(&self, name: &str) -> Option<&In> {
        let Self::Dict(pairs) = self else { return None };
        pairs
            .iter()
            .find(|(key, _)| key.as_text() == Some(name))
            .map(|(_, value)| value)
    }
}

/// A method's positional and keyword arguments, owned, so they can go to a worker.
#[derive(Clone, Debug, Default)]
pub(crate) struct Args {
    pub(crate) items: Vec<In>,
    pub(crate) keywords: Vec<(String, In)>,
}
impl Args {
    pub(crate) fn read(
        graph: &Graph,
        args: NodeId,
        kwargs: Option<NodeId>,
        strings: &[Vec<u8>],
    ) -> Result<Self> {
        let items = match In::read(graph, args, strings, 0)? {
            In::List(items) => items,
            _ => bail!("arguments must be a tuple"),
        };
        let mut keywords = Vec::new();
        if let Some(node) = kwargs
            && let In::Dict(pairs) = In::read(graph, node, strings, 0)?
        {
            for (key, value) in pairs {
                if let In::Text(key) = key {
                    keywords.push((key, value));
                }
            }
        }
        Ok(Self { items, keywords })
    }
    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }
    pub(crate) fn get(&self, index: usize) -> Option<&In> {
        self.items.get(index).filter(|value| !value.is_none())
    }
    pub(crate) fn int(&self, index: usize) -> Result<i64> {
        self.items
            .get(index)
            .and_then(In::as_int)
            .with_context(|| format!("argument {index} must be an integer"))
    }
    pub(crate) fn id(&self, index: usize) -> Result<u64> {
        let value = self.int(index)?;
        ensure!(value > 0, "argument {index} must be a positive identity");
        Ok(value as u64)
    }
    pub(crate) fn opt_int(&self, index: usize) -> Option<i64> {
        self.items.get(index).and_then(In::as_int)
    }
    pub(crate) fn float(&self, index: usize) -> Result<f64> {
        self.items
            .get(index)
            .and_then(In::as_float)
            .with_context(|| format!("argument {index} must be a number"))
    }
    pub(crate) fn text(&self, index: usize) -> Result<&str> {
        self.items
            .get(index)
            .and_then(In::as_text)
            .with_context(|| format!("argument {index} must be text"))
    }
    pub(crate) fn opt_text(&self, index: usize) -> Option<&str> {
        self.items.get(index).and_then(In::as_text)
    }
    pub(crate) fn truth(&self, index: usize) -> bool {
        match self.items.get(index) {
            Some(In::Bool(value)) => *value,
            Some(In::Int(value)) => *value != 0,
            Some(In::Text(text)) => !text.is_empty(),
            Some(In::List(items)) => !items.is_empty(),
            _ => false,
        }
    }
    /// A list, tuple or set of identities, or the keys of a dict.
    pub(crate) fn ids(&self, index: usize) -> Result<Vec<u64>> {
        let values: Vec<&In> = match self.items.get(index) {
            Some(In::List(items)) => items.iter().collect(),
            Some(In::Dict(pairs)) => pairs.iter().map(|(key, _)| key).collect(),
            Some(In::None) | None => Vec::new(),
            _ => bail!("argument {index} must be a list of identities"),
        };
        values
            .into_iter()
            .map(|value| {
                let value = value.as_int().context("identity list entry")?;
                ensure!(value > 0, "identity list entry must be positive");
                Ok(value as u64)
            })
            .collect()
    }
    pub(crate) fn keyword(&self, name: &str) -> Option<&In> {
        self.keywords
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
            .filter(|value| !value.is_none())
    }
}

/// What a column of a row holds. Everything numeric is eight bytes wide, which keeps
/// the row layout simple: the client reads columns by name, whatever their width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Int,
    Float,
    /// Wallclock filetime.
    Time,
    Text,
}
impl Kind {
    fn db_type(self) -> i64 {
        match self {
            Self::Int => 20,
            Self::Float => 5,
            Self::Time => 64,
            Self::Text => 130,
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Cell {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
}
impl From<i64> for Cell {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}
impl From<u64> for Cell {
    fn from(value: u64) -> Self {
        Self::Int(value as i64)
    }
}
impl From<f64> for Cell {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}
impl From<&str> for Cell {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}
impl From<String> for Cell {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}
impl<T: Into<Cell>> From<Option<T>> for Cell {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}
/// `row![a, b, c]` turns anything cell-like into a row.
#[macro_export]
macro_rules! row {
    ($($cell:expr),* $(,)?) => { vec![$($crate::wire::Cell::from($cell)),*] };
}

pub(crate) type Columns = &'static [(&'static str, Kind)];

/// A `dbutil.CRowset`.
pub(crate) fn rows(columns: Columns, rows: Vec<Vec<Cell>>) -> Out {
    Out::Rows(columns, rows)
}
/// A single `blue.DBRow`.
pub(crate) fn row(columns: Columns, row: Vec<Cell>) -> Out {
    Out::Row(columns, row)
}

/// A reply or event argument, in the shapes the client actually reads.
#[derive(Clone, Debug)]
pub(crate) enum Out {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    /// A Python byte string: attribute and column names, which a DBRow only
    /// accepts as `str` (00739:77).
    Name(&'static str),
    Tuple(Vec<Out>),
    List(Vec<Out>),
    Dict(Vec<(Out, Out)>),
    /// `util.KeyVal`.
    KeyVal(Vec<(&'static str, Out)>),
    Rows(Columns, Vec<Vec<Cell>>),
    Row(Columns, Vec<Cell>),
    /// A `dbutil.CIndexedRowset`: a dict of rows keyed by one column.
    Indexed(Columns, &'static str, Vec<Vec<Cell>>),
    /// The client's own `util.IndexRowset`, for lists its handlers add rows to by
    /// column name (see `python_rowset`).
    PythonIndexed(Columns, &'static str, Vec<Vec<Cell>>),
    /// A new-style pass-by-value class whose attributes the client reads directly,
    /// sent as pickle's `__newobj__` form: `cls.__new__(cls)`, then its `__dict__`.
    /// The plain object form serves old-style classes (util.Rowset, util.Moniker);
    /// new-style ones such as util.PagedResultSet fail to unpickle from it.
    Instance(&'static str, Vec<(&'static str, Out)>),
    /// A graph some other part of the server already prepared.
    Prepared(Arc<Graph>),
    /// `util.Moniker`: what the client binds to reach a service object (00591:14).
    Moniker {
        service: &'static str,
        node: u64,
        key: i64,
    },
}
impl From<Cell> for Out {
    fn from(value: Cell) -> Self {
        match value {
            Cell::Null => Self::None,
            Cell::Int(value) => Self::Int(value),
            Cell::Float(value) => Self::Float(value),
            Cell::Text(value) => Self::Text(value),
        }
    }
}
impl From<i64> for Out {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}
impl From<u64> for Out {
    fn from(value: u64) -> Self {
        Self::Int(value as i64)
    }
}
impl From<bool> for Out {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}
impl From<f64> for Out {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}
impl From<&str> for Out {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}
impl From<String> for Out {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}
impl<T: Into<Out>> From<Option<T>> for Out {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::None, Into::into)
    }
}

use crucysian_protocol::push;
/// A client-side `util.Rowset`, or a `util.IndexRowset` keyed by `key`: old-style
/// pass-by-value classes whose pickled state is their attributes (00746:25, :251). Their
/// header is a list of column-name strings, which change handlers build new rows from
/// (01015:135); a DBRowDescriptor-backed CRowset breaks those handlers.
pub(crate) fn python_rowset(
    graph: &mut Graph,
    header: &[&[u8]],
    lines: Vec<Vec<Value>>,
    key: Option<&[u8]>,
) -> Result<NodeId> {
    let names = header
        .iter()
        .map(|name| push(graph, Value::Bytes(name.to_vec())))
        .collect();
    let names = push(graph, Value::List(names));
    let header_key = push(graph, Value::Bytes(b"header".to_vec()));
    let (class, mut state): (&[u8], _) = match key {
        None => (b"util.Rowset", Vec::new()),
        Some(_) => (b"util.IndexRowset", Vec::new()),
    };
    state.push((header_key, names));
    match key {
        None => {
            let lines = lines
                .into_iter()
                .map(|line| {
                    let cells = line.into_iter().map(|value| push(graph, value)).collect();
                    push(graph, Value::List(cells))
                })
                .collect();
            let lines = push(graph, Value::List(lines));
            let lines_key = push(graph, Value::Bytes(b"lines".to_vec()));
            state.push((lines_key, lines));
        }
        Some(name) => {
            let at = header
                .iter()
                .position(|column| *column == name)
                .context("index column not in header")?;
            let mut items = Vec::with_capacity(lines.len());
            for line in lines {
                let id = push(graph, line.get(at).cloned().context("index cell")?);
                let cells = line.into_iter().map(|value| push(graph, value)).collect();
                items.push((id, push(graph, Value::List(cells))));
            }
            let items = push(graph, Value::Dict(items));
            let items_key = push(graph, Value::Bytes(b"items".to_vec()));
            let id_key = push(graph, Value::Bytes(b"idName".to_vec()));
            let id_name = push(graph, Value::Bytes(name.to_vec()));
            state.push((items_key, items));
            state.push((id_key, id_name));
        }
    }
    let state = push(graph, Value::Dict(state));
    let class = push(graph, Value::Bytes(class.to_vec()));
    Ok(push(graph, Value::Instance { class, state }))
}
/// A cell as a plain Python value, for the client's own Python rowsets.
fn plain(cell: Cell) -> Value {
    match cell {
        Cell::Null => Value::None,
        Cell::Int(value) => Value::Int(value),
        Cell::Float(value) => Value::Float(value),
        Cell::Text(value) => Value::Unicode(value),
    }
}
fn descriptor(graph: &mut Graph, columns: Columns) -> NodeId {
    let class = push(graph, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut header = Vec::with_capacity(columns.len());
    for (name, kind) in columns {
        let name = push(graph, Value::Bytes(name.as_bytes().to_vec()));
        let kind = push(graph, Value::Int(kind.db_type()));
        header.push(push(graph, Value::Tuple(vec![name, kind])));
    }
    let header = push(graph, Value::Tuple(header));
    let args = push(graph, Value::Tuple(vec![header]));
    let constructor = push(graph, Value::Tuple(vec![class, args]));
    push(
        graph,
        Value::Reduce {
            data: constructor,
            list: vec![],
            dict: vec![],
        },
    )
}
fn db_row(
    graph: &mut Graph,
    descriptor: NodeId,
    columns: Columns,
    cells: Vec<Cell>,
    max_bytes: usize,
) -> Result<NodeId> {
    ensure!(cells.len() == columns.len(), "row cell count");
    let literals = columns
        .iter()
        .filter(|(_, kind)| *kind != Kind::Text)
        .count();
    let null_start = literals * 8;
    let mut raw = vec![0_u8; null_start + columns.len().div_ceil(8)];
    let mut objects = Vec::new();
    let mut at = 0;
    for (index, ((_, kind), cell)) in columns.iter().zip(cells).enumerate() {
        let slot = (*kind != Kind::Text).then(|| {
            at += 8;
            at - 8
        });
        match (kind, cell, slot) {
            (Kind::Int | Kind::Time, Cell::Int(value), Some(slot)) => {
                raw[slot..slot + 8].copy_from_slice(&value.to_le_bytes());
            }
            (Kind::Float, Cell::Float(value), Some(slot)) => {
                raw[slot..slot + 8].copy_from_slice(&value.to_le_bytes());
            }
            (Kind::Float, Cell::Int(value), Some(slot)) => {
                raw[slot..slot + 8].copy_from_slice(&(value as f64).to_le_bytes());
            }
            (Kind::Int | Kind::Time, Cell::Float(value), Some(slot)) => {
                raw[slot..slot + 8].copy_from_slice(&(value as i64).to_le_bytes());
            }
            (Kind::Text, Cell::Text(text), None) => {
                objects.push(push(graph, Value::Unicode(text)));
            }
            (Kind::Text, Cell::Int(value), None) => {
                objects.push(push(graph, Value::Unicode(value.to_string())));
            }
            (Kind::Text, Cell::Float(value), None) => {
                objects.push(push(graph, Value::Unicode(value.to_string())));
            }
            (_, Cell::Null, slot) => {
                raw[null_start + index / 8] |= 1 << (index % 8);
                if slot.is_none() {
                    objects.push(push(graph, Value::None));
                }
            }
            _ => bail!("row cell does not match its column"),
        }
    }
    let packed = pack_dbrow_literals(&raw, max_bytes)?;
    Ok(push(
        graph,
        Value::DbRow {
            descriptor,
            packed,
            objects,
        },
    ))
}
impl Out {
    fn add(self, graph: &mut Graph, max_bytes: usize) -> Result<NodeId> {
        Ok(match self {
            Self::None => push(graph, Value::None),
            Self::Bool(value) => push(graph, Value::Bool(value)),
            Self::Int(value) => push(graph, Value::Int(value)),
            Self::Float(value) => push(graph, Value::Float(value)),
            Self::Text(value) => push(graph, Value::Unicode(value)),
            Self::Name(value) => push(graph, Value::Bytes(value.as_bytes().to_vec())),
            Self::Tuple(items) => {
                let items = items
                    .into_iter()
                    .map(|item| item.add(graph, max_bytes))
                    .collect::<Result<_>>()?;
                push(graph, Value::Tuple(items))
            }
            Self::List(items) => {
                let items = items
                    .into_iter()
                    .map(|item| item.add(graph, max_bytes))
                    .collect::<Result<_>>()?;
                push(graph, Value::List(items))
            }
            Self::Dict(pairs) => {
                let pairs = pairs
                    .into_iter()
                    .map(|(key, value)| {
                        Ok((key.add(graph, max_bytes)?, value.add(graph, max_bytes)?))
                    })
                    .collect::<Result<_>>()?;
                push(graph, Value::Dict(pairs))
            }
            Self::KeyVal(fields) => {
                let mut pairs = Vec::with_capacity(fields.len());
                for (name, value) in fields {
                    let key = push(graph, Value::Bytes(name.as_bytes().to_vec()));
                    pairs.push((key, value.add(graph, max_bytes)?));
                }
                let state = push(graph, Value::Dict(pairs));
                // An instance's class is a plain string, never a global.
                let class = push(graph, Value::Bytes(b"util.KeyVal".to_vec()));
                push(graph, Value::Instance { class, state })
            }
            Self::Rows(columns, rows) => {
                let descriptor = descriptor(graph, columns);
                let mut encoded = Vec::with_capacity(rows.len());
                for row in rows {
                    encoded.push(db_row(graph, descriptor, columns, row, max_bytes)?);
                }
                let class = push(graph, Value::Global(b"dbutil.CRowset".to_vec()));
                let class = push(graph, Value::Tuple(vec![class]));
                let key = push(graph, Value::Bytes(b"header".to_vec()));
                let state = push(graph, Value::Dict(vec![(key, descriptor)]));
                let data = push(graph, Value::Tuple(vec![class, state]));
                push(
                    graph,
                    Value::NewObj {
                        data,
                        list: encoded,
                        dict: vec![],
                    },
                )
            }
            Self::Row(columns, cells) => {
                let descriptor = descriptor(graph, columns);
                db_row(graph, descriptor, columns, cells, max_bytes)?
            }
            Self::Indexed(columns, key, rows) => {
                let at = columns
                    .iter()
                    .position(|(name, _)| *name == key)
                    .context("index column")?;
                let descriptor = descriptor(graph, columns);
                let mut pairs = Vec::with_capacity(rows.len());
                for row in rows {
                    let id = match row.get(at) {
                        Some(Cell::Int(value)) => push(graph, Value::Int(*value)),
                        Some(Cell::Text(value)) => push(graph, Value::Unicode(value.clone())),
                        _ => bail!("index column value"),
                    };
                    pairs.push((id, db_row(graph, descriptor, columns, row, max_bytes)?));
                }
                let class = push(graph, Value::Global(b"dbutil.CIndexedRowset".to_vec()));
                let class = push(graph, Value::Tuple(vec![class]));
                let header = push(graph, Value::Bytes(b"header".to_vec()));
                let name = push(graph, Value::Bytes(b"columnName".to_vec()));
                let column = push(graph, Value::Bytes(key.as_bytes().to_vec()));
                let state = push(
                    graph,
                    Value::Dict(vec![(header, descriptor), (name, column)]),
                );
                let data = push(graph, Value::Tuple(vec![class, state]));
                push(
                    graph,
                    Value::NewObj {
                        data,
                        list: vec![],
                        dict: pairs,
                    },
                )
            }
            Self::PythonIndexed(columns, key, rows) => {
                let header: Vec<&[u8]> = columns.iter().map(|(name, _)| name.as_bytes()).collect();
                let lines = rows
                    .into_iter()
                    .map(|row| row.into_iter().map(plain).collect())
                    .collect();
                python_rowset(graph, &header, lines, Some(key.as_bytes()))?
            }
            Self::Instance(class, fields) => {
                let mut pairs = Vec::with_capacity(fields.len());
                for (name, value) in fields {
                    let key = push(graph, Value::Bytes(name.as_bytes().to_vec()));
                    pairs.push((key, value.add(graph, max_bytes)?));
                }
                let state = push(graph, Value::Dict(pairs));
                let class = push(graph, Value::Global(class.as_bytes().to_vec()));
                let class = push(graph, Value::Tuple(vec![class]));
                let data = push(graph, Value::Tuple(vec![class, state]));
                push(
                    graph,
                    Value::NewObj {
                        data,
                        list: vec![],
                        dict: vec![],
                    },
                )
            }
            Self::Moniker { service, node, key } => {
                let service = push(graph, Value::Bytes(service.as_bytes().to_vec()));
                let node = push(graph, Value::Int(node as i64));
                let key = push(graph, Value::Int(key));
                let check = push(graph, Value::None);
                let state = push(graph, Value::Tuple(vec![service, node, key, check]));
                let class = push(graph, Value::Bytes(b"util.Moniker".to_vec()));
                push(graph, Value::Instance { class, state })
            }
            Self::Prepared(prepared) => {
                let offset = graph.nodes.len();
                graph.nodes.extend(
                    prepared
                        .nodes
                        .iter()
                        .map(|value| rebase(value.clone(), offset)),
                );
                offset + prepared.root
            }
        })
    }
    pub(crate) fn graph(self, limits: Limits) -> Result<Graph> {
        let mut graph = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        graph.root = self.add(&mut graph, limits.bytes)?;
        encode_legacy(&graph, limits)?;
        Ok(graph)
    }
}
fn rebase(value: Value, offset: NodeId) -> Value {
    let shift = |items: Vec<NodeId>| items.into_iter().map(|n| n + offset).collect();
    let shift_pairs = |pairs: Vec<(NodeId, NodeId)>| {
        pairs
            .into_iter()
            .map(|(a, b)| (a + offset, b + offset))
            .collect()
    };
    match value {
        Value::Tuple(items) => Value::Tuple(shift(items)),
        Value::List(items) => Value::List(shift(items)),
        Value::Dict(pairs) => Value::Dict(shift_pairs(pairs)),
        Value::Instance { class, state } => Value::Instance {
            class: class + offset,
            state: state + offset,
        },
        Value::Reduce { data, list, dict } => Value::Reduce {
            data: data + offset,
            list: shift(list),
            dict: shift_pairs(dict),
        },
        Value::NewObj { data, list, dict } => Value::NewObj {
            data: data + offset,
            list: shift(list),
            dict: shift_pairs(dict),
        },
        Value::Callback { data } => Value::Callback {
            data: data + offset,
        },
        Value::DbRow {
            descriptor,
            packed,
            objects,
        } => Value::DbRow {
            descriptor: descriptor + offset,
            packed,
            objects: shift(objects),
        },
        other => other,
    }
}

/// A SQLite value as a row cell. Blobs have no meaning on the wire, so they read as null.
pub(crate) fn cell(value: rusqlite::types::Value) -> Cell {
    use rusqlite::types::Value as Sql;
    match value {
        Sql::Null | Sql::Blob(_) => Cell::Null,
        Sql::Integer(value) => Cell::Int(value),
        Sql::Real(value) => Cell::Float(value),
        Sql::Text(value) => Cell::Text(value),
    }
}
/// Rows straight from a query whose columns line up with `columns`.
pub(crate) fn sql_cells(rows: Vec<Vec<rusqlite::types::Value>>) -> Vec<Vec<Cell>> {
    rows.into_iter()
        .map(|row| row.into_iter().map(cell).collect())
        .collect()
}
/// A client change dict: `{column: (old, new)}`, keyed by byte-string column names.
/// The client applies it with `row[key] = new`, which a DBRow refuses for unicode.
pub(crate) fn change(pairs: Vec<(&'static str, Out, Out)>) -> Out {
    Out::Dict(
        pairs
            .into_iter()
            .map(|(name, old, new)| (Out::Name(name), Out::Tuple(vec![old, new])))
            .collect(),
    )
}
/// The distinct values of a list, sorted, for fanout targets.
pub(crate) fn distinct(values: impl IntoIterator<Item = u64>) -> Vec<u64> {
    values
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{DbCell, dbrow_cells, decode};

    const COLUMNS: Columns = &[
        ("itemID", Kind::Int),
        ("name", Kind::Text),
        ("price", Kind::Float),
        ("empty", Kind::Int),
        ("note", Kind::Text),
        ("when", Kind::Time),
    ];

    #[test]
    fn rows_decode_to_the_cells_they_were_given() -> Result<()> {
        let limits = Limits::default();
        let reply = rows(
            COLUMNS,
            vec![row![
                7_i64,
                "Rifter",
                1.5_f64,
                None::<i64>,
                None::<String>,
                9_i64
            ]],
        );
        let wire = encode_legacy(&reply.graph(limits)?, limits)?;
        let graph = decode(&wire, limits)?;
        let Value::NewObj { list, .. } = &graph.nodes[graph.root] else {
            bail!("not a rowset")
        };
        let (_, cells) = dbrow_cells(&graph, list[0])?;
        assert_eq!(cells[0], DbCell::Signed(7));
        let DbCell::Object(name) = cells[1] else {
            bail!("name is not an object")
        };
        assert_eq!(graph.nodes[name], Value::Unicode("Rifter".into()));
        assert_eq!(cells[2], DbCell::Float64(1.5));
        assert_eq!(cells[3], DbCell::Null);
        assert_eq!(cells[4], DbCell::Null);
        assert_eq!(cells[5], DbCell::Unsigned(9));
        Ok(())
    }

    #[test]
    fn decimal_isk_is_preserved_and_invalid_amounts_never_become_free() -> Result<()> {
        assert_eq!(In::Float(250.01).isk_minor()?, 25_001);
        assert_eq!(In::Float(0.01).isk_minor()?, 1);
        assert_eq!(In::Int(250).isk_minor()?, 25_000);
        for amount in [
            In::None,
            In::Bool(true),
            In::Float(-1.0),
            In::Float(f64::NAN),
            In::Float(f64::INFINITY),
            In::Int(i64::MAX),
        ] {
            assert!(amount.isk_minor().is_err());
        }
        Ok(())
    }

    #[test]
    fn arguments_come_through_as_plain_values() -> Result<()> {
        let mut graph = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        let one = push(&mut graph, Value::Int(5));
        let name = push(&mut graph, Value::Unicode("a".into()));
        let list = push(&mut graph, Value::List(vec![one, one]));
        let root = push(&mut graph, Value::Tuple(vec![one, name, list]));
        let args = Args::read(&graph, root, None, &[])?;
        assert_eq!(args.int(0)?, 5);
        assert_eq!(args.text(1)?, "a");
        assert_eq!(args.ids(2)?, vec![5, 5]);
        assert!(args.int(9).is_err());
        Ok(())
    }
}

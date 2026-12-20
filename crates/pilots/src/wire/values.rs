//! Small constructors and borrowed read views over the existing inert Blue arena.
//! References and DBRow values are always interpreted in their own graph.
use anyhow::{Context, Result, ensure};
use crucysian_protocol::{
    DbCell, Graph, Limits, NodeId, Value, dbrow_cells, decode,
    object_refs::{NestedBudget, Reference, positive_ref_id},
    push, resolve_bytes,
};
use std::sync::Arc;
pub type Strings = Arc<Vec<Vec<u8>>>;
pub const LIMITS: Limits = Limits {
    bytes: 32 * 1024 * 1024,
    nodes: 1_000_000,
    depth: 64,
    container_items: 500_000,
    shared: 500_000,
};

#[derive(Clone)]
pub enum Arg {
    Nil,
    I(i64),
    F(f64),
    B(bool),
    Text(String),
    Bytes(Vec<u8>),
    Tuple(Vec<Arg>),
    List(Vec<Arg>),
    Dict(Vec<(&'static str, Arg)>),
    Ids(Vec<(i64, Arg)>),
    Kv(Vec<(&'static str, Arg)>),
    Named(&'static str, Vec<Arg>),
}
pub fn tag(name: &str) -> Arg {
    Arg::Bytes(name.as_bytes().to_vec())
}
impl Arg {
    pub fn put(self, g: &mut Graph) -> NodeId {
        let val = match self {
            Self::Nil => Value::None,
            Self::I(v) => Value::Int(v),
            Self::F(v) => Value::Float(v),
            Self::B(v) => Value::Bool(v),
            Self::Text(v) => Value::Unicode(v),
            Self::Bytes(v) => Value::Bytes(v),
            Self::Tuple(v) => Value::Tuple(v.into_iter().map(|n| n.put(g)).collect()),
            Self::List(v) => Value::List(v.into_iter().map(|n| n.put(g)).collect()),
            Self::Dict(v) => Value::Dict(
                v.into_iter()
                    .map(|(name, x)| (tag(name).put(g), x.put(g)))
                    .collect(),
            ),
            Self::Ids(v) => Value::Dict(
                v.into_iter()
                    .map(|(id, x)| (Self::I(id).put(g), x.put(g)))
                    .collect(),
            ),
            Self::Kv(v) => {
                let class = tag("util.KeyVal").put(g);
                let state = Self::Dict(v).put(g);
                Value::Instance { class, state }
            }
            Self::Named(name, args) => {
                let class = push(g, Value::Global(name.as_bytes().to_vec()));
                let mut values = vec![class];
                values.extend(args.into_iter().map(|n| n.put(g)));
                let args = push(g, Value::Tuple(values));
                let data = push(g, Value::Tuple(vec![args]));
                Value::NewObj {
                    data,
                    list: vec![],
                    dict: vec![],
                }
            }
        };
        push(g, val)
    }
    pub fn encode(self) -> Result<Vec<u8>> {
        let mut g = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        g.root = self.put(&mut g);
        Ok(crucysian_protocol::encode_legacy(&g, LIMITS)?)
    }
}

pub struct Reply {
    pub graph: Graph,
    pub table: Strings,
    pub refs: Vec<Handle>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handle {
    pub id: Vec<u8>,
    pub reference: i64,
}

impl Reply {
    pub fn new(graph: Graph, table: Strings, refs: Vec<Handle>) -> Result<Self> {
        let mut reply = Self { graph, table, refs };
        let root = reply.root();
        if let Value::Instance { class, state } = *root.value()
            && root.at(class).bytes() == Some(b"objectCaching.CachedMethodCallResult")
        {
            let data = root
                .at(state)
                .index(1)
                .and_then(Node::bytes)
                .context("Cached result has no value")?;
            reply.graph = decode(data, LIMITS)?;
        }
        Ok(reply)
    }
    pub fn root(&self) -> Node<'_> {
        self.node(self.graph.root)
    }
    pub fn node(&self, n: usize) -> Node<'_> {
        Node {
            g: &self.graph,
            t: &self.table,
            id: n,
        }
    }
    pub fn handle(&self, node: Node<'_>) -> Result<Handle> {
        let l = Limits::default();
        let mut b = NestedBudget::new(l, l.bytes, l.nodes, 1024 * 1024, 256 * 1024, 1)?;
        let r = Reference::decode(node.g, node.id, node.t, &mut b, 64)?;
        let h = Handle {
            id: resolve_bytes(r.graph(), r.object_id(), node.t)?.to_vec(),
            reference: positive_ref_id(r.graph(), r.ref_id())?,
        };
        ensure!(self.refs.contains(&h), "Missing bound object metadata");
        Ok(h)
    }
    pub fn rows(&self) -> impl Iterator<Item = Row<'_>> {
        self.root().items().filter_map(Node::row)
    }
}

/// Verify even an empty service reply before trusting it as evidence of
/// absent jobs, assets or applications. Required columns are signed DBTYPE_I8.
pub(crate) fn checked_rows<const N: usize>(
    root: Node<'_>,
    index: Option<&str>,
    required: [&str; N],
) -> Option<usize> {
    use crucysian_protocol::{Value, dbrow_schema};
    let Value::NewObj { data, list, dict } = root.value() else {
        return None;
    };
    // An alliance inbox and outbox have the very same columns. Only the
    // index tells them apart when empty. Both registry services supply the
    // DBRow header even on an empty response (server wire::Out::Rows/Indexed).
    let constructor = root.at(*data);
    let metadata = constructor.index(1)?;
    let Value::Global(class) = constructor.index(0)?.index(0)?.value() else {
        return None;
    };
    let count = match index {
        Some(key)
            if class == b"dbutil.CIndexedRowset"
                && list.is_empty()
                && metadata.get("columnName")?.text()? == key =>
        {
            dict.len()
        }
        None if class == b"dbutil.CRowset"
            && dict.is_empty()
            && metadata.get("columnName").is_none() =>
        {
            list.len()
        }
        _ => return None,
    };
    let header = metadata.get("header")?;
    let columns = dbrow_schema(root.g, header.id).ok()?;
    for field in required {
        let mut found = columns
            .iter()
            .filter(|c| root.at(c.name).text() == Some(field));
        if found.next()?.db_type != 20 || found.next().is_some() {
            return None;
        }
    }
    Some(count)
}

#[derive(Clone, Copy)]
pub struct Node<'a> {
    pub g: &'a Graph,
    pub t: &'a [Vec<u8>],
    pub id: usize,
}
impl<'a> Node<'a> {
    pub fn at(self, id: usize) -> Self {
        Self { id, ..self }
    }
    pub fn value(self) -> &'a Value {
        &self.g.nodes[self.id]
    }
    pub fn bytes(self) -> Option<&'a [u8]> {
        match self.value() {
            Value::Stream(b) => Some(b),
            Value::Unicode(s) => Some(s.as_bytes()),
            _ => resolve_bytes(self.g, self.id, self.t).ok(),
        }
    }
    pub fn text(self) -> Option<&'a str> {
        std::str::from_utf8(self.bytes()?).ok()
    }
    pub fn integer(self) -> Option<i64> {
        match self.value() {
            Value::Int(i) => Some(*i),
            Value::Bool(b) => Some(i64::from(*b)),
            Value::Long(b) if !b.is_empty() && b.len() <= 16 => {
                let mut buf = if b[b.len() - 1] & 128 == 0 {
                    [0; 16]
                } else {
                    [255; 16]
                };
                buf[..b.len()].copy_from_slice(b);
                i64::try_from(i128::from_le_bytes(buf)).ok()
            }
            _ => None,
        }
    }
    pub fn float(self) -> Option<f64> {
        match self.value() {
            Value::Float(v) if v.is_finite() => Some(*v),
            _ => self.integer().map(|n| n as f64),
        }
    }
    pub fn none(self) -> bool {
        matches!(self.value(), Value::None)
    }
    pub fn seq(self) -> &'a [NodeId] {
        match self.value() {
            Value::Tuple(v)
            | Value::List(v)
            | Value::NewObj { list: v, .. }
            | Value::Reduce { list: v, .. } => v,
            _ => &[],
        }
    }
    pub fn items(self) -> impl Iterator<Item = Self> + 'a {
        self.seq().iter().map(move |&id| self.at(id))
    }
    pub fn index(self, n: usize) -> Option<Self> {
        self.seq().get(n).map(|&id| self.at(id))
    }
    pub fn pairs(self) -> impl Iterator<Item = (Self, Self)> + 'a {
        let a = if let Value::Instance { state, .. } = self.value() {
            self.at(*state)
        } else {
            self
        };
        let pairs: &[_] = match a.value() {
            Value::Dict(v) | Value::NewObj { dict: v, .. } | Value::Reduce { dict: v, .. } => v,
            _ => &[],
        };
        pairs.iter().map(move |&(k, v)| (self.at(k), self.at(v)))
    }
    pub fn get(self, name: &str) -> Option<Self> {
        self.pairs()
            .find(|(k, _)| k.bytes() == Some(name.as_bytes()))
            .map(|(_, v)| v)
    }
    pub fn key(self, id: i64) -> Option<Self> {
        self.pairs()
            .find(|(k, _)| k.integer() == Some(id))
            .map(|(_, v)| v)
    }
    pub fn int(self, name: &str) -> Option<i64> {
        self.get(name).and_then(Self::integer)
    }
    pub fn row(self) -> Option<Row<'a>> {
        if !matches!(self.value(), Value::DbRow { .. }) {
            return None;
        }
        let (cols, cells) = dbrow_cells(self.g, self.id).ok()?;
        let fields = cols
            .into_iter()
            .zip(cells)
            .filter_map(|(c, x)| Some((self.at(c.name).bytes()?, x)))
            .collect();
        Some(Row { node: self, fields })
    }
}
pub struct Row<'a> {
    node: Node<'a>,
    fields: Vec<(&'a [u8], DbCell)>,
}
impl<'a> Row<'a> {
    pub fn cell(&self, key: &str) -> Option<&DbCell> {
        self.fields
            .iter()
            .find(|(k, _)| *k == key.as_bytes())
            .map(|(_, v)| v)
    }
    pub fn int(&self, key: &str) -> Option<i64> {
        match self.cell(key)? {
            DbCell::Signed(n) => Some(*n),
            DbCell::Unsigned(n) => i64::try_from(*n).ok(),
            DbCell::Boolean(b) => Some(i64::from(*b)),
            DbCell::Object(o) => self.node.at(*o).integer(),
            _ => None,
        }
    }
    pub fn num(&self, key: &str) -> Option<f64> {
        match self.cell(key)? {
            DbCell::Float32(v) => Some(f64::from(*v)),
            DbCell::Float64(v) => Some(*v),
            DbCell::Currency(v) => Some(*v as f64 / 10000.),
            _ => self.int(key).map(|v| v as f64),
        }
    }
    pub fn text(&self, key: &str) -> Option<&'a str> {
        if let DbCell::Object(id) = self.cell(key)? {
            self.node.at(*id).text()
        } else {
            None
        }
    }
}

//! Numeric DBRows for ship and organisation replies, encoded with the
//! production codec so tests exercise the same read views as live pilots.
use crate::wire::{LIMITS, Reply};
use crucysian_protocol::{Graph, NodeId, Value, decode, encode_legacy, pack_dbrow_literals, push};

pub fn numeric_rows<const N: usize>(
    g: &mut Graph,
    columns: [&str; N],
    rows: &[(i64, [i64; N])],
) -> (NodeId, Vec<(NodeId, NodeId)>) {
    let class = push(g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut header = vec![];
    for field in columns {
        let name = push(g, Value::Bytes(field.as_bytes().to_vec()));
        let kind = push(g, Value::Int(20));
        header.push(push(g, Value::Tuple(vec![name, kind])));
    }
    let header = push(g, Value::Tuple(header));
    let args = push(g, Value::Tuple(vec![header]));
    let data = push(g, Value::Tuple(vec![class, args]));
    let descriptor = push(
        g,
        Value::Reduce {
            data,
            list: vec![],
            dict: vec![],
        },
    );
    let mut dict = Vec::new();
    for (id, values) in rows {
        let key = push(g, Value::Int(*id));
        let mut raw = vec![0; N * 8 + N.div_ceil(8)];
        for (bytes, value) in raw.as_chunks_mut::<8>().0.iter_mut().zip(values) {
            bytes.copy_from_slice(&value.to_le_bytes());
        }
        let packed = pack_dbrow_literals(&raw, 4096).unwrap();
        let value = push(
            g,
            Value::DbRow {
                descriptor,
                packed,
                objects: vec![],
            },
        );
        dict.push((key, value));
    }
    (descriptor, dict)
}

pub fn rowset<const N: usize>(
    columns: [&str; N],
    rows: &[(i64, [i64; N])],
    index: Option<&str>,
) -> Reply {
    let mut graph = Graph {
        nodes: Vec::new(),
        root: 0,
    };
    let g = &mut graph;
    let (descriptor, mut dict) = numeric_rows(g, columns, rows);
    let class = if index.is_some() {
        "dbutil.CIndexedRowset"
    } else {
        "dbutil.CRowset"
    };
    let kind = push(g, Value::Global(class.as_bytes().to_vec()));
    let kind = push(g, Value::Tuple(vec![kind]));
    let header = push(g, Value::Bytes(b"header".to_vec()));
    let mut fields = vec![(header, descriptor)];
    if let Some(name) = index {
        let key = push(g, Value::Bytes(b"columnName".to_vec()));
        let value = push(g, Value::Bytes(name.as_bytes().to_vec()));
        fields.push((key, value));
    }
    let state = push(g, Value::Dict(fields));
    let data = push(g, Value::Tuple(vec![kind, state]));
    let list = if index.is_some() {
        vec![]
    } else {
        dict.drain(..).map(|(_, row)| row).collect()
    };
    g.root = push(g, Value::NewObj { data, list, dict });
    let bytes = encode_legacy(&graph, LIMITS).unwrap();
    Reply::new(decode(&bytes, LIMITS).unwrap(), Default::default(), vec![]).unwrap()
}

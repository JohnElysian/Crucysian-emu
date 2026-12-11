//! A target `dbutil.CRowset` built from plain integer and text cells, for replies
//! whose rows the client only reads by attribute name.
use anyhow::{Result, ensure};
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, pack_dbrow_literals};

/// Target DBTYPE codes, as already published by the bulk data.
const DB_I8: i64 = 20;
const DB_WSTR: i64 = 130;

#[derive(Clone, Copy)]
pub(crate) enum Column {
    Int(&'static [u8]),
    Text(&'static [u8]),
}
pub(crate) enum Cell {
    Int(i64),
    Text(String),
}

use crucysian_protocol::push;

pub(crate) fn rowset(columns: &[Column], rows: Vec<Vec<Cell>>, limits: Limits) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let class = push(&mut g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut header = Vec::with_capacity(columns.len());
    for column in columns {
        let (name, kind) = match column {
            Column::Int(name) => (*name, DB_I8),
            Column::Text(name) => (*name, DB_WSTR),
        };
        let name = push(&mut g, Value::Bytes(name.to_vec()));
        let kind = push(&mut g, Value::Int(kind));
        header.push(push(&mut g, Value::Tuple(vec![name, kind])));
    }
    let header = push(&mut g, Value::Tuple(header));
    let args = push(&mut g, Value::Tuple(vec![header]));
    let constructor = push(&mut g, Value::Tuple(vec![class, args]));
    let descriptor = push(
        &mut g,
        Value::Reduce {
            data: constructor,
            list: vec![],
            dict: vec![],
        },
    );
    let mut encoded = Vec::with_capacity(rows.len());
    for row in rows {
        ensure!(row.len() == columns.len(), "rowset cell count");
        let mut raw = Vec::with_capacity(row.len() * 8 + 1);
        let mut objects = Vec::new();
        for (column, cell) in columns.iter().zip(row) {
            match (column, cell) {
                (Column::Int(_), Cell::Int(value)) => raw.extend_from_slice(&value.to_le_bytes()),
                (Column::Text(_), Cell::Text(text)) => {
                    objects.push(push(&mut g, Value::Unicode(text)));
                }
                _ => anyhow::bail!("rowset cell type"),
            }
        }
        // The null bitmap follows the literals, with no column null here.
        raw.resize(raw.len() + columns.len().div_ceil(8), 0);
        encoded.push(push(
            &mut g,
            Value::DbRow {
                descriptor,
                packed: pack_dbrow_literals(&raw, limits.bytes)?,
                objects,
            },
        ));
    }
    let class = push(&mut g, Value::Global(b"dbutil.CRowset".to_vec()));
    let class = push(&mut g, Value::Tuple(vec![class]));
    let key = push(&mut g, Value::Bytes(b"header".to_vec()));
    let state = push(&mut g, Value::Dict(vec![(key, descriptor)]));
    let data = push(&mut g, Value::Tuple(vec![class, state]));
    g.root = push(
        &mut g,
        Value::NewObj {
            data,
            list: encoded,
            dict: vec![],
        },
    );
    encode_legacy(&g, limits)?;
    Ok(g)
}

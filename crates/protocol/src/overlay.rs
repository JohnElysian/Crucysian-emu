//! Integer binding for immutable, topologically ordered marshal templates.
//!
//! Unchanged nodes retain their base IDs. Each changed ancestor is appended once,
//! preserving aliases without cloning byte, string or MarshalStream buffers.
use crate::{Error, Graph, Limits, NodeId, Result, Value};

/// Pass this arena with its original base to `encode_legacy_overlay`.
pub struct GraphOverlay {
    pub nodes: Vec<Value>,
    pub root: NodeId,
}

/// Bind distinct existing integer nodes. Templates must be DAGs whose children
/// precede their parent. Forward references and cycles are deliberately rejected,
/// even though some are representable by the general marshal codec.
///
/// DBRows whose children change are rejected: rebuilding their owned packed
/// buffer would violate this helper's no-buffer-copy contract. Unchanged DBRows
/// remain borrowed base nodes. All other Value child forms are supported.
pub fn substitute_integers(
    base: &Graph,
    replacements: &[(NodeId, i64)],
    limits: Limits,
) -> Result<GraphOverlay> {
    if base.nodes.len() > limits.nodes || replacements.len() > limits.nodes {
        return Err(Error::Limit("overlay nodes"));
    }
    if base.root >= base.nodes.len() {
        return Err(Error::Invalid("overlay root"));
    }
    let mut edges = 0usize;
    let mut opaque_bytes = 0usize;
    let mut depths = vec![0usize; base.nodes.len()];
    for (id, value) in base.nodes.iter().enumerate() {
        validate_container(value, limits)?;
        opaque_bytes = opaque_bytes
            .checked_add(buffer_bytes(value)?)
            .ok_or(Error::Limit("overlay bytes"))?;
        if opaque_bytes > limits.bytes {
            return Err(Error::Limit("overlay bytes"));
        }
        children(value, |child| {
            if child >= id {
                return Err(Error::Invalid("overlay requires a topological DAG"));
            }
            edges = edges.checked_add(1).ok_or(Error::Limit("overlay edges"))?;
            if edges >= limits.nodes {
                return Err(Error::Limit("overlay edges"));
            }
            depths[id] = depths[id].max(
                depths[child]
                    .checked_add(1)
                    .ok_or(Error::Limit("overlay depth"))?,
            );
            Ok(())
        })?;
        if depths[id] > limits.depth.min(256) {
            return Err(Error::Limit("overlay depth"));
        }
    }
    let mut reachable = vec![false; base.nodes.len()];
    reachable[base.root] = true;
    for id in (0..=base.root).rev() {
        if reachable[id] {
            children(&base.nodes[id], |child| {
                reachable[child] = true;
                Ok(())
            })?;
        }
    }
    let mut bindings = vec![None; base.nodes.len()];
    for &(target, value) in replacements {
        if target >= base.nodes.len() || !reachable[target] {
            return Err(Error::Invalid("overlay replacement is not reachable"));
        }
        if !matches!(base.nodes[target], Value::Int(_)) {
            return Err(Error::Invalid("overlay replacement is not an integer"));
        }
        if bindings[target].replace(value).is_some() {
            return Err(Error::Invalid("duplicate overlay replacement"));
        }
    }
    let mut mapped: Vec<NodeId> = (0..base.nodes.len()).collect();
    let mut nodes = Vec::new();
    for (id, value) in base.nodes.iter().enumerate() {
        if !reachable[id] {
            continue;
        }
        let replacement = if let Some(number) = bindings[id] {
            if matches!(value,Value::Int(previous) if *previous==number) {
                continue;
            }
            Some(Value::Int(number))
        } else {
            let mut changed = false;
            children(value, |child| {
                changed |= mapped[child] != child;
                Ok(())
            })?;
            if !changed {
                continue;
            }
            Some(remap(value, &mapped)?)
        };
        if let Some(value) = replacement {
            if base
                .nodes
                .len()
                .checked_add(nodes.len())
                .is_none_or(|count| count >= limits.nodes)
            {
                return Err(Error::Limit("overlay nodes"));
            }
            children(&value, |_| {
                edges = edges.checked_add(1).ok_or(Error::Limit("overlay edges"))?;
                if edges >= limits.nodes {
                    return Err(Error::Limit("overlay edges"));
                }
                Ok(())
            })?;
            mapped[id] = base.nodes.len() + nodes.len();
            nodes.push(value);
        }
    }
    Ok(GraphOverlay {
        root: mapped[base.root],
        nodes,
    })
}

fn children(value: &Value, mut visit: impl FnMut(NodeId) -> Result<()>) -> Result<()> {
    match value {
        Value::Tuple(items) | Value::List(items) => {
            for &id in items {
                visit(id)?;
            }
        }
        Value::Dict(items) => {
            for &(key, value) in items {
                visit(key)?;
                visit(value)?;
            }
        }
        Value::Instance { class, state } => {
            visit(*class)?;
            visit(*state)?;
        }
        Value::Reduce { data, list, dict } | Value::NewObj { data, list, dict } => {
            visit(*data)?;
            for &id in list {
                visit(id)?;
            }
            for &(key, value) in dict {
                visit(key)?;
                visit(value)?;
            }
        }
        Value::Callback { data } => visit(*data)?,
        Value::DbRow {
            descriptor,
            objects,
            ..
        } => {
            visit(*descriptor)?;
            for &id in objects {
                visit(id)?;
            }
        }
        Value::None
        | Value::Bool(_)
        | Value::Int(_)
        | Value::Float(_)
        | Value::Bytes(_)
        | Value::Unicode(_)
        | Value::UnicodeUnits(_)
        | Value::StringTable(_)
        | Value::Long(_)
        | Value::Global(_)
        | Value::Stream(_) => {}
    }
    Ok(())
}
fn validate_container(value: &Value, limits: Limits) -> Result<()> {
    let length = match value {
        Value::Tuple(v) | Value::List(v) => v.len(),
        Value::Dict(v) => v.len(),
        Value::Reduce { list, dict, .. } | Value::NewObj { list, dict, .. } => {
            list.len().max(dict.len())
        }
        Value::DbRow { objects, .. } => objects.len(),
        _ => 0,
    };
    if length > limits.container_items {
        return Err(Error::Limit("overlay container items"));
    }
    Ok(())
}
fn buffer_bytes(value: &Value) -> Result<usize> {
    Ok(match value {
        Value::Bytes(v) | Value::Long(v) | Value::Global(v) | Value::Stream(v) => v.len(),
        Value::Unicode(v) => v.len(),
        Value::UnicodeUnits(v) => v
            .len()
            .checked_mul(2)
            .ok_or(Error::Limit("overlay bytes"))?,
        Value::DbRow { packed, .. } => packed.len(),
        _ => 0,
    })
}
fn remap(value: &Value, ids: &[NodeId]) -> Result<Value> {
    let list = |items: &[NodeId]| items.iter().map(|&id| ids[id]).collect();
    let dict = |items: &[(NodeId, NodeId)]| {
        items
            .iter()
            .map(|&(key, value)| (ids[key], ids[value]))
            .collect()
    };
    Ok(match value {
        Value::Tuple(v) => Value::Tuple(list(v)),
        Value::List(v) => Value::List(list(v)),
        Value::Dict(v) => Value::Dict(dict(v)),
        Value::Instance { class, state } => Value::Instance {
            class: ids[*class],
            state: ids[*state],
        },
        Value::Reduce {
            data,
            list: items,
            dict: pairs,
        } => Value::Reduce {
            data: ids[*data],
            list: list(items),
            dict: dict(pairs),
        },
        Value::NewObj {
            data,
            list: items,
            dict: pairs,
        } => Value::NewObj {
            data: ids[*data],
            list: list(items),
            dict: dict(pairs),
        },
        Value::Callback { data } => Value::Callback { data: ids[*data] },
        Value::DbRow { .. } => {
            return Err(Error::Invalid(
                "changed DBRow requires an owned packed buffer",
            ));
        }
        _ => {
            return Err(Error::Invalid(
                "overlay scalar cannot have changed children",
            ));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode, encode_legacy_overlay};

    #[test]
    fn binding_preserves_aliases_and_borrowed_buffers_and_rejects_invalid_templates() -> Result<()>
    {
        let base = Graph {
            root: 4,
            nodes: vec![
                Value::Int(-99),
                Value::Stream(vec![7; 65536]),
                Value::List(vec![0, 1]),
                Value::Bytes(vec![9; 65536]),
                Value::Tuple(vec![2, 2, 3]),
            ],
        };
        let stream_pointer = match &base.nodes[1] {
            Value::Stream(v) => v.as_ptr(),
            _ => unreachable!(),
        };
        let overlay = substitute_integers(&base, &[(0, 42)], Limits::default())?;
        assert_eq!(overlay.nodes.len(), 3);
        assert!(
            overlay
                .nodes
                .iter()
                .all(|value| !matches!(value, Value::Stream(_) | Value::Bytes(_)))
        );
        let Value::Tuple(items) = &overlay.nodes[overlay.root - base.nodes.len()] else {
            panic!("root")
        };
        assert_eq!(items[0], items[1]);
        assert_eq!(items[2], 3);
        let Value::List(items) = &overlay.nodes[items[0] - base.nodes.len()] else {
            panic!("alias")
        };
        assert_eq!(items[1], 1);
        assert!(matches!(&base.nodes[1],Value::Stream(bytes) if bytes.as_ptr()==stream_pointer));
        let decoded = decode(
            &encode_legacy_overlay(&base, &overlay.nodes, overlay.root, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Tuple(root) = &decoded.nodes[decoded.root] else {
            panic!("tuple")
        };
        assert_eq!(root[0], root[1]);
        let Value::List(child) = &decoded.nodes[root[0]] else {
            panic!("list")
        };
        assert_eq!(decoded.nodes[child[0]], Value::Int(42));
        for replacement in [vec![(1, 1)], vec![(99, 1)], vec![(0, 1), (0, 2)]] {
            assert!(substitute_integers(&base, &replacement, Limits::default()).is_err());
        }
        assert!(
            substitute_integers(
                &base,
                &[(0, 42)],
                Limits {
                    nodes: 7,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        assert!(
            substitute_integers(
                &base,
                &[(0, 42)],
                Limits {
                    bytes: 65536,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        assert!(
            substitute_integers(
                &base,
                &[(0, 42)],
                Limits {
                    depth: 1,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        for graph in [
            Graph {
                root: 0,
                nodes: vec![Value::List(vec![1]), Value::Int(1)],
            },
            Graph {
                root: 0,
                nodes: vec![Value::List(vec![0])],
            },
        ] {
            assert!(substitute_integers(&graph, &[], Limits::default()).is_err());
        }
        let dbrow = Graph {
            root: 1,
            nodes: vec![
                Value::Int(1),
                Value::DbRow {
                    descriptor: 0,
                    packed: vec![8],
                    objects: vec![],
                },
            ],
        };
        assert!(substitute_integers(&dbrow, &[(0, 2)], Limits::default()).is_err());
        Ok(())
    }
}

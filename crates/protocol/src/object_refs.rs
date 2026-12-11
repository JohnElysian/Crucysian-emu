//! Inert object-reference, OID metadata and release-notification shapes.
//!
//! These source-derived views do not execute callbacks, resolve objects,
//! authorize sessions or mutate a registry. Native interoperability remains
//! unverified. All nested streams share a caller-owned, conservative budget.
use crate::{
    Error, Graph, Limits, NodeId, Result, Value, decode_with_budget, encode_legacy_overlay,
    resolve_bytes,
    rpc::{PayloadOverlay, resolve_serialized_payload},
};
use std::collections::{BTreeMap, BTreeSet};

const MAX_ID_BYTES: usize = 128;
const MAX_ENTRIES: usize = 4096;

/// Allocation is conservatively charged by the caller-selected per-stream
/// ceiling, including failed decodes. Reset this only at a packet boundary;
/// input buffers, outer graphs and allocator overhead are separate budgets.
pub struct NestedBudget {
    limits: Limits,
    bytes_left: usize,
    nodes_left: usize,
    allocations_left: usize,
    allocation_per_stream: usize,
    streams_left: usize,
}
impl NestedBudget {
    pub fn new(
        limits: Limits,
        bytes: usize,
        nodes: usize,
        allocations: usize,
        allocation_per_stream: usize,
        streams: usize,
    ) -> Result<Self> {
        if limits.bytes == 0
            || limits.bytes > 32 * 1024 * 1024
            || limits.nodes == 0
            || limits.nodes > 5_000_000
            || limits.depth == 0
            || limits.depth > 128
            || limits.container_items == 0
            || limits.container_items > 2_000_000
            || limits.shared > 2_000_000
            || bytes == 0
            || bytes > 32 * 1024 * 1024
            || nodes == 0
            || nodes > 5_000_000
            || allocations == 0
            || allocations > 512 * 1024 * 1024
            || allocation_per_stream == 0
            || allocation_per_stream > allocations
            || streams == 0
            || streams > MAX_ENTRIES
        {
            return Err(Error::Limit("nested budget"));
        }
        Ok(Self {
            limits,
            bytes_left: bytes,
            nodes_left: nodes,
            allocations_left: allocations,
            allocation_per_stream,
            streams_left: streams,
        })
    }
    fn decode(&mut self, bytes: &[u8]) -> Result<Graph> {
        if self.streams_left == 0
            || bytes.len() > self.bytes_left
            || self.nodes_left == 0
            || self.allocations_left < self.allocation_per_stream
        {
            return Err(Error::Limit("nested budget"));
        }
        // Reserve the full allocation allowance before decoding. This is
        // conservative for small streams and prevents cumulative undercharge.
        self.streams_left -= 1;
        self.bytes_left -= bytes.len();
        self.allocations_left -= self.allocation_per_stream;
        let limits = Limits {
            nodes: self.limits.nodes.min(self.nodes_left),
            ..self.limits
        };
        let graph = decode_with_budget(bytes, limits, self.allocation_per_stream)?;
        self.nodes_left = self
            .nodes_left
            .checked_sub(graph.nodes.len())
            .ok_or(Error::Limit("nested nodes"))?;
        Ok(graph)
    }
}

fn node(graph: &Graph, id: NodeId) -> Result<&Value> {
    graph
        .nodes
        .get(id)
        .ok_or(Error::Invalid("invalid object-reference node"))
}
fn tuple(graph: &Graph, id: NodeId) -> Result<&[NodeId]> {
    match node(graph, id)? {
        Value::Tuple(v) => Ok(v),
        _ => Err(Error::Invalid("expected tuple")),
    }
}
fn text<'a>(graph: &'a Graph, id: NodeId, table: &'a [Vec<u8>]) -> Result<&'a [u8]> {
    match node(graph, id)? {
        Value::Unicode(s) => Ok(s.as_bytes()),
        _ => resolve_bytes(graph, id, table),
    }
}
fn object_id<'a>(graph: &'a Graph, id: NodeId, table: &'a [Vec<u8>]) -> Result<&'a [u8]> {
    let value = text(graph, id, table)?;
    if value.is_empty() || value.len() > MAX_ID_BYTES || !value.iter().all(u8::is_ascii_graphic) {
        return Err(Error::Invalid("invalid object ID text"));
    }
    Ok(value)
}
fn reference_id(graph: &Graph, id: NodeId) -> Result<()> {
    match node(graph, id)? {
        Value::Int(_) | Value::Long(_) => Ok(()),
        _ => Err(Error::Invalid("invalid reference ID")),
    }
}
/// Optional registry boundary: a reference ID must be positive and fit a
/// signed 64-bit value. The inert views themselves preserve Int/Long exactly.
pub fn positive_ref_id(graph: &Graph, id: NodeId) -> Result<i64> {
    let result = match node(graph, id)? {
        Value::Int(n) => *n,
        Value::Long(bytes) if !bytes.is_empty() && bytes.last().is_some_and(|b| b & 0x80 == 0) => {
            if bytes.iter().skip(8).any(|b| *b != 0) {
                return Err(Error::Invalid("reference ID overflow"));
            }
            let mut raw = [0u8; 8];
            let n = bytes.len().min(8);
            raw[..n].copy_from_slice(&bytes[..n]);
            i64::try_from(u64::from_le_bytes(raw))
                .map_err(|_| Error::Invalid("reference ID overflow"))?
        }
        _ => return Err(Error::Invalid("invalid positive reference ID")),
    };
    if result <= 0 {
        return Err(Error::Invalid("invalid positive reference ID"));
    }
    Ok(result)
}
fn attributes(graph: &Graph, id: NodeId, table: &[Vec<u8>], max_entries: usize) -> Result<()> {
    let Value::Dict(pairs) = node(graph, id)? else {
        return Err(Error::Invalid("public attributes are not a dictionary"));
    };
    if pairs.is_empty() || pairs.len() > max_entries {
        return Err(Error::Limit("public attributes"));
    }
    let mut keys = BTreeSet::new();
    for (key, value) in pairs {
        let name = text(graph, *key, table)?;
        if name.is_empty() || name.len() > MAX_ID_BYTES || !name.is_ascii() || !keys.insert(name) {
            return Err(Error::Invalid("invalid or duplicate public attribute"));
        }
        node(graph, *value)?;
    }
    Ok(())
}

/// Decoded callback payload. IDs are graph-local and attributes stay opaque.
pub struct Reference {
    graph: Graph,
    object_id: NodeId,
    public_attributes: Option<NodeId>,
    ref_id: NodeId,
}
impl Reference {
    pub fn decode(
        outer: &Graph,
        callback: NodeId,
        table: &[Vec<u8>],
        budget: &mut NestedBudget,
        max_attributes: usize,
    ) -> Result<Self> {
        if max_attributes == 0 || max_attributes > MAX_ENTRIES {
            return Err(Error::Limit("public attributes"));
        }
        let Value::Callback { data } = node(outer, callback)? else {
            return Err(Error::Invalid("expected callback"));
        };
        let bytes = resolve_serialized_payload(outer, *data, table)?;
        let graph = budget.decode(bytes)?;
        let parts = tuple(&graph, graph.root)?;
        let (object, attrs, ref_id) = match parts {
            [object, ref_id] => (*object, None, *ref_id),
            [object, attrs, ref_id] => (*object, Some(*attrs), *ref_id),
            _ => return Err(Error::Invalid("invalid object-reference arity")),
        };
        object_id(&graph, object, table)?;
        reference_id(&graph, ref_id)?;
        if let Some(attrs) = attrs {
            attributes(&graph, attrs, table, max_attributes)?;
        }
        Ok(Self {
            graph,
            object_id: object,
            public_attributes: attrs,
            ref_id,
        })
    }
    pub fn graph(&self) -> &Graph {
        &self.graph
    }
    pub fn object_id(&self) -> NodeId {
        self.object_id
    }
    pub fn public_attributes(&self) -> Option<NodeId> {
        self.public_attributes
    }
    pub fn ref_id(&self) -> NodeId {
        self.ref_id
    }
}

/// Build an inert callback referencing caller-owned identity and optional
/// public attributes. The result is an overlay, not a Macho packet.
pub fn build_reference(
    base: &Graph,
    object: NodeId,
    attrs: Option<NodeId>,
    ref_id: NodeId,
    table: &[Vec<u8>],
    limits: Limits,
    max_attributes: usize,
) -> Result<PayloadOverlay> {
    if max_attributes == 0 || max_attributes > MAX_ENTRIES {
        return Err(Error::Limit("public attributes"));
    }
    object_id(base, object, table)?;
    reference_id(base, ref_id)?;
    if let Some(attrs) = attrs {
        attributes(base, attrs, table, max_attributes)?;
    }
    let mut fields = vec![object];
    fields.extend(attrs);
    fields.push(ref_id);
    let offset = base.nodes.len();
    let encoded = encode_legacy_overlay(base, &[Value::Tuple(fields)], offset, limits)?;
    let root = offset.checked_add(1).ok_or(Error::Limit("nodes"))?;
    Ok(PayloadOverlay {
        nodes: vec![Value::Bytes(encoded), Value::Callback { data: offset }],
        root,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OidEntry {
    pub object_id: NodeId,
    pub ref_id: NodeId,
}

/// OID fields plus the original OOB node; unrelated metadata stays intact.
pub struct OidMetadata {
    pub oob: NodeId,
    pub added: Vec<OidEntry>,
    pub removed: Vec<OidEntry>,
}
impl OidMetadata {
    pub fn view(graph: &Graph, oob: NodeId, table: &[Vec<u8>], max_entries: usize) -> Result<Self> {
        if max_entries == 0 || max_entries > MAX_ENTRIES {
            return Err(Error::Limit("OID entries"));
        }
        let pairs = match node(graph, oob)? {
            Value::None => &[][..],
            Value::Dict(v) => v.as_slice(),
            _ => return Err(Error::Invalid("invalid OOB dictionary")),
        };
        if pairs.len() > max_entries {
            return Err(Error::Limit("OOB entries"));
        }
        let mut plus = None;
        let mut minus = None;
        for &(key, value) in pairs {
            node(graph, value)?;
            let name = match node(graph, key)? {
                Value::Bytes(_) | Value::Unicode(_) | Value::StringTable(_) => {
                    text(graph, key, table)?
                }
                _ => {
                    node(graph, value)?;
                    continue;
                }
            };
            let slot = match name {
                b"OID+" => &mut plus,
                b"OID-" => &mut minus,
                _ => continue,
            };
            if slot.replace(value).is_some() {
                return Err(Error::Invalid("duplicate OID metadata"));
            }
        }
        let added = oid_entries(graph, plus, table, max_entries)?;
        let removed = oid_entries(graph, minus, table, max_entries)?;
        if added
            .len()
            .checked_add(removed.len())
            .is_none_or(|n| n > max_entries)
        {
            return Err(Error::Limit("OID entries"));
        }
        Ok(Self {
            oob,
            added,
            removed,
        })
    }
}

/// Append OID maps to an existing OOB dictionary without removing unrelated
/// entries. Existing OID maps cannot be overwritten by the same operation.
pub fn build_oid_oob(
    base: &Graph,
    existing: Option<NodeId>,
    added: &[OidEntry],
    removed: &[OidEntry],
    table: &[Vec<u8>],
    limits: Limits,
    max_entries: usize,
) -> Result<PayloadOverlay> {
    if max_entries == 0
        || max_entries > MAX_ENTRIES
        || added
            .len()
            .checked_add(removed.len())
            .is_none_or(|n| n > max_entries)
    {
        return Err(Error::Limit("OID entries"));
    }
    let mut previous_count = 0usize;
    let mut pairs = match existing {
        None => Vec::new(),
        Some(id) => {
            let old = OidMetadata::view(base, id, table, max_entries)?;
            previous_count = old.added.len() + old.removed.len();
            if (!added.is_empty() && !old.added.is_empty())
                || (!removed.is_empty() && !old.removed.is_empty())
            {
                return Err(Error::Invalid("OID map already present"));
            }
            match node(base, id)? {
                Value::None => Vec::new(),
                Value::Dict(v) => v.clone(),
                _ => return Err(Error::Invalid("invalid OOB dictionary")),
            }
        }
    };
    if previous_count
        .checked_add(added.len())
        .and_then(|n| n.checked_add(removed.len()))
        .is_none_or(|n| n > max_entries)
    {
        return Err(Error::Limit("OID entries"));
    }
    let mut existing_plus = false;
    let mut existing_minus = false;
    for &(key, _) in &pairs {
        if matches!(
            node(base, key)?,
            Value::Bytes(_) | Value::Unicode(_) | Value::StringTable(_)
        ) {
            match text(base, key, table)? {
                b"OID+" => existing_plus = true,
                b"OID-" => existing_minus = true,
                _ => {}
            }
        }
    }
    let offset = base.nodes.len();
    let mut nodes = Vec::new();
    for (name, entries) in [(b"OID+".as_slice(), added), (b"OID-".as_slice(), removed)] {
        if entries.is_empty() {
            continue;
        }
        // Even an existing empty map is an existing OID field and may not be
        // silently shadowed by a duplicate key.
        if (name == b"OID+" && existing_plus) || (name == b"OID-" && existing_minus) {
            return Err(Error::Invalid("OID map already present"));
        }
        let mut seen = BTreeSet::new();
        let mut map = Vec::with_capacity(entries.len());
        for entry in entries {
            if !seen.insert(object_id(base, entry.object_id, table)?) {
                return Err(Error::Invalid("duplicate OID entry"));
            }
            reference_id(base, entry.ref_id)?;
            map.push((entry.object_id, entry.ref_id));
        }
        let key = offset
            .checked_add(nodes.len())
            .ok_or(Error::Limit("nodes"))?;
        nodes.push(Value::Bytes(name.to_vec()));
        let value = offset
            .checked_add(nodes.len())
            .ok_or(Error::Limit("nodes"))?;
        nodes.push(Value::Dict(map));
        pairs.push((key, value));
    }
    if pairs.len() > max_entries || pairs.len() > limits.container_items {
        return Err(Error::Limit("OOB entries"));
    }
    let root = offset
        .checked_add(nodes.len())
        .ok_or(Error::Limit("nodes"))?;
    nodes.push(Value::Dict(pairs));
    // Validate the complete reachable OOB overlay and all caller-owned nodes
    // under the requested traversal/output bounds before returning it.
    encode_legacy_overlay(base, &nodes, root, limits)?;
    Ok(PayloadOverlay { nodes, root })
}

/// A marker-1 release notification, separate from ordinary object requests.
pub struct ReleaseNotice {
    graph: Graph,
    entries: Vec<OidEntry>,
    kwargs: Option<NodeId>,
}
impl ReleaseNotice {
    pub fn decode(
        outer: &Graph,
        payload: NodeId,
        table: &[Vec<u8>],
        budget: &mut NestedBudget,
        max_entries: usize,
    ) -> Result<Self> {
        if max_entries == 0 || max_entries > MAX_ENTRIES {
            return Err(Error::Limit("release entries"));
        }
        let wrapper = tuple(outer, payload)?;
        if wrapper.len() != 2 || !matches!(node(outer, wrapper[0])?, Value::Int(1)) {
            return Err(Error::Invalid("invalid object notification wrapper"));
        }
        let graph = budget.decode(resolve_serialized_payload(outer, wrapper[1], table)?)?;
        let fields = tuple(&graph, graph.root)?;
        if !(3..=4).contains(&fields.len())
            || text(&graph, fields[1], table)? != b"ClientHasReleasedTheseObjects"
        {
            return Err(Error::Invalid("invalid release notification"));
        }
        if !matches!(node(&graph, fields[2])?, Value::Tuple(v) if v.is_empty()) {
            return Err(Error::Invalid("invalid release arguments"));
        }
        let kwargs = fields.get(3).copied();
        if let Some(kwargs) = kwargs
            && !matches!(node(&graph, kwargs)?, Value::Dict(_))
        {
            return Err(Error::Invalid("invalid release keywords"));
        }
        let Value::List(values) = node(&graph, fields[0])? else {
            return Err(Error::Invalid("invalid release list"));
        };
        if values.len() > max_entries {
            return Err(Error::Limit("release entries"));
        }
        let mut entries = Vec::with_capacity(values.len());
        for &value in values {
            let pair = tuple(&graph, value)?;
            if pair.len() != 2 {
                return Err(Error::Invalid("invalid release entry"));
            }
            object_id(&graph, pair[0], table)?;
            reference_id(&graph, pair[1])?;
            entries.push(OidEntry {
                object_id: pair[0],
                ref_id: pair[1],
            });
        }
        Ok(Self {
            graph,
            entries,
            kwargs,
        })
    }
    pub fn graph(&self) -> &Graph {
        &self.graph
    }
    pub fn entries(&self) -> &[OidEntry] {
        &self.entries
    }
    pub fn kwargs(&self) -> Option<NodeId> {
        self.kwargs
    }

    /// Optional policy check: compare OID- with maxima of the release list.
    /// It does not revoke anything and rejects nonpositive/overflow reference
    /// IDs rather than deciding which session owns an object.
    pub fn matches_removed(
        &self,
        outer: &Graph,
        metadata: &OidMetadata,
        table: &[Vec<u8>],
    ) -> Result<bool> {
        let mut maxima = BTreeMap::new();
        for entry in &self.entries {
            let name = object_id(&self.graph, entry.object_id, table)?;
            let value = positive_ref_id(&self.graph, entry.ref_id)?;
            maxima
                .entry(name)
                .and_modify(|old: &mut i64| *old = (*old).max(value))
                .or_insert(value);
        }
        if maxima.len() != metadata.removed.len() {
            return Ok(false);
        }
        for entry in &metadata.removed {
            let name = object_id(outer, entry.object_id, table)?;
            if maxima.get(name).copied() != Some(positive_ref_id(outer, entry.ref_id)?) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Build the target release payload from caller-supplied values, preserving
/// duplicate release pairs and keyword data. No reference is revoked here.
pub fn build_release_payload(
    base: &Graph,
    entries: &[OidEntry],
    kwargs: Option<NodeId>,
    table: &[Vec<u8>],
    limits: Limits,
    max_entries: usize,
) -> Result<PayloadOverlay> {
    if max_entries == 0 || max_entries > MAX_ENTRIES || entries.len() > max_entries {
        return Err(Error::Limit("release entries"));
    }
    if let Some(kwargs) = kwargs
        && !matches!(node(base, kwargs)?, Value::Dict(_))
    {
        return Err(Error::Invalid("invalid release keywords"));
    }
    let offset = base.nodes.len();
    let mut inner_nodes = Vec::new();
    let mut ids = Vec::with_capacity(entries.len());
    for entry in entries {
        object_id(base, entry.object_id, table)?;
        reference_id(base, entry.ref_id)?;
        ids.push(
            offset
                .checked_add(inner_nodes.len())
                .ok_or(Error::Limit("nodes"))?,
        );
        inner_nodes.push(Value::Tuple(vec![entry.object_id, entry.ref_id]));
    }
    let list = offset
        .checked_add(inner_nodes.len())
        .ok_or(Error::Limit("nodes"))?;
    inner_nodes.push(Value::List(ids));
    let method = offset
        .checked_add(inner_nodes.len())
        .ok_or(Error::Limit("nodes"))?;
    inner_nodes.push(Value::Bytes(b"ClientHasReleasedTheseObjects".to_vec()));
    let args = offset
        .checked_add(inner_nodes.len())
        .ok_or(Error::Limit("nodes"))?;
    inner_nodes.push(Value::Tuple(vec![]));
    let mut fields = vec![list, method, args];
    fields.extend(kwargs);
    let inner_root = offset
        .checked_add(inner_nodes.len())
        .ok_or(Error::Limit("nodes"))?;
    inner_nodes.push(Value::Tuple(fields));
    let encoded = encode_legacy_overlay(base, &inner_nodes, inner_root, limits)?;
    let root = offset.checked_add(2).ok_or(Error::Limit("nodes"))?;
    Ok(PayloadOverlay {
        nodes: vec![
            Value::Int(1),
            Value::Bytes(encoded),
            Value::Tuple(vec![offset, offset + 1]),
        ],
        root,
    })
}

fn oid_entries(
    graph: &Graph,
    id: Option<NodeId>,
    table: &[Vec<u8>],
    max_entries: usize,
) -> Result<Vec<OidEntry>> {
    let Some(id) = id else {
        return Ok(Vec::new());
    };
    let Value::Dict(pairs) = node(graph, id)? else {
        return Err(Error::Invalid("invalid OID map"));
    };
    if pairs.len() > max_entries {
        return Err(Error::Limit("OID entries"));
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(pairs.len());
    for &(object, ref_id) in pairs {
        if !seen.insert(object_id(graph, object, table)?) {
            return Err(Error::Invalid("duplicate OID entry"));
        }
        reference_id(graph, ref_id)?;
        out.push(OidEntry {
            object_id: object,
            ref_id,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn budget(streams: usize) -> NestedBudget {
        NestedBudget::new(Limits::default(), 4096, 1024, streams * 8192, 8192, streams).unwrap()
    }
    fn data(value: &[u8]) -> Vec<u8> {
        let mut b = vec![19, value.len() as u8];
        b.extend_from_slice(value);
        b
    }
    fn tuple_bytes(values: &[Vec<u8>]) -> Vec<u8> {
        let mut b = vec![20, values.len() as u8];
        for value in values {
            b.extend_from_slice(value);
        }
        b
    }
    fn stream(body: Vec<u8>) -> Vec<u8> {
        let mut b = vec![0x7e, 0, 0, 0, 0];
        b.extend(body);
        b
    }
    fn wrap(bytes: Vec<u8>) -> Graph {
        Graph {
            root: 2,
            nodes: vec![Value::Int(1), Value::Bytes(bytes), Value::Tuple(vec![0, 1])],
        }
    }

    #[test]
    fn reference_fixture_is_inert_and_shares_nested_budget() -> Result<()> {
        // Independent target ObjectCall tuple inside Blue's opcode-25 data.
        let inner = stream(tuple_bytes(&[data(b"N=1:42"), vec![6, 7]]));
        let graph = Graph {
            root: 1,
            nodes: vec![Value::Stream(inner), Value::Callback { data: 0 }],
        };
        let mut budget = budget(2);
        for _ in 0..2 {
            let reference = Reference::decode(&graph, graph.root, &[], &mut budget, 8)?;
            assert_eq!(
                object_id(reference.graph(), reference.object_id(), &[])?,
                b"N=1:42"
            );
            assert_eq!(positive_ref_id(reference.graph(), reference.ref_id())?, 7);
            assert!(reference.public_attributes().is_none());
        }
        assert!(matches!(
            Reference::decode(&graph, graph.root, &[], &mut budget, 8),
            Err(Error::Limit("nested budget"))
        ));
        let Value::Stream(inner) = &graph.nodes[0] else {
            panic!("bytes")
        };
        let mut bytes_budget =
            NestedBudget::new(Limits::default(), inner.len() * 2 - 1, 64, 16384, 8192, 2)?;
        Reference::decode(&graph, graph.root, &[], &mut bytes_budget, 8)?;
        assert!(matches!(
            Reference::decode(&graph, graph.root, &[], &mut bytes_budget, 8),
            Err(Error::Limit("nested budget"))
        ));
        let mut nodes_budget = NestedBudget::new(Limits::default(), 4096, 3, 16384, 8192, 2)?;
        Reference::decode(&graph, graph.root, &[], &mut nodes_budget, 8)?;
        assert!(matches!(
            Reference::decode(&graph, graph.root, &[], &mut nodes_budget, 8),
            Err(Error::Limit("nested budget"))
        ));
        Ok(())
    }

    #[test]
    fn reference_attributes_are_structural_and_never_interpreted() -> Result<()> {
        // The attribute value itself is a callback marker, retained inert.
        let mut dict = vec![22, 1, 25];
        dict.extend(data(b"nested"));
        dict.extend(data(b"name"));
        let inner = stream(tuple_bytes(&[data(b"N=1:7"), dict, vec![6, 9]]));
        let outer = Graph {
            root: 1,
            nodes: vec![Value::Bytes(inner), Value::Callback { data: 0 }],
        };
        let reference = Reference::decode(&outer, outer.root, &[], &mut budget(1), 8)?;
        let Value::Dict(attrs) = &reference.graph().nodes[reference.public_attributes().unwrap()]
        else {
            panic!("attributes")
        };
        assert!(matches!(
            reference.graph().nodes[attrs[0].1],
            Value::Callback { .. }
        ));
        let bad = Graph {
            root: 2,
            nodes: vec![
                Value::Bytes(b"N=1:7".to_vec()),
                Value::Int(9),
                Value::Dict(vec![]),
            ],
        };
        assert!(build_reference(&bad, 0, Some(2), 1, &[], Limits::default(), 8).is_err());
        let valid = Graph {
            root: 4,
            nodes: vec![
                Value::Bytes(b"N=1:7".to_vec()),
                Value::Long(vec![9]),
                Value::Bytes(b"name".to_vec()),
                Value::Int(12),
                Value::Dict(vec![(2, 3)]),
            ],
        };
        let payload = build_reference(&valid, 0, Some(4), 1, &[], Limits::default(), 8)?;
        let mut outer = valid;
        outer.nodes.extend(payload.nodes);
        outer.root = payload.root;
        let reference = Reference::decode(&outer, outer.root, &[], &mut budget(1), 8)?;
        assert_eq!(positive_ref_id(reference.graph(), reference.ref_id())?, 9);
        assert!(reference.public_attributes().is_some());
        Ok(())
    }

    #[test]
    fn release_fixture_and_oid_maxima_preserve_unrelated_oob() -> Result<()> {
        let mut list = vec![21, 2];
        list.extend(tuple_bytes(&[data(b"N=1:42"), vec![6, 3]]));
        list.extend(tuple_bytes(&[data(b"N=1:42"), vec![6, 5]]));
        let inner = stream(tuple_bytes(&[
            list,
            data(b"ClientHasReleasedTheseObjects"),
            vec![36],
            vec![22, 0],
        ]));
        let mut payload = wrap(inner.clone());
        payload.nodes[1] = Value::Stream(inner);
        let notice = ReleaseNotice::decode(&payload, payload.root, &[], &mut budget(1), 8)?;
        assert_eq!(notice.entries().len(), 2);
        assert!(notice.kwargs().is_some());
        let oob = Graph {
            root: 6,
            nodes: vec![
                Value::Bytes(b"N=1:42".to_vec()),
                Value::Int(5),
                Value::Dict(vec![(0, 1)]),
                Value::Bytes(b"OID-".to_vec()),
                Value::Bytes(b"unrelated".to_vec()),
                Value::Int(77),
                Value::Dict(vec![(3, 2), (4, 5)]),
            ],
        };
        let metadata = OidMetadata::view(&oob, oob.root, &[], 8)?;
        assert!(notice.matches_removed(&oob, &metadata, &[])?);
        let mut stale = oob.clone();
        stale.nodes[1] = Value::Int(3);
        assert!(!notice.matches_removed(&stale, &metadata, &[])?);
        assert_eq!(metadata.oob, oob.root);
        Ok(())
    }

    #[test]
    fn oid_maps_reject_duplicate_keys_and_reference_overflow() -> Result<()> {
        let mut graph = Graph {
            root: 6,
            nodes: vec![
                Value::Bytes(b"N=1:1".to_vec()),
                Value::Unicode("N=1:1".into()),
                Value::Int(5),
                Value::Dict(vec![(0, 2), (1, 2)]),
                Value::Bytes(b"OID+".to_vec()),
                Value::Unicode("OID+".into()),
                Value::Dict(vec![(4, 3)]),
            ],
        };
        assert!(OidMetadata::view(&graph, graph.root, &[], 8).is_err());
        graph.nodes[3] = Value::Dict(vec![(0, 2)]);
        graph.nodes[6] = Value::Dict(vec![(4, 3), (5, 3)]);
        assert!(OidMetadata::view(&graph, graph.root, &[], 8).is_err());
        graph.nodes.push(Value::Long(vec![0xff]));
        assert!(positive_ref_id(&graph, 7).is_err());
        graph.nodes.push(Value::Long(vec![0xff, 0]));
        assert_eq!(positive_ref_id(&graph, 8)?, 255);
        graph.nodes.push(Value::Long(vec![0xff; 9]));
        assert!(positive_ref_id(&graph, 9).is_err());
        graph
            .nodes
            .push(Value::Long(vec![0, 0, 0, 0, 0, 0, 0, 0, 1, 0]));
        assert!(positive_ref_id(&graph, 10).is_err());
        Ok(())
    }

    #[test]
    fn builders_keep_existing_metadata_and_release_duplicate_pairs() -> Result<()> {
        let base = Graph {
            root: 5,
            nodes: vec![
                Value::Bytes(b"N=1:1".to_vec()),
                Value::Int(2),
                Value::Int(3),
                Value::Bytes(b"other".to_vec()),
                Value::Bool(true),
                Value::Dict(vec![(3, 4)]),
            ],
        };
        let entries = [
            OidEntry {
                object_id: 0,
                ref_id: 1,
            },
            OidEntry {
                object_id: 0,
                ref_id: 2,
            },
        ];
        let payload = build_release_payload(&base, &entries, None, &[], Limits::default(), 8)?;
        let mut graph = base.clone();
        graph.nodes.extend(payload.nodes);
        graph.root = payload.root;
        let notice = ReleaseNotice::decode(&graph, graph.root, &[], &mut budget(1), 8)?;
        assert_eq!(notice.entries().len(), 2);
        let oob = build_oid_oob(
            &base,
            Some(base.root),
            &[entries[0]],
            &[entries[1]],
            &[],
            Limits::default(),
            8,
        )?;
        let mut graph = base.clone();
        graph.nodes.extend(oob.nodes);
        graph.root = oob.root;
        let view = OidMetadata::view(&graph, graph.root, &[], 8)?;
        assert_eq!(view.added.len(), 1);
        assert_eq!(view.removed.len(), 1);
        assert!(notice.matches_removed(&graph, &view, &[])?);
        assert!(matches!(&graph.nodes[graph.root],Value::Dict(pairs) if pairs.contains(&(3,4))));
        assert!(
            build_oid_oob(
                &base,
                Some(base.root),
                &entries,
                &[],
                &[],
                Limits::default(),
                8
            )
            .is_err()
        );
        let plus = build_oid_oob(
            &base,
            Some(base.root),
            &[entries[0]],
            &[],
            &[],
            Limits::default(),
            8,
        )?;
        let mut existing = base.clone();
        existing.nodes.extend(plus.nodes);
        existing.root = plus.root;
        let extra = [
            entries[1],
            OidEntry {
                object_id: 3,
                ref_id: 2,
            },
        ];
        assert!(matches!(
            build_oid_oob(
                &existing,
                Some(existing.root),
                &[],
                &extra,
                &[],
                Limits::default(),
                2
            ),
            Err(Error::Limit("OID entries"))
        ));
        Ok(())
    }
}

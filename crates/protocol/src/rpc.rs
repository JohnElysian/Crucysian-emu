//! Inert target service-call payload views and bounded builders.
//!
//! The client GPCS service layer creates `(1, method, args, kwargs)`;
//! ObjectCall then places `(0, blue.marshal.Save(service_tuple))` in the
//! Macho CallReq payload. A normal CallRsp payload is the serialized result
//! itself. This is a source-derived subset, not proof of native interoperability.
//! No Python objects, imports, object-ID callbacks, or service methods run here.
use crate::{
    Error, Graph, Limits, NodeId, Result, Value, decode, encode_legacy_overlay,
    macho::{Body, Packet},
    resolve_bytes,
};
use std::sync::Arc;

fn node(graph: &Graph, id: NodeId) -> Result<&Value> {
    graph
        .nodes
        .get(id)
        .ok_or(Error::Invalid("invalid RPC node"))
}
/// Serialized payloads may be Blue's MarshalStream, returned by marshal.Save,
/// or its byte-buffer representation. This does not broaden identifier/text
/// resolution; callers must still decode the bytes under their own budget.
pub(crate) fn resolve_serialized_payload<'a>(
    graph: &'a Graph,
    id: NodeId,
    table: &'a [Vec<u8>],
) -> Result<&'a [u8]> {
    match node(graph, id)? {
        Value::Stream(bytes) => Ok(bytes),
        Value::Bytes(_) | Value::StringTable(_) => resolve_bytes(graph, id, table),
        _ => Err(Error::Invalid("not a serialized payload")),
    }
}
fn tuple(graph: &Graph, id: NodeId) -> Result<&[NodeId]> {
    match node(graph, id)? {
        Value::Tuple(v) => Ok(v),
        _ => Err(Error::Invalid("expected RPC tuple")),
    }
}
fn method(graph: &Graph, id: NodeId, table: &[Vec<u8>]) -> Result<()> {
    match node(graph, id)? {
        Value::Bytes(_) | Value::Unicode(_) | Value::UnicodeUnits(_) => Ok(()),
        Value::StringTable(_) => {
            resolve_bytes(graph, id, table)?;
            Ok(())
        }
        _ => Err(Error::Invalid("invalid RPC method")),
    }
}
fn args(graph: &Graph, id: NodeId) -> Result<()> {
    match node(graph, id)? {
        Value::Tuple(_) => Ok(()),
        _ => Err(Error::Invalid("RPC arguments are not a tuple")),
    }
}
fn kwargs(graph: &Graph, id: NodeId) -> Result<()> {
    match node(graph, id)? {
        Value::Dict(_) => Ok(()),
        _ => Err(Error::Invalid("RPC keywords are not a dictionary")),
    }
}
fn marker(graph: &Graph, id: NodeId, expected: i64) -> Result<()> {
    match node(graph, id)? {
        Value::Int(n) if *n == expected => Ok(()),
        _ => Err(Error::Invalid("unsupported RPC layer marker")),
    }
}

/// What a call says about the client's own cached copy of its result (00764:211).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MachoVersion {
    /// The sentinel `1`: the client holds nothing for this call.
    First,
    /// The `[wallclock, adler32]` version of the copy it holds, sent when that copy needs
    /// revalidating, such as the first use in a new client run (00021:647).
    Held { stamp: i64, checksum: i64 },
}

fn version_integer(value: &Value) -> Result<i64> {
    match value {
        Value::Int(n) => Ok(*n),
        Value::Long(bytes) => {
            let negative = bytes.last().is_some_and(|byte| byte & 0x80 != 0);
            let fill = if negative { 0xff } else { 0 };
            if bytes.len() > 8 && bytes[8..].iter().any(|byte| *byte != fill) {
                return Err(Error::Invalid("unsupported cached-method version"));
            }
            let mut raw = [fill; 8];
            let used = bytes.len().min(8);
            raw[..used].copy_from_slice(&bytes[..used]);
            Ok(i64::from_le_bytes(raw))
        }
        _ => Err(Error::Invalid("unsupported cached-method version")),
    }
}

fn macho_version(graph: &Graph, value: NodeId) -> Result<MachoVersion> {
    match node(graph, value)? {
        Value::Int(1) => Ok(MachoVersion::First),
        Value::List(parts) | Value::Tuple(parts) if parts.len() == 2 => Ok(MachoVersion::Held {
            stamp: version_integer(node(graph, parts[0])?)?,
            checksum: version_integer(node(graph, parts[1])?)?,
        }),
        _ => Err(Error::Invalid("unsupported cached-method version")),
    }
}

// Removes the transport's own keyword, so handlers see only the call's keywords.
// Callers decide whether their particular transport layer should normalize.
fn take_default_macho_version(
    graph: &mut Arc<Graph>,
    kwargs_id: &mut Option<NodeId>,
    table: &[Vec<u8>],
    limits: Limits,
) -> Result<Option<MachoVersion>> {
    let Some(id) = *kwargs_id else {
        return Ok(None);
    };
    let pairs = match node(graph, id)? {
        Value::Dict(pairs) => pairs,
        _ => return Err(Error::Invalid("RPC keywords are not a dictionary")),
    };
    let mut keys = std::collections::HashSet::with_capacity(pairs.len());
    let mut metadata = None;
    for (index, &(key, value)) in pairs.iter().enumerate() {
        let raw = match node(graph, key)? {
            Value::Unicode(text) => text.as_bytes(),
            Value::Bytes(_) | Value::StringTable(_) => resolve_bytes(graph, key, table)?,
            _ => return Err(Error::Invalid("unsupported RPC keyword key")),
        };
        if raw.is_empty() || raw.len() > 128 || !raw.is_ascii() || raw.contains(&0) {
            return Err(Error::Invalid("unsupported RPC keyword key"));
        }
        let folded = raw.to_ascii_lowercase();
        if !keys.insert(folded.clone()) {
            return Err(Error::Invalid("duplicate or ambiguous RPC keyword"));
        }
        if folded == b"machoversion" {
            if raw != b"machoVersion" {
                return Err(Error::Invalid("ambiguous machoVersion keyword"));
            }
            metadata = Some((index, macho_version(graph, value)?));
        }
    }
    if let Some((index, version)) = metadata {
        if graph.nodes.len() >= limits.nodes {
            return Err(Error::Limit("nodes"));
        }
        // Copy the dictionary rather than mutating potentially aliased args.
        let mut cleaned = pairs.clone();
        cleaned.remove(index);
        let clean_id = graph.nodes.len();
        Arc::make_mut(graph).nodes.push(Value::Dict(cleaned));
        *kwargs_id = Some(clean_id);
        Ok(Some(version))
    } else {
        Ok(None)
    }
}

/// A decoded inner service stream. Node IDs refer only to `graph()`, and
/// arguments and keyword entries remain opaque and unmodified.
#[derive(Clone)]
pub struct ServiceRequest {
    graph: Arc<Graph>,
    method: NodeId,
    args: NodeId,
    kwargs: Option<NodeId>,
    held_checksum: Option<i64>,
}
impl ServiceRequest {
    /// Only the documented ObjectCall forwarding form `(0, serialized)` and the
    /// service form `(1, method, args[, kwargs])` are accepted. Other object
    /// call forms are intentionally unsupported rather than misinterpreted.
    pub fn decode(
        outer: &Graph,
        payload: NodeId,
        table: &[Vec<u8>],
        limits: Limits,
    ) -> Result<Self> {
        let wrapper = tuple(outer, payload)?;
        if wrapper.len() != 2 {
            return Err(Error::Invalid("invalid ObjectCall request wrapper"));
        }
        marker(outer, wrapper[0], 0)?;
        let bytes = resolve_serialized_payload(outer, wrapper[1], table)?;
        let graph = decode(bytes, limits)?;
        let fields = tuple(&graph, graph.root)?;
        if !(3..=4).contains(&fields.len()) {
            return Err(Error::Invalid("invalid service request arity"));
        }
        marker(&graph, fields[0], 1)?;
        method(&graph, fields[1], table)?;
        args(&graph, fields[2])?;
        if let Some(&keywords) = fields.get(3) {
            kwargs(&graph, keywords)?;
        }
        let (method, args, kwargs) = (fields[1], fields[2], fields.get(3).copied());
        Ok(Self {
            graph: Arc::new(graph),
            method,
            args,
            kwargs,
            held_checksum: None,
        })
    }
    pub fn graph(&self) -> &Graph {
        &self.graph
    }
    pub fn method(&self) -> NodeId {
        self.method
    }
    pub fn args(&self) -> NodeId {
        self.args
    }
    pub fn kwargs(&self) -> Option<NodeId> {
        self.kwargs
    }
    /// The checksum of the copy the client already holds for this cached call, if any.
    pub fn held_checksum(&self) -> Option<i64> {
        self.held_checksum
    }
    /// View the exact `(method, args, kwargs)` bind call in the same graph.
    /// Unlike the outer service call, its keywords are passed directly to the
    /// target object; no transport metadata is added or removed here.
    pub fn nested_call(&self, id: NodeId, table: &[Vec<u8>]) -> Result<Self> {
        let fields = tuple(&self.graph, id)?;
        if fields.len() != 3 {
            return Err(Error::Invalid("invalid nested bind call arity"));
        }
        method(&self.graph, fields[0], table)?;
        args(&self.graph, fields[1])?;
        kwargs(&self.graph, fields[2])?;
        Ok(Self {
            graph: Arc::clone(&self.graph),
            method: fields[0],
            args: fields[1],
            kwargs: Some(fields[2]),
            held_checksum: None,
        })
    }
    /// Remove the target's service-call metadata before an application handler sees
    /// keywords, keeping the held copy's checksum for a handler whose result is cached.
    /// Duplicate or case-ambiguous keyword names are rejected, never resolved by
    /// arbitrary dictionary order. Unrelated keyword values remain untouched.
    pub fn take_default_macho_version(
        &mut self,
        table: &[Vec<u8>],
        limits: Limits,
    ) -> Result<Option<MachoVersion>> {
        let version = take_default_macho_version(&mut self.graph, &mut self.kwargs, table, limits)?;
        if let Some(MachoVersion::Held { checksum, .. }) = version {
            self.held_checksum = Some(checksum);
        }
        Ok(version)
    }
}

/// The target ObjectCall layer's marker-1 request. The object ID, arguments,
/// and keyword values are inert nodes; this does not authorize or resolve the
/// referenced object or execute any callback.
#[derive(Clone)]
pub struct ObjectRequest {
    graph: Arc<Graph>,
    object_id: NodeId,
    method: NodeId,
    args: NodeId,
    kwargs: Option<NodeId>,
}
impl ObjectRequest {
    pub fn decode(
        outer: &Graph,
        payload: NodeId,
        table: &[Vec<u8>],
        limits: Limits,
    ) -> Result<Self> {
        let wrapper = tuple(outer, payload)?;
        if wrapper.len() != 2 {
            return Err(Error::Invalid("invalid ObjectCall request wrapper"));
        }
        marker(outer, wrapper[0], 1)?;
        let graph = decode(
            resolve_serialized_payload(outer, wrapper[1], table)?,
            limits,
        )?;
        let fields = tuple(&graph, graph.root)?;
        if !(3..=4).contains(&fields.len()) {
            return Err(Error::Invalid("invalid object request arity"));
        }
        method(&graph, fields[0], table)?;
        method(&graph, fields[1], table)?;
        args(&graph, fields[2])?;
        if let Some(&keywords) = fields.get(3) {
            kwargs(&graph, keywords)?;
        }
        let (object_id, method, args, kwargs) =
            (fields[0], fields[1], fields[2], fields.get(3).copied());
        Ok(Self {
            graph: Arc::new(graph),
            object_id,
            method,
            args,
            kwargs,
        })
    }
    pub fn graph(&self) -> &Graph {
        &self.graph
    }
    pub fn object_id(&self) -> NodeId {
        self.object_id
    }
    pub fn method(&self) -> NodeId {
        self.method
    }
    pub fn args(&self) -> NodeId {
        self.args
    }
    pub fn kwargs(&self) -> Option<NodeId> {
        self.kwargs
    }
    /// Remove default metadata for a locally owned bound object. Forwarded
    /// ObjectConnection targets have different semantics and must not use it.
    pub fn take_default_macho_version(
        &mut self,
        table: &[Vec<u8>],
        limits: Limits,
    ) -> Result<Option<MachoVersion>> {
        take_default_macho_version(&mut self.graph, &mut self.kwargs, table, limits)
    }
}

/// Construct marker-1 wrapping over caller-owned inert values. No object ID,
/// method, authorization, OID metadata, or service success is invented here.
pub fn build_object_request_payload(
    base: &Graph,
    object_id: NodeId,
    method_id: NodeId,
    args_id: NodeId,
    kwargs_id: Option<NodeId>,
    table: &[Vec<u8>],
    limits: Limits,
) -> Result<PayloadOverlay> {
    method(base, object_id, table)?;
    method(base, method_id, table)?;
    args(base, args_id)?;
    if let Some(id) = kwargs_id {
        kwargs(base, id)?;
    }
    let offset = base.nodes.len();
    let mut fields = vec![object_id, method_id, args_id];
    fields.extend(kwargs_id);
    let inner = encode_legacy_overlay(base, &[Value::Tuple(fields)], offset, limits)?;
    let bytes = offset.checked_add(1).ok_or(Error::Limit("nodes"))?;
    let root = offset.checked_add(2).ok_or(Error::Limit("nodes"))?;
    Ok(PayloadOverlay {
        nodes: vec![
            Value::Int(1),
            Value::Bytes(inner),
            Value::Tuple(vec![offset, bytes]),
        ],
        root,
    })
}

/// An overlay's node IDs begin at `base.nodes.len()`; append nodes as needed
/// before passing the base and overlay to `encode_legacy_overlay`.
pub struct PayloadOverlay {
    pub nodes: Vec<Value>,
    pub root: NodeId,
}
/// Construct the nested service request without cloning the supplied graph.
/// The caller owns all arguments, keyword semantics and any `machoVersion`.
pub fn build_service_request_payload(
    base: &Graph,
    method_id: NodeId,
    args_id: NodeId,
    kwargs_id: Option<NodeId>,
    table: &[Vec<u8>],
    limits: Limits,
) -> Result<PayloadOverlay> {
    method(base, method_id, table)?;
    args(base, args_id)?;
    if let Some(id) = kwargs_id {
        kwargs(base, id)?;
    }
    let offset = base.nodes.len();
    let tuple_id = offset.checked_add(1).ok_or(Error::Limit("nodes"))?;
    let mut fields = vec![offset, method_id, args_id];
    fields.extend(kwargs_id);
    let inner = encode_legacy_overlay(
        base,
        &[Value::Int(1), Value::Tuple(fields)],
        tuple_id,
        limits,
    )?;
    let root = offset.checked_add(2).ok_or(Error::Limit("nodes"))?;
    Ok(PayloadOverlay {
        nodes: vec![
            Value::Int(0),
            Value::Bytes(inner),
            Value::Tuple(vec![offset, tuple_id]),
        ],
        root,
    })
}
/// Encode an already-authoritative return value as the direct CallRsp payload.
/// This constructs no Macho packet, exception, success result or service reply.
pub fn build_service_response_payload(
    base: &Graph,
    result: NodeId,
    limits: Limits,
) -> Result<PayloadOverlay> {
    node(base, result)?;
    let bytes = encode_legacy_overlay(base, &[], result, limits)?;
    Ok(PayloadOverlay {
        nodes: vec![Value::Bytes(bytes)],
        root: base.nodes.len(),
    })
}
/// Decode the direct serialized result in a normal CallRsp. The result remains
/// an inert graph and no pass-by-reference object callback is invoked.
pub fn decode_service_response(
    outer: &Graph,
    payload: NodeId,
    table: &[Vec<u8>],
    limits: Limits,
) -> Result<Graph> {
    decode(resolve_serialized_payload(outer, payload, table)?, limits)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitialSessionState {
    pub sid: NodeId,
    pub session_type: NodeId,
    pub state: NodeId,
}
impl InitialSessionState {
    /// Inspect only the observed dictionary state; this does not decide which
    /// properties a server should emit or when the notification is sent.
    pub fn view(graph: &Graph, packet: &Packet) -> Result<Self> {
        let Body::SessionInitial {
            sid,
            session_type,
            initial_state,
        } = packet.body
        else {
            return Err(Error::Invalid("not an initial session notification"));
        };
        for id in [sid, session_type] {
            if !matches!(node(graph, id)?, Value::Int(_) | Value::Long(_)) {
                return Err(Error::Invalid("invalid session identity"));
            }
        }
        if !matches!(node(graph, initial_state)?, Value::Dict(_)) {
            return Err(Error::Invalid("initial session state is not a dictionary"));
        }
        Ok(Self {
            sid,
            session_type,
            state: initial_state,
        })
    }
    /// Build the existing Macho body from caller-owned authoritative values.
    pub fn body(self, graph: &Graph) -> Result<Body> {
        for id in [self.sid, self.session_type] {
            if !matches!(node(graph, id)?, Value::Int(_) | Value::Long(_)) {
                return Err(Error::Invalid("invalid session identity"));
            }
        }
        if !matches!(node(graph, self.state)?, Value::Dict(_)) {
            return Err(Error::Invalid("initial session state is not a dictionary"));
        }
        Ok(Body::SessionInitial {
            sid: self.sid,
            session_type: self.session_type,
            initial_state: self.state,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macho::Address;
    fn data(bytes: &[u8]) -> Vec<u8> {
        let mut v = vec![19, bytes.len() as u8];
        v.extend_from_slice(bytes);
        v
    }
    fn tuple_wire(values: &[Vec<u8>]) -> Vec<u8> {
        let mut v = vec![20, values.len() as u8];
        for x in values {
            v.extend_from_slice(x)
        }
        v
    }
    fn stream(body: Vec<u8>) -> Vec<u8> {
        let mut v = vec![0x7e, 0, 0, 0, 0];
        v.extend(body);
        v
    }
    fn inner() -> Vec<u8> {
        // Hand-written reader grammar: (1, 'GetInitVals', (), {'machoVersion':1}).
        let dictionary = {
            let mut v = vec![22, 1, 9];
            v.extend(data(b"machoVersion"));
            v
        };
        stream(tuple_wire(&[
            vec![9],
            data(b"GetInitVals"),
            vec![36],
            dictionary,
        ]))
    }
    fn outer(bytes: Vec<u8>) -> Graph {
        Graph {
            nodes: vec![Value::Int(0), Value::Bytes(bytes), Value::Tuple(vec![0, 1])],
            root: 2,
        }
    }
    #[test]
    fn native_marshaler_stream_payload_is_bounded_and_never_used_as_text() -> Result<()> {
        // Independent legacy reader grammar: ObjectCall's (0, MarshalStream)
        // wrapper. Opcode43 is Blue's finalized WriteStream, not a text string.
        let inner = inner();
        let mut serialized = vec![43, inner.len() as u8];
        serialized.extend_from_slice(&inner);
        let wire = stream(tuple_wire(&[vec![8], serialized]));
        let graph = decode(&wire, Limits::default())?;
        let Value::Tuple(wrapper) = &graph.nodes[graph.root] else {
            panic!("wrapper")
        };
        assert!(matches!(graph.nodes[wrapper[1]], Value::Stream(_)));
        let mut request = ServiceRequest::decode(&graph, graph.root, &[], Limits::default())?;
        assert_eq!(
            resolve_bytes(request.graph(), request.method(), &[])?,
            b"GetInitVals"
        );
        assert_eq!(
            request.take_default_macho_version(&[], Limits::default())?,
            Some(MachoVersion::First)
        );
        assert!(resolve_bytes(&graph, wrapper[1], &[]).is_err());
        assert!(method(&graph, wrapper[1], &[]).is_err());
        assert!(matches!(
            ServiceRequest::decode(
                &graph,
                graph.root,
                &[],
                Limits {
                    bytes: inner.len() - 1,
                    ..Limits::default()
                }
            ),
            Err(Error::Limit("bytes"))
        ));
        let table = vec![inner];
        let indexed = Graph {
            root: 0,
            nodes: vec![Value::StringTable(1)],
        };
        assert_eq!(resolve_serialized_payload(&indexed, 0, &table)?, table[0]);
        for value in [
            Value::None,
            Value::Int(1),
            Value::Unicode("text".into()),
            Value::StringTable(0),
            Value::StringTable(2),
        ] {
            let invalid = Graph {
                root: 0,
                nodes: vec![value],
            };
            assert!(resolve_serialized_payload(&invalid, 0, &table).is_err());
        }
        Ok(())
    }
    #[test]
    fn source_object_request_fixture_keeps_identity_and_metadata_inert() -> Result<()> {
        // ObjectCallGPCS grammar, independently assembled: marker-1 wrapper
        // containing a serialized (objectID, method, args, kwargs) tuple.
        let mut dictionary = vec![22, 1, 9];
        dictionary.extend(data(b"machoVersion"));
        let inner = stream(tuple_wire(&[
            data(b"N=1:42"),
            data(b"List"),
            vec![36],
            dictionary,
        ]));
        let outer = Graph {
            root: 2,
            nodes: vec![
                Value::Int(1),
                Value::Stream(inner),
                Value::Tuple(vec![0, 1]),
            ],
        };
        let request = ObjectRequest::decode(&outer, outer.root, &[], Limits::default())?;
        assert_eq!(
            resolve_bytes(request.graph(), request.object_id(), &[])?,
            b"N=1:42"
        );
        assert_eq!(
            resolve_bytes(request.graph(), request.method(), &[])?,
            b"List"
        );
        assert!(matches!(&request.graph().nodes[request.args()], Value::Tuple(v) if v.is_empty()));
        let Value::Dict(kwargs) = &request.graph().nodes[request.kwargs().unwrap()] else {
            panic!("kwargs")
        };
        assert_eq!(
            resolve_bytes(request.graph(), kwargs[0].0, &[])?,
            b"machoVersion"
        );
        assert!(matches!(request.graph().nodes[kwargs[0].1], Value::Int(1)));
        assert!(ServiceRequest::decode(&outer, outer.root, &[], Limits::default()).is_err());
        Ok(())
    }

    #[test]
    fn object_metadata_normalizes_only_the_local_default_and_preserves_aliases() -> Result<()> {
        let mut dictionary = vec![22, 2, 9];
        dictionary.extend(data(b"machoVersion"));
        dictionary.extend([6, 42]);
        dictionary.extend(data(b"business"));
        let inner = stream(tuple_wire(&[
            data(b"N=1:42"),
            data(b"List"),
            vec![36],
            dictionary,
        ]));
        let outer = Graph {
            root: 2,
            nodes: vec![Value::Int(1), Value::Bytes(inner), Value::Tuple(vec![0, 1])],
        };
        let mut request = ObjectRequest::decode(&outer, outer.root, &[], Limits::default())?;
        let original = request.clone();
        assert!(Arc::ptr_eq(&request.graph, &original.graph));
        assert_eq!(
            request.take_default_macho_version(&[], Limits::default())?,
            Some(MachoVersion::First)
        );
        let Value::Dict(cleaned) = &request.graph().nodes[request.kwargs().unwrap()] else {
            panic!("cleaned keywords")
        };
        assert_eq!(cleaned.len(), 1);
        assert_eq!(
            resolve_bytes(request.graph(), cleaned[0].0, &[])?,
            b"business"
        );
        assert_eq!(request.graph().nodes[cleaned[0].1], Value::Int(42));
        assert!(
            matches!(&original.graph().nodes[original.kwargs().unwrap()], Value::Dict(v) if v.len() == 2)
        );
        assert_eq!(
            request.take_default_macho_version(&[], Limits::default())?,
            None
        );

        let mut unsupported = original.clone();
        let Value::Dict(pairs) = &unsupported.graph.nodes[unsupported.kwargs.unwrap()] else {
            panic!("keywords")
        };
        let value_id = pairs[0].1;
        Arc::make_mut(&mut unsupported.graph).nodes[value_id] = Value::Int(0);
        assert!(
            unsupported
                .take_default_macho_version(&[], Limits::default())
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn nested_bind_call_is_a_validated_shared_view_without_metadata_changes() -> Result<()> {
        // Independently assembled target-shaped MachoBindObject arguments;
        // the inner call receives its own kwargs directly, not service metadata.
        let mut inner_kwargs = vec![22, 1, 8]; // integer zero
        inner_kwargs.extend(data(b"machoVersion"));
        let nested = tuple_wire(&[
            data(b"GetInventory"),
            tuple_wire(&[vec![6, 4], vec![1]]),
            inner_kwargs,
        ]);
        let service = stream(tuple_wire(&[
            vec![9],
            data(b"MachoBindObject"),
            tuple_wire(&[vec![1], nested]),
            vec![22, 0],
        ]));
        let outer = outer(service);
        let request = ServiceRequest::decode(&outer, outer.root, &[], Limits::default())?;
        let Value::Tuple(outer_args) = &request.graph().nodes[request.args()] else {
            panic!("args")
        };
        let nested = request.nested_call(outer_args[1], &[])?;
        assert!(Arc::ptr_eq(&request.graph, &nested.graph));
        assert_eq!(
            resolve_bytes(nested.graph(), nested.method(), &[])?,
            b"GetInventory"
        );
        let Value::Dict(pairs) = &nested.graph().nodes[nested.kwargs().unwrap()] else {
            panic!("kwargs")
        };
        assert_eq!(nested.graph().nodes[pairs[0].1], Value::Int(0));
        assert!(request.nested_call(request.args(), &[]).is_err());
        assert!(request.nested_call(usize::MAX, &[]).is_err());
        Ok(())
    }

    #[test]
    fn object_request_builder_preserves_graph_values_and_rejects_bad_shapes() -> Result<()> {
        let base = Graph {
            root: 0,
            nodes: vec![
                Value::Bytes(b"N=1:9".to_vec()),
                Value::Bytes(b"GetInventory".to_vec()),
                Value::Int(4),
                Value::Tuple(vec![2]),
                Value::Dict(vec![]),
            ],
        };
        let built = build_object_request_payload(&base, 0, 1, 3, Some(4), &[], Limits::default())?;
        let mut outer = base.clone();
        outer.nodes.extend(built.nodes);
        outer.root = built.root;
        let request = ObjectRequest::decode(&outer, outer.root, &[], Limits::default())?;
        assert_eq!(
            resolve_bytes(request.graph(), request.object_id(), &[])?,
            b"N=1:9"
        );
        assert!(
            matches!(&request.graph().nodes[request.args()], Value::Tuple(v) if matches!(request.graph().nodes[v[0]], Value::Int(4)))
        );
        assert!(
            build_object_request_payload(&base, 2, 1, 3, None, &[], Limits::default()).is_err()
        );
        assert!(
            build_object_request_payload(&base, 0, 1, 2, None, &[], Limits::default()).is_err()
        );
        let mut wrong_marker = outer.clone();
        wrong_marker.nodes[base.nodes.len()] = Value::Int(0);
        assert!(
            ObjectRequest::decode(&wrong_marker, wrong_marker.root, &[], Limits::default())
                .is_err()
        );
        assert!(
            ObjectRequest::decode(
                &outer,
                outer.root,
                &[],
                Limits {
                    nodes: 2,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn source_derived_nested_service_request_is_inert_and_keeps_keywords() -> Result<()> {
        let graph = outer(inner());
        let request = ServiceRequest::decode(&graph, graph.root, &[], Limits::default())?;
        assert_eq!(
            request.graph().nodes[request.method()],
            Value::Bytes(b"GetInitVals".to_vec())
        );
        assert!(matches!(&request.graph().nodes[request.args()],Value::Tuple(v) if v.is_empty()));
        let kwargs = request.kwargs().unwrap();
        let Value::Dict(pairs) = &request.graph().nodes[kwargs] else {
            panic!("dict")
        };
        assert_eq!(
            request.graph().nodes[pairs[0].0],
            Value::Bytes(b"machoVersion".to_vec())
        );
        assert_eq!(request.graph().nodes[pairs[0].1], Value::Int(1));
        Ok(())
    }
    #[test]
    fn macho_metadata_is_removed_without_changing_aliased_args_or_other_keywords() -> Result<()> {
        let mut request = ServiceRequest {
            graph: Arc::new(Graph {
                root: 0,
                nodes: vec![
                    Value::None,
                    Value::Bytes(b"machoVersion".to_vec()),
                    Value::Int(1),
                    Value::Bytes(b"business".to_vec()),
                    Value::Int(42),
                    Value::Dict(vec![(1, 2), (3, 4)]),
                    Value::Tuple(vec![5]),
                ],
            }),
            method: 0,
            args: 6,
            kwargs: Some(5),
            held_checksum: None,
        };
        let original = request.clone();
        assert!(Arc::ptr_eq(&request.graph, &original.graph));
        assert_eq!(
            request.take_default_macho_version(&[], Limits::default())?,
            Some(MachoVersion::First)
        );
        assert_eq!(request.graph.nodes[5], Value::Dict(vec![(1, 2), (3, 4)]));
        assert_eq!(
            request.graph.nodes[request.kwargs.unwrap()],
            Value::Dict(vec![(3, 4)])
        );
        assert_eq!(request.graph.nodes[request.args], Value::Tuple(vec![5]));
        assert!(!Arc::ptr_eq(&request.graph, &original.graph));
        assert_eq!(original.kwargs, Some(5));
        assert_eq!(original.graph.nodes[5], Value::Dict(vec![(1, 2), (3, 4)]));
        assert_eq!(
            request.take_default_macho_version(&[], Limits::default())?,
            None
        );
        Ok(())
    }
    #[test]
    fn macho_version_names_the_cached_copy_a_client_holds() {
        // The list form a client sends when revalidating, with a Python long stamp.
        let mut request = ServiceRequest {
            graph: Arc::new(Graph {
                root: 5,
                nodes: vec![
                    Value::Bytes(b"machoVersion".to_vec()),
                    Value::Long(134383698243869210_i64.to_le_bytes().to_vec()),
                    Value::Int(-1229641798),
                    Value::List(vec![1, 2]),
                    Value::None,
                    Value::Dict(vec![(0, 3)]),
                ],
            }),
            method: 4,
            args: 4,
            kwargs: Some(5),
            held_checksum: None,
        };
        assert_eq!(
            request.take_default_macho_version(&[], Limits::default()).unwrap(),
            Some(MachoVersion::Held {
                stamp: 134383698243869210,
                checksum: -1229641798,
            })
        );
        assert_eq!(request.held_checksum(), Some(-1229641798));
        let Value::Dict(cleaned) = &request.graph().nodes[request.kwargs().unwrap()] else {
            panic!("keywords")
        };
        assert!(cleaned.is_empty());
    }
    #[test]
    fn macho_metadata_rejects_ambiguous_keys_and_unsupported_versions() {
        for (key, value, duplicate) in [
            (b"MachoVersion".as_slice(), Value::Int(1), false),
            (b"machoVersion".as_slice(), Value::Int(0), false),
            (b"machoVersion".as_slice(), Value::None, false),
            (b"machoVersion".as_slice(), Value::Tuple(vec![]), false),
            (b"machoVersion".as_slice(), Value::Int(1), true),
        ] {
            let mut nodes = vec![Value::Bytes(key.to_vec()), value, Value::Dict(vec![(0, 1)])];
            if duplicate {
                nodes.push(Value::Bytes(b"MACHOVERSION".to_vec()));
                nodes[2] = Value::Dict(vec![(0, 1), (3, 1)]);
            }
            let mut request = ServiceRequest {
                graph: Arc::new(Graph { root: 2, nodes }),
                method: 0,
                args: 0,
                kwargs: Some(2),
                held_checksum: None,
            };
            assert!(
                request
                    .take_default_macho_version(&[], Limits::default())
                    .is_err()
            );
        }
    }
    #[test]
    fn source_derived_normal_response_and_three_field_request() -> Result<()> {
        // Independent wire fixture: the normal response is a marshal stream
        // directly, rather than the `(0, bytes)` request wrapper.
        let result = Graph {
            root: 0,
            nodes: vec![Value::Stream(stream(tuple_wire(&[vec![9], vec![8]])))],
        };
        let decoded = decode_service_response(&result, 0, &[], Limits::default())?;
        let Value::Tuple(values) = &decoded.nodes[decoded.root] else {
            panic!("tuple")
        };
        assert_eq!(decoded.nodes[values[0]], Value::Int(1));
        assert_eq!(decoded.nodes[values[1]], Value::Int(0));
        // ServiceCall.CallUp also accepts legacy three-element service tuples.
        let graph = outer(stream(tuple_wire(&[
            vec![9],
            data(b"GetVersion"),
            vec![36],
        ])));
        let request = ServiceRequest::decode(&graph, graph.root, &[], Limits::default())?;
        assert!(request.kwargs().is_none());
        Ok(())
    }
    #[test]
    fn request_and_response_builders_compose_with_overlay_without_cloning_base() -> Result<()> {
        let base = Graph {
            root: 0,
            nodes: vec![
                Value::Bytes(b"GetInitVals".to_vec()),
                Value::Tuple(vec![3]),
                Value::Dict(vec![(4, 5)]),
                Value::Global(b"inert.example".to_vec()),
                Value::Bytes(b"machoVersion".to_vec()),
                Value::Int(1),
            ],
        };
        let request = build_service_request_payload(&base, 0, 1, Some(2), &[], Limits::default())?;
        let mut nodes = base.nodes.clone();
        nodes.extend(request.nodes);
        let graph = Graph {
            root: request.root,
            nodes,
        };
        let parsed = ServiceRequest::decode(&graph, graph.root, &[], Limits::default())?;
        let Value::Tuple(arguments) = &parsed.graph().nodes[parsed.args()] else {
            panic!("tuple")
        };
        assert_eq!(
            parsed.graph().nodes[arguments[0]],
            Value::Global(b"inert.example".to_vec())
        );
        let Value::Dict(keywords) = &parsed.graph().nodes[parsed.kwargs().unwrap()] else {
            panic!("dict")
        };
        assert_eq!(
            parsed.graph().nodes[keywords[0].0],
            Value::Bytes(b"machoVersion".to_vec())
        );
        let response = build_service_response_payload(&base, 3, Limits::default())?;
        let mut nodes = base.nodes.clone();
        nodes.extend(response.nodes);
        let graph = Graph {
            root: response.root,
            nodes,
        };
        let parsed = decode_service_response(&graph, graph.root, &[], Limits::default())?;
        assert_eq!(
            parsed.nodes[parsed.root],
            Value::Global(b"inert.example".to_vec())
        );
        Ok(())
    }
    #[test]
    fn wrong_markers_shapes_and_nested_limits_are_rejected() {
        let mut graph = outer(inner());
        graph.nodes[0] = Value::Int(1);
        assert!(ServiceRequest::decode(&graph, graph.root, &[], Limits::default()).is_err());
        let graph = outer(stream(tuple_wire(&[vec![8], data(b"method"), vec![36]])));
        assert!(ServiceRequest::decode(&graph, graph.root, &[], Limits::default()).is_err());
        let graph = outer(stream(tuple_wire(&[vec![9], data(b"method"), vec![1]])));
        assert!(ServiceRequest::decode(&graph, graph.root, &[], Limits::default()).is_err());
        let graph = outer(stream(tuple_wire(&[
            vec![9],
            data(b"method"),
            vec![36],
            vec![1],
        ])));
        assert!(ServiceRequest::decode(&graph, graph.root, &[], Limits::default()).is_err());
        let graph = outer(inner());
        assert!(
            ServiceRequest::decode(
                &graph,
                graph.root,
                &[],
                Limits {
                    bytes: 4,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        assert!(decode_service_response(&graph, graph.root, &[], Limits::default()).is_err());
    }
    #[test]
    fn session_initial_state_requires_caller_owned_dictionary_and_ids() -> Result<()> {
        let graph = Graph {
            root: 0,
            nodes: vec![
                Value::Int(7),
                Value::Int(5),
                Value::Dict(vec![]),
                Value::None,
            ],
        };
        let address = Address::Any {
            service: 3,
            call_id: 3,
        };
        let packet = Packet {
            source: address,
            destination: address,
            user_id: 3,
            oob: 3,
            context_key: 3,
            body: Body::SessionInitial {
                sid: 0,
                session_type: 1,
                initial_state: 2,
            },
        };
        let initial = InitialSessionState::view(&graph, &packet)?;
        assert_eq!(initial.body(&graph)?, packet.body);
        let invalid = InitialSessionState {
            state: 3,
            ..initial
        };
        assert!(invalid.body(&graph).is_err());
        let invalid = InitialSessionState { sid: 3, ..initial };
        assert!(invalid.body(&graph).is_err());
        Ok(())
    }
}

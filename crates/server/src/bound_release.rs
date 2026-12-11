//! Bounded, inert adapters for target object-release metadata. These functions
//! do not authorize or mutate a session; callers apply the result to the
//! authenticated session's registry before dispatching the associated packet.
use crate::bound_objects::BoundObjectId;
use anyhow::{Context, Result, bail, ensure};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value,
    object_refs::{NestedBudget, OidEntry, OidMetadata, ReleaseNotice, positive_ref_id},
    resolve_bytes,
};

const MAX_RELEASES: usize = 4096;
const NESTED_ALLOCATION_BYTES: usize = 16 * 1024 * 1024;

fn text<'a>(graph: &'a Graph, id: NodeId, table: &'a [Vec<u8>]) -> Result<&'a [u8]> {
    match graph.nodes.get(id).context("invalid release node")? {
        Value::Unicode(s) => Ok(s.as_bytes()),
        Value::Bytes(_) | Value::StringTable(_) => Ok(resolve_bytes(graph, id, table)?),
        _ => bail!("invalid release text"),
    }
}

fn metadata(graph: &Graph, oob: NodeId, table: &[Vec<u8>], limits: Limits) -> Result<OidMetadata> {
    ensure!(
        graph.nodes.len() <= limits.nodes,
        "release graph exceeds node limit"
    );
    ensure!(
        limits.bytes > 0 && limits.container_items > 0,
        "invalid release limits"
    );
    let pairs = match graph.nodes.get(oob).context("invalid OOB node")? {
        Value::None => &[][..],
        Value::Dict(pairs) => pairs.as_slice(),
        _ => bail!("invalid OOB dictionary"),
    };
    for &(key, _) in pairs {
        ensure!(
            matches!(text(graph, key, table)?, b"OID-" | b"OID+"),
            "unsupported OOB field"
        );
    }
    let metadata = OidMetadata::view(graph, oob, table, limits.container_items.min(MAX_RELEASES))?;
    ensure!(metadata.added.is_empty(), "incoming OID+ is unsupported");
    Ok(metadata)
}

fn release_entry(
    graph: &Graph,
    entry: &OidEntry,
    table: &[Vec<u8>],
) -> Result<(BoundObjectId, u64)> {
    let id = BoundObjectId::parse(std::str::from_utf8(text(graph, entry.object_id, table)?)?)?;
    let reference = u64::try_from(positive_ref_id(graph, entry.ref_id)?)?;
    Ok((id, reference))
}

/// Parse incoming per-packet OID- maxima. Unrelated OOB and nonempty OID+
/// are rejected rather than silently discarded. No registry action occurs.
pub fn incoming_oid_releases(
    graph: &Graph,
    oob: NodeId,
    table: &[Vec<u8>],
    limits: Limits,
) -> Result<Vec<(BoundObjectId, u64)>> {
    let metadata = metadata(graph, oob, table, limits)?;
    metadata
        .removed
        .iter()
        .map(|entry| release_entry(graph, entry, table))
        .collect()
}

/// Parse the source-shaped one-way release notice and independently compare
/// its list maxima to the associated OID- map. The nested marshal stream is
/// decoded inertly under a fixed allocation ceiling. No response is created.
pub fn parse_release_notification(
    graph: &Graph,
    payload: NodeId,
    oob: NodeId,
    table: &[Vec<u8>],
    limits: Limits,
) -> Result<Vec<(BoundObjectId, u64)>> {
    let metadata = metadata(graph, oob, table, limits)?;
    let mut budget = NestedBudget::new(
        limits,
        limits.bytes,
        limits.nodes,
        NESTED_ALLOCATION_BYTES,
        NESTED_ALLOCATION_BYTES,
        1,
    )?;
    let notice = ReleaseNotice::decode(
        graph,
        payload,
        table,
        &mut budget,
        limits.container_items.min(MAX_RELEASES),
    )?;
    if let Some(kwargs) = notice.kwargs() {
        let Some(Value::Dict(pairs)) = notice.graph().nodes.get(kwargs) else {
            bail!("invalid release keywords")
        };
        match pairs.as_slice() {
            [] => {}
            [(key, value)] => ensure!(
                text(notice.graph(), *key, table)? == b"machoVersion"
                    && matches!(notice.graph().nodes.get(*value), Some(Value::Int(1))),
                "unsupported release keywords"
            ),
            _ => bail!("unsupported release keywords"),
        }
    }
    // Validate every listed entry, even older duplicate versions that are not
    // maxima, before accepting the outer map.
    for entry in notice.entries() {
        release_entry(notice.graph(), entry, table)?;
    }
    ensure!(
        notice.matches_removed(graph, &metadata, table)?,
        "release list and OID- disagree"
    );
    metadata
        .removed
        .iter()
        .map(|entry| release_entry(graph, entry, table))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::object_refs::{OidEntry, build_oid_oob, build_release_payload};

    fn bytes(value: &[u8]) -> Vec<u8> {
        let mut result = vec![19, value.len() as u8];
        result.extend_from_slice(value);
        result
    }
    fn tuple(values: &[Vec<u8>]) -> Vec<u8> {
        let mut result = vec![20, values.len() as u8];
        for value in values {
            result.extend_from_slice(value);
        }
        result
    }
    // Independently constructed legacy-reader grammar: two releases of the
    // same object, and the later reference wins in the outer OID- map.
    fn fixture(first_id: &[u8], first_ref: Vec<u8>, kwargs: Vec<u8>) -> Graph {
        let mut entries = vec![21, 2];
        entries.extend(tuple(&[bytes(first_id), first_ref]));
        entries.extend(tuple(&[bytes(b"N=17:9"), vec![6, 5]]));
        let mut inner = vec![0x7e, 0, 0, 0, 0];
        inner.extend(tuple(&[
            entries,
            bytes(b"ClientHasReleasedTheseObjects"),
            vec![36],
            kwargs,
        ]));
        Graph {
            root: 2,
            nodes: vec![
                Value::Int(1),
                Value::Bytes(inner),
                Value::Tuple(vec![0, 1]),
                Value::Bytes(b"N=17:9".to_vec()),
                Value::Int(5),
                Value::Dict(vec![(3, 4)]),
                Value::Bytes(b"OID-".to_vec()),
                Value::Dict(vec![(6, 5)]),
            ],
        }
    }
    fn default_kwargs() -> Vec<u8> {
        let mut dict = vec![22, 1, 9];
        dict.extend(bytes(b"machoVersion"));
        dict
    }

    #[test]
    fn release_notice_requires_matching_oid_maxima_and_strict_metadata() -> Result<()> {
        let g = fixture(b"N=17:9", vec![6, 3], default_kwargs());
        let expected = vec![(BoundObjectId::parse("N=17:9")?, 5)];
        assert_eq!(
            incoming_oid_releases(&g, 7, &[], Limits::default())?,
            expected
        );
        assert_eq!(
            parse_release_notification(&g, 2, 7, &[], Limits::default())?,
            expected
        );
        let mut mismatch = g.clone();
        mismatch.nodes[4] = Value::Int(3);
        assert!(parse_release_notification(&mismatch, 2, 7, &[], Limits::default()).is_err());
        let mut unknown = g.clone();
        unknown.nodes.push(Value::Bytes(b"unrelated".to_vec()));
        unknown.nodes[7] = Value::Dict(vec![(6, 5), (8, 4)]);
        assert!(incoming_oid_releases(&unknown, 7, &[], Limits::default()).is_err());
        let mut plus = g.clone();
        plus.nodes.push(Value::Bytes(b"OID+".to_vec()));
        plus.nodes[7] = Value::Dict(vec![(6, 5), (8, 5)]);
        assert!(incoming_oid_releases(&plus, 7, &[], Limits::default()).is_err());
        plus.nodes.push(Value::Dict(vec![]));
        plus.nodes[7] = Value::Dict(vec![(6, 5), (8, 9)]);
        assert_eq!(
            incoming_oid_releases(&plus, 7, &[], Limits::default())?,
            expected
        );
        Ok(())
    }

    #[test]
    fn release_rejects_noncanonical_ids_unsafe_refs_and_keyword_versions() {
        for g in [
            fixture(b"N=017:9", vec![6, 3], default_kwargs()),
            fixture(b"N=17:9", vec![7], default_kwargs()),
            fixture(
                b"N=17:9",
                vec![47, 9, 0, 0, 0, 0, 0, 0, 0, 128, 0],
                default_kwargs(),
            ),
            fixture(
                b"N=17:9",
                vec![6, 3],
                vec![
                    22, 1, 8, 19, 12, b'm', b'a', b'c', b'h', b'o', b'V', b'e', b'r', b's', b'i',
                    b'o', b'n',
                ],
            ),
        ] {
            assert!(parse_release_notification(&g, 2, 7, &[], Limits::default()).is_err());
        }
        let mut bad = fixture(b"N=17:9", vec![6, 3], default_kwargs());
        bad.nodes[3] = Value::Bytes(b"N=17:09".to_vec());
        assert!(incoming_oid_releases(&bad, 7, &[], Limits::default()).is_err());
        bad.nodes[3] = Value::Bytes(b"N=17:9".to_vec());
        bad.nodes[4] = Value::Int(0);
        assert!(incoming_oid_releases(&bad, 7, &[], Limits::default()).is_err());
    }

    #[test]
    fn maximum_release_batch_fits_nested_allocation_ceiling() -> Result<()> {
        let mut g = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        let mut entries = Vec::with_capacity(MAX_RELEASES);
        for i in 1..=MAX_RELEASES {
            let object_id = g.nodes.len();
            g.nodes.push(Value::Bytes(format!("N=17:{i}").into_bytes()));
            let ref_id = g.nodes.len();
            g.nodes.push(Value::Int(i64::try_from(i)?));
            entries.push(OidEntry { object_id, ref_id });
        }
        let limits = Limits::default();
        let payload = build_release_payload(&g, &entries, None, &[], limits, MAX_RELEASES)?;
        g.nodes.extend(payload.nodes);
        let oob = build_oid_oob(&g, None, &[], &entries, &[], limits, MAX_RELEASES)?;
        g.nodes.extend(oob.nodes);
        let releases = parse_release_notification(&g, payload.root, oob.root, &[], limits)?;
        assert_eq!(releases.len(), MAX_RELEASES);
        assert_eq!(releases[0], (BoundObjectId::parse("N=17:1")?, 1));
        assert_eq!(
            releases[MAX_RELEASES - 1],
            (BoundObjectId::parse("N=17:4096")?, 4096)
        );
        Ok(())
    }
}

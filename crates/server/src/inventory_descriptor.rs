//! Source-shaped inventory descriptor and typed snapshot projection.
//!
//! The target fixes the field indices and supplies the two virtual getters.
//! Physical DBTYPE widths are a documented project compatibility policy, not
//! a captured historical descriptor. Binding and owned reads use inventory_service.
use crate::{
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy, pack_dbrow_literals, resolve_bytes, rpc::ServiceRequest,
};
use crucysian_storage::inventory::InventoryItem;
use std::sync::Arc;

const COLUMNS: [(&[u8], i64); 9] = [
    (b"itemID", 20),
    (b"typeID", 3),
    (b"ownerID", 3),
    (b"locationID", 20),
    (b"flagID", 2),
    (b"quantity", 3),
    (b"groupID", 3),
    (b"categoryID", 3),
    (b"customInfo", 129),
];
const VIRTUAL: [(&[u8], &[u8]); 2] = [
    (b"stacksize", b"util.StackSize"),
    (b"singleton", b"util.Singleton"),
];

/// Explicit cold-start wire policy, not a second mutable character item.
/// Source consumers and historical uncertainties: CHARACTER_ITEM_EVIDENCE.md.
pub fn cold_character_item(
    profile: &crucysian_storage::CharacterStateSnapshot,
    type_id: u32,
) -> InventoryItem {
    InventoryItem {
        item: crucysian_storage::Item {
            id: profile.character_id,
            type_id: u64::from(type_id),
            owner_id: profile.character_id,
            // Docked the pilot stands in the station; in space it is in its ship.
            location_id: profile.station_id.unwrap_or(profile.ship_item_id),
            quantity: 1,
        },
        flag_id: 57,
        encoded_singleton: 1,
    }
}

/// The caller supplies the installed client's already verified string table.
/// The reply is constructed and checked once, then shared across requests.
pub struct InventoryDescriptorService {
    strings: Arc<[Vec<u8>]>,
    reply: Arc<Graph>,
}
impl InventoryDescriptorService {
    pub fn new(strings: Arc<[Vec<u8>]>, limits: Limits) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "marshal string table mismatch"
        );
        let reply = descriptor(limits)?;
        Ok(Self {
            strings,
            reply: Arc::new(reply),
        })
    }

    /// Blocking projection of an already authorized, consistent snapshot. This
    /// performs no ownership lookup; the caller must bind catalog and snapshot
    /// to its authenticated storage authority before invoking it.
    pub fn rowset(
        &self,
        catalog: &InventoryTypeCatalog,
        items: &[InventoryItem],
        limits: Limits,
    ) -> Result<Graph> {
        project_rows(&self.reply, items, limits, |id| catalog.classify(id))
    }
    /// One real inventory row using exactly the shared physical/virtual descriptor.
    pub fn item(
        &self,
        catalog: &InventoryTypeCatalog,
        item: &InventoryItem,
        limits: Limits,
    ) -> Result<Graph> {
        let mut graph = self.rowset(catalog, std::slice::from_ref(item), limits)?;
        let Value::NewObj { list, .. } = &graph.nodes[graph.root] else {
            anyhow::bail!("invalid inventory projection");
        };
        graph.root = list[0];
        Ok(graph)
    }
    fn handle(&self, request: &ServiceRequest) -> Result<Arc<Graph>> {
        let graph = request.graph();
        let method = match graph.nodes.get(request.method()) {
            Some(Value::Unicode(s)) => s.as_bytes(),
            _ => resolve_bytes(graph, request.method(), &self.strings)?,
        };
        ensure!(
            method == b"GetItemDescriptor",
            "unsupported inventory method"
        );
        ensure!(
            matches!(graph.nodes.get(request.args()), Some(Value::Tuple(args)) if args.is_empty()),
            "inventory descriptor takes no positional arguments"
        );
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(kwargs), Some(Value::Dict(entries)) if entries.is_empty()),
                "inventory descriptor takes no keyword arguments"
            );
        }
        Ok(Arc::clone(&self.reply))
    }
}

/// One inventory row's fixed columns, in the order Blue lays them out.
fn row_literals(
    value: &InventoryItem,
    kind: &crate::static_catalog::InventoryTypeFacts,
) -> Result<[u8; 40]> {
    ensure!(
        u64::from(kind.type_id) == value.item.type_id,
        "inventory type mismatch"
    );
    ensure!(
        value.item.location_id > 0 && value.item.owner_id > 0,
        "invalid inventory place"
    );
    let mut raw = [0_u8; 40];
    raw[0..8].copy_from_slice(&i64::try_from(value.item.id)?.to_le_bytes());
    raw[8..16].copy_from_slice(&i64::try_from(value.item.location_id)?.to_le_bytes());
    // Blue sorts the two I8s ahead of the I4s, preserving declaration
    // order inside equal-width groups. Flag follows as I2; customInfo's
    // ninth null bit lies in the second bitmap byte.
    for (slot, number) in [
        i32::try_from(value.item.type_id)?,
        i32::try_from(value.item.owner_id)?,
        i32::try_from(value.wire_quantity()?)?,
        i32::try_from(kind.group_id)?,
        i32::try_from(kind.category_id)?,
    ]
    .into_iter()
    .enumerate()
    {
        raw[16 + slot * 4..20 + slot * 4].copy_from_slice(&number.to_le_bytes());
    }
    raw[36..38].copy_from_slice(&i16::try_from(value.flag_id)?.to_le_bytes());
    raw[39] = 1;
    Ok(raw)
}

/// Wire size of one prepared row: DBRow tag, shared descriptor reference (two bytes),
/// packed length, the 43 packed bytes and the customInfo None.
pub const ROW_BYTES: usize = 48;
const ROW_SLOT_OFFSET: usize = 2;

/// The bytes of one row with the template's default descriptor reference.
pub fn prepared_row(
    item: &InventoryItem,
    kind: &crate::static_catalog::InventoryTypeFacts,
) -> Result<[u8; ROW_BYTES]> {
    let raw = row_literals(item, kind)?;
    let packed = pack_dbrow_literals(&raw, ROW_BYTES)?;
    ensure!(packed.len() == ROW_BYTES - 5, "inventory row layout");
    let mut row = [0_u8; ROW_BYTES];
    row[0] = 42;
    row[1] = 27;
    row[ROW_SLOT_OFFSET] = PLAIN_ROWSET_SLOT;
    row[3] = packed.len() as u8;
    row[4..ROW_BYTES - 1].copy_from_slice(&packed);
    row[ROW_BYTES - 1] = 1;
    Ok(row)
}
/// The descriptor's one-based shared slot when the rowset is the whole reply. Checked
/// against the real encoder when each template is built.
const PLAIN_ROWSET_SLOT: u8 = 6;

/// A reply with its rows left out: rows go between `head` and `tail` unchanged, so a
/// reply costs one copy however many items a pilot owns.
pub struct RowsetTemplate {
    head: Vec<u8>,
    tail: Vec<u8>,
    slot: u8,
}
impl RowsetTemplate {
    /// `empty` and `one` are the same reply with no rows and with a single row. The
    /// rowset must close the stream, which every caller's shape does.
    fn from_replies(empty: &Graph, one: &Graph, limits: Limits) -> Result<Self> {
        let empty = encode_legacy(empty, limits)?;
        let one = encode_legacy(one, limits)?;
        ensure!(
            one.len() == empty.len() + ROW_BYTES && empty.len() >= 5,
            "rowset template row size"
        );
        let shared = i32::from_le_bytes([empty[1], empty[2], empty[3], empty[4]]);
        let at = empty
            .len()
            .checked_sub(usize::try_from(shared)? * 4 + 2)
            .ok_or_else(|| anyhow::anyhow!("rowset template trailer"))?;
        ensure!(
            at >= 5
                && empty[at..at + 2] == [45, 45]
                && one[..at] == empty[..at]
                && one[at + ROW_BYTES..] == empty[at..]
                && one[at] == 42
                && one[at + 1] == 27,
            "rowset template shape"
        );
        Ok(Self {
            slot: one[at + ROW_SLOT_OFFSET],
            head: empty[..at].to_vec(),
            tail: empty[at..].to_vec(),
        })
    }
    /// Copy the rows in. A wrapped reply numbers the descriptor differently, and that
    /// one byte per row is the only thing that ever needs patching.
    pub fn encode<'a>(
        &self,
        rows: usize,
        chunks: impl Iterator<Item = &'a [u8]>,
        limits: Limits,
    ) -> Result<Vec<u8>> {
        let total = rows
            .checked_mul(ROW_BYTES)
            .and_then(|n| n.checked_add(self.head.len() + self.tail.len()))
            .filter(|n| *n <= limits.bytes)
            .ok_or_else(|| anyhow::anyhow!("inventory reply exceeds the frame limit"))?;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&self.head);
        for chunk in chunks {
            let start = out.len();
            out.extend_from_slice(chunk);
            if self.slot != PLAIN_ROWSET_SLOT {
                for row in out[start..].chunks_exact_mut(ROW_BYTES) {
                    row[ROW_SLOT_OFFSET] = self.slot;
                }
            }
        }
        out.extend_from_slice(&self.tail);
        ensure!(out.len() == total, "inventory reply row count");
        Ok(out)
    }
}

fn sample_rows(descriptor: &Graph, limits: Limits) -> Result<(Graph, Graph)> {
    let kind = crate::static_catalog::InventoryTypeFacts {
        type_id: 1,
        group_id: 1,
        category_id: 1,
    };
    let sample = InventoryItem {
        item: crucysian_storage::Item {
            id: 1,
            type_id: 1,
            owner_id: 1,
            location_id: 1,
            quantity: 1,
        },
        flag_id: 4,
        encoded_singleton: 0,
    };
    Ok((
        project_rows(descriptor, &[], limits, |_| Ok(kind))?,
        project_rows(descriptor, std::slice::from_ref(&sample), limits, |_| Ok(kind))?,
    ))
}

impl InventoryDescriptorService {
    /// The rowset as the whole reply, built once at startup.
    pub fn rowset_template(&self, limits: Limits) -> Result<RowsetTemplate> {
        let (empty, one) = sample_rows(&self.reply, limits)?;
        let template = RowsetTemplate::from_replies(&empty, &one, limits)?;
        ensure!(
            template.slot == PLAIN_ROWSET_SLOT,
            "inventory rowset descriptor slot"
        );
        Ok(template)
    }
    /// The rowset last inside a larger reply, such as a moniker bind's result tuple.
    /// `wrap` adds the rest to the graph and returns its new root.
    pub fn wrapped_rowset_template(
        &self,
        limits: Limits,
        wrap: impl Fn(&mut Graph) -> Result<()>,
    ) -> Result<RowsetTemplate> {
        let (mut empty, mut one) = sample_rows(&self.reply, limits)?;
        wrap(&mut empty)?;
        wrap(&mut one)?;
        RowsetTemplate::from_replies(&empty, &one, limits)
    }
}

fn project_rows(
    descriptor: &Graph,
    items: &[InventoryItem],
    limits: Limits,
    classify: impl Fn(u64) -> Result<crate::static_catalog::InventoryTypeFacts>,
) -> Result<Graph> {
    ensure!(
        items.len() <= 10_000
            && items.len() <= limits.container_items
            && descriptor
                .nodes
                .len()
                .checked_add(items.len())
                .and_then(|n| n.checked_add(7))
                .is_some_and(|n| n <= limits.nodes),
        "inventory rowset exceeds graph budget"
    );
    // Fixed-width values, packed data and references require at least this
    // many wire bytes. Final encoding enforces the exact aggregate limit.
    ensure!(
        items.len() <= limits.bytes / 40,
        "inventory rowset exceeds byte budget"
    );
    let mut graph = descriptor.clone();
    let descriptor = graph.root;
    let class = push(&mut graph, Value::Global(b"dbutil.CRowset".to_vec()));
    let class = push(&mut graph, Value::Tuple(vec![class]));
    let header = push(&mut graph, Value::Bytes(b"header".to_vec()));
    let state = push(&mut graph, Value::Dict(vec![(header, descriptor)]));
    let state = push(&mut graph, Value::Tuple(vec![class, state]));
    let none = push(&mut graph, Value::None);
    let mut rows = Vec::with_capacity(items.len());
    let mut previous = 0;
    for value in items {
        ensure!(
            value.item.id > previous,
            "inventory IDs are not in unique order"
        );
        previous = value.item.id;
        let raw = row_literals(value, &classify(value.item.type_id)?)?;
        let packed = pack_dbrow_literals(&raw, limits.bytes)?;
        rows.push(push(
            &mut graph,
            Value::DbRow {
                descriptor,
                packed,
                objects: vec![none],
            },
        ));
    }
    graph.root = push(
        &mut graph,
        Value::NewObj {
            data: state,
            list: rows,
            dict: vec![],
        },
    );
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
impl ServiceHandler for InventoryDescriptorService {
    fn call<'a>(
        &'a self,
        _session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move { self.handle(request) })
    }
}

use crucysian_protocol::push;
fn descriptor(limits: Limits) -> Result<Graph> {
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    let class = push(&mut graph, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut columns = Vec::with_capacity(COLUMNS.len());
    for (name, kind) in COLUMNS {
        let name = push(&mut graph, Value::Bytes(name.to_vec()));
        let kind = push(&mut graph, Value::Int(kind));
        columns.push(push(&mut graph, Value::Tuple(vec![name, kind])));
    }
    let columns = push(&mut graph, Value::Tuple(columns));
    let args = push(&mut graph, Value::Tuple(vec![columns]));
    let mut virtuals = Vec::with_capacity(VIRTUAL.len());
    for (name, getter) in VIRTUAL {
        let name = push(&mut graph, Value::Bytes(name.to_vec()));
        let getter = push(&mut graph, Value::Global(getter.to_vec()));
        virtuals.push(push(&mut graph, Value::Tuple(vec![name, getter])));
    }
    let state = push(&mut graph, Value::List(virtuals));
    let reduce = push(&mut graph, Value::Tuple(vec![class, args, state]));
    graph.root = push(
        &mut graph,
        Value::Reduce {
            data: reduce,
            list: vec![],
            dict: vec![],
        },
    );
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{
        DbCell, dbrow_cells, dbrow_schema, decode, rpc::build_service_request_payload,
    };

    #[test]
    fn inventory_rows_preserve_wide_ids_singleton_and_all_location_flags() -> Result<()> {
        use crate::static_catalog::InventoryTypeFacts;
        use crucysian_storage::Item;
        let limits = Limits::default();
        let descriptor = descriptor(limits)?;
        let items = [
            InventoryItem {
                item: Item {
                    id: 4_294_967_297,
                    type_id: 606,
                    owner_id: 90_000_000,
                    location_id: 9_000_000_000,
                    quantity: 1,
                },
                flag_id: 4,
                encoded_singleton: 2,
            },
            InventoryItem {
                item: Item {
                    id: 4_294_967_298,
                    type_id: 606,
                    owner_id: 90_000_000,
                    location_id: 9_000_000_000,
                    quantity: 17,
                },
                flag_id: 5,
                encoded_singleton: 0,
            },
        ];
        let classify = |_| {
            Ok(InventoryTypeFacts {
                type_id: 606,
                group_id: 237,
                category_id: 6,
            })
        };
        let graph = project_rows(&descriptor, &items, limits, classify)?;
        let graph = decode(&encode_legacy(&graph, limits)?, limits)?;
        let Value::NewObj { list, .. } = &graph.nodes[graph.root] else {
            panic!("CRowset")
        };
        assert_eq!(list.len(), 2);
        assert_eq!(
            dbrow_cells(&graph, list[0])?.1,
            vec![
                DbCell::Signed(4_294_967_297),
                DbCell::Signed(606),
                DbCell::Signed(90_000_000),
                DbCell::Signed(9_000_000_000),
                DbCell::Signed(4),
                DbCell::Signed(-2),
                DbCell::Signed(237),
                DbCell::Signed(6),
                DbCell::Null,
            ]
        );
        let second = dbrow_cells(&graph, list[1])?.1;
        assert_eq!(second[4], DbCell::Signed(5));
        assert_eq!(second[5], DbCell::Signed(17));
        assert!(
            project_rows(&descriptor, &items, Limits { nodes: 1, ..limits }, classify).is_err()
        );
        assert!(
            project_rows(&descriptor, &items, limits, |_| anyhow::bail!(
                "unknown type"
            ))
            .is_err()
        );
        let mut invalid = items.clone();
        invalid[1].item.id = invalid[0].item.id;
        assert!(project_rows(&descriptor, &invalid, limits, classify).is_err());
        invalid[1] = items[1].clone();
        invalid[1].item.owner_id = i32::MAX as u64 + 1;
        assert!(project_rows(&descriptor, &invalid, limits, classify).is_err());
        Ok(())
    }

    /// The fast path has no encoder of its own to trust: it must produce exactly what
    /// the real encoder does, for the plain reply and for a wrapped one.
    #[test]
    fn prepared_rows_match_the_real_encoder_byte_for_byte() -> Result<()> {
        let limits = Limits::default();
        let service = InventoryDescriptorService {
            strings: Arc::from(Vec::new()),
            reply: Arc::new(descriptor(limits)?),
        };
        let kind = crate::static_catalog::InventoryTypeFacts {
            type_id: 587,
            group_id: 25,
            category_id: 6,
        };
        let items: Vec<InventoryItem> = (0..600u64)
            .map(|n| InventoryItem {
                item: crucysian_storage::Item {
                    id: 100_000_000_000 + n,
                    type_id: 587,
                    owner_id: 90_000_001,
                    location_id: 60_003_760,
                    quantity: n + 1,
                },
                flag_id: 4,
                encoded_singleton: 0,
            })
            .collect();
        let real = project_rows(&service.reply, &items, limits, |_| Ok(kind))?;
        let rows: Vec<[u8; ROW_BYTES]> = items
            .iter()
            .map(|item| prepared_row(item, &kind))
            .collect::<Result<_>>()?;
        let chunks = || rows.iter().map(|row| row.as_slice());

        let plain = service.rowset_template(limits)?;
        assert_eq!(
            plain.encode(rows.len(), chunks(), limits)?,
            encode_legacy(&real, limits)?
        );

        let wrap = |graph: &mut Graph| -> Result<()> {
            let result = graph.root;
            let name = push(graph, Value::Bytes(b"N=1:1".to_vec()));
            graph.root = push(graph, Value::Tuple(vec![name, result]));
            Ok(())
        };
        let mut wrapped = real.clone();
        wrap(&mut wrapped)?;
        let template = service.wrapped_rowset_template(limits, wrap)?;
        assert_eq!(
            template.encode(rows.len(), chunks(), limits)?,
            encode_legacy(&wrapped, limits)?
        );
        Ok(())
    }

    #[test]
    fn descriptor_has_source_index_order_and_virtual_state() -> Result<()> {
        let limits = Limits::default();
        let graph = descriptor(limits)?;
        let graph = decode(&encode_legacy(&graph, limits)?, limits)?;
        let cols = dbrow_schema(&graph, graph.root)?;
        assert_eq!(cols.len(), COLUMNS.len());
        for (actual, (name, kind)) in cols.iter().zip(COLUMNS) {
            assert_eq!(resolve_bytes(&graph, actual.name, &[])?, name);
            assert_eq!(actual.db_type, kind);
        }
        let Value::Reduce { data, .. } = graph.nodes[graph.root] else {
            panic!("descriptor")
        };
        let Value::Tuple(parts) = &graph.nodes[data] else {
            panic!("reduce")
        };
        assert_eq!(parts.len(), 3);
        let Value::List(virtuals) = &graph.nodes[parts[2]] else {
            panic!("virtual state")
        };
        assert_eq!(virtuals.len(), 2);
        // The target explicitly exports these functions into util; its source
        // filename is not their registered global namespace.
        let exported_getters: [(&[u8], &[u8]); 2] = [
            (b"stacksize", b"util.StackSize"),
            (b"singleton", b"util.Singleton"),
        ];
        for (&entry, (name, getter)) in virtuals.iter().zip(exported_getters) {
            let Value::Tuple(pair) = &graph.nodes[entry] else {
                panic!("virtual entry")
            };
            assert_eq!(pair.len(), 2);
            assert_eq!(resolve_bytes(&graph, pair[0], &[])?, name);
            assert!(matches!(&graph.nodes[pair[1]], Value::Global(bytes) if bytes == getter));
        }
        Ok(())
    }

    #[test]
    fn descriptor_decodes_independent_packed_signed_quantity() -> Result<()> {
        let mut graph = descriptor(Limits::default())?;
        // Independent known layout: I8 IDs first, five I4s, I2 flag, then
        // two null bytes. Signed negative quantity carries singleton semantics.
        let mut raw = Vec::new();
        raw.extend_from_slice(&101_i64.to_le_bytes());
        raw.extend_from_slice(&201_i64.to_le_bytes());
        for n in [301_i32, 401, -1, 501, 601] {
            raw.extend_from_slice(&n.to_le_bytes());
        }
        raw.extend_from_slice(&4_i16.to_le_bytes());
        raw.extend_from_slice(&[0, 1]);
        let mut packed = Vec::new();
        for chunk in raw.chunks(16) {
            packed.push(0);
            packed.extend_from_slice(chunk);
        }
        let none = push(&mut graph, Value::None);
        let descriptor_id = graph.root;
        let row = push(
            &mut graph,
            Value::DbRow {
                descriptor: descriptor_id,
                packed,
                objects: vec![none],
            },
        );
        let (_, cells) = dbrow_cells(&graph, row)?;
        assert_eq!(
            cells,
            vec![
                DbCell::Signed(101),
                DbCell::Signed(301),
                DbCell::Signed(401),
                DbCell::Signed(201),
                DbCell::Signed(4),
                DbCell::Signed(-1),
                DbCell::Signed(501),
                DbCell::Signed(601),
                DbCell::Null
            ]
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_method_arguments_and_too_small_limit() -> Result<()> {
        let mut graph = Graph {
            root: 0,
            nodes: vec![
                Value::Bytes(b"GetItemDescriptor".to_vec()),
                Value::Tuple(vec![2]),
                Value::Int(1),
            ],
        };
        let payload = build_service_request_payload(&graph, 0, 1, None, &[], Limits::default())?;
        graph.nodes.extend(payload.nodes);
        graph.root = payload.root;
        let request = ServiceRequest::decode(&graph, graph.root, &[], Limits::default())?;
        let service = InventoryDescriptorService {
            strings: Arc::from([]),
            reply: Arc::new(descriptor(Limits::default())?),
        };
        assert!(service.handle(&request).is_err());
        assert!(
            descriptor(Limits {
                bytes: 4,
                ..Limits::default()
            })
            .is_err()
        );
        Ok(())
    }
}

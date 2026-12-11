//! Inert read-side Blue shapes. Historical descriptor widths remain project policy.
use super::{Actor, ChannelId, ChannelScope};
use anyhow::{Result, ensure};
use crucysian_protocol::{Graph, Limits, NodeId, Value, encode_legacy, pack_dbrow_literals};
use crucysian_storage::chat::ChatChannel;

pub(super) use crucysian_protocol::push;
pub(super) fn number(v: u64) -> Value {
    i64::try_from(v).map_or_else(
        |_| {
            let mut bytes = v.to_le_bytes().to_vec();
            bytes.push(0);
            Value::Long(bytes)
        },
        Value::Int,
    )
}
pub(super) fn optional(v: Option<u64>) -> Value {
    v.map_or(Value::None, number)
}
pub(super) fn channel(g: &mut Graph, id: &ChannelId) -> NodeId {
    match id {
        ChannelId::Numeric(id) => push(g, number(*id)),
        ChannelId::Scoped(scope, id) => {
            let name = push(g, Value::Bytes(scope.name().as_bytes().to_vec()));
            let id = push(g, number(*id));
            let pair = push(g, Value::Tuple(vec![name, id]));
            push(g, Value::Tuple(vec![pair]))
        }
    }
}
fn kv(g: &mut Graph, fields: Vec<(&[u8], Value)>) -> NodeId {
    let fields = fields
        .into_iter()
        .map(|(name, value)| {
            let name = push(g, Value::Bytes(name.to_vec()));
            let value = push(g, value);
            (name, value)
        })
        .collect();
    let state = push(g, Value::Dict(fields));
    let class = push(g, Value::Bytes(b"util.KeyVal".to_vec()));
    push(g, Value::Instance { class, state })
}
pub(super) fn info(
    g: &mut Graph,
    id: &ChannelId,
    catalog: Option<&ChatChannel>,
    motd: &str,
) -> NodeId {
    let mailing = catalog.is_some_and(|c| c.mailing_list);
    let owner = catalog.map_or(Value::None, |c| number(c.owner_id));
    let display = catalog.map_or(Value::None, |c| Value::Unicode(c.display_name.clone()));
    let object = kv(
        g,
        vec![
            (b"ownerID", owner),
            (b"displayName", display),
            (
                b"temporary",
                Value::Bool(catalog.is_some_and(|c| c.temporary)),
            ),
            (b"groupMessageID", Value::None),
            (b"channelMessageID", Value::None),
            (b"mailingList", Value::Bool(mailing)),
            (
                b"subscribed",
                Value::Bool(catalog.is_some_and(|c| c.subscribed)),
            ),
            (b"memberless", Value::Bool(mailing)),
            (b"motd", Value::Unicode(motd.to_owned())),
            (b"languageRestriction", Value::None),
            (b"password", Value::None),
        ],
    );
    let channel_id = channel(g, id);
    let key = push(g, Value::Bytes(b"channelID".to_vec()));
    let Value::Instance { state, .. } = g.nodes[object] else {
        unreachable!("KeyVal builder")
    };
    let Value::Dict(ref mut fields) = g.nodes[state] else {
        unreachable!("KeyVal dictionary")
    };
    fields.push((key, channel_id));
    object
}
enum Cell {
    Int(Option<i64>),
    Time(Option<u64>),
    Text(Option<String>),
    Bool(bool),
}
fn rowset(
    g: &mut Graph,
    columns: &[(&[u8], i64)],
    rows: Vec<Vec<Cell>>,
    limits: Limits,
) -> Result<NodeId> {
    ensure!(
        rows.len() <= limits.container_items && columns.len() <= limits.container_items,
        "chat rowset budget"
    );
    let class = push(g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut cols = Vec::with_capacity(columns.len());
    for (name, kind) in columns {
        let name = push(g, Value::Bytes(name.to_vec()));
        let kind = push(g, Value::Int(*kind));
        cols.push(push(g, Value::Tuple(vec![name, kind])));
    }
    let cols = push(g, Value::Tuple(cols));
    let args = push(g, Value::Tuple(vec![cols]));
    let ctor = push(g, Value::Tuple(vec![class, args]));
    let descriptor = push(
        g,
        Value::Reduce {
            data: ctor,
            list: vec![],
            dict: vec![],
        },
    );
    let none = push(g, Value::None);
    // DBRow stores scalars by descending width, followed by boolean bits
    // and then one null bit per descriptor column. Object slots retain the
    // descriptor order. I8 identity fields become Python long in native Blue;
    // target ChannelHash requires channel identifiers to be Python int.
    let wide = columns
        .iter()
        .filter(|(_, kind)| matches!(kind, 20 | 64))
        .count();
    let narrow = columns.iter().filter(|(_, kind)| *kind == 3).count();
    let booleans = columns.iter().filter(|(_, kind)| *kind == 11).count();
    ensure!(
        columns
            .iter()
            .all(|(_, kind)| matches!(kind, 3 | 11 | 20 | 64 | 128 | 130)),
        "unsupported chat column kind"
    );
    let fixed = wide * 8 + narrow * 4;
    let null_start = fixed * 8 + booleans;
    let mut ids = Vec::with_capacity(rows.len());
    for row in rows {
        ensure!(row.len() == columns.len(), "chat column mismatch");
        let mut raw = vec![0u8; (null_start + columns.len()).div_ceil(8)];
        let (mut wide_offset, mut narrow_offset, mut bool_offset) = (0, wide * 8, fixed * 8);
        let mut objects = Vec::new();
        for (index, cell) in row.into_iter().enumerate() {
            let kind = columns[index].1;
            let null = match cell {
                Cell::Text(value) => {
                    ensure!(kind == 130, "chat text column kind");
                    let null = value.is_none();
                    objects.push(value.map_or(none, |text| push(g, Value::Unicode(text))));
                    null
                }
                Cell::Int(value) => {
                    ensure!(matches!(kind, 3 | 20), "chat integer column kind");
                    if kind == 3 {
                        if let Some(value) = value {
                            raw[narrow_offset..narrow_offset + 4]
                                .copy_from_slice(&i32::try_from(value)?.to_le_bytes());
                        }
                        narrow_offset += 4;
                    } else {
                        if let Some(value) = value {
                            raw[wide_offset..wide_offset + 8].copy_from_slice(&value.to_le_bytes());
                        }
                        wide_offset += 8;
                    }
                    value.is_none()
                }
                Cell::Time(value) => {
                    ensure!(kind == 64, "chat timestamp column kind");
                    if let Some(value) = value {
                        raw[wide_offset..wide_offset + 8].copy_from_slice(&value.to_le_bytes());
                    }
                    wide_offset += 8;
                    value.is_none()
                }
                Cell::Bool(value) => {
                    ensure!(kind == 11, "chat boolean column kind");
                    if value {
                        raw[bool_offset / 8] |= 1 << (bool_offset % 8);
                    }
                    bool_offset += 1;
                    false
                }
            };
            if null {
                let bit = null_start + index;
                raw[bit / 8] |= 1 << (bit % 8);
            }
        }
        ids.push(push(
            g,
            Value::DbRow {
                descriptor,
                packed: pack_dbrow_literals(&raw, limits.bytes)?,
                objects,
            },
        ));
    }
    let class = push(g, Value::Global(b"dbutil.CRowset".to_vec()));
    let ctor = push(g, Value::Tuple(vec![class]));
    let header = push(g, Value::Bytes(b"header".to_vec()));
    let state = push(g, Value::Dict(vec![(header, descriptor)]));
    let data = push(g, Value::Tuple(vec![ctor, state]));
    Ok(push(
        g,
        Value::NewObj {
            data,
            list: ids,
            dict: vec![],
        },
    ))
}
pub(super) fn members(g: &mut Graph, actors: &[Actor], limits: Limits) -> Result<NodeId> {
    ensure!(actors.len() <= limits.container_items, "chat roster budget");
    // The target indexes this mutable Rowset, then inserts raw lists for live
    // JoinChannel events. util.IndexRowset wraps those lists as util.Row on
    // access. CRowset.Index produces a plain dictionary instead, leaving later
    // arrivals without .charID and breaking the native member-list refresh.
    let columns: &[&[u8]] = &[
        b"charID",
        b"corpID",
        b"allianceID",
        b"warFactionID",
        b"role",
        b"extra",
    ];
    ensure!(
        columns.len() <= limits.container_items,
        "chat roster columns"
    );
    let lines = actors
        .iter()
        .map(|actor| {
            vec![
                number(actor.character),
                number(actor.corporation),
                optional(actor.alliance),
                optional(actor.war_faction),
                number(actor.roles),
                Value::None,
            ]
        })
        .collect();
    crate::wire::python_rowset(g, columns, lines, None)
}
pub(super) fn acl(g: &mut Graph, catalog: Option<&ChatChannel>, limits: Limits) -> Result<NodeId> {
    let rows = catalog.map_or_else(Vec::new, |c| {
        c.acl
            .iter()
            .map(|a| {
                vec![
                    Cell::Int(a.accessor.map(|n| n as i64)),
                    Cell::Int(Some(i64::from(a.mode))),
                    Cell::Time(a.until_filetime),
                    Cell::Int(Some(i64::from(a.original_mode))),
                    Cell::Text(Some(a.reason.clone())),
                    Cell::Text(Some(a.admin.clone())),
                ]
            })
            .collect()
    });
    rowset(
        g,
        &[
            (b"accessor", 3),
            (b"mode", 3),
            (b"untilWhen", 64),
            (b"originalMode", 3),
            (b"reason", 130),
            (b"admin", 130),
        ],
        rows,
        limits,
    )
}
pub(super) fn catalog(
    channels: &[ChatChannel],
    member_counts: &[usize],
    limits: Limits,
) -> Result<Graph> {
    ensure!(
        channels.len() == member_counts.len(),
        "chat catalog count mismatch"
    );
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let rows = channels
        .iter()
        .zip(member_counts)
        .map(|(c, count)| {
            Ok(vec![
                Cell::Int(Some(i64::try_from(c.id)?)),
                Cell::Int(Some(i64::try_from(c.owner_id)?)),
                Cell::Text(Some(c.display_name.clone())),
                Cell::Bool(c.mailing_list),
                Cell::Bool(c.subscribed),
                Cell::Bool(c.mailing_list),
                Cell::Bool(c.temporary),
                Cell::Int(None),
                Cell::Int(None),
                Cell::Int(Some(i64::try_from(*count)?)),
            ])
        })
        .collect::<Result<_>>()?;
    g.root = rowset(
        &mut g,
        &[
            (b"channelID", 3),
            (b"ownerID", 3),
            (b"displayName", 130),
            (b"mailingList", 11),
            (b"subscribed", 11),
            (b"memberless", 11),
            (b"temporary", 11),
            (b"groupMessageID", 3),
            (b"channelMessageID", 3),
            (b"estimatedMemberCount", 3),
        ],
        rows,
        limits,
    )?;
    encode_legacy(&g, limits)?;
    Ok(g)
}
pub(super) fn event(
    id: &ChannelId,
    count: usize,
    method: &str,
    who: &Actor,
    message: Option<&str>,
    limits: Limits,
) -> Result<Graph> {
    let args = message
        .map(|text| vec![Value::Unicode(text.to_owned())])
        .unwrap_or_default();
    event_args(id, count, method, who, args, limits)
}
pub(super) fn event_args(
    id: &ChannelId,
    count: usize,
    method: &str,
    who: &Actor,
    args: Vec<Value>,
    limits: Limits,
) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let id = channel(&mut g, id);
    let count = push(&mut g, Value::Int(i64::try_from(count)?));
    let method = push(&mut g, Value::Bytes(method.as_bytes().to_vec()));
    let who = [
        optional(who.alliance),
        number(who.corporation),
        number(who.character),
        number(who.roles),
        number(who.corporation_roles),
        optional(who.war_faction),
    ]
    .into_iter()
    .map(|v| push(&mut g, v))
    .collect();
    let who = push(&mut g, Value::Tuple(who));
    let args = args.into_iter().map(|value| push(&mut g, value)).collect();
    let args = push(&mut g, Value::Tuple(args));
    g.root = push(&mut g, Value::Tuple(vec![id, count, method, who, args]));
    encode_legacy(&g, limits)?;
    Ok(g)
}
pub(super) fn empty() -> Graph {
    Graph {
        root: 0,
        nodes: vec![Value::None],
    }
}
pub(super) fn scope(name: &[u8]) -> Option<ChannelScope> {
    match name {
        b"global" => Some(ChannelScope::Global),
        b"corpid" => Some(ChannelScope::Corporation),
        b"allianceid" => Some(ChannelScope::Alliance),
        b"warfactionid" => Some(ChannelScope::Militia),
        b"solarsystemid2" => Some(ChannelScope::Local),
        b"constellationid" => Some(ChannelScope::Constellation),
        b"regionid" => Some(ChannelScope::Region),
        _ => None,
    }
}

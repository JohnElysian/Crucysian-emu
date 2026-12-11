//! Crucible mailMgr projection over the canonical transactional mailbox.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    outbound::{OutboundHub, SelectedEvent, SelectedIdentity},
    owner_service::OwnerService,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::clock::filetime_now;
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy, pack_dbrow_literals, resolve_bytes,
    rpc::ServiceRequest,
};
use crucysian_storage::{
    Storage,
    mail::{MailHeader, MailOwner, MailSend, MailSync, MailingList},
};
use flate2::{Compression, write::ZlibEncoder};
use std::{io::Write, sync::Arc};
pub const MAIL_METHODS: &[&str] = &[
    "SyncMail",
    "GetMailHeaders",
    "GetBody",
    "GetLabels",
    "MarkAsRead",
    "MarkAsUnread",
    "MoveToTrash",
    "MoveFromTrash",
    "DeleteMail",
    "MarkAllAsRead",
    "MarkAllAsUnread",
    "MoveAllToTrash",
    "MoveAllFromTrash",
    "EmptyTrash",
    "MarkAsReadByLabel",
    "MarkAsReadByList",
    "MarkAsUnreadByList",
    "MoveToTrashByList",
    "MarkAsUnreadByLabel",
    "MoveToTrashByLabel",
    "CreateLabel",
    "EditLabel",
    "DeleteLabel",
    "AssignLabels",
    "RemoveLabels",
    "SendMail",
    "PrimeOwners",
];
pub const MAILING_LIST_METHODS: &[&str] = &[
    "GetJoinedLists",
    "GetInfo",
    "Create",
    "Join",
    "Leave",
    "GetMembers",
    "GetSettings",
    "SetDefaultAccess",
    "SetEntityAccess",
    "ClearEntityAccess",
    "SetMembersMuted",
    "SetMembersOperator",
    "SetMembersClear",
    "KickMembers",
    "Delete",
    "GetWelcomeMail",
    "SaveWelcomeMail",
    "SendWelcomeMail",
    "ClearWelcomeMail",
];
pub struct MailService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    outbound: Arc<OutboundHub>,
    owners: Arc<OwnerService>,
    limits: Limits,
}
impl MailService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        outbound: Arc<OutboundHub>,
        owners: Arc<OwnerService>,
        limits: Limits,
    ) -> Self {
        Self {
            storage,
            work,
            strings,
            outbound,
            owners,
            limits,
        }
    }
}
use crucysian_protocol::push;
fn keyval(g: &mut Graph, fields: Vec<(&[u8], NodeId)>) -> NodeId {
    let mut kv = Vec::new();
    for (name, v) in fields {
        let k = push(g, Value::Bytes(name.to_vec()));
        kv.push((k, v));
    }
    let state = push(g, Value::Dict(kv));
    let class = push(g, Value::Bytes(b"util.KeyVal".to_vec()));
    push(g, Value::Instance { class, state })
}
fn optional_int(g: &mut Graph, v: Option<u64>) -> NodeId {
    push(g, v.map_or(Value::None, |n| Value::Int(n as i64)))
}
fn descriptor(g: &mut Graph, columns: &[(&[u8], i64)]) -> NodeId {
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
    push(
        g,
        Value::Reduce {
            data: ctor,
            list: vec![],
            dict: vec![],
        },
    )
}
fn rowset(g: &mut Graph, descriptor: NodeId, rows: Vec<NodeId>) -> NodeId {
    let class = push(g, Value::Global(b"dbutil.CRowset".to_vec()));
    let ctor = push(g, Value::Tuple(vec![class]));
    let key = push(g, Value::Bytes(b"header".to_vec()));
    let state = push(g, Value::Dict(vec![(key, descriptor)]));
    let data = push(g, Value::Tuple(vec![ctor, state]));
    push(
        g,
        Value::NewObj {
            data,
            list: rows,
            dict: vec![],
        },
    )
}
fn header_descriptor(g: &mut Graph) -> NodeId {
    descriptor(
        g,
        &[
            (b"messageID", 20),
            (b"senderID", 20),
            (b"toCharacterIDs", 130),
            (b"toListID", 20),
            (b"toCorpOrAllianceID", 20),
            (b"title", 130),
            (b"sentDate", 20),
        ],
    )
}
fn header_row(
    g: &mut Graph,
    descriptor: NodeId,
    mail: &MailHeader,
    limits: Limits,
) -> Result<NodeId> {
    let mut raw = Vec::with_capacity(41);
    for value in [
        Some(mail.message_id),
        Some(mail.sender_id),
        mail.to_list,
        mail.to_corporation,
        Some(mail.sent_date),
    ] {
        raw.extend_from_slice(&value.unwrap_or(0).to_le_bytes());
    }
    let mut nulls = 0u8;
    if mail.to_list.is_none() {
        nulls |= 1 << 3;
    }
    if mail.to_corporation.is_none() {
        nulls |= 1 << 4;
    }
    raw.push(nulls);
    let recipients = push(g, Value::Unicode(mail.to_characters.clone()));
    let title = push(g, Value::Unicode(mail.title.clone()));
    Ok(push(
        g,
        Value::DbRow {
            descriptor,
            packed: pack_dbrow_literals(&raw, limits.bytes)?,
            objects: vec![recipients, title],
        },
    ))
}
fn headers_rowset(g: &mut Graph, headers: &[MailHeader], limits: Limits) -> Result<NodeId> {
    let descriptor = header_descriptor(g);
    let mut rows = Vec::with_capacity(headers.len());
    for mail in headers {
        rows.push(header_row(g, descriptor, mail, limits)?);
    }
    Ok(rowset(g, descriptor, rows))
}
fn project_sync(
    snapshot: &MailSync,
    first: Option<u64>,
    last: u64,
    limits: Limits,
) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let header_desc = header_descriptor(&mut g);
    let mut fresh = Vec::new();
    let mut old = Vec::new();
    for mail in &snapshot.headers {
        let row = header_row(&mut g, header_desc, mail, limits)?;
        if mail.message_id > last {
            fresh.push(row);
        } else if first.is_some_and(|n| mail.message_id < n) {
            old.push(row);
        }
    }
    let new = rowset(&mut g, header_desc, fresh);
    let old = rowset(&mut g, header_desc, old);
    let status_desc = descriptor(
        &mut g,
        &[(b"messageID", 20), (b"statusMask", 20), (b"labelMask", 20)],
    );
    let mut status_rows = Vec::with_capacity(snapshot.statuses.len());
    for status in &snapshot.statuses {
        let mut raw = Vec::with_capacity(25);
        for value in [
            status.message_id,
            u64::from(status.status),
            u64::from(status.labels),
        ] {
            raw.extend_from_slice(&value.to_le_bytes());
        }
        raw.push(0);
        status_rows.push(push(
            &mut g,
            Value::DbRow {
                descriptor: status_desc,
                packed: pack_dbrow_literals(&raw, limits.bytes)?,
                objects: vec![],
            },
        ));
    }
    let statuses = rowset(&mut g, status_desc, status_rows);
    g.root = keyval(
        &mut g,
        vec![
            (b"newMail", new),
            (b"oldMail", old),
            (b"mailStatus", statuses),
        ],
    );
    encode_legacy(&g, limits)?;
    Ok(g)
}
fn event(h: &MailHeader, recipients: &[u64], limits: Limits) -> Result<Arc<SelectedEvent>> {
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let message = push(&mut g, Value::Int(h.message_id as i64));
    let sender = push(&mut g, Value::Int(h.sender_id as i64));
    let date = push(&mut g, Value::Int(h.sent_date as i64));
    let mut ids = Vec::new();
    for n in recipients {
        ids.push(push(&mut g, Value::Int(*n as i64)));
    }
    let ids = push(&mut g, Value::List(ids));
    let list = optional_int(&mut g, h.to_list);
    let corporation = optional_int(&mut g, h.to_corporation);
    let title = push(&mut g, Value::Unicode(h.title.clone()));
    let status = push(&mut g, Value::Int(i64::from(h.status)));
    g.root = push(
        &mut g,
        Value::Tuple(vec![
            message,
            sender,
            date,
            ids,
            list,
            corporation,
            title,
            status,
        ]),
    );
    encode_legacy(&g, limits)?;
    Ok(Arc::new(SelectedEvent {
        name: "OnMailSent",
        arguments: Arc::new(g),
    }))
}
fn list_event(
    name: &'static str,
    list: u64,
    character: Option<u64>,
    limits: Limits,
) -> Result<Arc<SelectedEvent>> {
    let mut graph = Graph {
        root: 0,
        nodes: vec![],
    };
    let list = push(&mut graph, Value::Int(i64::try_from(list)?));
    let mut args = vec![list];
    if let Some(character) = character {
        args.push(push(&mut graph, Value::Int(i64::try_from(character)?)));
    }
    graph.root = push(&mut graph, Value::Tuple(args));
    encode_legacy(&graph, limits)?;
    Ok(Arc::new(SelectedEvent {
        name,
        arguments: Arc::new(graph),
    }))
}
fn integer(g: &Graph, n: NodeId) -> Result<u64> {
    let n = crate::bulk_service::integer(g.nodes.get(n).context("mail integer missing")?)?;
    ensure!(n > 0, "invalid mail identity");
    Ok(n as u64)
}
fn integer_zero(g: &Graph, n: NodeId) -> Result<u64> {
    let n = crate::bulk_service::integer(g.nodes.get(n).context("mail integer missing")?)?;
    ensure!(n >= 0, "invalid mail integer");
    Ok(n as u64)
}
// The compose window uses False as the absence of a reply/forward source;
// actual sources are message IDs, not arbitrary boolean flags.
fn message_reference(g: &Graph, n: NodeId) -> Result<Option<u64>> {
    if matches!(g.nodes.get(n), Some(Value::Bool(false))) {
        return Ok(None);
    }
    let id = integer_zero(g, n)?;
    Ok((id > 0).then_some(id))
}
fn send_references(g: &Graph, args: &[NodeId]) -> Result<(Option<u64>, Option<u64>)> {
    ensure!(args.len() == 7, "send arguments");
    Ok((
        message_reference(g, args[5])?,
        message_reference(g, args[6])?,
    ))
}
fn text(g: &Graph, n: NodeId, strings: &[Vec<u8>]) -> Result<String> {
    crate::wire::client_text(g, n, strings)
}
fn ids(g: &Graph, n: NodeId) -> Result<Vec<u64>> {
    ids_up_to(g, n, 100)
}
fn ids_up_to(g: &Graph, n: NodeId, limit: usize) -> Result<Vec<u64>> {
    let Some(Value::List(v) | Value::Tuple(v)) = g.nodes.get(n) else {
        bail!("mail IDs must be a sequence")
    };
    ensure!(v.len() <= limit, "mail ID batch bound");
    v.iter().map(|n| integer(g, *n)).collect()
}
fn none(g: &Graph, n: NodeId) -> bool {
    matches!(g.nodes.get(n), Some(Value::None))
}
fn py27_space(c: char) -> bool {
    matches!(c as u32, 0x09..=0x0d | 0x1c..=0x20 | 0x85 | 0xa0 | 0x1680 | 0x180e | 0x2000..=0x200a | 0x2028 | 0x2029 | 0x202f | 0x205f | 0x3000)
}
fn list_name(name: &str) -> Result<(String, Vec<u8>)> {
    ensure!(
        !name.is_empty() && name.encode_utf16().count() <= 60,
        "invalid mailing list name"
    );
    let mut display = String::new();
    let mut key = String::new();
    let mut previous = None;
    for c in name.chars() {
        if !py27_space(c) {
            key.push(c);
        }
        if !py27_space(c) || previous != Some(c) {
            display.push(c);
        }
        previous = Some(c);
    }
    let key = key.rsplit('\\').next().context("invalid list name")?;
    ensure!(!key.is_empty(), "empty mailing list key");
    Ok((display, crate::chat::python27_name_key(key)?))
}
fn list_row(g: &mut Graph, list: &MailingList) -> Result<NodeId> {
    let units = list
        .name_key
        .chunks_exact(2)
        .map(|v| u16::from_le_bytes([v[0], v[1]]))
        .collect::<Vec<_>>();
    let key = String::from_utf16(&units)?;
    let id = push(g, Value::Int(list.id as i64));
    let name = push(g, Value::Unicode(key));
    let display = push(g, Value::Unicode(list.display_name.clone()));
    let muted = push(g, Value::Bool(list.role == 0));
    let operator = push(g, Value::Bool(list.role == 2));
    let owner = push(g, Value::Bool(list.role == 3));
    Ok(keyval(
        g,
        vec![
            (b"id", id),
            (b"name", name),
            (b"displayName", display),
            (b"isMuted", muted),
            (b"isOperator", operator),
            (b"isOwner", owner),
        ],
    ))
}
impl ServiceHandler for MailService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("mail requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "mail authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("mail requires selected character")?;
            let who = MailOwner {
                account: selected.account_id,
                character: selected.character_id,
                context_revision: selected.context_revision,
            };
            let g = request.graph();
            let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?.to_vec();
            let Some(Value::Tuple(a)) = g.nodes.get(request.args()) else {
                bail!("mail arguments must be tuple")
            };
            if let Some(k) = request.kwargs() {
                let Some(Value::Dict(v)) = g.nodes.get(k) else {
                    bail!("invalid mail keywords")
                };
                for (key, value) in v {
                    let name = match g.nodes.get(*key) {
                        Some(Value::Unicode(s)) => s.as_bytes(),
                        _ => resolve_bytes(g, *key, &self.strings)?,
                    };
                    ensure!(
                        method == b"SendMail"
                            && name == b"approvedCost"
                            && integer_zero(g, *value)? == 0,
                        "mail keyword or approved cost unsupported"
                    );
                }
                ensure!(v.len() <= 1, "duplicate mail keyword");
            }
            let storage = self.storage.clone();
            let outbound = Arc::clone(&self.outbound);
            let identity = session.outbound_identity();
            let expected = SelectedIdentity {
                character_id: who.character,
                context_revision: who.context_revision,
            };
            let limits = self.limits;
            let fence: crucysian_storage::mail::MailFence = {
                let hub = Arc::clone(&outbound);
                Arc::new(move || {
                    hub.try_reserve_selected_at(identity, expected, &[])
                        .map(|permit| Box::new(permit) as Box<dyn Send>)
                        .map_err(|_| {
                            crucysian_storage::Error::Conflict("mail selected lease ended")
                        })
                })
            };
            let result = match method.as_slice() {
                b"GetJoinedLists" | b"GetInfo" => {
                    let list = if method == b"GetInfo" {
                        ensure!(a.len() == 1, "mailing list info arguments");
                        Some(integer(g, a[0])?)
                    } else {
                        ensure!(a.is_empty(), "joined lists arguments");
                        None
                    };
                    let (graph, guard) = self
                        .work
                        .submit(move || -> Result<_> {
                            let mut g = Graph {
                                root: 0,
                                nodes: vec![],
                            };
                            let revision = if let Some(list) = list {
                                let (info, revision) = storage.mailing_list_info(who, list)?;
                                g.root = if let Some(info) = info {
                                    list_row(&mut g, &info)?
                                } else {
                                    push(&mut g, Value::None)
                                };
                                revision
                            } else {
                                let (lists, revision) = storage.joined_mailing_lists(who)?;
                                let mut entries = Vec::with_capacity(lists.len());
                                for list in &lists {
                                    let id = push(&mut g, Value::Int(list.id as i64));
                                    let row = list_row(&mut g, list)?;
                                    entries.push((id, row));
                                }
                                g.root = push(&mut g, Value::Dict(entries));
                                revision
                            };
                            encode_legacy(&g, limits)?;
                            let (current, guard) = storage
                                .reserve_character_publication(who.account, who.character)?;
                            ensure!(
                                current.context_revision == who.context_revision
                                    && current.data_revision == revision,
                                "mailing list snapshot changed"
                            );
                            Ok((Arc::new(g), guard))
                        })?
                        .await??;
                    return Ok(ServiceReply::guarded_graph(graph, guard));
                }
                b"GetWelcomeMail" => {
                    ensure!(a.len() == 1, "mailing list welcome arguments");
                    let list = integer(g, a[0])?;
                    let (graph, guard) = self
                        .work
                        .submit(move || -> Result<_> {
                            let (template, revision) = storage.mailing_list_welcome(who, list)?;
                            let mut graph = Graph {
                                root: 0,
                                nodes: vec![],
                            };
                            let mut rows = Vec::new();
                            if let Some((title, body)) = template {
                                let title = push(&mut graph, Value::Unicode(title));
                                let body = push(&mut graph, Value::Unicode(body));
                                rows.push(keyval(
                                    &mut graph,
                                    vec![(b"title", title), (b"body", body)],
                                ));
                            }
                            graph.root = push(&mut graph, Value::List(rows));
                            encode_legacy(&graph, limits)?;
                            let (current, guard) = storage
                                .reserve_character_publication(who.account, who.character)?;
                            ensure!(
                                current.context_revision == who.context_revision
                                    && current.data_revision == revision,
                                "mailing list welcome changed"
                            );
                            Ok((Arc::new(graph), guard))
                        })?
                        .await??;
                    return Ok(ServiceReply::guarded_graph(graph, guard));
                }
                b"SaveWelcomeMail" | b"SendWelcomeMail" | b"ClearWelcomeMail" => {
                    let clear = method == b"ClearWelcomeMail";
                    ensure!(
                        a.len() == if clear { 1 } else { 3 },
                        "mailing list welcome mutation arguments"
                    );
                    let list = integer(g, a[0])?;
                    let template = if clear {
                        None
                    } else {
                        Some((text(g, a[1], &self.strings)?, text(g, a[2], &self.strings)?))
                    };
                    let send_all = method == b"SendWelcomeMail";
                    let now = filetime_now()?;
                    self.work
                        .submit(move || -> Result<()> {
                            let (actor, publication) = storage.save_mailing_list_welcome(
                                who,
                                list,
                                template,
                                send_all,
                                now,
                                move |header, targets| {
                                    let actor = outbound
                                        .try_reserve_selected_at(identity, expected, &[])
                                        .map_err(|_| {
                                            crucysian_storage::Error::Conflict(
                                                "mailing list actor unavailable",
                                            )
                                        })?;
                                    let publication = if let Some(header) = header {
                                        let event = event(header, &[], limits).map_err(|e| {
                                            crucysian_storage::Error::Integrity(format!(
                                                "welcome event: {e:#}"
                                            ))
                                        })?;
                                        Some(
                                            outbound
                                                .try_reserve_characters_selected(
                                                    targets,
                                                    (identity, expected),
                                                    move |_| Ok(Arc::clone(&event)),
                                                )
                                                .map_err(|_| {
                                                    crucysian_storage::Error::Conflict(
                                                        "welcome notification unavailable",
                                                    )
                                                })?,
                                        )
                                    } else {
                                        None
                                    };
                                    Ok((actor, publication))
                                },
                            )?;
                            if let Some(publication) = publication {
                                publication.commit();
                            }
                            drop(actor);
                            Ok(())
                        })?
                        .await??;
                    Value::None
                }
                b"GetMembers" | b"GetSettings" => {
                    ensure!(a.len() == 1, "mailing list administration read arguments");
                    let list = integer(g, a[0])?;
                    let (graph, guard) = self
                        .work
                        .submit(move || -> Result<_> {
                            let mut graph = Graph {
                                root: 0,
                                nodes: vec![],
                            };
                            let revision = if method == b"GetMembers" {
                                let (members, revision) =
                                    storage.mailing_list_members(who, list)?;
                                let mut entries = Vec::with_capacity(members.len());
                                for (character, role) in members {
                                    let key =
                                        push(&mut graph, Value::Int(i64::try_from(character)?));
                                    let value = push(&mut graph, Value::Int(i64::from(role)));
                                    entries.push((key, value));
                                }
                                graph.root = push(&mut graph, Value::Dict(entries));
                                revision
                            } else {
                                let settings = storage.mailing_list_settings(who, list)?;
                                let mut entries = Vec::with_capacity(settings.access.len());
                                for (entity, access) in settings.access {
                                    let key = push(&mut graph, Value::Int(i64::try_from(entity)?));
                                    let value = push(&mut graph, Value::Int(i64::from(access)));
                                    entries.push((key, value));
                                }
                                let access = push(&mut graph, Value::Dict(entries));
                                let default_access = push(
                                    &mut graph,
                                    Value::Int(i64::from(settings.default_access)),
                                );
                                let default_role = push(
                                    &mut graph,
                                    Value::Int(i64::from(settings.default_member_access)),
                                );
                                let cost =
                                    push(&mut graph, Value::Int(i64::try_from(settings.cost)?));
                                graph.root = keyval(
                                    &mut graph,
                                    vec![
                                        (b"defaultAccess", default_access),
                                        (b"defaultMemberAccess", default_role),
                                        (b"mailCost", cost),
                                        (b"access", access),
                                    ],
                                );
                                settings.data_revision
                            };
                            encode_legacy(&graph, limits)?;
                            let (current, guard) = storage
                                .reserve_character_publication(who.account, who.character)?;
                            ensure!(
                                current.context_revision == who.context_revision
                                    && current.data_revision == revision,
                                "mailing list snapshot changed"
                            );
                            Ok((Arc::new(graph), guard))
                        })?
                        .await??;
                    return Ok(ServiceReply::guarded_graph(graph, guard));
                }
                b"SetDefaultAccess" => {
                    ensure!(a.len() == 4, "mailing list defaults arguments");
                    let list = integer(g, a[0])?;
                    let access = u8::try_from(integer_zero(g, a[1])?)?;
                    let role = u8::try_from(integer_zero(g, a[2])?)?;
                    let cost = integer_zero(g, a[3])?;
                    self.work
                        .submit(move || {
                            storage.set_mailing_list_defaults(who, list, access, role, cost, fence)
                        })?
                        .await??;
                    Value::None
                }
                b"SetEntityAccess" | b"ClearEntityAccess" => {
                    ensure!(
                        a.len() == if method == b"SetEntityAccess" { 3 } else { 2 },
                        "mailing list entity arguments"
                    );
                    let list = integer(g, a[0])?;
                    let entity = integer(g, a[1])?;
                    let access = if method == b"SetEntityAccess" {
                        Some(u8::try_from(integer_zero(g, a[2])?)?)
                    } else {
                        None
                    };
                    self.work
                        .submit(move || {
                            storage.set_mailing_list_access(who, list, entity, access, fence)
                        })?
                        .await??;
                    Value::None
                }
                b"SetMembersMuted"
                | b"SetMembersOperator"
                | b"SetMembersClear"
                | b"KickMembers" => {
                    ensure!(a.len() == 2, "mailing list member change arguments");
                    let list = integer(g, a[0])?;
                    let members = ids_up_to(g, a[1], 1000)?;
                    let operation = match method.as_slice() {
                        b"SetMembersMuted" => 0,
                        b"SetMembersClear" => 1,
                        b"SetMembersOperator" => 2,
                        _ => 3,
                    };
                    self.work
                        .submit(move || -> Result<()> {
                            let (actor_permit, publication) = storage.set_mailing_list_members(
                                who,
                                list,
                                members,
                                operation,
                                move |targets, op| {
                                    let actor = outbound
                                        .try_reserve_selected_at(identity, expected, &[])
                                        .map_err(|_| {
                                            crucysian_storage::Error::Conflict(
                                                "mailing list actor unavailable",
                                            )
                                        })?;
                                    let event_name = match op {
                                        0 => "OnMailingListSetMuted",
                                        1 => "OnMailingListSetClear",
                                        2 => "OnMailingListSetOperator",
                                        _ => "OnMailingListLeave",
                                    };
                                    let publication = outbound
                                        .try_reserve_characters_selected(
                                            targets,
                                            (identity, expected),
                                            move |selected| {
                                                list_event(
                                                    event_name,
                                                    list,
                                                    (op == 3).then_some(selected.character_id),
                                                    limits,
                                                )
                                            },
                                        )
                                        .map_err(|_| {
                                            crucysian_storage::Error::Conflict(
                                                "mailing list notification unavailable",
                                            )
                                        })?;
                                    Ok((actor, publication))
                                },
                            )?;
                            publication.commit();
                            drop(actor_permit);
                            Ok(())
                        })?
                        .await??;
                    Value::None
                }
                b"Delete" => {
                    ensure!(a.len() == 1, "mailing list deletion arguments");
                    let list = integer(g, a[0])?;
                    self.work
                        .submit(move || -> Result<()> {
                            let publication =
                                storage.delete_mailing_list(who, list, move |targets| {
                                    let event =
                                        list_event("OnMailingListDeleted", list, None, limits)
                                            .map_err(|e| {
                                                crucysian_storage::Error::Integrity(format!(
                                                    "mailing list event: {e:#}"
                                                ))
                                            })?;
                                    outbound
                                        .try_reserve_characters_selected(
                                            targets,
                                            (identity, expected),
                                            move |_| Ok(Arc::clone(&event)),
                                        )
                                        .map_err(|_| {
                                            crucysian_storage::Error::Conflict(
                                                "mailing list notification unavailable",
                                            )
                                        })
                                })?;
                            publication.commit();
                            Ok(())
                        })?
                        .await??;
                    Value::None
                }
                b"Create" => {
                    ensure!(a.len() == 4, "mailing list creation arguments");
                    let name = text(g, a[0], &self.strings)?;
                    let (name, key) = list_name(&name)?;
                    let access = u8::try_from(integer_zero(g, a[1])?)?;
                    let role = u8::try_from(integer_zero(g, a[2])?)?;
                    let cost = integer_zero(g, a[3])?;
                    let now = filetime_now()?;
                    Value::Int(
                        self.work
                            .submit(move || {
                                storage.create_mailing_list(
                                    who, name, key, access, role, cost, now, fence,
                                )
                            })?
                            .await?? as i64,
                    )
                }
                b"Join" => {
                    ensure!(a.len() == 1, "mailing list join arguments");
                    let (_, key) = list_name(&text(g, a[0], &self.strings)?)?;
                    let now = filetime_now()?;
                    let list = self
                        .work
                        .submit(move || -> Result<_> {
                            let (list, (actor, publication)) =
                                storage.join_mailing_list(who, key, now, move |welcome| {
                                    let actor = outbound
                                        .try_reserve_selected_at(identity, expected, &[])
                                        .map_err(|_| {
                                            crucysian_storage::Error::Conflict(
                                                "mailing list actor unavailable",
                                            )
                                        })?;
                                    let publication = if let Some(welcome) = welcome {
                                        let event = event(welcome, &[], limits).map_err(|e| {
                                            crucysian_storage::Error::Integrity(format!(
                                                "welcome event: {e:#}"
                                            ))
                                        })?;
                                        Some(
                                            outbound
                                                .try_reserve_characters_selected(
                                                    &[who.character],
                                                    (identity, expected),
                                                    move |_| Ok(Arc::clone(&event)),
                                                )
                                                .map_err(|_| {
                                                    crucysian_storage::Error::Conflict(
                                                        "welcome notification unavailable",
                                                    )
                                                })?,
                                        )
                                    } else {
                                        None
                                    };
                                    Ok((actor, publication))
                                })?;
                            if let Some(publication) = publication {
                                publication.commit();
                            }
                            drop(actor);
                            Ok(list)
                        })?
                        .await??;
                    let mut g = Graph {
                        root: 0,
                        nodes: vec![],
                    };
                    g.root = list_row(&mut g, &list)?;
                    encode_legacy(&g, limits)?;
                    return Ok(ServiceReply::graph(Arc::new(g)));
                }
                b"Leave" => {
                    ensure!(a.len() == 1, "mailing list leave arguments");
                    let list = integer(g, a[0])?;
                    self.work
                        .submit(move || storage.leave_mailing_list(who, list, false, fence))?
                        .await??;
                    Value::None
                }
                b"PrimeOwners" => {
                    ensure!(a.len() == 1, "owner prime arguments");
                    let ids = ids_up_to(g, a[0], 4096)?;
                    let owners = Arc::clone(&self.owners);
                    let graph = self
                        .work
                        .submit(move || owners.prime_mail_owners(ids))?
                        .await??;
                    return Ok(ServiceReply::graph(Arc::new(graph)));
                }
                b"SyncMail" | b"GetMailHeaders" | b"GetLabels" => {
                    let first = if method == b"SyncMail" {
                        ensure!(a.len() == 2, "sync arguments");
                        if none(g, a[0]) {
                            None
                        } else {
                            Some(integer(g, a[0])?)
                        }
                    } else {
                        None
                    };
                    let last = if method == b"SyncMail" {
                        integer_zero(g, a[1])?
                    } else {
                        0
                    };
                    let requested = if method == b"GetMailHeaders" {
                        ensure!(a.len() == 1, "headers arguments");
                        Some(ids(g, a[0])?)
                    } else {
                        if method == b"GetLabels" {
                            ensure!(a.is_empty(), "labels arguments");
                        }
                        None
                    };
                    let (graph, guard) = self
                        .work
                        .submit(move || -> Result<_> {
                            let (graph, revision) = if method == b"SyncMail" {
                                let snapshot = storage.mail_sync(who, first, last)?;
                                (
                                    project_sync(&snapshot, first, last, limits)?,
                                    snapshot.data_revision,
                                )
                            } else {
                                let mut g = Graph {
                                    root: 0,
                                    nodes: vec![],
                                };
                                let revision = if let Some(requested) = requested {
                                    let (headers, revision) =
                                        storage.mail_headers(who, requested)?;
                                    g.root = headers_rowset(&mut g, &headers, limits)?;
                                    revision
                                } else {
                                    let (labels, revision) = storage.mail_labels(who)?;
                                    let mut out = Vec::with_capacity(labels.len());
                                    for label in &labels {
                                        let id = push(&mut g, Value::Int(label.id as i64));
                                        let name = push(&mut g, Value::Unicode(label.name.clone()));
                                        let color =
                                            optional_int(&mut g, label.color.map(u64::from));
                                        let row = keyval(
                                            &mut g,
                                            vec![
                                                (b"labelID", id),
                                                (b"name", name),
                                                (b"color", color),
                                            ],
                                        );
                                        out.push((id, row));
                                    }
                                    g.root = push(&mut g, Value::Dict(out));
                                    revision
                                };
                                (g, revision)
                            };
                            encode_legacy(&graph, limits)?;
                            let (current, guard) = storage
                                .reserve_character_publication(who.account, who.character)?;
                            ensure!(
                                current.context_revision == who.context_revision
                                    && current.data_revision == revision,
                                "mail snapshot changed"
                            );
                            Ok((Arc::new(graph), guard))
                        })?
                        .await??;
                    return Ok(ServiceReply::guarded_graph(graph, guard));
                }
                b"GetBody" => {
                    ensure!(a.len() == 2, "body arguments");
                    let message = integer(g, a[0])?;
                    let mark = match g.nodes.get(a[1]) {
                        Some(Value::Bool(v)) => *v,
                        Some(Value::Int(v)) => *v != 0,
                        _ => bail!("invalid mark read"),
                    };
                    let now = filetime_now()?;
                    let compressed = self
                        .work
                        .submit(move || -> Result<Vec<u8>> {
                            let body = storage.mail_body(who, message, mark, now, fence)?;
                            let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
                            z.write_all(body.as_bytes())?;
                            Ok(z.finish()?)
                        })?
                        .await??;
                    Value::Bytes(compressed)
                }
                b"SendMail" => {
                    ensure!(a.len() == 7, "send arguments");
                    let recipients = ids(g, a[0])?;
                    if !none(g, a[2]) {
                        let group = integer(g, a[2])?;
                        if group == selected.corporation_id
                            && (1_000_000..2_000_000).contains(&group)
                        {
                            use crucysian_protocol::exceptions::{
                                UserError, UserErrorArgs, UserErrorCode,
                            };
                            return Ok(ServiceReply::user_error(UserError::new(
                                UserErrorCode::MailNpcCorporation,
                                UserErrorArgs::None,
                            )?));
                        }
                    }
                    ensure!(none(g, a[2]), "corporation sends unavailable");
                    let to_list = if none(g, a[1]) {
                        None
                    } else {
                        Some(integer(g, a[1])?)
                    };
                    let title = text(g, a[3], &self.strings)?;
                    let body = text(g, a[4], &self.strings)?;
                    let (reply, forward) = send_references(g, a)?;
                    let now = filetime_now()?;
                    let input = MailSend {
                        who,
                        recipients: recipients.clone(),
                        to_list,
                        title,
                        body,
                        reply_to: reply,
                        forward_from: forward,
                        now,
                    };
                    let message = self
                        .work
                        .submit(move || -> Result<u64> {
                            let (message, publication) =
                                storage.send_mail(input, move |header, targets| {
                                    let event =
                                        event(header, &recipients, limits).map_err(|e| {
                                            crucysian_storage::Error::Integrity(format!(
                                                "mail event: {e:#}"
                                            ))
                                        })?;
                                    outbound
                                        .try_reserve_characters_selected(
                                            targets,
                                            (identity, expected),
                                            move |_| Ok(Arc::clone(&event)),
                                        )
                                        .map_err(|_| {
                                            crucysian_storage::Error::Conflict(
                                                "mail delivery unavailable",
                                            )
                                        })
                                })?;
                            publication.commit();
                            Ok(message)
                        })?
                        .await??;
                    Value::Int(message as i64)
                }
                b"MarkAsRead" | b"MarkAsUnread" | b"MoveToTrash" | b"MoveFromTrash"
                | b"DeleteMail" => {
                    ensure!(a.len() == 1, "mail batch arguments");
                    let ids = ids(g, a[0])?;
                    self.work
                        .submit(move || match method.as_slice() {
                            b"MarkAsRead" => storage.change_mail_flags(who, ids, 1, 0, fence),
                            b"MarkAsUnread" => storage.change_mail_flags(who, ids, 0, 1, fence),
                            b"MoveToTrash" => storage.change_mail_flags(who, ids, 8, 0, fence),
                            b"MoveFromTrash" => storage.change_mail_flags(who, ids, 0, 8, fence),
                            _ => storage.delete_mail(who, ids, fence),
                        })?
                        .await??;
                    Value::None
                }
                b"MarkAllAsRead"
                | b"MarkAllAsUnread"
                | b"MoveAllToTrash"
                | b"MoveAllFromTrash"
                | b"EmptyTrash"
                | b"MarkAsReadByLabel"
                | b"MarkAsUnreadByLabel"
                | b"MoveToTrashByLabel"
                | b"MarkAsReadByList"
                | b"MarkAsUnreadByList"
                | b"MoveToTrashByList" => {
                    let label = if method.ends_with(b"ByLabel") {
                        ensure!(a.len() == 1, "label bulk arguments");
                        Some(u32::try_from(integer(g, a[0])?)?)
                    } else if method.ends_with(b"ByList") {
                        ensure!(a.len() == 1, "list bulk arguments");
                        None
                    } else {
                        ensure!(a.is_empty(), "bulk mail arguments");
                        None
                    };
                    let list = if method.ends_with(b"ByList") {
                        Some(integer(g, a[0])?)
                    } else {
                        None
                    };
                    let op = match method.as_slice() {
                        b"MarkAllAsRead" | b"MarkAsReadByLabel" | b"MarkAsReadByList" => 1,
                        b"MarkAllAsUnread" | b"MarkAsUnreadByLabel" | b"MarkAsUnreadByList" => 2,
                        b"MoveAllToTrash" | b"MoveToTrashByLabel" | b"MoveToTrashByList" => 3,
                        b"MoveAllFromTrash" => 4,
                        _ => 5,
                    };
                    self.work
                        .submit(move || storage.bulk_mail(who, label, list, op, fence))?
                        .await??;
                    Value::None
                }
                b"CreateLabel" => {
                    ensure!(a.len() == 2, "create label arguments");
                    let name = text(g, a[0], &self.strings)?;
                    let color = if none(g, a[1]) {
                        None
                    } else {
                        Some(u32::try_from(integer_zero(g, a[1])?)?)
                    };
                    Value::Int(
                        self.work
                            .submit(move || storage.create_mail_label(who, name, color, fence))?
                            .await?? as i64,
                    )
                }
                b"EditLabel" => {
                    ensure!(a.len() == 3, "edit label arguments");
                    let label = u32::try_from(integer(g, a[0])?)?;
                    let name = if none(g, a[1]) {
                        None
                    } else {
                        Some(text(g, a[1], &self.strings)?)
                    };
                    let color = if none(g, a[2]) {
                        None
                    } else {
                        Some(u32::try_from(integer_zero(g, a[2])?)?)
                    };
                    self.work
                        .submit(move || storage.edit_mail_label(who, label, name, color, fence))?
                        .await??;
                    Value::None
                }
                b"DeleteLabel" => {
                    ensure!(a.len() == 1, "delete label arguments");
                    let label = u32::try_from(integer(g, a[0])?)?;
                    self.work
                        .submit(move || storage.delete_mail_label(who, label, fence))?
                        .await??;
                    Value::None
                }
                b"AssignLabels" | b"RemoveLabels" => {
                    ensure!(a.len() == 2, "assign label arguments");
                    let ids = ids(g, a[0])?;
                    let label = u32::try_from(integer(g, a[1])?)?;
                    let assign = method == b"AssignLabels";
                    self.work
                        .submit(move || storage.assign_mail_label(who, ids, label, assign, fence))?
                        .await??;
                    Value::None
                }
                _ => bail!("unsupported mail method"),
            };
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|p| p.character_id == who.character
                        && p.context_revision == who.context_revision),
                "mail selection changed"
            );
            Ok(ServiceReply::graph(Arc::new(Graph {
                root: 0,
                nodes: vec![result],
            })))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{decode, rpc::build_service_request_payload};

    #[test]
    fn native_send_mail_preserves_optional_message_references() -> Result<()> {
        let request = |reply: Value, forward: Value| -> Result<ServiceRequest> {
            let mut graph = Graph {
                root: 0,
                nodes: vec![
                    Value::Bytes(b"SendMail".to_vec()),
                    Value::Int(90_000_002),
                    Value::List(vec![1]),
                    Value::None,
                    Value::None,
                    Value::Unicode("x".into()),
                    Value::Unicode("y".into()),
                    reply,
                    forward,
                    Value::Tuple(vec![2, 3, 4, 5, 6, 7, 8]),
                ],
            };
            let payload =
                build_service_request_payload(&graph, 0, 9, None, &[], Limits::default())?;
            graph.nodes.extend(payload.nodes);
            graph.root = payload.root;
            let bytes = encode_legacy(&graph, Limits::default())?;
            let wire = decode(&bytes, Limits::default())?;
            Ok(ServiceRequest::decode(
                &wire,
                wire.root,
                &[],
                Limits::default(),
            )?)
        };
        for (reply, forward, expected) in [
            (Value::Bool(false), Value::Bool(false), (None, None)),
            (Value::Int(0), Value::Int(0), (None, None)),
            (Value::Int(123), Value::Int(456), (Some(123), Some(456))),
        ] {
            let req = request(reply, forward)?;
            let Some(Value::Tuple(args)) = req.graph().nodes.get(req.args()) else {
                bail!("native send arguments missing");
            };
            assert_eq!(send_references(req.graph(), args)?, expected);
        }
        for invalid in [Value::Bool(true), Value::Int(-1), Value::None] {
            let req = request(invalid, Value::Bool(false))?;
            let Some(Value::Tuple(args)) = req.graph().nodes.get(req.args()) else {
                bail!("native send arguments missing");
            };
            assert!(send_references(req.graph(), args).is_err());
        }
        Ok(())
    }
}

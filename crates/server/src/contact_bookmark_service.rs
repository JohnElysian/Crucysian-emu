//! Source-shaped reads of explicitly initialized, sealed contact/bookmark state.
use crate::{
    agent_service::AgentCatalog,
    blocking_work::BlockingWork,
    inventory_service::same_inventory_context,
    login::LoginSession,
    outbound::{OutboundHub, SelectedEvent, SelectedIdentity},
    owner_service::{OwnerService, StaticContactOwner},
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, rpc::ServiceRequest};
use crucysian_storage::{
    Storage,
    contact_bookmarks::{
        Contact, ContactBookmarksRequest, ContactBookmarksSnapshot, ContactFence,
        ContactLabelMutation, ContactMutation, ContactNotification, ContactNotificationChange,
        ContactNotificationRequest,
    },
};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub enum ContactBookmarkKind {
    CorporationBookmarks,
    PersonalBookmarks,
    Contacts,
    OnlineStatus,
    Notifications,
}
pub const CONTACT_METHODS: &[&str] = &[
    "GetContactList",
    "AddContact",
    "EditContact",
    "EditContactsRelationshipID",
    "DeleteContacts",
    "BlockOwners",
    "UnblockOwners",
    "GetLabels",
    "CreateLabel",
    "EditLabel",
    "DeleteLabel",
    "AssignLabels",
    "RemoveLabels",
];
pub const CONTACT_NOTIFICATION_METHODS: &[&str] = &[
    "GetUnprocessed",
    "GetByGroupID",
    "MarkAsProcessed",
    "MarkAllAsProcessed",
    "MarkGroupAsProcessed",
    "DeleteNotifications",
    "DeleteAllNotifications",
    "DeleteGroupNotifications",
];
pub struct ContactBookmarkService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    kind: ContactBookmarkKind,
    outbound: Arc<OutboundHub>,
    limits: Limits,
    targets: Option<(Arc<OwnerService>, Arc<AgentCatalog>)>,
    graph: Arc<Graph>,
}
impl ContactBookmarkService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
        kind: ContactBookmarkKind,
        outbound: Arc<OutboundHub>,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "contact/bookmark marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            kind,
            outbound,
            limits,
            targets: None,
            graph: Arc::new(if matches!(kind, ContactBookmarkKind::Notifications) {
                Graph {
                    root: 0,
                    nodes: vec![Value::None],
                }
            } else {
                project(kind, limits)?
            }),
        })
    }
    pub fn with_targets(mut self, owners: Arc<OwnerService>, agents: Arc<AgentCatalog>) -> Self {
        self.targets = Some((owners, agents));
        self
    }
}
impl ServiceHandler for ContactBookmarkService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("contact/bookmark read requires selected reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "contact/bookmark authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("contact/bookmark read requires selected character")?;
            let g = request.graph();
            let method = crate::bulk_service::ascii(g, request.method(), &self.strings)?;
            let method = method.to_vec();
            let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
                bail!("contact arguments must be tuple")
            };
            if let Some(kwargs) = request.kwargs() {
                let Some(Value::Dict(values)) = g.nodes.get(kwargs) else {
                    bail!("invalid contact keywords")
                };
                ensure!(values.is_empty(), "contact keywords unsupported");
            }
            let input = ContactBookmarksRequest {
                account_id: selected.account_id,
                character_id: selected.character_id,
                expected_context_revision: selected.context_revision,
            };
            if matches!(self.kind, ContactBookmarkKind::Notifications) {
                if method == b"GetUnprocessed" || method == b"GetByGroupID" {
                    let group = if method == b"GetUnprocessed" {
                        ensure!(args.is_empty(), "notification read arguments");
                        None
                    } else {
                        ensure!(args.len() == 1, "notification group arguments");
                        Some(integer(g, args[0])?)
                    };
                    let unread = method == b"GetUnprocessed";
                    let db = self.storage.clone();
                    let selection = Arc::clone(&selected);
                    let limits = self.limits;
                    let (graph, guard) = self
                        .work
                        .submit(move || -> Result<_> {
                            let snapshot = db.contact_notifications(input, group, unread)?;
                            ensure!(
                                same_inventory_context(&selection, &snapshot.profile),
                                "notification context changed"
                            );
                            let graph = Arc::new(project_notifications(&snapshot.entries, limits)?);
                            let (current, guard) = db.reserve_character_publication(
                                selection.account_id,
                                selection.character_id,
                            )?;
                            ensure!(
                                same_inventory_context(&selection, &current)
                                    && current.data_revision == snapshot.profile.data_revision,
                                "notification changed before publication"
                            );
                            Ok((graph, guard))
                        })?
                        .await??;
                    ensure!(
                        session
                            .selected_character()?
                            .is_some_and(|s| Arc::ptr_eq(&s, &selected)),
                        "notification selection revoked"
                    );
                    return Ok(ServiceReply::guarded_graph(graph, guard));
                }
                let change = match method.as_slice() {
                    b"MarkAsProcessed" => {
                        ensure!(args.len() == 1, "notification mark arguments");
                        ContactNotificationChange::Mark(ids(g, args[0])?)
                    }
                    b"DeleteNotifications" => {
                        ensure!(args.len() == 1, "notification delete arguments");
                        ContactNotificationChange::Delete(ids(g, args[0])?)
                    }
                    b"MarkAllAsProcessed" => {
                        ensure!(args.is_empty(), "notification mark all arguments");
                        ContactNotificationChange::MarkAll
                    }
                    b"DeleteAllNotifications" => {
                        ensure!(args.is_empty(), "notification delete all arguments");
                        ContactNotificationChange::DeleteAll
                    }
                    b"MarkGroupAsProcessed" => {
                        ensure!(args.len() == 1, "notification group mark arguments");
                        ContactNotificationChange::MarkGroup(integer(g, args[0])?)
                    }
                    b"DeleteGroupNotifications" => {
                        ensure!(args.len() == 1, "notification group delete arguments");
                        ContactNotificationChange::DeleteGroup(integer(g, args[0])?)
                    }
                    _ => bail!("unsupported notification method"),
                };
                let hub = Arc::clone(&self.outbound);
                let identity = session.outbound_identity();
                let expected = SelectedIdentity {
                    character_id: selected.character_id,
                    context_revision: selected.context_revision,
                };
                let fence: ContactFence = Arc::new(move || {
                    hub.try_reserve_selected_at(identity, expected, &[])
                        .map(|p| Box::new(p) as Box<dyn Send>)
                        .map_err(|_| {
                            crucysian_storage::Error::Conflict("notification selected lease ended")
                        })
                });
                let now = crucysian_domain::clock::filetime_now()?;
                let db = self.storage.clone();
                self.work
                    .submit(move || db.mutate_contact_notifications(input, change, now, fence))?
                    .await??;
                return Ok(ServiceReply::graph(Arc::new(Graph {
                    root: 0,
                    nodes: vec![Value::None],
                })));
            }
            if matches!(self.kind, ContactBookmarkKind::Contacts)
                && matches!(
                    method.as_slice(),
                    b"CreateLabel"
                        | b"EditLabel"
                        | b"DeleteLabel"
                        | b"AssignLabels"
                        | b"RemoveLabels"
                )
            {
                let change = match method.as_slice() {
                    b"CreateLabel" => {
                        ensure!(args.len() == 2, "contact label create arguments");
                        let name = label_name(g, args[0], &self.strings)?;
                        let key = crate::chat::python27_name_key(&name)?;
                        ContactLabelMutation::Create {
                            name,
                            key,
                            color: optional_color(g, args[1])?,
                        }
                    }
                    b"EditLabel" => {
                        ensure!(args.len() == 3, "contact label edit arguments");
                        let label = integer(g, args[0])?;
                        let name = if matches!(g.nodes.get(args[1]), Some(Value::None)) {
                            None
                        } else {
                            Some(label_name(g, args[1], &self.strings)?)
                        };
                        let key = name
                            .as_ref()
                            .map(|v| crate::chat::python27_name_key(v))
                            .transpose()?;
                        let color = optional_color(g, args[2])?;
                        ensure!(
                            name.is_some() || color.is_some(),
                            "contact label edit is empty"
                        );
                        ContactLabelMutation::Edit {
                            label,
                            name,
                            key,
                            color,
                        }
                    }
                    b"DeleteLabel" => {
                        ensure!(args.len() == 1, "contact label delete arguments");
                        ContactLabelMutation::Delete {
                            label: integer(g, args[0])?,
                        }
                    }
                    _ => {
                        ensure!(args.len() == 2, "contact label assignment arguments");
                        ContactLabelMutation::Assign {
                            ids: ids(g, args[0])?,
                            label: integer(g, args[1])?,
                            assign: method == b"AssignLabels",
                        }
                    }
                };
                let hub = Arc::clone(&self.outbound);
                let identity = session.outbound_identity();
                let expected = SelectedIdentity {
                    character_id: selected.character_id,
                    context_revision: selected.context_revision,
                };
                let fence: ContactFence = Arc::new(move || {
                    hub.try_reserve_selected_at(identity, expected, &[])
                        .map(|p| Box::new(p) as Box<dyn Send>)
                        .map_err(|_| {
                            crucysian_storage::Error::Conflict("contact selected lease ended")
                        })
                });
                let db = self.storage.clone();
                let output = self
                    .work
                    .submit(move || db.mutate_contact_labels(input, change, fence))?
                    .await??;
                return Ok(ServiceReply::graph(Arc::new(Graph {
                    root: 0,
                    nodes: vec![output.map_or(Value::None, |v| Value::Int(v as i64))],
                })));
            }
            if matches!(self.kind, ContactBookmarkKind::Contacts)
                && method != b"GetContactList"
                && method != b"GetLabels"
            {
                let mut notice = None;
                let mutation = match method.as_slice() {
                    b"AddContact" | b"EditContact" => {
                        ensure!(
                            args.len() == 5 || (method == b"AddContact" && args.len() == 1),
                            "contact mutation arguments"
                        );
                        let target = integer(g, args[0])?;
                        if args.len() == 1 {
                            let (owners, agents) = self
                                .targets
                                .as_ref()
                                .context("contact catalogs unavailable")?;
                            ensure!(
                                owners.static_contact_owner(target)
                                    == Some(StaticContactOwner::Character)
                                    && agents.assignment(u32::try_from(target)?).is_some(),
                                "unknown NPC agent"
                            );
                        }
                        let relationship = if args.len() == 1 {
                            0.0
                        } else {
                            number(g, args[1])?
                        };
                        let watch = if args.len() == 1 {
                            false
                        } else {
                            boolean(g, args[2])?
                        };
                        let notify = if args.len() == 1 {
                            false
                        } else {
                            boolean(g, args[3])?
                        };
                        ensure!(!watch, "watchlist live presence unavailable");
                        if notify {
                            ensure!(args.len() == 5, "contact notification arguments");
                            let message = match g.nodes.get(args[4]) {
                                Some(Value::None) => String::new(),
                                _ => crate::wire::client_text(g, args[4], &self.strings)?,
                            };
                            notice = Some(ContactNotificationRequest {
                                message,
                                created: crucysian_domain::clock::filetime_now()?,
                            });
                        }
                        let contact = Contact {
                            id: target,
                            relationship,
                            watch,
                            labels: 0,
                        };
                        if method == b"AddContact" {
                            ContactMutation::Add(contact)
                        } else {
                            ContactMutation::Edit(contact)
                        }
                    }
                    b"EditContactsRelationshipID" => {
                        ensure!(args.len() == 2, "contact edit arguments");
                        ContactMutation::EditRelationships(ids(g, args[0])?, number(g, args[1])?)
                    }
                    b"DeleteContacts" => {
                        ensure!(args.len() == 1, "contact delete arguments");
                        ContactMutation::Delete(ids(g, args[0])?)
                    }
                    b"BlockOwners" => {
                        ensure!(args.len() == 1, "contact block arguments");
                        ContactMutation::Block(ids(g, args[0])?)
                    }
                    b"UnblockOwners" => {
                        ensure!(args.len() == 1, "contact unblock arguments");
                        ContactMutation::Unblock(ids(g, args[0])?)
                    }
                    _ => bail!("unsupported contact mutation"),
                };
                let (owners, agents) = self
                    .targets
                    .as_ref()
                    .context("contact catalogs unavailable")?;
                let targets: Vec<u64> = match &mutation {
                    ContactMutation::Add(c) | ContactMutation::Edit(c) => vec![c.id],
                    ContactMutation::EditRelationships(ids, _)
                    | ContactMutation::Delete(ids)
                    | ContactMutation::Block(ids)
                    | ContactMutation::Unblock(ids) => ids.clone(),
                };
                let mut static_targets = Vec::new();
                for id in targets {
                    if let Some(kind) = owners.static_contact_owner(id) {
                        ensure!(
                            !matches!(
                                mutation,
                                ContactMutation::Block(_) | ContactMutation::Unblock(_)
                            ),
                            "cannot block NPC owner"
                        );
                        if kind == StaticContactOwner::Character {
                            ensure!(
                                agents.assignment(u32::try_from(id)?).is_some(),
                                "NPC character is not a verified agent"
                            );
                        }
                        static_targets.push(id);
                    }
                }
                let hub = Arc::clone(&self.outbound);
                let identity = session.outbound_identity();
                let expected = SelectedIdentity {
                    character_id: selected.character_id,
                    context_revision: selected.context_revision,
                };
                let fence: ContactFence = Arc::new(move || {
                    hub.try_reserve_selected_at(identity, expected, &[])
                        .map(|p| Box::new(p) as Box<dyn Send>)
                        .map_err(|_| {
                            crucysian_storage::Error::Conflict("contact selected lease ended")
                        })
                });
                let db = self.storage.clone();
                let hub = Arc::clone(&self.outbound);
                let limits = self.limits;
                self.work
                    .submit(move || -> Result<()> {
                        let (actor, publication) = db.mutate_contacts(
                            input,
                            mutation,
                            static_targets,
                            notice,
                            move |notification| {
                                let actor = fence()?;
                                let publication = if let Some(notification) = notification {
                                    let ev =
                                        notification_event(notification, limits).map_err(|e| {
                                            crucysian_storage::Error::Integrity(format!(
                                                "contact notification encoding: {e:#}"
                                            ))
                                        })?;
                                    Some(
                                        hub.try_reserve_characters_selected(
                                            &[notification.receiver],
                                            (identity, expected),
                                            move |_| Ok(Arc::clone(&ev)),
                                        )
                                        .map_err(|_| {
                                            crucysian_storage::Error::Conflict(
                                                "contact notification unavailable",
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
                return Ok(ServiceReply::graph(Arc::new(Graph {
                    root: 0,
                    nodes: vec![Value::None],
                })));
            }
            let expected = match self.kind {
                ContactBookmarkKind::CorporationBookmarks
                | ContactBookmarkKind::PersonalBookmarks => b"GetBookmarks".as_slice(),
                ContactBookmarkKind::Contacts if method == b"GetLabels" => b"GetLabels".as_slice(),
                ContactBookmarkKind::Contacts => b"GetContactList".as_slice(),
                ContactBookmarkKind::OnlineStatus => b"GetInitialState".as_slice(),
                ContactBookmarkKind::Notifications => unreachable!(),
            };
            ensure!(
                method == expected && args.is_empty(),
                "unsupported contact/bookmark read"
            );
            let db = self.storage.clone();
            let selection = Arc::clone(&selected);
            let graph = Arc::clone(&self.graph);
            let kind = self.kind;
            let limits = self.limits;
            let labels_read = method == b"GetLabels";
            let (graph, guard) = self
                .work
                .submit(move || -> Result<_> {
                    let snapshot = db.contact_bookmarks_snapshot(input)?;
                    ensure!(
                        same_inventory_context(&selection, &snapshot.profile),
                        "contact/bookmark context changed"
                    );
                    let graph = if matches!(kind, ContactBookmarkKind::Contacts) {
                        if labels_read {
                            Arc::new(project_labels(&snapshot, limits)?)
                        } else {
                            Arc::new(project_contacts(&snapshot, limits)?)
                        }
                    } else {
                        graph
                    };
                    let (current, guard) = db.reserve_character_publication(
                        selection.account_id,
                        selection.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&selection, &current)
                            && current.data_revision == snapshot.profile.data_revision,
                        "contact/bookmark changed before publication"
                    );
                    Ok((graph, guard))
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|s| Arc::ptr_eq(&s, &selected)),
                "contact/bookmark selection revoked"
            );
            Ok(ServiceReply::guarded_graph(graph, guard))
        })
    }
}
use crucysian_protocol::push;
fn project(kind: ContactBookmarkKind, limits: Limits) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    g.root = match kind {
        ContactBookmarkKind::CorporationBookmarks => {
            let a = push(&mut g, Value::Dict(vec![]));
            let b = push(&mut g, Value::Dict(vec![]));
            push(&mut g, Value::Tuple(vec![a, b]))
        }
        ContactBookmarkKind::PersonalBookmarks => {
            let a = push(&mut g, Value::List(vec![]));
            let b = push(&mut g, Value::List(vec![]));
            push(&mut g, Value::Tuple(vec![a, b]))
        }
        ContactBookmarkKind::Contacts => {
            let addresses = push(&mut g, Value::Bytes(b"addresses".to_vec()));
            let blocked = push(&mut g, Value::Bytes(b"blocked".to_vec()));
            let a = push(&mut g, Value::List(vec![]));
            let b = push(&mut g, Value::List(vec![]));
            let state = push(&mut g, Value::Dict(vec![(addresses, a), (blocked, b)]));
            let class = push(&mut g, Value::Bytes(b"util.KeyVal".to_vec()));
            push(&mut g, Value::Instance { class, state })
        }
        ContactBookmarkKind::Notifications => unreachable!(),
        ContactBookmarkKind::OnlineStatus => {
            let cls = push(&mut g, Value::Global(b"blue.DBRowDescriptor".to_vec()));
            let name = push(&mut g, Value::Bytes(b"contactID".to_vec()));
            let ty = push(&mut g, Value::Int(3));
            let field = push(&mut g, Value::Tuple(vec![name, ty]));
            let online = push(&mut g, Value::Bytes(b"online".to_vec()));
            let boolean = push(&mut g, Value::Int(11));
            let online_field = push(&mut g, Value::Tuple(vec![online, boolean]));
            let fields = push(&mut g, Value::Tuple(vec![field, online_field]));
            let args = push(&mut g, Value::Tuple(vec![fields]));
            let ctor = push(&mut g, Value::Tuple(vec![cls, args]));
            let header = push(
                &mut g,
                Value::Reduce {
                    data: ctor,
                    list: vec![],
                    dict: vec![],
                },
            );
            let cls = push(&mut g, Value::Global(b"dbutil.CRowset".to_vec()));
            let cls = push(&mut g, Value::Tuple(vec![cls]));
            let key = push(&mut g, Value::Bytes(b"header".to_vec()));
            let state = push(&mut g, Value::Dict(vec![(key, header)]));
            let data = push(&mut g, Value::Tuple(vec![cls, state]));
            push(
                &mut g,
                Value::NewObj {
                    data,
                    list: vec![],
                    dict: vec![],
                },
            )
        }
    };
    encode_legacy(&g, limits)?;
    Ok(g)
}

fn integer(g: &Graph, n: usize) -> Result<u64> {
    let v = crate::bulk_service::integer(g.nodes.get(n).context("missing contact ID")?)?;
    ensure!(v > 0, "invalid contact ID");
    Ok(v as u64)
}
fn number(g: &Graph, n: usize) -> Result<f64> {
    match g.nodes.get(n) {
        Some(Value::Int(v)) => Ok(*v as f64),
        Some(Value::Float(v)) => Ok(*v),
        _ => bail!("invalid relationship"),
    }
}
fn boolean(g: &Graph, n: usize) -> Result<bool> {
    match g.nodes.get(n) {
        Some(Value::Bool(v)) => Ok(*v),
        Some(Value::Int(0)) => Ok(false),
        Some(Value::Int(1)) => Ok(true),
        _ => bail!("invalid contact boolean"),
    }
}
fn ids(g: &Graph, n: usize) -> Result<Vec<u64>> {
    let Some(Value::Tuple(v) | Value::List(v)) = g.nodes.get(n) else {
        bail!("invalid contact IDs")
    };
    ensure!(!v.is_empty() && v.len() <= 1024, "invalid contact batch");
    v.iter().map(|n| integer(g, *n)).collect()
}
fn keyval(g: &mut Graph, fields: Vec<(&[u8], usize)>) -> usize {
    let mut items = Vec::with_capacity(fields.len());
    for (name, value) in fields {
        let key = push(g, Value::Bytes(name.to_vec()));
        items.push((key, value));
    }
    let state = push(g, Value::Dict(items));
    let class = push(g, Value::Bytes(b"util.KeyVal".to_vec()));
    push(g, Value::Instance { class, state })
}
fn project_contacts(snapshot: &ContactBookmarksSnapshot, limits: Limits) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let mut contacts = Vec::with_capacity(snapshot.contacts.len());
    for contact in &snapshot.contacts {
        let id = push(&mut g, Value::Int(contact.id as i64));
        let watch = push(&mut g, Value::Bool(contact.watch));
        let relationship = push(&mut g, Value::Float(contact.relationship));
        let labels = push(&mut g, Value::Int(i64::try_from(contact.labels)?));
        contacts.push(keyval(
            &mut g,
            vec![
                (b"contactID", id),
                (b"inWatchlist", watch),
                (b"relationshipID", relationship),
                (b"labelMask", labels),
            ],
        ));
    }
    let mut blocked = Vec::with_capacity(snapshot.blocked.len());
    for id in &snapshot.blocked {
        let value = push(&mut g, Value::Int(*id as i64));
        blocked.push(keyval(&mut g, vec![(b"senderID", value)]));
    }
    let addresses = push(&mut g, Value::List(contacts));
    let blocked = push(&mut g, Value::List(blocked));
    g.root = keyval(
        &mut g,
        vec![(b"addresses", addresses), (b"blocked", blocked)],
    );
    encode_legacy(&g, limits)?;
    Ok(g)
}

fn label_name(g: &Graph, n: usize, strings: &[Vec<u8>]) -> Result<String> {
    let value = crate::wire::client_text(g, n, strings)?;
    ensure!(
        !value.is_empty() && value.encode_utf16().count() <= 40 && !value.contains('\0'),
        "invalid contact label name"
    );
    Ok(value)
}
fn optional_color(g: &Graph, n: usize) -> Result<Option<u32>> {
    if matches!(g.nodes.get(n), Some(Value::None)) {
        return Ok(None);
    }
    let v = crate::bulk_service::integer(g.nodes.get(n).context("missing color")?)?;
    ensure!(v >= 0, "invalid color");
    Ok(Some(u32::try_from(v)?))
}
fn project_labels(snapshot: &ContactBookmarksSnapshot, limits: Limits) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let mut entries = Vec::with_capacity(snapshot.labels.len());
    for label in &snapshot.labels {
        let id = push(&mut g, Value::Int(label.id as i64));
        let name = push(&mut g, Value::Unicode(label.name.clone()));
        let color = push(
            &mut g,
            label
                .color
                .map_or(Value::None, |v| Value::Int(i64::from(v))),
        );
        let value = keyval(
            &mut g,
            vec![(b"labelID", id), (b"name", name), (b"color", color)],
        );
        entries.push((id, value));
    }
    g.root = push(&mut g, Value::Dict(entries));
    encode_legacy(&g, limits)?;
    Ok(g)
}

fn notification_data(g: &mut Graph, n: &ContactNotification) -> usize {
    let Some(relationship) = n.relationship else {
        return push(g, Value::Bytes(n.message.clone().into_bytes()));
    };
    let level_key = push(g, Value::Bytes(b"level".to_vec()));
    let level = push(g, Value::Float(relationship));
    let message_key = push(g, Value::Bytes(b"message".to_vec()));
    let message = push(g, Value::Unicode(n.message.clone()));
    push(g, Value::Dict(vec![(level_key, level), (message_key, message)]))
}

pub(crate) fn notification_event(n: &ContactNotification, limits: Limits) -> Result<Arc<SelectedEvent>> {
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let id = push(&mut g, Value::Int(n.id as i64));
    let kind = push(&mut g, Value::Int(i64::from(n.kind)));
    let sender = push(&mut g, Value::Int(n.sender as i64));
    let created = push(&mut g, Value::Int(n.created as i64));
    let data = notification_data(&mut g, n);
    g.root = push(&mut g, Value::Tuple(vec![id, kind, sender, created, data]));
    encode_legacy(&g, limits)?;
    Ok(Arc::new(SelectedEvent {
        name: "OnNotificationReceived",
        arguments: Arc::new(g),
    }))
}

fn project_notifications(entries: &[ContactNotification], limits: Limits) -> Result<Graph> {
    let mut g = Graph {
        root: 0,
        nodes: vec![],
    };
    let mut rows = Vec::with_capacity(entries.len());
    for n in entries {
        let id = push(&mut g, Value::Int(n.id as i64));
        let kind = push(&mut g, Value::Int(i64::from(n.kind)));
        let sender = push(&mut g, Value::Int(n.sender as i64));
        let receiver = push(&mut g, Value::Int(n.receiver as i64));
        let processed = push(&mut g, Value::Bool(n.processed));
        let created = push(&mut g, Value::Int(n.created as i64));
        let data = notification_data(&mut g, n);
        rows.push(keyval(
            &mut g,
            vec![
                (b"notificationID", id),
                (b"typeID", kind),
                (b"senderID", sender),
                (b"receiverID", receiver),
                (b"processed", processed),
                (b"created", created),
                (b"data", data),
            ],
        ));
    }
    g.root = push(&mut g, Value::List(rows));
    encode_legacy(&g, limits)?;
    Ok(g)
}

//! The notepad's `charMgr` calls (00669). The client gives the flat list of notes
//! its folders and settings through label prefixes, so the server only stores text.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    wire_rowset::{Cell, Column, rowset},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, exceptions::PublicError, rpc::ServiceRequest,
};
use crucysian_storage::{Error as StorageError, Storage};
use std::sync::Arc;

pub const NOTEPAD_METHODS: &[&str] = &[
    "GetOwnerNoteLabels",
    "GetOwnerNote",
    "AddOwnerNote",
    "EditOwnerNote",
    "RemoveOwnerNote",
];

pub struct NotepadService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
}
impl NotepadService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "notepad marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            limits,
        })
    }
    fn text(&self, g: &Graph, node: NodeId) -> Result<String> {
        crate::wire::client_text(g, node, &self.strings)
    }
    async fn serve(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> Result<ServiceReply> {
        ensure!(
            session.uses_storage(&self.storage),
            "notepad session authority mismatch"
        );
        let selected = session
            .selected_character()?
            .context("the notepad needs a selected character")?;
        let (account, character) = (selected.account_id, selected.character_id);
        let g = request.graph();
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(g.nodes.get(kwargs), Some(Value::Dict(fields)) if fields.is_empty()),
                "the notepad takes no keywords"
            );
        }
        let Some(Value::Tuple(args)) = g.nodes.get(request.args()) else {
            bail!("invalid notepad arguments");
        };
        let note_id = |node: NodeId| -> Result<u64> {
            Ok(u64::try_from(crate::bulk_service::integer(
                g.nodes.get(node).context("missing note ID")?,
            )?)?)
        };
        let (storage, limits) = (self.storage.clone(), self.limits);
        let job = match crate::bulk_service::ascii(g, request.method(), &self.strings)? {
            b"GetOwnerNoteLabels" if args.is_empty() => self.work.submit(move || -> Result<Graph> {
                let mut rows = Vec::new();
                for (id, label) in storage.owner_note_labels(account, character)? {
                    rows.push(vec![Cell::Int(i64::try_from(id)?), Cell::Text(label)]);
                }
                rowset(&[Column::Int(b"noteID"), Column::Text(b"label")], rows, limits)
            })?,
            b"GetOwnerNote" if args.len() == 1 => {
                let note = note_id(args[0])?;
                self.work.submit(move || -> Result<Graph> {
                    let mut rows = Vec::new();
                    if let Some(found) = storage.owner_note(account, character, note)? {
                        rows.push(vec![
                            Cell::Int(i64::try_from(found.note_id)?),
                            Cell::Text(found.label),
                            Cell::Text(found.note),
                        ]);
                    }
                    rowset(
                        &[
                            Column::Int(b"noteID"),
                            Column::Text(b"label"),
                            Column::Text(b"note"),
                        ],
                        rows,
                        limits,
                    )
                })?
            }
            b"AddOwnerNote" if args.len() == 2 => {
                let (label, text) = (self.text(g, args[0])?, self.text(g, args[1])?);
                self.work.submit(move || -> Result<Graph> {
                    let created = storage.add_owner_note(account, character, label, text)?;
                    Ok(Graph {
                        root: 0,
                        nodes: vec![Value::Int(i64::try_from(created)?)],
                    })
                })?
            }
            b"EditOwnerNote" if matches!(args.len(), 2 | 3) => {
                let (note, label) = (note_id(args[0])?, self.text(g, args[1])?);
                let text = args.get(2).map(|node| self.text(g, *node)).transpose()?;
                self.work.submit(move || -> Result<Graph> {
                    storage.edit_owner_note(account, character, note, label, text)?;
                    Ok(none_graph())
                })?
            }
            b"RemoveOwnerNote" if args.len() == 1 => {
                let note = note_id(args[0])?;
                self.work.submit(move || -> Result<Graph> {
                    storage.remove_owner_note(account, character, note)?;
                    Ok(none_graph())
                })?
            }
            _ => bail!("unsupported notepad call"),
        };
        match job.await? {
            Ok(graph) => Ok(ServiceReply::graph(Arc::new(graph))),
            Err(error) => match error.downcast_ref::<StorageError>() {
                Some(StorageError::NotFound) => {
                    Ok(ServiceReply::public_error(PublicError::PermissionDenied))
                }
                Some(StorageError::Invalid(_)) => {
                    Ok(ServiceReply::public_error(PublicError::BadRequest))
                }
                _ => Err(error),
            },
        }
    }
}
fn none_graph() -> Graph {
    Graph {
        root: 0,
        nodes: vec![Value::None],
    }
}

impl ServiceHandler for NotepadService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("the notepad requires the reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(self.serve(session, request))
    }
}

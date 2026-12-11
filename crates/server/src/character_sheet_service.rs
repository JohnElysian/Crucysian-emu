//! Owned selected-character home, clone and editable biography methods.
use crate::{
    blocking_work::BlockingWork,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Value, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::Storage;
use std::sync::Arc;
pub const CHARACTER_SHEET_METHODS: &[&str] = &[
    "GetHomeStation",
    "GetCloneTypeID",
    "GetCharacterDescription",
    "SetCharacterDescription",
    "GetNote",
    "SetNote",
];
pub struct CharacterSheetService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    types: Arc<InventoryTypeCatalog>,
}
impl CharacterSheetService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        types: Arc<InventoryTypeCatalog>,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings) && types.matches_storage(&storage)?,
            "character sheet authority mismatch"
        );
        let alpha = types.classify(u64::from(
            crucysian_storage::character_sheet::CLONE_GRADE_ALPHA,
        ))?;
        ensure!(
            alpha.group_id == 23,
            "target clone grade is not a clone type"
        );
        Ok(Self {
            storage,
            work,
            strings,
            types,
        })
    }
}
impl CharacterSheetService {
    fn handle<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "character sheet session authority mismatch"
            );
            let selected = session
                .selected_character()?
                .context("character sheet needs selected character")?;
            let graph = request.graph();
            let method = match graph.nodes.get(request.method()) {
                Some(Value::Unicode(s)) => s.as_bytes(),
                _ => resolve_bytes(graph, request.method(), &self.strings)?,
            };
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs),Some(Value::Dict(fields)) if fields.is_empty()),
                    "character sheet takes no keywords"
                );
            }
            let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
                anyhow::bail!("invalid character sheet arguments");
            };
            if method == b"GetNote" || method == b"SetNote" {
                let writing = method == b"SetNote";
                ensure!(
                    args.len() == if writing { 2 } else { 1 },
                    "invalid character note arguments"
                );
                let target = u64::try_from(crate::bulk_service::integer(
                    graph.nodes.get(args[0]).context("missing note subject")?,
                )?)?;
                let edit = if writing {
                    Some(match graph.nodes.get(args[1]) {
                        Some(Value::Unicode(value)) => value.clone(),
                        _ => std::str::from_utf8(resolve_bytes(graph, args[1], &self.strings)?)?
                            .to_owned(),
                    })
                } else {
                    None
                };
                let (storage, expected) = (self.storage.clone(), Arc::clone(&selected));
                let note = self
                    .work
                    .submit(move || {
                        storage.character_note(
                            expected.account_id,
                            expected.character_id,
                            expected.context_revision,
                            target,
                            edit,
                        )
                    })?
                    .await??;
                ensure!(
                    session
                        .selected_character()?
                        .is_some_and(|current| Arc::ptr_eq(&current, &selected)),
                    "character note selection ended"
                );
                return Ok(Arc::new(Graph {
                    root: 0,
                    nodes: vec![if writing {
                        Value::None
                    } else {
                        Value::Unicode(note)
                    }],
                }));
            }
            let description = match method {
                b"GetHomeStation" | b"GetCloneTypeID" => {
                    ensure!(args.is_empty(), "character sheet read takes no arguments");
                    None
                }
                b"GetCharacterDescription" => {
                    ensure!(
                        args.len() == 1
                            && crate::bulk_service::integer(
                                graph
                                    .nodes
                                    .get(args[0])
                                    .context("missing biography character")?
                            )? == i64::try_from(selected.character_id)?,
                        "biography lookup requires owned selected character"
                    );
                    None
                }
                b"SetCharacterDescription" => {
                    ensure!(args.len() == 1, "biography save takes one argument");
                    Some(match graph.nodes.get(args[0]) {
                        Some(Value::Unicode(value)) => value.clone(),
                        _ => std::str::from_utf8(resolve_bytes(graph, args[0], &self.strings)?)?
                            .to_owned(),
                    })
                }
                _ => anyhow::bail!("unsupported character sheet method"),
            };
            let (storage, types, expected) = (
                self.storage.clone(),
                Arc::clone(&self.types),
                Arc::clone(&selected),
            );
            let method = method.to_owned();
            let value = self
                .work
                .submit(move || -> Result<Value> {
                    if let Some(description) = description {
                        storage.set_character_biography(
                            expected.account_id,
                            expected.character_id,
                            expected.context_revision,
                            description,
                        )?;
                        return Ok(Value::None);
                    }
                    let snapshot = storage.character_sheet_snapshot(
                        expected.account_id,
                        expected.character_id,
                        expected.context_revision,
                    )?;
                    ensure!(
                        same_inventory_context(&expected, &snapshot.profile),
                        "character sheet context changed"
                    );
                    ensure!(
                        types.classify(u64::from(snapshot.clone_type_id))?.group_id == 23,
                        "medical clone no longer resolves"
                    );
                    Ok(match method.as_slice() {
                        b"GetHomeStation" => Value::Int(i64::try_from(snapshot.home_station_id)?),
                        b"GetCloneTypeID" => Value::Int(i64::from(snapshot.clone_type_id)),
                        b"GetCharacterDescription" => Value::Unicode(snapshot.biography),
                        _ => anyhow::bail!("unsupported character sheet result"),
                    })
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|current| Arc::ptr_eq(&current, &selected)),
                "character sheet selection ended"
            );
            Ok(Arc::new(Graph {
                root: 0,
                nodes: vec![value],
            }))
        })
    }
}
impl ServiceHandler for CharacterSheetService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            let method =
                crate::bulk_service::ascii(request.graph(), request.method(), &self.strings)?;
            ensure!(
                !matches!(method, b"GetNote" | b"SetNote"),
                "private notes require selected reply lifecycle"
            );
            self.handle(session, request).await
        })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let method =
                crate::bulk_service::ascii(request.graph(), request.method(), &self.strings)?;
            if !matches!(method, b"GetNote" | b"SetNote") {
                return Ok(ServiceReply::graph(self.handle(session, request).await?));
            }
            ensure!(
                session.uses_storage(&self.storage),
                "private note authority mismatch"
            );
            let expected = session
                .selected_character()?
                .context("private note requires selection")?;
            let storage = self.storage.clone();
            let captured = Arc::clone(&expected);
            let guard = self
                .work
                .submit(move || -> Result<_> {
                    let (current, guard) = storage.reserve_character_publication(
                        captured.account_id,
                        captured.character_id,
                    )?;
                    ensure!(
                        same_inventory_context(&captured, &current),
                        "private note selected context changed"
                    );
                    Ok(guard)
                })?
                .await??;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|current| Arc::ptr_eq(&current, &expected)),
                "private note selection ended before dispatch"
            );
            let graph = self.handle(session, request).await?;
            ensure!(
                session
                    .selected_character()?
                    .is_some_and(|current| Arc::ptr_eq(&current, &expected)),
                "private note selection ended before reply"
            );
            Ok(ServiceReply::guarded_graph(graph, guard))
        })
    }
}

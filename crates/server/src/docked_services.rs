//! Real persisted tutorial opt-out and injected live station presence.
//! Empty tutorial catalogs are emitted only for the explicit durable disabled
//! policy; guest rows always come from an authenticated live-presence authority.
use crate::{
    blocking_work::BlockingWork,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy, pack_dbrow_literals, resolve_bytes,
    rpc::ServiceRequest,
};
use crucysian_storage::{
    Storage,
    character_services::{CharacterTutorialState, TutorialCatalogState},
};
use std::{collections::BTreeSet, sync::Arc};

pub const TUTORIAL_METHODS: &[&str] = &["GetCharacterTutorialState", "GetTutorialsAndConnections"];
pub const STATION_GUEST_METHODS: &[&str] = &["GetGuests"];

pub struct TutorialService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    catalog: Arc<Graph>,
}
impl TutorialService {
    /// Blocking preparation. The immutable reply is derived from the actual
    /// initialized server catalog policy, never from absent character history.
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "tutorial marshal table mismatch"
        );
        let catalog = Arc::new(disabled_catalog(storage.tutorial_catalog_state()?, limits)?);
        Ok(Self {
            storage,
            work,
            strings,
            limits,
            catalog,
        })
    }
}
impl ServiceHandler for TutorialService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "tutorial session authority mismatch"
            );
            let method = no_arguments(request, &self.strings)?;
            match method {
                b"GetTutorialsAndConnections" => Ok(Arc::clone(&self.catalog)),
                b"GetCharacterTutorialState" => {
                    let selected = session
                        .selected_character()?
                        .context("tutorial state requires a selected character")?;
                    ensure!(
                        selected.account_id == session.account().id,
                        "tutorial selected account mismatch"
                    );
                    let storage = self.storage.clone();
                    let retained = Arc::clone(&selected);
                    let limits = self.limits;
                    let graph = self
                        .work
                        .submit(move || -> Result<Graph> {
                            let state = storage.character_tutorial_state_docked(
                                retained.account_id,
                                retained.character_id,
                                retained.context_revision,
                            )?;
                            tutorial_state(&state, limits)
                        })?
                        .await??;
                    let current = session
                        .selected_character()?
                        .context("tutorial selection ended")?;
                    ensure!(
                        Arc::ptr_eq(&selected, &current),
                        "tutorial selection changed during preparation"
                    );
                    Ok(Arc::new(graph))
                }
                _ => anyhow::bail!("unsupported tutorial method"),
            }
        })
    }
}
fn disabled_catalog(state: TutorialCatalogState, limits: Limits) -> Result<Graph> {
    let TutorialCatalogState::DisabledNoTutorialsOffered { policy_version } = state;
    ensure!(policy_version == 1, "unsupported tutorial catalog policy");
    let mut graph = Graph {
        root: 0,
        nodes: vec![],
    };
    let tutorials = rows(
        &mut graph,
        &[b"tutorialID", b"categoryID", b"tutorialNameID"],
        &[],
        limits,
    )?;
    let connections = rows(
        &mut graph,
        &[b"tutorialID", b"raceID", b"nextTutorialID"],
        &[],
        limits,
    )?;
    graph.root = push(&mut graph, Value::Tuple(vec![tutorials, connections]));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
fn tutorial_state(state: &CharacterTutorialState, limits: Limits) -> Result<Graph> {
    ensure!(
        state.policy_version == 1
            && state.disabled
            && !state.events.is_empty()
            && state.events.len() <= 4096
            && state.events.len() <= limits.container_items,
        "tutorial opt-out authority incomplete"
    );
    let mut values = Vec::with_capacity(state.events.len());
    for event in &state.events {
        ensure!(
            event.event_id > 0
                && event.occurred_filetime > 0
                && event.event_type_id == 158
                && event.tutorial_id.is_none()
                && event.page_id.is_none(),
            "unsupported persisted tutorial event"
        );
        values.push(vec![Some(i64::from(event.event_type_id)), None, None]);
    }
    let mut graph = Graph {
        root: 0,
        nodes: vec![],
    };
    graph.root = rows(
        &mut graph,
        &[b"eventTypeID", b"tutorialID", b"pageID"],
        &values,
        limits,
    )?;
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

/// Caller identity and selected context for the root's live registry query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StationGuestRequest {
    pub account_id: u64,
    pub session_id: u64,
    pub client_id: u64,
    pub character_id: u64,
    pub station_id: u64,
    pub context_revision: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StationGuest {
    pub character_id: u64,
    pub corporation_id: u64,
    pub alliance_id: Option<u64>,
    pub war_faction_id: Option<u64>,
}
/// The hold fences the exact station snapshot until its reply is written.
pub struct StationGuestSnapshot {
    pub guests: Vec<StationGuest>,
    pub hold: Arc<dyn Send + Sync>,
}
/// The implementation must return the live selected population of this exact
/// station, joined to canonical membership/affiliation in the same authority.
/// Missing initialization or stale caller identity is an error, not empty guests.
pub trait StationGuestSource: Send + Sync + 'static {
    fn uses_storage(&self, storage: &Storage) -> Result<bool>;
    fn guests(&self, requester: StationGuestRequest) -> Result<StationGuestSnapshot>;
    /// What a read refused as busy (a relocation at the station) waits on.
    fn presence_changes(&self) -> Option<Arc<crate::character_control::StationPresenceChanges>> {
        None
    }
}
pub struct StationGuestService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    source: Arc<dyn StationGuestSource>,
    limits: Limits,
    max_guests: usize,
}
impl StationGuestService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        source: Arc<dyn StationGuestSource>,
        limits: Limits,
        max_guests: usize,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "station guest marshal table mismatch"
        );
        ensure!(
            source.uses_storage(&storage)?,
            "station guest source authority mismatch"
        );
        ensure!(
            max_guests > 0 && max_guests <= limits.container_items,
            "invalid station guest limit"
        );
        Ok(Self {
            storage,
            work,
            strings,
            source,
            limits,
            max_guests,
        })
    }
}
impl ServiceHandler for StationGuestService {
    fn call<'a>(
        &'a self,
        _session: &'a LoginSession,
        _request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async { anyhow::bail!("station guests require reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "station guest session authority mismatch"
            );
            ensure!(
                no_arguments(request, &self.strings)? == b"GetGuests",
                "unsupported station guest method"
            );
            let selected = session
                .selected_character()?
                .context("station guests require a selected character")?;
            ensure!(
                selected.account_id == session.account().id,
                "station guest account mismatch"
            );
            let requester = StationGuestRequest {
                account_id: session.account().id,
                session_id: session.session_id(),
                client_id: session.client_id(),
                character_id: selected.character_id,
                station_id: selected.docked_station()?,
                context_revision: selected.context_revision,
            };
            let changes = self.source.presence_changes();
            let (graph, hold) = loop {
            let revision = changes.as_ref().map(|changes| changes.revision());
            let retained = Arc::clone(&selected);
            let storage = self.storage.clone();
            let source = Arc::clone(&self.source);
            let limits = self.limits;
            let max_guests = self.max_guests;
            let result = self
                .work
                .submit(move || -> Result<_> {
                    ensure!(
                        source.uses_storage(&storage)?,
                        "station guest source authority changed"
                    );
                    // Acquire the station read lease before consulting mutable
                    // character state, so a concurrent relocation returns Busy.
                    let snapshot = source.guests(requester)?;
                    let fresh = storage
                        .character_state_snapshot(requester.account_id, requester.character_id)?;
                    ensure!(
                        same_inventory_context(&retained, &fresh)
                            && !fresh.delete_prepare_time.is_some_and(|time| time > 0),
                        "station guest caller context changed"
                    );
                    let graph = guest_rows(requester, snapshot.guests, max_guests, limits)?;
                    Ok((graph, snapshot.hold))
                })?
                .await?;
            match result {
                Ok(value) => break value,
                Err(error)
                    if error
                        .downcast_ref::<crate::character_control::StationPresenceBusy>()
                        .is_some() =>
                {
                    // A pilot is being moved into or out of this station: read the
                    // guests the moment that finishes (the call deadline bounds it).
                    match (&changes, revision) {
                        (Some(changes), Some(revision)) => changes.wait(revision).await,
                        _ => {
                            return Ok(ServiceReply::public_error(
                                crucysian_protocol::exceptions::PublicError::Busy,
                            ));
                        }
                    }
                }
                Err(error)
                    if error
                        .downcast_ref::<crate::character_control::StationPresenceUnavailable>()
                        .is_some() =>
                {
                    return Ok(ServiceReply::public_error(
                        crucysian_protocol::exceptions::PublicError::Unavailable,
                    ));
                }
                Err(error) => return Err(error),
            }
            };
            let current = session
                .selected_character()?
                .context("station guest selection ended")?;
            ensure!(
                Arc::ptr_eq(&selected, &current),
                "station guest selection changed during preparation"
            );
            let mut reply = ServiceReply::graph(Arc::new(graph));
            reply._hold = Some(hold);
            Ok(reply)
        })
    }
}
fn guest_rows(
    requester: StationGuestRequest,
    mut guests: Vec<StationGuest>,
    max: usize,
    limits: Limits,
) -> Result<Graph> {
    ensure!(
        guests.len() <= max && guests.len() <= limits.container_items,
        "station guest population exceeds bounds"
    );
    ensure!(
        guests
            .iter()
            .any(|guest| guest.character_id == requester.character_id),
        "selected caller absent from live station presence"
    );
    guests.sort_unstable_by_key(|guest| guest.character_id);
    let mut graph = Graph {
        root: 0,
        nodes: vec![],
    };
    let mut entries = Vec::with_capacity(guests.len());
    let mut seen = BTreeSet::new();
    for guest in guests {
        ensure!(
            seen.insert(guest.character_id),
            "duplicate live station guest"
        );
        let mut fields = Vec::with_capacity(4);
        for id in [
            Some(guest.character_id),
            Some(guest.corporation_id),
            guest.alliance_id,
            guest.war_faction_id,
        ] {
            let value = match id {
                Some(value) => {
                    ensure!(value > 0, "zero live station guest identity");
                    Value::Int(i64::try_from(value)?)
                }
                None => Value::None,
            };
            fields.push(push(&mut graph, value));
        }
        entries.push(push(&mut graph, Value::Tuple(fields)));
    }
    graph.root = push(&mut graph, Value::List(entries));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

fn no_arguments<'a>(request: &'a ServiceRequest, strings: &'a [Vec<u8>]) -> Result<&'a [u8]> {
    let graph = request.graph();
    ensure!(
        matches!(graph.nodes.get(request.args()),Some(Value::Tuple(args)) if args.is_empty()),
        "docked read takes no arguments"
    );
    if let Some(kwargs) = request.kwargs() {
        ensure!(
            matches!(graph.nodes.get(kwargs),Some(Value::Dict(args)) if args.is_empty()),
            "docked read takes no keywords"
        );
    }
    Ok(match graph.nodes.get(request.method()) {
        Some(Value::Unicode(text)) => text.as_bytes(),
        _ => resolve_bytes(graph, request.method(), strings)?,
    })
}
use crucysian_protocol::push;
/// Explicit I8, nullable integer CRowset policy for the observed Index/Filter and
/// attribute consumers. It is not a recovered complete historical descriptor.
fn rows(
    graph: &mut Graph,
    columns: &[&[u8]],
    values: &[Vec<Option<i64>>],
    limits: Limits,
) -> Result<NodeId> {
    ensure!(
        columns.len() <= limits.container_items
            && values.len() <= limits.container_items
            && columns
                .len()
                .checked_mul(3)
                .and_then(|n| n.checked_add(values.len()))
                .and_then(|n| n.checked_add(graph.nodes.len()))
                .and_then(|n| n.checked_add(12))
                .is_some_and(|n| n <= limits.nodes),
        "docked rowset budget"
    );
    let class = push(graph, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut fields = Vec::with_capacity(columns.len());
    for name in columns {
        let name = push(graph, Value::Bytes(name.to_vec()));
        let kind = push(graph, Value::Int(20));
        fields.push(push(graph, Value::Tuple(vec![name, kind])));
    }
    let fields = push(graph, Value::Tuple(fields));
    let args = push(graph, Value::Tuple(vec![fields]));
    let ctor = push(graph, Value::Tuple(vec![class, args]));
    let descriptor = push(
        graph,
        Value::Reduce {
            data: ctor,
            list: vec![],
            dict: vec![],
        },
    );
    let class = push(graph, Value::Global(b"dbutil.CRowset".to_vec()));
    let class = push(graph, Value::Tuple(vec![class]));
    let key = push(graph, Value::Bytes(b"header".to_vec()));
    let header = push(graph, Value::Dict(vec![(key, descriptor)]));
    let data = push(graph, Value::Tuple(vec![class, header]));
    let mut list = Vec::with_capacity(values.len());
    let fixed = columns
        .len()
        .checked_mul(8)
        .context("docked row width overflow")?;
    for row in values {
        ensure!(row.len() == columns.len(), "docked row width mismatch");
        let mut raw = vec![0; fixed + columns.len().div_ceil(8)];
        for (index, value) in row.iter().enumerate() {
            if let Some(value) = value {
                raw[index * 8..index * 8 + 8].copy_from_slice(&value.to_le_bytes());
            } else {
                raw[fixed + index / 8] |= 1 << (index % 8);
            }
        }
        let packed = pack_dbrow_literals(&raw, limits.bytes)?;
        list.push(push(
            graph,
            Value::DbRow {
                descriptor,
                packed,
                objects: vec![],
            },
        ));
    }
    Ok(push(
        graph,
        Value::NewObj {
            data,
            list,
            dict: vec![],
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        character_service::tests::{account_service, authenticate, command, fixture, request},
        service_registry::ReplyCommit,
    };
    use crucysian_protocol::{DbCell, dbrow_cells, dbrow_schema, decode};
    use crucysian_storage::character_services::TutorialEvent;
    use rusqlite::Connection;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    fn rowset_header(graph: &Graph, id: NodeId) -> Result<(Vec<String>, usize)> {
        let Value::NewObj { data, list, .. } = &graph.nodes[id] else {
            anyhow::bail!("expected CRowset")
        };
        let Value::Tuple(state) = &graph.nodes[*data] else {
            anyhow::bail!("rowset ctor")
        };
        let Value::Dict(header) = &graph.nodes[state[1]] else {
            anyhow::bail!("rowset header")
        };
        let columns = dbrow_schema(graph, header[0].1)?
            .into_iter()
            .map(|column| Ok(std::str::from_utf8(resolve_bytes(graph, column.name, &[])?)?.into()))
            .collect::<Result<Vec<_>>>()?;
        Ok((columns, list.len()))
    }
    fn roundtrip(graph: &Graph) -> Result<Graph> {
        Ok(decode(
            &encode_legacy(graph, Limits::default())?,
            Limits::default(),
        )?)
    }
    #[test]
    fn disabled_catalog_and_actual_opt_out_rows_keep_target_index_filter_and_null_contracts()
    -> Result<()> {
        let fixture = fixture()?;
        let graph = roundtrip(&disabled_catalog(
            fixture.storage.tutorial_catalog_state()?,
            Limits::default(),
        )?)?;
        let Value::Tuple(catalogs) = &graph.nodes[graph.root] else {
            anyhow::bail!("two-tuple")
        };
        assert_eq!(catalogs.len(), 2);
        assert_eq!(
            rowset_header(&graph, catalogs[0])?,
            (
                vec![
                    "tutorialID".into(),
                    "categoryID".into(),
                    "tutorialNameID".into()
                ],
                0
            )
        );
        assert_eq!(
            rowset_header(&graph, catalogs[1])?,
            (
                vec![
                    "tutorialID".into(),
                    "raceID".into(),
                    "nextTutorialID".into()
                ],
                0
            )
        );
        let persisted = fixture
            .storage
            .character_tutorial_state(fixture.account, fixture.character)?;
        let graph = roundtrip(&tutorial_state(&persisted, Limits::default())?)?;
        let Value::NewObj { list, .. } = &graph.nodes[graph.root] else {
            anyhow::bail!("state CRowset")
        };
        assert_eq!(list.len(), 1);
        assert_eq!(
            dbrow_cells(&graph, list[0])?.1,
            vec![DbCell::Signed(158), DbCell::Null, DbCell::Null]
        );
        let no_history = CharacterTutorialState {
            policy_version: 1,
            disabled: true,
            events: vec![],
        };
        assert!(tutorial_state(&no_history, Limits::default()).is_err());
        let manufactured_completion = CharacterTutorialState {
            policy_version: 1,
            disabled: true,
            events: vec![TutorialEvent {
                event_id: 1,
                event_type_id: 158,
                tutorial_id: Some(1),
                page_id: None,
                occurred_filetime: 1,
            }],
        };
        assert!(tutorial_state(&manufactured_completion, Limits::default()).is_err());
        assert!(
            disabled_catalog(
                fixture.storage.tutorial_catalog_state()?,
                Limits {
                    nodes: 20,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        fixture.storage.shutdown()?;
        Ok(())
    }
    #[tokio::test(flavor = "current_thread")]
    async fn tutorial_handler_requires_real_selected_history_and_same_transaction_context()
    -> Result<()> {
        let fixture = fixture()?;
        let (accounts, host) = account_service(&fixture.storage)?;
        let session = authenticate(&host, "first").await?;
        let handler = TutorialService {
            storage: fixture.storage.clone(),
            work: BlockingWork::new(2)?,
            strings: Arc::from([]),
            limits: Limits::default(),
            catalog: Arc::new(disabled_catalog(
                fixture.storage.tutorial_catalog_state()?,
                Limits::default(),
            )?),
        };
        let state = request("GetCharacterTutorialState", vec![], false)?;
        assert!(handler.call(&session, &state).await.is_err());
        handler
            .call(
                &session,
                &request("GetTutorialsAndConnections", vec![], false)?,
            )
            .await?;
        let pending = session.character_control().reserve(fixture.character)?;
        Box::new(pending).commit();
        let output = handler.call(&session, &state).await?;
        assert_eq!(rowset_header(&output, output.root)?.1, 1);
        assert!(
            handler
                .call(
                    &session,
                    &request("GetCharacterTutorialState", vec![Value::Int(1)], false)?
                )
                .await
                .is_err()
        );
        let selected = session.selected_character()?.unwrap();
        assert!(
            fixture
                .storage
                .character_tutorial_state_docked(
                    fixture.account,
                    fixture.character,
                    selected.context_revision + 1
                )
                .is_err()
        );
        // The native host holds the selection fence until attachment finishes,
        // and the writer then releases it asynchronously.
        session
            .character_control()
            .finish_selection_attachment(&selected)?;
        fixture.storage.flush()?;
        let conn = Connection::open(&fixture.path)?;
        crucysian_storage::character_publication::register_unfenced(&conn)?;
        conn.execute(
            "DELETE FROM character_tutorial_events WHERE character_id=?1",
            [fixture.character as i64],
        )?;
        assert!(
            handler.call(&session, &state).await.is_err(),
            "absent opt-out cannot become an empty success"
        );
        drop(handler);
        drop(session);
        drop(host);
        accounts.shutdown().await?;
        fixture.storage.shutdown()?;
        Ok(())
    }

    struct Presence {
        storage: Storage,
        rows: Vec<StationGuest>,
        last: Mutex<Option<StationGuestRequest>>,
        fail: AtomicBool,
        busy: AtomicBool,
        holds_dropped: Arc<AtomicUsize>,
    }
    struct PresenceHold(Arc<AtomicUsize>);
    impl Drop for PresenceHold {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }
    impl StationGuestSource for Presence {
        fn uses_storage(&self, storage: &Storage) -> Result<bool> {
            Ok(self.storage.same_authority(storage))
        }
        fn guests(&self, request: StationGuestRequest) -> Result<StationGuestSnapshot> {
            if self.busy.load(Ordering::Acquire) {
                return Err(crate::character_control::StationPresenceBusy.into());
            }
            ensure!(
                !self.fail.load(Ordering::Acquire),
                "live presence unavailable"
            );
            *self.last.lock().unwrap() = Some(request);
            Ok(StationGuestSnapshot {
                guests: self.rows.clone(),
                hold: Arc::new(PresenceHold(Arc::clone(&self.holds_dropped))),
            })
        }
    }
    #[tokio::test(flavor = "current_thread")]
    async fn station_guests_are_live_four_tuples_with_exact_caller_context_and_no_empty_failure_facade()
    -> Result<()> {
        let fixture = fixture()?;
        let (accounts, host) = account_service(&fixture.storage)?;
        let first = authenticate(&host, "first").await?;
        let second = authenticate(&host, "second").await?;
        let second_id = fixture
            .storage
            .create_character_transaction(command(
                second.account().id,
                "Second Pilot",
                Arc::clone(&fixture.manifest),
            ))?
            .character_id;
        Box::new(first.character_control().reserve(fixture.character)?).commit();
        Box::new(second.character_control().reserve(second_id)?).commit();
        let presence = Arc::new(Presence {
            storage: fixture.storage.clone(),
            rows: vec![
                StationGuest {
                    character_id: fixture.character,
                    corporation_id: 5,
                    alliance_id: None,
                    war_faction_id: None,
                },
                StationGuest {
                    character_id: second_id,
                    corporation_id: 5,
                    alliance_id: None,
                    war_faction_id: None,
                },
            ],
            last: Mutex::new(None),
            fail: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            holds_dropped: Arc::new(AtomicUsize::new(0)),
        });
        let handler = StationGuestService {
            storage: fixture.storage.clone(),
            work: BlockingWork::new(2)?,
            strings: Arc::from([]),
            source: presence.clone(),
            limits: Limits::default(),
            max_guests: 4,
        };
        let query = request("GetGuests", vec![], false)?;
        let reply = handler.call_reply(&first, &query).await?;
        let crate::service_registry::ReplyBody::Graph(graph) = &reply.body else {
            anyhow::bail!("expected guest reply")
        };
        let graph = roundtrip(&graph)?;
        let Value::List(guests) = &graph.nodes[graph.root] else {
            anyhow::bail!("guest list")
        };
        assert_eq!(guests.len(), 2);
        for guest in guests {
            let Value::Tuple(fields) = &graph.nodes[*guest] else {
                anyhow::bail!("guest tuple")
            };
            assert_eq!(fields.len(), 4);
            assert_eq!(graph.nodes[fields[1]], Value::Int(5));
            assert_eq!(graph.nodes[fields[2]], Value::None);
            assert_eq!(graph.nodes[fields[3]], Value::None);
        }
        let selected = first.selected_character()?.unwrap();
        let expected = StationGuestRequest {
            account_id: first.account().id,
            session_id: first.session_id(),
            client_id: first.client_id(),
            character_id: fixture.character,
            station_id: 6,
            context_revision: selected.context_revision,
        };
        assert_eq!(*presence.last.lock().unwrap(), Some(expected));
        assert!(guest_rows(expected, vec![], 4, Limits::default()).is_err());
        assert!(
            guest_rows(
                expected,
                vec![presence.rows[0], presence.rows[0]],
                4,
                Limits::default()
            )
            .is_err()
        );
        assert!(guest_rows(expected, presence.rows.clone(), 1, Limits::default()).is_err());
        assert_eq!(presence.holds_dropped.load(Ordering::Acquire), 0);
        drop(reply);
        assert_eq!(presence.holds_dropped.load(Ordering::Acquire), 1);
        presence.busy.store(true, Ordering::Release);
        let busy = handler.call_reply(&first, &query).await?;
        assert!(matches!(
            busy.body,
            crate::service_registry::ReplyBody::PublicError(
                crucysian_protocol::exceptions::PublicError::Busy
            )
        ));
        presence.busy.store(false, Ordering::Release);
        presence.fail.store(true, Ordering::Release);
        assert!(handler.call_reply(&first, &query).await.is_err());
        assert!(
            handler
                .call_reply(&first, &request("GetGuests", vec![], true)?)
                .await
                .is_err()
        );
        drop(handler);
        drop(presence);
        drop(first);
        drop(second);
        drop(host);
        accounts.shutdown().await?;
        fixture.storage.shutdown()?;
        Ok(())
    }
}

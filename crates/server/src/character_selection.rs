//! Account-owned character selection and advisory name validation.
//!
//! The three-column descriptor is this server's explicit compatibility policy,
//! based on fields consumed by the build 360229 client. It is not a claim to
//! reproduce the historical server's complete descriptor. Character details,
//! creation, deletion execution, and native interoperability remain separate.
use crate::{
    blocking_work::BlockingWork,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::{
    character_names::character_name_policy_error, simulation_clock::SimulationClock, skills::SkillRules,
};
use crucysian_protocol::{Graph, Value, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::{SelectionCharacter, Storage};
use std::sync::Arc;

/// Uses the authenticated account and a shared bounded blocking-work gate.
/// The marshal string table must already be verified for the selected client.
pub struct CharacterService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    biomass_delay_seconds: u64,
    training: Option<(Arc<SkillRules>, Arc<SimulationClock>)>,
}
/// Backward-compatible name for existing registry compositions.
pub type CharacterSelectionHandler = CharacterService;
/// The client only displays whatever time the server returns, so the build holds
/// no evidence of this figure. Eight hours is the remembered live value.
const DEFAULT_BIOMASS_DELAY_SECONDS: u64 = 8 * 3600;
/// Development mode's wait, short enough to exercise deletion.
pub const DEVELOPMENT_BIOMASS_DELAY_SECONDS: u64 = 60;
const FILETIME_PER_SECOND: u64 = crucysian_domain::clock::FILETIME_SECOND;
pub const CHARACTER_SELECTION_METHODS: &[&str] = &[
    "GetCharactersToSelect",
    "ValidateNameEx",
    "IsUserReceivingCharacter",
    "PrepareCharacterForDelete",
    "CancelCharacterDeletePrepare",
    "DeleteCharacter",
];
impl CharacterService {
    pub fn new(storage: Storage, work: BlockingWork, strings: Arc<[Vec<u8>]>) -> Result<Self> {
        ensure!(
            strings.len() == 195,
            "expected verified client marshal string table"
        );
        Ok(Self {
            storage,
            work,
            strings,
            biomass_delay_seconds: DEFAULT_BIOMASS_DELAY_SECONDS,
            training: None,
        })
    }
    pub(crate) fn with_training(mut self, rules: Arc<SkillRules>, clock: Arc<SimulationClock>) -> Self {
        self.training = Some((rules, clock));
        self
    }
    /// A development server shortens the wait so termination can be exercised.
    pub fn with_biomass_delay(mut self, seconds: u64) -> Self {
        self.biomass_delay_seconds = seconds;
        self
    }
}
fn none_result() -> Arc<Graph> {
    Arc::new(Graph {
        root: 0,
        nodes: vec![Value::None],
    })
}
fn int_result(value: i64) -> Arc<Graph> {
    Arc::new(Graph {
        root: 0,
        nodes: vec![Value::Int(value)],
    })
}
impl ServiceHandler for CharacterService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "session belongs to a different authority"
            );
            let graph = request.graph();
            let method = match graph.nodes.get(request.method()) {
                Some(Value::Unicode(value)) => value.as_bytes(),
                _ => resolve_bytes(graph, request.method(), &self.strings)?,
            };
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs), Some(Value::Dict(entries)) if entries.is_empty()),
                    "selection takes no keyword arguments"
                );
            }
            let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
                anyhow::bail!("invalid character service arguments");
            };
            match method {
                b"GetCharactersToSelect" => {
                    ensure!(args.is_empty(), "selection takes no positional arguments");
                    let storage = self.storage.clone();
                    let account_id = session.account().id;
                    let graph = self
                        .work
                        .submit(move || {
                            let characters = storage.characters_for_selection(account_id)?;
                            selection_rowset(&characters)
                        })?
                        .await??;
                    Ok(Arc::new(graph))
                }
                b"ValidateNameEx" => {
                    ensure!(args.len() == 1, "name validation takes one argument");
                    // Names are stored composed, in any script.
                    let name = crucysian_domain::text::composed(&crate::wire::client_text(
                        graph,
                        args[0],
                        &self.strings,
                    )?);
                    let name = name.as_str();
                    if let Some(code) = character_name_policy_error(name) {
                        return Ok(int_result(code.client_code()));
                    }
                    let storage = self.storage.clone();
                    let name = name.to_owned();
                    let exists = self
                        .work
                        .submit(move || storage.character_name_exists(name))?
                        .await??;
                    Ok(int_result(if exists { -101 } else { 1 }))
                }
                // Character transfers do not exist here, so none can be arriving.
                b"IsUserReceivingCharacter" => {
                    ensure!(args.is_empty(), "receiving check takes no arguments");
                    Ok(Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Bool(false)],
                    }))
                }
                b"PrepareCharacterForDelete"
                | b"CancelCharacterDeletePrepare"
                | b"DeleteCharacter" => {
                    ensure!(args.len() == 1, "character deletion takes one identity");
                    let character = u64::try_from(crate::bulk_service::integer(
                        graph.nodes.get(args[0]).context("missing character identity")?,
                    )?)?;
                    ensure!(
                        session.selected_character()?.is_none(),
                        "character deletion runs from character selection"
                    );
                    let storage = self.storage.clone();
                    let account = session.account().id;
                    let now = crucysian_domain::clock::filetime_now()?;
                    let delay = self.biomass_delay_seconds.saturating_mul(FILETIME_PER_SECOND);
                    let training = self.training.clone();
                    let method = method.to_vec();
                    self.work
                        .submit(move || -> Result<Arc<Graph>> {
                            Ok(match method.as_slice() {
                                b"PrepareCharacterForDelete" => {
                                    let ready = storage.prepare_character_termination(
                                        account,
                                        character,
                                        now.saturating_add(delay),
                                    )?;
                                    int_result(i64::try_from(ready)?)
                                }
                                b"CancelCharacterDeletePrepare" => {
                                    storage.cancel_character_termination(account, character)?;
                                    none_result()
                                }
                                _ => {
                                    let training = match training {
                                        Some((rules, clock)) => Some((rules, clock.now()?)),
                                        None => None,
                                    };
                                    storage.terminate_character(account, character, now, training)?;
                                    none_result()
                                }
                            })
                        })?
                        .await?
                }
                _ => anyhow::bail!("unsupported character service method"),
            }
        })
    }
}

/// Construct a `dbutil.CRowset`; the caller must obtain the entire account's
/// bounded result from authoritative storage before invoking this function.
fn selection_rowset(characters: &[SelectionCharacter]) -> Result<Graph> {
    ensure!(characters.len() <= 3, "too many selection characters");
    let mut nodes = vec![
        Value::Global(b"blue.DBRowDescriptor".to_vec()), // 0
        Value::Bytes(b"characterID".to_vec()),
        Value::Int(20), // I8
        Value::Tuple(vec![1, 2]),
        Value::Bytes(b"characterName".to_vec()),
        Value::Int(130), // WSTR
        Value::Tuple(vec![4, 5]),
        Value::Bytes(b"deletePrepareDateTime".to_vec()),
        Value::Int(64), // FILETIME
        Value::Tuple(vec![7, 8]),
        Value::Tuple(vec![3, 6, 9]),
        Value::Tuple(vec![10]),
        Value::Tuple(vec![0, 11]),
        Value::Reduce {
            data: 12,
            list: vec![],
            dict: vec![],
        }, // 13
        Value::Global(b"dbutil.CRowset".to_vec()),
        Value::Tuple(vec![14]),
        Value::Bytes(b"header".to_vec()),
        Value::Dict(vec![(16, 13)]),
        Value::Tuple(vec![15, 17]),
    ];
    let mut row_ids = Vec::with_capacity(characters.len());
    for character in characters {
        let id = i64::try_from(character.id)?;
        ensure!(
            id > 0 && !character.name.is_empty() && character.name.len() <= 1024,
            "invalid selection character"
        );
        let mut raw = [0u8; 17];
        raw[..8].copy_from_slice(&id.to_le_bytes());
        if let Some(time) = character.delete_prepare_time {
            ensure!(time <= i64::MAX as u64, "invalid deletion timestamp");
            raw[8..16].copy_from_slice(&time.to_le_bytes());
        } else {
            raw[16] = 1 << 2;
        }
        // DBRow's zero/literal RLE: two eight-byte literal runs followed by
        // one literal byte. This fixed layout avoids any lossy conversion.
        let packed = crucysian_protocol::pack_dbrow_literals(&raw, 19)?;
        let name = nodes.len();
        nodes.push(Value::Unicode(character.name.clone()));
        row_ids.push(nodes.len());
        nodes.push(Value::DbRow {
            descriptor: 13,
            packed,
            objects: vec![name],
        });
    }
    let root = nodes.len();
    nodes.push(Value::NewObj {
        data: 18,
        list: row_ids,
        dict: vec![],
    });
    Ok(Graph { root, nodes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        account_service::{AccountLimits, AccountPolicy, AccountService},
        gps::{AccountRequest, PasswordEvidence},
        login::{LoginHost, LoginRegistry},
        transport::HandshakeHost,
    };
    use crucysian_protocol::{
        DbCell, Limits, dbrow_cells, dbrow_schema, decode, encode_legacy, resolve_bytes,
    };
    use zeroize::Zeroizing;

    fn request(method: &str, arguments: Vec<usize>) -> Result<ServiceRequest> {
        use crucysian_protocol::rpc::build_service_request_payload;
        let base = Graph {
            root: 0,
            nodes: vec![
                Value::Bytes(method.as_bytes().to_vec()),
                Value::Tuple(arguments),
                Value::Int(1),
            ],
        };
        let overlay = build_service_request_payload(&base, 0, 1, None, &[], Limits::default())?;
        let mut outer = base;
        outer.nodes.extend(overlay.nodes);
        outer.root = overlay.root;
        Ok(ServiceRequest::decode(
            &outer,
            outer.root,
            &[],
            Limits::default(),
        )?)
    }

    fn name_request(value: Value) -> Result<ServiceRequest> {
        use crucysian_protocol::rpc::build_service_request_payload;
        let base = Graph {
            root: 0,
            nodes: vec![
                Value::Bytes(b"ValidateNameEx".to_vec()),
                Value::Tuple(vec![2]),
                value,
            ],
        };
        let overlay = build_service_request_payload(&base, 0, 1, None, &[], Limits::default())?;
        let mut outer = base;
        outer.nodes.extend(overlay.nodes);
        outer.root = overlay.root;
        Ok(ServiceRequest::decode(
            &outer,
            outer.root,
            &[],
            Limits::default(),
        )?)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn real_authenticated_accounts_receive_only_their_stored_rows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Storage::open(dir.path().join("authority.sqlite"), 4)?;
        let peer = "127.0.0.1:26000".parse()?;
        let service = AccountService::new(
            db.clone(),
            AccountPolicy::Development,
            peer,
            AccountLimits {
                workers: 1,
                queue_capacity: 4,
            },
        )?;
        let host = LoginHost::new(
            service.handle(),
            LoginRegistry::new(2, 1)?,
            Arc::new(Vec::new()),
            None,
        );
        let auth = |name: &str| AccountRequest {
            username: name.into(),
            was_unicode: true,
            raw_username: None,
            password: PasswordEvidence::Plaintext(Zeroizing::new("test".into())),
            language: "EN".into(),
            affiliate_id: 0,
        };
        let first = host.authenticate(peer, auth("first")).await?.unwrap();
        let second = host.authenticate(peer, auth("second")).await?.unwrap();
        let gate = BlockingWork::new(2)?;
        let writer = db.clone();
        let account_id = first.session.account().id;
        gate.submit(move || writer.create_character(42, account_id, "Pilot".into()))?
            .await??;
        let handler =
            CharacterSelectionHandler::new(db.clone(), gate, vec![vec![b'x']; 195].into())?;
        let query = request("GetCharactersToSelect", vec![])?;
        // Matching numeric account IDs from another authority are not ownership.
        let other_db = Storage::open(dir.path().join("other-authority.sqlite"), 4)?;
        let other_service = AccountService::new(
            other_db.clone(),
            AccountPolicy::Development,
            peer,
            AccountLimits {
                workers: 1,
                queue_capacity: 4,
            },
        )?;
        let other_host = LoginHost::new(
            other_service.handle(),
            LoginRegistry::new(2, 1)?,
            Arc::new(Vec::new()),
            None,
        );
        let foreign = other_host
            .authenticate(peer, auth("foreign"))
            .await?
            .unwrap();
        assert_eq!(first.session.account().id, foreign.session.account().id);
        let other_handler = CharacterSelectionHandler::new(
            other_db.clone(),
            BlockingWork::new(2)?,
            vec![vec![b'x']; 195].into(),
        )?;
        assert!(other_handler.call(&first.session, &query).await.is_err());
        assert!(handler.call(&foreign.session, &query).await.is_err());
        assert!(
            handler
                .call(
                    &foreign.session,
                    &name_request(Value::Unicode("Pilot".into()))?
                )
                .await
                .is_err()
        );
        drop(other_handler);
        drop(foreign);
        drop(other_host);
        other_service.shutdown().await?;
        other_db.shutdown()?;
        let populated = handler.call(&first.session, &query).await?;
        let Value::NewObj { list, .. } = &populated.nodes[populated.root] else {
            panic!("rowset")
        };
        assert_eq!(list.len(), 1);
        let (_, cells) = dbrow_cells(&populated, list[0])?;
        assert_eq!(cells[0], DbCell::Signed(42));
        assert_eq!(cells[2], DbCell::Null);
        let empty = handler.call(&second.session, &query).await?;
        assert!(matches!(&empty.nodes[empty.root], Value::NewObj { list, .. } if list.is_empty()));
        for (name, expected) in [
            ("PILOT", -101),
            ("pilot42", 1),
            // The stock Randomize action fills only the surname. An empty
            // first-name field is sent as a leading separator, not a name.
            (" Hegirin", -5),
            ("Astra Hegirin", 1),
            ("A", -1),
            ("bad!", -5),
            ("a b c d", -6),
            ("a  b", -7),
            ("Éve", 1),
            ("Иван Петров", 1),
            ("李明", 1),
            // A Cyrillic "о" in a Latin name could pass for another pilot.
            ("Pilоt", -5),
        ] {
            let req = name_request(Value::Unicode(name.into()))?;
            let result = handler.call(&second.session, &req).await?;
            assert!(matches!(result.nodes[result.root], Value::Int(v) if v == expected));
        }
        let ascii = name_request(Value::Bytes(b"PiLoT".to_vec()))?;
        let result = handler.call(&first.session, &ascii).await?;
        assert!(matches!(result.nodes[result.root], Value::Int(-101)));
        assert!(
            handler
                .call(&first.session, &name_request(Value::Int(1))?)
                .await
                .is_err()
        );
        // Byte strings are cp1252: "é" alone is a name too short, not an error.
        let accented = handler
            .call(&first.session, &name_request(Value::Bytes(vec![0xe9]))?)
            .await?;
        assert!(matches!(accented.nodes[accented.root], Value::Int(-1)));
        assert!(
            handler
                .call(&first.session, &request("ValidateNameEx", vec![])?)
                .await
                .is_err()
        );
        assert!(
            handler
                .call(&first.session, &request("GetCharactersToSelect", vec![2])?)
                .await
                .is_err()
        );
        assert!(
            handler
                .call(&first.session, &request("Other", vec![])?)
                .await
                .is_err()
        );
        drop(first);
        drop(second);
        drop(handler);
        service.shutdown().await?;
        db.shutdown()?;
        Ok(())
    }

    #[test]
    fn selection_rowset_has_supported_descriptor_and_real_rows() -> Result<()> {
        let values = [
            SelectionCharacter {
                id: 42,
                name: "Éve".into(),
                delete_prepare_time: None,
            },
            SelectionCharacter {
                id: 999,
                name: "Another".into(),
                delete_prepare_time: Some(123456789),
            },
        ];
        for source in [&values[..0], &values[..]] {
            let graph = selection_rowset(source)?;
            let bytes = encode_legacy(&graph, Limits::default())?;
            let graph = decode(&bytes, Limits::default())?;
            let Value::NewObj { data, list, .. } = &graph.nodes[graph.root] else {
                panic!("rowset")
            };
            let Value::Tuple(args) = &graph.nodes[*data] else {
                panic!("rowset data")
            };
            let Value::Tuple(class) = &graph.nodes[args[0]] else {
                panic!("rowset class")
            };
            assert!(
                matches!(&graph.nodes[class[0]], Value::Global(guid) if guid == b"dbutil.CRowset")
            );
            let Value::Dict(state) = &graph.nodes[args[1]] else {
                panic!("rowset state")
            };
            assert_eq!(resolve_bytes(&graph, state[0].0, &[])?, b"header");
            let descriptor = state[0].1;
            let columns = dbrow_schema(&graph, descriptor)?;
            assert_eq!(
                columns
                    .iter()
                    .map(|c| (resolve_bytes(&graph, c.name, &[]).unwrap(), c.db_type))
                    .collect::<Vec<_>>(),
                vec![
                    (b"characterID".as_slice(), 20),
                    (b"characterName".as_slice(), 130),
                    (b"deletePrepareDateTime".as_slice(), 64)
                ]
            );
            assert_eq!(list.len(), source.len());
            for (&row, expected) in list.iter().zip(source) {
                let (_, cells) = dbrow_cells(&graph, row)?;
                assert_eq!(cells[0], DbCell::Signed(expected.id as i64));
                let DbCell::Object(name) = cells[1] else {
                    panic!("name")
                };
                assert!(matches!(&graph.nodes[name], Value::Unicode(s) if s == &expected.name));
                match expected.delete_prepare_time {
                    None => assert_eq!(cells[2], DbCell::Null),
                    Some(time) => assert_eq!(cells[2], DbCell::Unsigned(time)),
                }
            }
        }
        Ok(())
    }
}

//! The account-owned GetCharacterToSelect RPC. Selection lists, creation,
//! appearance, deletion and actual world entry retain their existing handlers.
use crate::{
    blocking_work::BlockingWork,
    bulk_service::BulkBaseline,
    character_details::{
        CharacterDetailInput, CharacterDetailProjection, CurrencyMinor, PaperDollState,
    },
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
    static_catalog::{InventoryTypeCatalog, integers},
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::{
    compatibility::{matches_target_marshal_table, sha256_matches_hex},
    skills::SkillRules,
};
use crucysian_protocol::{Graph, Limits, Value, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::{
    CharacterStateSnapshot, Storage,
    character_services::CharacterDetailSnapshot,
    static_snapshot::{SnapshotTable, StaticSnapshot},
};
use rusqlite::types::ValueRef;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const MAX_STATIONS: u64 = 100_000;
pub const CHARACTER_DETAIL_METHODS: &[&str] = &["GetCharacterToSelect"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Location {
    system: u64,
    constellation: u64,
    region: u64,
}
struct DetailLocations {
    stations: BTreeMap<u64, Location>,
}
impl DetailLocations {
    fn prepare(baseline: &Arc<BulkBaseline>) -> Result<Self> {
        let map = baseline.proof()?.open_verified_map_snapshot()?;
        let stations = map_table(&map, "npcStations")?;
        ensure!(
            stations.rows > 0 && stations.rows <= MAX_STATIONS,
            "station detail catalog exceeds bounds"
        );
        let station = column(stations, "stationID")?;
        let system = column(stations, "solarSystemID")?;
        let mut station_systems = BTreeMap::new();
        map.visit_rows("npcStations", |_, row| {
            let (ValueRef::Integer(station), ValueRef::Integer(system)) =
                (row.cell(station)?, row.cell(system)?)
            else {
                return Err(crucysian_storage::Error::Integrity(
                    "invalid station ancestry types".into(),
                ));
            };
            if station <= 0 || system <= 0 || station_systems.insert(station, system).is_some() {
                return Err(crucysian_storage::Error::Integrity(
                    "invalid or duplicate station ancestry".into(),
                ));
            }
            Ok(())
        })?;
        drop(map);
        let systems = integers(
            baseline,
            1_400_011,
            &["solarSystemID", "constellationID"],
            Some(&station_systems.values().copied().collect()),
        )?;
        let constellations = integers(
            baseline,
            1_400_010,
            &["constellationID", "regionID"],
            Some(&systems.values().map(|row| row[0]).collect()),
        )?;
        let regions = integers(
            baseline,
            1_400_009,
            &["regionID"],
            Some(&constellations.values().map(|row| row[0]).collect()),
        )?;
        Self::join(
            station_systems,
            systems.into_iter().map(|(id, row)| (id, row[0])).collect(),
            constellations
                .into_iter()
                .map(|(id, row)| (id, row[0]))
                .collect(),
            regions.keys().copied().collect(),
        )
    }
    fn join(
        stations: BTreeMap<i64, i64>,
        systems: BTreeMap<i64, i64>,
        constellations: BTreeMap<i64, i64>,
        regions: BTreeSet<i64>,
    ) -> Result<Self> {
        ensure!(
            !stations.is_empty() && stations.len() <= MAX_STATIONS as usize,
            "invalid station location count"
        );
        let mut result = BTreeMap::new();
        for (station, system) in stations {
            let constellation = *systems
                .get(&system)
                .context("station system has no verified parent")?;
            let region = *constellations
                .get(&constellation)
                .context("station constellation has no verified parent")?;
            ensure!(
                station > 0
                    && system > 0
                    && constellation > 0
                    && region > 0
                    && regions.contains(&region),
                "invalid verified station ancestry"
            );
            result.insert(
                station as u64,
                Location {
                    system: system as u64,
                    constellation: constellation as u64,
                    region: region as u64,
                },
            );
        }
        Ok(Self { stations: result })
    }
    fn validate(&self, profile: &CharacterStateSnapshot) -> Result<()> {
        // In space there is no station to check; the system came from one.
        let Some(station) = profile.station_id else {
            return Ok(());
        };
        ensure!(
            self.stations.get(&station)
                == Some(&Location {
                    system: profile.solar_system_id,
                    constellation: profile.constellation_id,
                    region: profile.region_id
                }),
            "current character placement differs from verified map ancestry"
        );
        Ok(())
    }
}
fn map_table<'a>(snapshot: &'a StaticSnapshot, name: &str) -> Result<&'a SnapshotTable> {
    let mut found = snapshot
        .tables()
        .iter()
        .filter(|table| table.source_name == name);
    let table = found.next().context("required map table absent")?;
    ensure!(found.next().is_none(), "ambiguous map table");
    Ok(table)
}
fn column(table: &SnapshotTable, name: &str) -> Result<usize> {
    let found = table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.name == name)
        .collect::<Vec<_>>();
    ensure!(
        found.len() == 1 && found[0].1.matches_declaration("INTEGER")?,
        "ambiguous map ancestry column"
    );
    Ok(found[0].0)
}

#[derive(Clone)]
pub struct CharacterDetailService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    rules: Arc<SkillRules>,
    clock: Arc<crucysian_domain::simulation_clock::SimulationClock>,
    types: Arc<InventoryTypeCatalog>,
    locations: Arc<DetailLocations>,
    projection: Arc<CharacterDetailProjection>,
    limits: Limits,
    _baseline: Arc<BulkBaseline>,
    /// Builds a shown pilot's dogma world ahead of selection.
    dogma: Option<Arc<crate::dogma_service::DogmaService>>,
    /// Reads a shown pilot's items ahead of selection.
    items: Option<Arc<crate::item_index::ItemIndex>>,
}
impl CharacterDetailService {
    /// Prefetch each shown pilot's dogma world, so selecting one finds it ready.
    pub fn with_dogma(mut self, dogma: Arc<crate::dogma_service::DogmaService>) -> Self {
        self.dogma = Some(dogma);
        self
    }
    /// Prefetch each shown pilot's items, so the first in-game read finds them held.
    pub fn with_items(mut self, items: Arc<crate::item_index::ItemIndex>) -> Self {
        self.items = Some(items);
        self
    }
    /// Blocking static preparation, before exposing this method in serviceInfo.
    /// The complete map proof is checked once; request-time joins are compact.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        baseline: Arc<BulkBaseline>,
        rules: Arc<SkillRules>,
        types: Arc<InventoryTypeCatalog>,
        limits: Limits,
        clock: Arc<crucysian_domain::simulation_clock::SimulationClock>,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "character detail marshal table mismatch"
        );
        ensure!(
            baseline.proof()?.uses_storage(&storage)
                && types.matches_baseline(&baseline)
                && rules.generation() == baseline.generation()
                && sha256_matches_hex(rules.manifest_sha256(), baseline.manifest_sha256()),
            "character detail catalog authority mismatch"
        );
        let locations = Arc::new(DetailLocations::prepare(&baseline)?);
        let projection = Arc::new(CharacterDetailProjection::new(limits)?);
        Ok(Self {
            storage,
            work,
            strings,
            rules,
            clock,
            types,
            locations,
            projection,
            limits,
            _baseline: baseline,
            dogma: None,
            items: None,
        })
    }
    /// Reuse the same retained static ancestry/type verification at world-entry
    /// composition; this performs no SQL and does not grant character control.
    pub(crate) fn validate_docked_profile(&self, profile: &CharacterStateSnapshot) -> Result<()> {
        ensure!(
            profile.catalog_generation == self.rules.generation()
                && profile.catalog_manifest_sha256 == *self.rules.manifest_sha256(),
            "character detail publication changed"
        );
        self.locations.validate(profile)?;
        ensure!(
            self.types.classify(profile.ship_type_id)?.category_id == 6,
            "active docked item is not a verified ship type"
        );
        Ok(())
    }
}
impl ServiceHandler for CharacterDetailService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "character detail session authority mismatch"
            );
            let character = character_argument(request, &self.strings)?;
            let service = self.clone();
            let account = session.account().id;
            let enforce_subscription = session.subscription_enforced();
            let result = self
                .work
                .submit(move || -> Result<Graph> {
                    let mut timer = crate::phase_timer::PhaseTimer::start(format!(
                        "character detail for {character}"
                    ));
                    let snapshot = service.storage.character_detail_snapshot(
                        account,
                        character,
                        crate::clock::filetime_now()?,
                        service.clock.now()?,
                        Arc::clone(&service.rules),
                    )?;
                    timer.mark("snapshot");
                    service.validate_docked_profile(&snapshot.profile)?;
                    if let Some(dogma) = &service.dogma {
                        dogma.prefetch_world(account, character, snapshot.profile.context_revision);
                    }
                    if let Some(items) = &service.items {
                        items.prefetch(character);
                    }
                    timer.mark("prefetch");
                    let mut input = detail_input(snapshot)?;
                    if !enforce_subscription {
                        input.user_type = crucysian_storage::account_profile::USER_TYPE_PAID;
                    }
                    let graph = service.projection.project(account, &input, service.limits);
                    timer.mark("project");
                    timer.finish();
                    graph
                })?
                .await??;
            Ok(Arc::new(result))
        })
    }
}
fn character_argument(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<u64> {
    let graph = request.graph();
    let method = match graph.nodes.get(request.method()) {
        Some(Value::Unicode(value)) => value.as_bytes(),
        _ => resolve_bytes(graph, request.method(), strings)?,
    };
    ensure!(
        method == b"GetCharacterToSelect",
        "unsupported character detail method"
    );
    if let Some(kwargs) = request.kwargs() {
        ensure!(
            matches!(graph.nodes.get(kwargs),Some(Value::Dict(items)) if items.is_empty()),
            "character details take no keyword arguments"
        );
    }
    let Some(Value::Tuple(arguments)) = graph.nodes.get(request.args()) else {
        anyhow::bail!("invalid character detail arguments")
    };
    ensure!(
        arguments.len() == 1,
        "character detail lookup requires exactly one character ID"
    );
    let character = crate::bulk_service::integer(
        graph
            .nodes
            .get(arguments[0])
            .context("missing character detail ID")?,
    )?;
    ensure!(character > 0, "invalid character detail ID");
    Ok(character as u64)
}
fn detail_input(snapshot: CharacterDetailSnapshot) -> Result<CharacterDetailInput> {
    let days_left = snapshot.days_left();
    let skill_points = snapshot.skills.total_skill_points();
    let skill_queue_end_time = snapshot.skills.queue_end_filetime;
    let profile = snapshot.profile;
    let membership = snapshot.membership;
    let paper_doll_state = match snapshot.paperdoll_state {
        0 => PaperDollState::NoRecustomization,
        1 => PaperDollState::Resculpting,
        2 => PaperDollState::NoExistingCustomization,
        3 => PaperDollState::FullRecustomizing,
        4 => PaperDollState::ForceRecustomize,
        _ => anyhow::bail!("unknown persisted paperdoll lifecycle"),
    };
    Ok(CharacterDetailInput {
        account_id: profile.account_id,
        character_id: profile.character_id,
        unread_mail_count: snapshot.unread_mail_count,
        upcoming_event_count: snapshot.upcoming_event_count,
        unprocessed_notifications: snapshot.unprocessed_notifications,
        petition_message: snapshot.petition_message,
        gender: profile.gender_id,
        bloodline_id: profile.bloodline_id,
        create_date_time: profile.created_filetime,
        start_date_time: membership.start_filetime,
        corporation_id: membership.corporation_id,
        world_space_id: snapshot.world_space_id,
        station_id: profile.station_id,
        solar_system_id: profile.solar_system_id,
        constellation_id: Some(profile.constellation_id),
        region_id: Some(profile.region_id),
        alliance_id: membership.affiliation.alliance_id,
        short_name: membership.affiliation.alliance_short_name,
        alliance_member_start_date: membership.affiliation.alliance_member_start_filetime,
        bounty: CurrencyMinor {
            minor_units: snapshot.bounty_minor_units,
            minor_units_per_unit: snapshot.isk_minor_units_per_unit,
        },
        skill_queue_end_time,
        skill_points,
        ship_type_id: Some(profile.ship_type_id),
        ship_name: snapshot.ship_custom_name,
        security_rating: snapshot.security_rating,
        title: membership.title,
        balance: CurrencyMinor {
            minor_units: profile.wallet_balance,
            minor_units_per_unit: snapshot.isk_minor_units_per_unit,
        },
        aur_balance: CurrencyMinor {
            minor_units: snapshot.aur_minor_units,
            minor_units_per_unit: snapshot.aur_minor_units_per_unit,
        },
        days_left,
        user_type: snapshot.account.user_type,
        paper_doll_state,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        account_service::{AccountLimits, AccountPolicy, AccountService},
        gps::{AccountRequest, PasswordEvidence},
        login::{LoginHost, LoginRegistry},
        transport::HandshakeHost,
    };
    use crucysian_domain::skills::{
        SkillGrant, SkillRuleSpec, StarterSkillManifest, TrainingAttributes,
    };
    use crucysian_protocol::{
        DbCell, dbrow_cells, decode, encode_legacy, rpc::build_service_request_payload,
    };
    use crucysian_storage::CreateCharacterCommand;
    use rusqlite::Connection;
    use zeroize::Zeroizing;

    pub(crate) struct Fixture {
        pub storage: Storage,
        pub path: std::path::PathBuf,
        pub account: u64,
        pub character: u64,
        pub rules: Arc<SkillRules>,
        pub manifest: Arc<StarterSkillManifest>,
        _dir: tempfile::TempDir,
    }
    pub(crate) fn fixture() -> Result<Fixture> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("services.sqlite");
        let storage = Storage::open(&path, 8)?;
        let account = storage
            .lookup_or_create_development_account("first".into())?
            .id;
        {
            let conn = Connection::open(&path)?;
            crucysian_storage::character_publication::register_unfenced(&conn)?;
            conn.execute_batch("CREATE TABLE static_cache_123(itemID INTEGER); INSERT INTO static_cache_123 VALUES(1);
                INSERT INTO static_table_registry VALUES('cache_123','static_cache_123',1); UPDATE static_generation SET generation=1 WHERE singleton=1;")?;
            conn.execute(
                "INSERT INTO static_publication VALUES(1,1,?1,?1,'{}')",
                ["ab".repeat(32)],
            )?;
        }
        let rules = Arc::new(SkillRules::new(
            1,
            [0xab; 32],
            vec![SkillRuleSpec {
                type_id: 3300,
                rank: 1.0,
                primary_attribute: 167,
                secondary_attribute: 168,
                prerequisites: vec![],
            }],
        )?);
        let manifest = Arc::new(StarterSkillManifest::new(
            1,
            Arc::clone(&rules),
            vec![SkillGrant {
                type_id: 3300,
                level: 1,
            }],
            TrainingAttributes::new([19.0, 20.0, 20.0, 20.0, 20.0])?,
        )?);
        let character = storage
            .create_character_transaction(command(account, "Stored Pilot", Arc::clone(&manifest)))?
            .character_id;
        Ok(Fixture {
            storage,
            path,
            account,
            character,
            rules,
            manifest,
            _dir: dir,
        })
    }
    pub(crate) fn command(
        account: u64,
        name: &str,
        manifest: Arc<StarterSkillManifest>,
    ) -> CreateCharacterCommand {
        CreateCharacterCommand {
            account_id: account,
            name: name.into(),
            bloodline_id: 1,
            race_id: 2,
            gender_id: 0,
            ancestry_id: 3,
            school_id: 4,
            corporation_id: 5,
            station_id: 6,
            solar_system_id: 7,
            constellation_id: 8,
            region_id: 9,
            ship_type_id: 10,
            appearance_v1: b"CCA1synthetic".to_vec(),
            portrait_v1: b"CCP1synthetic".to_vec(),
            request_sha256: [name.len() as u8; 32],
            created_filetime: 100,
            catalog_generation: 1,
            catalog_manifest_sha256: [0xab; 32],
            policy_version: 1,
            starter_skills: manifest,
        }
    }
    pub(crate) fn request(
        method: &str,
        values: Vec<Value>,
        keyword: bool,
    ) -> Result<ServiceRequest> {
        let mut graph = Graph {
            root: 0,
            nodes: vec![Value::Bytes(method.as_bytes().to_vec())],
        };
        let args = values
            .into_iter()
            .map(|value| {
                let id = graph.nodes.len();
                graph.nodes.push(value);
                id
            })
            .collect();
        let args_id = graph.nodes.len();
        graph.nodes.push(Value::Tuple(args));
        let kwargs = if keyword {
            let key = graph.nodes.len();
            graph.nodes.push(Value::Bytes(b"unexpected".to_vec()));
            let value = graph.nodes.len();
            graph.nodes.push(Value::Int(1));
            let dict = graph.nodes.len();
            graph.nodes.push(Value::Dict(vec![(key, value)]));
            Some(dict)
        } else {
            None
        };
        let payload =
            build_service_request_payload(&graph, 0, args_id, kwargs, &[], Limits::default())?;
        graph.nodes.extend(payload.nodes);
        graph.root = payload.root;
        Ok(ServiceRequest::decode(
            &graph,
            graph.root,
            &[],
            Limits::default(),
        )?)
    }
    pub(crate) fn account_service(storage: &Storage) -> Result<(AccountService, LoginHost)> {
        let peer = "127.0.0.1:26000".parse()?;
        let accounts = AccountService::new(
            storage.clone(),
            AccountPolicy::Development,
            peer,
            AccountLimits {
                workers: 1,
                queue_capacity: 4,
            },
        )?;
        let host = LoginHost::new(
            accounts.handle(),
            LoginRegistry::new(4, 42)?,
            Arc::new(vec![]),
            None,
        );
        Ok((accounts, host))
    }
    pub(crate) async fn authenticate(host: &LoginHost, name: &str) -> Result<LoginSession> {
        Ok(host
            .authenticate(
                "127.0.0.1:26000".parse()?,
                AccountRequest {
                    username: name.into(),
                    was_unicode: true,
                    raw_username: None,
                    password: PasswordEvidence::Plaintext(Zeroizing::new("test".into())),
                    language: "EN".into(),
                    affiliate_id: 0,
                },
            )
            .await?
            .context("fixture auth denied")?
            .session)
    }
    fn fields(graph: &Graph) -> Result<BTreeMap<String, DbCell>> {
        let Value::NewObj { list, .. } = &graph.nodes[graph.root] else {
            anyhow::bail!("expected CRowset")
        };
        ensure!(list.len() == 1, "one owned detail row");
        let (columns, cells) = dbrow_cells(graph, list[0])?;
        columns
            .into_iter()
            .zip(cells)
            .map(|(column, cell)| {
                Ok((
                    std::str::from_utf8(resolve_bytes(graph, column.name, &[])?)?.into(),
                    cell,
                ))
            })
            .collect()
    }
    #[test]
    fn canonical_snapshot_maps_all_29_fields_and_keeps_pending_deletion_readable() -> Result<()> {
        let fixture = fixture()?;
        let projection = CharacterDetailProjection::new(Limits::default())?;
        let conn = Connection::open(&fixture.path)?;
        crucysian_storage::character_publication::register_unfenced(&conn)?;
        conn.execute(
            "UPDATE wallets SET balance=12345 WHERE id=?1",
            [fixture.character as i64],
        )?;
        conn.execute("UPDATE item_custom_names SET custom_name='Named ship' WHERE item_id=(SELECT active_ship_id FROM character_runtime WHERE character_id=?1)",[fixture.character as i64])?;
        conn.execute("INSERT INTO mailbox_messages(character_id,sender_id,subject,body,delivered_filetime) VALUES(?1,5,'s','b',100)",[fixture.character as i64])?;
        let snapshot = fixture.storage.character_detail_snapshot(
            fixture.account,
            fixture.character,
            110,
            110,
            Arc::clone(&fixture.rules),
        )?;
        let days_left = snapshot.days_left();
        let graph =
            projection.project(fixture.account, &detail_input(snapshot)?, Limits::default())?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let actual = fields(&graph)?;
        assert_eq!(actual.len(), 29);
        assert_eq!(actual["balance"], DbCell::Float64(123.45));
        assert_eq!(actual["skillPoints"], DbCell::Float64(250.0));
        let DbCell::Object(name) = actual["shipName"] else {
            anyhow::bail!("ship name is not a text object")
        };
        assert_eq!(graph.nodes[name], Value::Unicode("Named ship".into()));
        assert_eq!(actual["unreadMailCount"], DbCell::Signed(1));
        let days_left = days_left.context("development account has paid time")?;
        assert!(days_left > 0);
        assert_eq!(actual["daysLeft"], DbCell::Signed(days_left));
        assert_eq!(actual["userType"], DbCell::Signed(21));
        assert_eq!(actual["createDateTime"], DbCell::Unsigned(100));
        fixture.storage.set_character_delete_prepare_time(
            fixture.account,
            fixture.character,
            Some(200),
        )?;
        let snapshot = fixture.storage.character_detail_snapshot(
            fixture.account,
            fixture.character,
            120,
            120,
            Arc::clone(&fixture.rules),
        )?;
        projection.project(fixture.account, &detail_input(snapshot)?, Limits::default())?;
        assert!(
            fixture
                .storage
                .character_state_snapshot(fixture.account, fixture.character)
                .is_err()
        );
        assert!(
            fixture
                .storage
                .character_detail_snapshot(
                    fixture.account + 1,
                    fixture.character,
                    120,
                    120,
                    Arc::clone(&fixture.rules)
                )
                .is_err()
        );
        conn.execute(
            "DELETE FROM character_security WHERE character_id=?1",
            [fixture.character as i64],
        )?;
        assert!(
            fixture
                .storage
                .character_detail_snapshot(
                    fixture.account,
                    fixture.character,
                    120,
                    120,
                    Arc::clone(&fixture.rules)
                )
                .is_err()
        );
        fixture.storage.shutdown()?;
        Ok(())
    }
    #[test]
    fn exact_method_grammar_and_verified_location_joins_reject_unknown_inputs() -> Result<()> {
        let query = request("GetCharacterToSelect", vec![Value::Int(90_000_001)], false)?;
        assert_eq!(character_argument(&query, &[])?, 90_000_001);
        for query in [
            request("GetCharacterDetails", vec![Value::Int(1)], false)?,
            request("GetCharacterToSelect", vec![], false)?,
            request("GetCharacterToSelect", vec![Value::Int(0)], false)?,
            request(
                "GetCharacterToSelect",
                vec![Value::Unicode("1".into())],
                false,
            )?,
            request("GetCharacterToSelect", vec![Value::Int(1)], true)?,
        ] {
            assert!(character_argument(&query, &[]).is_err());
        }
        let fixture = fixture()?;
        let profile = fixture
            .storage
            .character_state_snapshot(fixture.account, fixture.character)?;
        let locations = DetailLocations::join(
            BTreeMap::from([(6, 7)]),
            BTreeMap::from([(7, 8)]),
            BTreeMap::from([(8, 9)]),
            BTreeSet::from([9]),
        )?;
        locations.validate(&profile)?;
        let mut corrupt = profile;
        corrupt.region_id = 99;
        assert!(locations.validate(&corrupt).is_err());
        assert!(
            DetailLocations::join(
                BTreeMap::from([(6, 7)]),
                BTreeMap::new(),
                BTreeMap::from([(8, 9)]),
                BTreeSet::from([9])
            )
            .is_err()
        );
        fixture.storage.shutdown()?;
        Ok(())
    }
}

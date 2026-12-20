//! Private synthetic source-shaped RPC fixture, not a native client capture.
use super::*;
use crate::{
    account_service::{AccountLimits, AccountPolicy, AccountService},
    bulk_publication::{test_client_profile, verify_native_bulk},
    bulk_service::BulkBaseline,
    character_creation_catalog::CharacterCreationCatalog,
    character_creation_policy::StartingPolicy,
    character_customization::fixture_graph_with_target_ids,
    dispatch::{DispatchLimits, Dispatcher},
    gps::{AccountRequest, PasswordEvidence},
    login::{LoginHost, LoginRegistry, LoginSession},
    service_registry::{MethodRegistration, RegistryLimits, ServiceRegistration, ServiceRegistry},
    transport::HandshakeHost,
};
use crucysian_domain::roles::ROLE_LOGIN;
use crucysian_protocol::{
    decode, encode_legacy,
    macho::{Address, Body, Packet},
    rpc::{build_service_request_payload, decode_service_response},
};
use rusqlite::{Connection, OpenFlags, params};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use zeroize::Zeroizing;

fn private_paths() -> Result<(PathBuf, PathBuf, PathBuf)> {
    let project = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("crate parent")?
        .parent()
        .context("workspace root")?;
    let private = project
        .join("_local/research/customization-private-proof.sqlite")
        .canonicalize()?;
    let requested = PathBuf::from(
        std::env::var_os("CRUCYSIAN_PRIVATE_DB_COPY").context("private database copy required")?,
    )
    .canonicalize()?;
    ensure!(
        requested == private && requested.starts_with(project.join("_local").canonicalize()?),
        "refusing database other than designated private copy"
    );
    Ok((
        private,
        project.join("../Client"),
        project.join("_local/research/creation-catalog-candidate.json"),
    ))
}
fn ro(path: &Path) -> Result<Connection> {
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?)
}
pub(crate) fn pick(receipt: &[u8]) -> Result<(i64, i64, i64)> {
    let data: serde_json::Value = serde_json::from_slice(receipt)?;
    let ancestor = data["ancestries"]
        .as_array()
        .context("ancestries")?
        .first()
        .context("empty ancestries")?;
    let ancestry = ancestor["ancestryID"].as_i64().context("ancestry")?;
    let bloodline = ancestor["bloodlineID"].as_i64().context("bloodline")?;
    let race = data["playable_bloodlines"][bloodline.to_string()]
        .as_i64()
        .context("race")?;
    let school = data["schools"]
        .as_array()
        .context("schools")?
        .iter()
        .find(|s| s["raceID"].as_i64() == Some(race))
        .context("matching school")?["schoolID"]
        .as_i64()
        .context("school ID")?;
    Ok((bloodline, ancestry, school))
}
pub(crate) fn request(
    table: &[Vec<u8>],
    bloodline: i64,
    ancestry: i64,
    school: i64,
    call: i64,
) -> Result<Vec<u8>> {
    request_named(table, bloodline, ancestry, school, call, "Wire Pilot")
}
pub(crate) fn request_named(
    table: &[Vec<u8>],
    bloodline: i64,
    ancestry: i64,
    school: i64,
    call: i64,
    character_name: &str,
) -> Result<Vec<u8>> {
    let (mut g, appearance, portrait) = fixture_graph_with_target_ids();
    let mut add = |v: Value| {
        let n = g.nodes.len();
        g.nodes.push(v);
        n
    };
    let name = add(Value::Unicode(character_name.into()));
    let bloodline = add(Value::Int(bloodline));
    let gender = add(Value::Int(0));
    let ancestry = add(Value::Int(ancestry));
    let school = add(Value::Int(school));
    let args = add(Value::Tuple(vec![
        name, bloodline, gender, ancestry, appearance, portrait, school,
    ]));
    let method = add(Value::Bytes(b"CreateCharacterWithDoll".to_vec()));
    let key = add(Value::Bytes(b"machoVersion".to_vec()));
    let one = add(Value::Int(1));
    let kwargs = add(Value::Dict(vec![(key, one)]));
    let payload =
        build_service_request_payload(&g, method, args, Some(kwargs), table, Limits::default())?;
    g.nodes.extend(payload.nodes);
    let none = g.nodes.len();
    g.nodes.push(Value::None);
    let client = g.nodes.len();
    g.nodes.push(Value::Int(0));
    let call_node = g.nodes.len();
    g.nodes.push(Value::Int(call));
    let node = g.nodes.len();
    g.nodes.push(Value::Int(1));
    let service = g.nodes.len();
    g.nodes.push(Value::Bytes(b"charUnboundMgr".to_vec()));
    g.root = Packet {
        source: Address::Client {
            client_id: client,
            call_id: call_node,
            service: none,
        },
        destination: Address::Node {
            node_id: node,
            service,
            call_id: none,
        },
        user_id: none,
        body: Body::CallRequest {
            payload: Some(payload.root),
        },
        oob: none,
        context_key: none,
    }
    .append(&mut g, table, Limits::default())?;
    Ok(encode_legacy(&g, Limits::default())?)
}
pub(crate) fn result(bytes: &[u8], table: &[Vec<u8>], expected_call: i64) -> Result<i64> {
    let g = decode(bytes, Limits::default())?;
    let p = Packet::view(&g, g.root, table)?;
    let Address::Client { call_id, .. } = p.destination else {
        anyhow::bail!("bad result destination")
    };
    ensure!(
        g.nodes[call_id] == Value::Int(expected_call),
        "wrong result call ID"
    );
    let Body::CallResponse { payload } = p.body else {
        anyhow::bail!("expected creation response")
    };
    let response = decode_service_response(&g, payload, table, Limits::default())?;
    let Value::Int(id) = response.nodes[response.root] else {
        anyhow::bail!("invalid character result")
    };
    ensure!(
        (90_000_000..98_000_000).contains(&id),
        "invalid character ID range"
    );
    Ok(id)
}
pub(crate) async fn login(host: &LoginHost, peer: std::net::SocketAddr) -> Result<LoginSession> {
    login_named(host, peer, "wire_fixture").await
}
pub(crate) async fn login_named(
    host: &LoginHost,
    peer: std::net::SocketAddr,
    username: &str,
) -> Result<LoginSession> {
    Ok(host
        .authenticate(
            peer,
            AccountRequest {
                username: username.into(),
                was_unicode: true,
                raw_username: None,
                password: PasswordEvidence::Plaintext(Zeroizing::new("fixture".into())),
                language: "EN".into(),
                affiliate_id: 0,
            },
        )
        .await?
        .context("authentication denied")?
        .session)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "mutates only explicitly selected private source-backed test authority"]
async fn source_shaped_creation_rpc_is_atomic_and_durable() -> Result<()> {
    let (path, client, receipt_path) = private_paths()?;
    {
        let conn = ro(&path)?;
        let collision:i64=conn.query_row("SELECT (SELECT count(*) FROM characters WHERE name='Wire Pilot' COLLATE NOCASE)+(SELECT count(*) FROM accounts WHERE username='wire_fixture')",[],|r|r.get(0))?;
        ensure!(
            collision == 0,
            "private fixture already exists; preserve for review"
        );
    }
    let receipt = std::fs::read(receipt_path)?;
    let (bloodline, ancestry, school) = pick(&receipt)?;
    let storage = Storage::open(&path, 1024)?;
    let profile = test_client_profile(&storage)?;
    let proof = Arc::new(verify_native_bulk(&storage, &client, Arc::clone(&profile))?);
    let baseline = Arc::new(BulkBaseline::prepare_owned(proof)?);
    let strings: Arc<[Vec<u8>]> = profile.marshal_table().into();
    let catalog = Arc::new(CharacterCreationCatalog::prepare(
        Arc::clone(&baseline),
        &client,
        Arc::clone(&strings),
        &receipt,
        Limits::default(),
    )?);
    let policy = Arc::new(CharacterCreationPolicy::prepare(
        Arc::clone(&baseline),
        catalog,
        StartingPolicy::SchoolHomeAndBloodlineRookieShip,
    )?);
    let (choice, location) = policy.validate_selection(bloodline, ancestry, school, 0)?;
    let custom = Arc::new(CharacterCustomizationCatalog::prepare(
        Arc::clone(&baseline),
        Arc::clone(&strings),
    )?);
    let types = Arc::new(crate::static_catalog::InventoryTypeCatalog::prepare(
        Arc::clone(&baseline),
    )?);
    let dogma = Arc::new(crate::dogma_static::DogmaStaticCatalog::prepare(
        Arc::clone(&baseline),
        Arc::clone(&types),
    )?);
    let skills = crate::skill_catalog::SkillCatalog::prepare(Arc::clone(&baseline), types, dogma)?;
    let starters = Arc::new(skills.starter_manifests()?);
    let work = BlockingWork::new(3)?;
    let detached_strings: Arc<[Vec<u8>]> = strings.to_vec().into();
    assert!(
        CharacterCreationService::new(
            storage.clone(),
            work.clone(),
            detached_strings,
            Arc::clone(&policy),
            Arc::clone(&custom),
            Arc::clone(&starters)
        )
        .is_err()
    );
    let alternate_dir = tempfile::tempdir()?;
    let alternate = Storage::open(alternate_dir.path().join("other.sqlite"), 8)?;
    assert!(
        CharacterCreationService::new(
            alternate.clone(),
            work.clone(),
            Arc::clone(&strings),
            Arc::clone(&policy),
            Arc::clone(&custom),
            Arc::clone(&starters)
        )
        .is_err()
    );
    alternate.shutdown()?;
    let service = Arc::new(CharacterCreationService::new(
        storage.clone(),
        work.clone(),
        Arc::clone(&strings),
        policy,
        custom,
        starters,
    )?);
    let registry = Arc::new(ServiceRegistry::new(
        1,
        vec![ServiceRegistration {
            name: "charUnboundMgr".into(),
            route: None,
            methods: vec![MethodRegistration {
                name: "CreateCharacterWithDoll".into(),
                roles: ROLE_LOGIN,
                implementation_revision: [1; 32],
                handler: service,
            }],
        }],
        RegistryLimits {
            services: 1,
            methods_per_service: 1,
            total_methods: 1,
            identifier_bytes: 64,
            route_bytes: 64,
        },
    )?);
    let dispatcher = Dispatcher::new(
        registry,
        Arc::new(strings.to_vec()),
        work,
        1,
        DispatchLimits {
            max_inflight: 2,
            max_frame_bytes: 2 * 1024 * 1024,
            handler_deadline: Duration::from_secs(20),
            graph: Limits::default(),
            request: Limits::default(),
        },
    )?;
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
        LoginRegistry::new(4, 1)?,
        Arc::new(strings.to_vec()),
        None,
    );
    let first = login(&host, peer).await?;
    let account = first.account().id;
    let mut connection = dispatcher.connection(first)?;
    let mut prepared = connection
        .prepare(request(&strings, bloodline, ancestry, school, 101)?)
        .await?;
    let character = result(&prepared.take_bytes(), &strings, 101)?;
    prepared.commit();
    let mut lost = connection
        .prepare(request(&strings, bloodline, ancestry, school, 102)?)
        .await?;
    assert_eq!(result(&lost.take_bytes(), &strings, 102)?, character);
    drop(lost);
    drop(connection);
    let mut retry = dispatcher.connection(login(&host, peer).await?)?;
    let mut prepared = retry
        .prepare(request(&strings, bloodline, ancestry, school, 103)?)
        .await?;
    assert_eq!(result(&prepared.take_bytes(), &strings, 103)?, character);
    prepared.commit();
    drop(retry);
    let mut invalid = dispatcher.connection(login(&host, peer).await?)?;
    assert!(
        invalid
            .prepare(request(&strings, bloodline, ancestry, 999_999, 104)?)
            .await
            .is_err()
    );
    drop(invalid);
    dispatcher.shutdown(Duration::from_secs(20)).await?;
    drop(dispatcher);
    drop(host);
    accounts.shutdown().await?;
    drop(baseline);
    storage.shutdown()?;
    let reopened = Storage::open(&path, 1024)?;
    let selected = reopened.characters_for_selection(account)?;
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].id, character as u64);
    assert_eq!(selected[0].name, "Wire Pilot");
    reopened.shutdown()?;
    let conn = ro(&path)?;
    let (owner,item_location,kind,station,balance,appearance,portrait,receipts):(i64,i64,i64,i64,i64,i64,i64,i64)=conn.query_row("SELECT i.owner_id,i.location_id,i.type_id,p.station_id,w.balance,length(c.appearance),length(c.portrait),(SELECT count(*) FROM character_creation_receipts WHERE account_id=?1) FROM character_profiles p JOIN items i ON i.id=p.ship_item_id JOIN character_customization c ON c.character_id=p.character_id JOIN character_wallets cw ON cw.character_id=p.character_id JOIN wallets w ON w.id=cw.wallet_id WHERE p.character_id=?2",params![account as i64,character],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?)))?;
    assert_eq!(
        (owner, item_location, station),
        (character, location.station_id, location.station_id)
    );
    assert_eq!(kind, choice.ship_type_id);
    assert_eq!(balance, 500_000);
    assert!(appearance > 0 && portrait > 0);
    assert_eq!(receipts, 1);
    Ok(())
}

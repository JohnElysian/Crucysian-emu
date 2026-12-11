//! Owner-scoped portrait lookup from the stored CPP1 encoding.
//! The original complete database descriptor and native interoperability remain unknown.
use crate::{
    blocking_work::BlockingWork,
    character_customization::{CharacterCustomizationCatalog, StoredPortrait, StoredPose},
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Result, bail, ensure};
use crucysian_domain::compatibility::sha256_matches_hex;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::Storage;
use std::sync::Arc;

#[derive(Clone)]
pub struct CharacterPortraitService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    catalog: Arc<CharacterCustomizationCatalog>,
    limits: Limits,
}
impl CharacterPortraitService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        catalog: Arc<CharacterCustomizationCatalog>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            catalog.matches_storage(&storage)? && catalog.matches_strings(&strings),
            "portrait service authority or marshal table mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            catalog,
            limits,
        })
    }

    fn handle(&self, account: u64, request: &ServiceRequest) -> Result<Arc<Graph>> {
        let graph = request.graph();
        let method = match graph.nodes.get(request.method()) {
            Some(Value::Unicode(text)) => text.as_bytes(),
            _ => resolve_bytes(graph, request.method(), &self.strings)?,
        };
        ensure!(
            method == b"GetPaperDollPortraitDataFor",
            "unsupported portrait method"
        );
        if let Some(keywords) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(keywords),Some(Value::Dict(items)) if items.is_empty()),
                "portrait lookup takes no keyword arguments"
            );
        }
        let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
            bail!("invalid portrait arguments")
        };
        ensure!(args.len() == 1, "portrait lookup requires one character ID");
        let value = graph
            .nodes
            .get(args[0])
            .ok_or_else(|| anyhow::anyhow!("invalid portrait character ID"))?;
        let character = crate::bulk_service::integer(value)?;
        ensure!(character > 0, "invalid portrait character ID");
        let profile = self
            .storage
            .character_identity_snapshot(account, character as u64)?;
        let custom = self
            .storage
            .character_customization(account, character as u64)?;
        ensure!(
            self.catalog
                .supports_identity(profile.bloodline_id, profile.gender_id),
            "portrait character is outside the prepared catalog"
        );
        let (generation, manifest) = self.catalog.publication();
        ensure!(
            profile.catalog_generation == generation
                && sha256_matches_hex(&profile.catalog_manifest_sha256, manifest),
            "portrait publication differs from current catalog"
        );
        let portrait = self
            .catalog
            .decode_stored_portrait(&custom.portrait_v1, self.limits)?;
        Ok(Arc::new(response(&portrait, self.limits)?))
    }
}
impl ServiceHandler for CharacterPortraitService {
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
            let account = session.account().id;
            let request = request.clone();
            let service = self.clone();
            self.work
                .submit(move || service.handle(account, &request))?
                .await?
        })
    }
}

enum Cell {
    Integer(i64),
    Float(f64),
}

/// Use the stock util.Row access contract: all portrait attributes remain available
/// by name, while __keys__ enumerates only fields consumed as animation controls.
/// The original server descriptor is unknown; this is a source-backed projection.
fn response(p: &StoredPortrait, limits: Limits) -> Result<Graph> {
    let mut fields: Vec<(Vec<u8>, Cell)> = Vec::new();
    for (name, value) in [
        (b"cameraX".as_slice(), p.position[0]),
        (b"cameraY".as_slice(), p.position[1]),
        (b"cameraZ".as_slice(), p.position[2]),
        (b"cameraFieldOfView".as_slice(), p.fov),
        (b"cameraPoiX".as_slice(), p.poi[0]),
        (b"cameraPoiY".as_slice(), p.poi[1]),
        (b"cameraPoiZ".as_slice(), p.poi[2]),
        (b"lightIntensity".as_slice(), p.intensity),
    ] {
        fields.push((name.to_vec(), Cell::Float(value)));
    }
    for (name, value) in [
        (b"backgroundID".as_slice(), p.background),
        (b"lightID".as_slice(), p.light),
        (b"lightColorID".as_slice(), p.light_color),
    ] {
        fields.push((name.to_vec(), Cell::Integer(value)));
    }
    let mut pose_fields = Vec::new();
    for (name, value) in &p.pose {
        match (name.as_slice(), value) {
            (b"HeadLookTarget", StoredPose::Vector(values)) => {
                for (name, value) in [
                    b"headLookTargetX".as_slice(),
                    b"headLookTargetY",
                    b"headLookTargetZ",
                ]
                .into_iter()
                .zip(values)
                {
                    pose_fields.push(name.to_vec());
                    fields.push((name.to_vec(), Cell::Float(*value)));
                }
            }
            (b"PortraitPoseNumber", StoredPose::Scalar(value)) => {
                ensure!(
                    value.is_finite() && (0.0..6.0).contains(value) && value.fract() == 0.0,
                    "invalid portrait pose number"
                );
                pose_fields.push(b"portraitPoseNumber".to_vec());
                fields.push((b"portraitPoseNumber".to_vec(), Cell::Float(*value)));
            }
            (name, StoredPose::Scalar(value)) => {
                let mut name = name.to_vec();
                ensure!(
                    name.first().is_some_and(u8::is_ascii_uppercase),
                    "invalid pose key"
                );
                name[0] = name[0].to_ascii_lowercase();
                pose_fields.push(name.clone());
                fields.push((name, Cell::Float(*value)));
            }
            _ => bail!("invalid pose projection"),
        }
    }
    ensure!(
        fields.len() <= limits.container_items,
        "portrait row exceeds field budget"
    );
    let mut graph = Graph {
        root: 0,
        nodes: Vec::new(),
    };
    use crucysian_protocol::push;
    let mut header = Vec::with_capacity(fields.len());
    let mut line = Vec::with_capacity(fields.len());
    for (name, value) in fields {
        header.push(push(&mut graph, Value::Bytes(name)));
        let cell = match value {
            Cell::Integer(value) => Value::Int(value),
            Cell::Float(value) => {
                ensure!(value.is_finite(), "invalid portrait float");
                Value::Float(value)
            }
        };
        line.push(push(&mut graph, cell));
    }
    let pose_fields = pose_fields
        .into_iter()
        .map(|name| push(&mut graph, Value::Bytes(name)))
        .collect();
    let header_key = push(&mut graph, Value::Bytes(b"header".to_vec()));
    let header = push(&mut graph, Value::List(header));
    let line_key = push(&mut graph, Value::Bytes(b"line".to_vec()));
    let line = push(&mut graph, Value::List(line));
    let keys_key = push(&mut graph, Value::Bytes(b"__keys__".to_vec()));
    let keys = push(&mut graph, Value::List(pose_fields));
    let state = push(
        &mut graph,
        Value::Dict(vec![
            (header_key, header),
            (line_key, line),
            (keys_key, keys),
        ]),
    );
    let class = push(&mut graph, Value::Bytes(b"util.Row".to_vec()));
    let row = push(&mut graph, Value::Instance { class, state });
    graph.root = push(&mut graph, Value::List(vec![row]));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::decode;
    use std::collections::BTreeMap;

    #[test]
    fn source_consumed_row_has_real_attributes_and_pose_components() -> Result<()> {
        let portrait = StoredPortrait {
            position: [1.0, 2.0, 3.0],
            fov: 0.5,
            poi: [4.0, 5.0, 6.0],
            background: 7,
            light: 10866,
            light_color: 10866,
            intensity: 0.75,
            pose: BTreeMap::from([
                (
                    b"HeadLookTarget".to_vec(),
                    StoredPose::Vector([0.1, 0.2, 0.3]),
                ),
                (b"PortraitPoseNumber".to_vec(), StoredPose::Scalar(2.0)),
                (b"SmileLeft".to_vec(), StoredPose::Scalar(0.4)),
            ]),
        };
        let limits = Limits::default();
        let output = response(&portrait, limits)?;
        let output = decode(&encode_legacy(&output, limits)?, limits)?;
        let Value::List(rows) = &output.nodes[output.root] else {
            panic!("portrait result sequence")
        };
        assert_eq!(rows.len(), 1);
        let Value::Instance { class, state } = output.nodes[rows[0]] else {
            panic!("stock row instance")
        };
        assert_eq!(resolve_bytes(&output, class, &[])?, b"util.Row");
        let Value::Dict(state) = &output.nodes[state] else {
            panic!("row state")
        };
        let member = |name: &[u8]| -> Result<usize> {
            state
                .iter()
                .find_map(|(key, value)| {
                    (resolve_bytes(&output, *key, &[]).ok()? == name).then_some(*value)
                })
                .ok_or_else(|| anyhow::anyhow!("missing row member"))
        };
        let Value::List(header) = &output.nodes[member(b"header")?] else {
            panic!("header")
        };
        let Value::List(line) = &output.nodes[member(b"line")?] else {
            panic!("line")
        };
        let Value::List(keys) = &output.nodes[member(b"__keys__")?] else {
            panic!("pose keys")
        };
        let fields = header
            .iter()
            .zip(line.iter())
            .map(|(name, value)| {
                Ok((
                    resolve_bytes(&output, *name, &[])?.to_vec(),
                    &output.nodes[*value],
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let pose_keys = keys
            .iter()
            .map(|id| Ok(resolve_bytes(&output, *id, &[])?))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(fields.get(b"cameraX".as_slice()), Some(&&Value::Float(1.0)));
        assert_eq!(
            fields.get(b"cameraPoiZ".as_slice()),
            Some(&&Value::Float(6.0))
        );
        assert_eq!(fields.get(b"lightID".as_slice()), Some(&&Value::Int(10866)));
        assert_eq!(
            fields.get(b"backgroundID".as_slice()),
            Some(&&Value::Int(7))
        );
        assert_eq!(
            fields.get(b"portraitPoseNumber".as_slice()),
            Some(&&Value::Float(2.0))
        );
        assert_eq!(
            fields.get(b"headLookTargetY".as_slice()),
            Some(&&Value::Float(0.2))
        );
        assert_eq!(
            fields.get(b"smileLeft".as_slice()),
            Some(&&Value::Float(0.4))
        );
        assert!(pose_keys.contains(&b"portraitPoseNumber".as_slice()));
        assert!(pose_keys.contains(&b"headLookTargetY".as_slice()));
        assert!(pose_keys.contains(&b"smileLeft".as_slice()));
        for non_pose in [
            b"lightID".as_slice(),
            b"lightColorID",
            b"lightIntensity",
            b"cameraPoiX",
            b"cameraFieldOfView",
            b"backgroundID",
        ] {
            assert!(!pose_keys.contains(&non_pose));
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires the designated private authority copy and installed target resources"]
    fn private_stored_portrait_is_owner_scoped_and_decodes() -> Result<()> {
        use anyhow::Context;
        use rusqlite::{Connection, OpenFlags};
        use std::path::PathBuf;

        let project = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let local = project.join("_local").canonicalize()?;
        let designated = local
            .join("research/customization-private-proof.sqlite")
            .canonicalize()?;
        let supplied = PathBuf::from(
            std::env::var_os("CRUCYSIAN_PRIVATE_DB_COPY")
                .context("private database copy required")?,
        )
        .canonicalize()?;
        ensure!(
            supplied == designated && supplied.starts_with(&local),
            "invalid private fixture path"
        );
        let db = Connection::open_with_flags(&supplied, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let schema: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            schema == crucysian_storage::SCHEMA_VERSION,
            "private fixture must already use the current schema"
        );
        let (account, character): (i64, i64) = db.query_row(
            "SELECT a.id,c.id FROM accounts a JOIN characters c ON c.account_id=a.id WHERE a.username=?1 AND c.name=?2 COLLATE NOCASE",
            ["wire_fixture", "Wire Pilot"], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let account = u64::try_from(account)?;
        drop(db);
        let storage = Storage::open(&supplied, 8)?;
        let client = project.join("../Client");
        let profile = crate::bulk_publication::test_client_profile(&storage)?;
        let proof = Arc::new(crate::bulk_publication::verify_native_bulk(
            &storage,
            &client,
            Arc::clone(&profile),
        )?);
        let baseline = Arc::new(crate::bulk_service::BulkBaseline::prepare_owned(proof)?);
        let strings: Arc<[Vec<u8>]> = profile.marshal_table().into();
        let catalog = Arc::new(CharacterCustomizationCatalog::prepare(
            baseline,
            strings.clone(),
        )?);
        let limits = Limits {
            bytes: 2 * 1024 * 1024,
            nodes: 65_536,
            depth: 32,
            container_items: 16_384,
            shared: 65_536,
        };
        let service = CharacterPortraitService::new(
            storage.clone(),
            BlockingWork::new(2)?,
            strings.clone(),
            catalog,
            limits,
        )?;
        let inner = Graph {
            root: 0,
            nodes: vec![
                Value::Tuple(vec![1, 2, 3]),
                Value::Int(1),
                Value::Bytes(b"GetPaperDollPortraitDataFor".to_vec()),
                Value::Tuple(vec![4]),
                Value::Int(character),
            ],
        };
        let outer = Graph {
            root: 0,
            nodes: vec![
                Value::Tuple(vec![1, 2]),
                Value::Int(0),
                Value::Bytes(encode_legacy(&inner, limits)?),
            ],
        };
        let request = ServiceRequest::decode(&outer, 0, &strings, limits)?;
        let result = service.handle(account, &request)?;
        let Value::List(rows) = &result.nodes[result.root] else {
            bail!("expected portrait rowset")
        };
        ensure!(rows.len() == 1, "expected one stored portrait");
        let Value::Instance { class, .. } = result.nodes[rows[0]] else {
            bail!("expected stock row instance")
        };
        ensure!(
            resolve_bytes(&result, class, &[])? == b"util.Row",
            "expected util.Row"
        );
        assert!(
            service
                .handle(
                    account.checked_add(1).context("account overflow")?,
                    &request
                )
                .is_err()
        );
        drop(service);
        storage.shutdown()?;
        Ok(())
    }
}

//! Source-bound reconstruction of the creation catalog.
//!
//! The target server tables are unavailable. Three ancestry label mappings
//! are explicit cross-version inferences, not certified historical rows.
//! No game text or catalog records are embedded in the executable.
use crate::{
    bulk_service::BulkBaseline,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use crucysian_domain::compatibility::matches_target_marshal_table;
use crucysian_protocol::{Graph, Limits, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::Path,
    sync::Arc,
};

const RECEIPT_SHA: &str = "703e826aae8324df404bb5e23112d9836fec9cc9bcebb3115ad5bd17cfcf76f7";
const LOCALIZATION_SHA: &str = "3a9bbaaf71288516d4de761d3a9810022b6d061ec9320e84df92fe67e373ef8e";
const SOURCES: [(u64, &str); 3] = [
    (
        2800006,
        "ca18ea19e6ed79cadf89b1c02e4a2cec83ff36da263121416500d44af12a5e83",
    ),
    (
        3200002,
        "f673a48f2cf956989eeac06a2aa73553fd5920faadcb75c54d43ce6f090008e7",
    ),
    (
        3200016,
        "e620c854c4e03b32792a560fa0a8b0e57d3ebfc1782e1ec871efb30c9bf948bf",
    ),
];
const BLOODLINE_COLUMNS: [(&str, i64); 20] = [
    ("bloodlineID", 3),
    ("bloodlineName", 130),
    ("raceID", 17),
    ("description", 130),
    ("maleDescription", 130),
    ("femaleDescription", 130),
    ("shipTypeID", 3),
    ("corporationID", 3),
    ("perception", 17),
    ("willpower", 17),
    ("charisma", 17),
    ("memory", 17),
    ("intelligence", 17),
    ("shortDescription", 130),
    ("shortMaleDescription", 130),
    ("shortFemaleDescription", 130),
    ("iconID", 3),
    ("bloodlineNameID", 3),
    ("descriptionID", 3),
    ("dataID", 3),
];

/// All decoding and filesystem work is blocking; prepare before exposing RPCs.
pub struct CharacterCreationCatalog {
    strings: Arc<[Vec<u8>]>,
    first: Arc<Graph>,
    extra: Arc<Graph>,
    choices: CreationChoices,
    // Pins the exact authority generation used to verify native data.
    _baseline: Arc<BulkBaseline>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CreationSelection {
    pub bloodline_id: i64,
    pub race_id: i64,
    pub gender_id: i64,
    pub ancestry_id: i64,
    pub school_id: i64,
    pub corporation_id: i64,
    pub ship_type_id: i64,
}
struct CreationChoices {
    bloodlines: BTreeMap<i64, (i64, i64)>,
    ancestries: BTreeMap<i64, i64>,
    schools: BTreeMap<i64, (i64, i64)>,
}
fn field(row: &Fields, name: &[u8]) -> Result<i64> {
    let mut values = row.iter().filter(|(key, _)| *key == name);
    let Some((_, Value::Int(value))) = values.next() else {
        bail!("creation choice field is missing or invalid");
    };
    ensure!(
        *value > 0 && values.next().is_none(),
        "ambiguous creation choice field"
    );
    Ok(*value)
}
impl CreationChoices {
    fn identity(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(b"crucysian-creation-choice-index-v1\0");
        hash.update(RECEIPT_SHA.as_bytes());
        for (&id, &(race, ship)) in &self.bloodlines {
            for value in [id, race, ship] {
                hash.update(value.to_le_bytes());
            }
        }
        for (&id, &bloodline) in &self.ancestries {
            for value in [id, bloodline] {
                hash.update(value.to_le_bytes());
            }
        }
        for (&id, &(race, corp)) in &self.schools {
            for value in [id, race, corp] {
                hash.update(value.to_le_bytes());
            }
        }
        hash.finalize().into()
    }
    fn prepare(data: &Data, bloodlines: &[Fields]) -> Result<Self> {
        let bloodlines = bloodlines
            .iter()
            .map(|row| {
                Ok((
                    field(row, b"bloodlineID")?,
                    (field(row, b"raceID")?, field(row, b"shipTypeID")?),
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let ancestries = data
            .ancestries
            .iter()
            .map(|row| Ok((field(row, b"ancestryID")?, field(row, b"bloodlineID")?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let schools = data
            .schools
            .iter()
            .map(|row| {
                Ok((
                    field(row, b"schoolID")?,
                    (field(row, b"raceID")?, field(row, b"corporationID")?),
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        ensure!(
            bloodlines.len() == 12 && ancestries.len() == 36 && schools.len() == 12,
            "creation choice index is incomplete"
        );
        Ok(Self {
            bloodlines,
            ancestries,
            schools,
        })
    }
}

impl CharacterCreationCatalog {
    pub(crate) fn identity(&self) -> [u8; 32] {
        self.choices.identity()
    }
    pub(crate) fn matches_baseline(&self, baseline: &Arc<BulkBaseline>) -> bool {
        Arc::ptr_eq(&self._baseline, baseline)
    }
    /// Accept only the reviewed private receipt and matching target sources.
    /// The client directory must remain quiescent throughout preparation.
    pub fn prepare(
        baseline: Arc<BulkBaseline>,
        client: &Path,
        strings: Arc<[Vec<u8>]>,
        receipt: &[u8],
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "client marshal string table mismatch"
        );
        verify_receipt(receipt)?;
        verify_localization(client)?;
        let proof = baseline.proof()?;
        verify_source_pins(proof.source_receipts().map(|s| (s.id, s.sha256)))?;
        let parsed: Json = serde_json::from_slice(receipt)?;
        let data = parse_receipt(&parsed)?;
        let bloodline_rows = proof.load_verified_source(3200002, 16 * 1024 * 1024)?;
        let mut bloodlines = Vec::new();
        let columns = bloodline_rows.columns();
        ensure!(
            columns.len() == BLOODLINE_COLUMNS.len()
                && columns
                    .iter()
                    .zip(BLOODLINE_COLUMNS)
                    .all(|(actual, (name, kind))| actual.name == name && actual.db_type == kind),
            "unexpected verified bloodline descriptor"
        );
        let mut seen = BTreeSet::new();
        for row in bloodline_rows.normalized_rows()? {
            let row = row?;
            let (
                NormalizedCell::Integer(id),
                NormalizedCell::Integer(race),
                NormalizedCell::Integer(name),
                NormalizedCell::Integer(description),
            ) = (row.cells[0], row.cells[2], row.cells[17], row.cells[18])
            else {
                bail!("unexpected bloodline cell type");
            };
            if data.bloodlines.get(&id) == Some(&race) {
                ensure!(
                    id > 0 && name > 0 && description > 0 && seen.insert(id),
                    "invalid or duplicate bloodline row"
                );
                let mut fields = Vec::with_capacity(columns.len());
                for ((name, kind), cell) in BLOODLINE_COLUMNS.into_iter().zip(row.cells) {
                    let value = match (kind, cell) {
                        (_, NormalizedCell::Null) => Value::None,
                        (3 | 17, NormalizedCell::Integer(value)) => Value::Int(value),
                        (130, NormalizedCell::Text(value)) => {
                            Value::Unicode(std::str::from_utf8(value)?.to_owned())
                        }
                        _ => bail!("unexpected verified bloodline field type"),
                    };
                    fields.push((name.as_bytes(), value));
                }
                bloodlines.push(fields);
            }
        }
        ensure!(
            bloodlines.len() == 12,
            "playable bloodlines do not match published rows"
        );
        let choices = CreationChoices::prepare(&data, &bloodlines)?;
        let first = response(&[(b"bloodlines", bloodlines)], limits)?;
        let extra = response(
            &[(b"ancestries", data.ancestries), (b"schools", data.schools)],
            limits,
        )?;
        Ok(Self {
            strings,
            first: Arc::new(first),
            extra: Arc::new(extra),
            choices,
            _baseline: baseline,
        })
    }

    pub(crate) fn selection(
        &self,
        bloodline: i64,
        ancestry: i64,
        school: i64,
        gender: i64,
    ) -> Result<CreationSelection> {
        ensure!([0, 1].contains(&gender), "unsupported creation gender");
        let &(race, ship) = self
            .choices
            .bloodlines
            .get(&bloodline)
            .context("unsupported playable bloodline")?;
        ensure!(
            self.choices.ancestries.get(&ancestry) == Some(&bloodline),
            "ancestry does not belong to bloodline"
        );
        let &(school_race, corporation) = self
            .choices
            .schools
            .get(&school)
            .context("unsupported school")?;
        ensure!(school_race == race, "school does not belong to race");
        Ok(CreationSelection {
            bloodline_id: bloodline,
            race_id: race,
            gender_id: gender,
            ancestry_id: ancestry,
            school_id: school,
            corporation_id: corporation,
            ship_type_id: ship,
        })
    }

    pub(crate) fn school_corporations(&self) -> impl Iterator<Item = (i64, i64)> + '_ {
        self.choices
            .schools
            .values()
            .map(|&(race, corp)| (corp, race))
    }
    pub(crate) fn rookie_ship_types(&self) -> impl Iterator<Item = i64> + '_ {
        self.choices.bloodlines.values().map(|&(_, ship)| ship)
    }

    fn handle(&self, request: &ServiceRequest) -> Result<Arc<Graph>> {
        let graph = request.graph();
        let method = match graph.nodes.get(request.method()) {
            Some(Value::Unicode(text)) => text.as_bytes(),
            _ => resolve_bytes(graph, request.method(), &self.strings)?,
        };
        ensure!(
            matches!(graph.nodes.get(request.args()), Some(Value::Tuple(args)) if args.is_empty()),
            "creation info takes no arguments"
        );
        if let Some(keywords) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(keywords), Some(Value::Dict(entries)) if entries.is_empty()),
                "creation info takes no keyword arguments"
            );
        }
        match method {
            b"GetCharCreationInfo" => Ok(Arc::clone(&self.first)),
            b"GetCharNewExtraCreationInfo" => Ok(Arc::clone(&self.extra)),
            _ => bail!("unsupported creation catalog method"),
        }
    }
}

impl ServiceHandler for CharacterCreationCatalog {
    fn call<'a>(
        &'a self,
        _session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move { self.handle(request) })
    }
}

fn verify_receipt(receipt: &[u8]) -> Result<()> {
    ensure!(
        receipt.len() <= 64 * 1024
            && base16ct::lower::encode_string(&Sha256::digest(receipt)) == RECEIPT_SHA,
        "creation catalog receipt mismatch"
    );
    Ok(())
}

fn verify_source_pins<'a>(sources: impl Iterator<Item = (u64, &'a str)>) -> Result<()> {
    let mut found = BTreeSet::new();
    for (id, digest) in sources {
        if let Some((_, expected)) = SOURCES.iter().find(|(required, _)| *required == id) {
            ensure!(
                found.insert(id) && digest == *expected,
                "creation source digest mismatch"
            );
        }
    }
    ensure!(
        found.len() == SOURCES.len(),
        "creation source not published"
    );
    Ok(())
}

fn verify_localization(client: &Path) -> Result<()> {
    let mut file = File::open(client.join("resLocalization.stuff"))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() == 59_856_466,
        "unexpected localization archive"
    );
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 65536];
    let mut bytes = 0u64;
    let mut bounded = (&mut file).take(meta.len() + 1);
    loop {
        let n = bounded.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
        bytes += n as u64;
    }
    ensure!(
        bytes == meta.len()
            && file.metadata()?.len() == meta.len()
            && base16ct::lower::encode_string(&digest.finalize()) == LOCALIZATION_SHA,
        "target localization archive changed"
    );
    Ok(())
}

type Fields = Vec<(&'static [u8], Value)>;
struct Data {
    bloodlines: BTreeMap<i64, i64>,
    ancestries: Vec<Fields>,
    schools: Vec<Fields>,
}

fn integer(value: &Json, key: &str) -> Result<i64> {
    let value = value
        .get(key)
        .and_then(Json::as_i64)
        .context("invalid creation catalog field")?;
    ensure!(value > 0, "invalid creation catalog value");
    Ok(value)
}

fn parse_receipt(json: &Json) -> Result<Data> {
    ensure!(
        json.get("format").and_then(Json::as_u64) == Some(1),
        "unsupported catalog receipt"
    );
    let blood = json
        .get("playable_bloodlines")
        .and_then(Json::as_object)
        .context("missing playable bloodlines")?;
    ensure!(blood.len() == 12, "invalid playable bloodline count");
    let mut bloodlines = BTreeMap::new();
    for (key, value) in blood {
        let id = key.parse::<i64>()?;
        let race = value.as_i64().context("invalid race")?;
        ensure!(
            id > 0 && [1, 2, 4, 8].contains(&race) && bloodlines.insert(id, race).is_none(),
            "invalid playable bloodline"
        );
    }
    let mut ancestry_groups = BTreeMap::<i64, usize>::new();
    let mut ids = BTreeSet::new();
    let mut ancestries: Vec<Fields> = Vec::new();
    let rows = json
        .get("ancestries")
        .and_then(Json::as_array)
        .context("missing ancestry records")?;
    ensure!(rows.len() == 36, "invalid ancestry count");
    for row in rows {
        let id = integer(row, "ancestryID")?;
        let bloodline = integer(row, "bloodlineID")?;
        let name = integer(row, "ancestryNameID")?;
        let description = integer(row, "descriptionID")?;
        ensure!(
            ids.insert(id) && bloodlines.contains_key(&bloodline),
            "invalid ancestry association"
        );
        *ancestry_groups.entry(bloodline).or_default() += 1;
        ancestries.push(vec![
            (b"ancestryID", Value::Int(id)),
            (b"bloodlineID", Value::Int(bloodline)),
            (b"ancestryNameID", Value::Int(name)),
            (b"descriptionID", Value::Int(description)),
        ]);
    }
    ensure!(
        bloodlines
            .keys()
            .all(|k| ancestry_groups.get(k) == Some(&3)),
        "incomplete ancestry groups"
    );
    let mut school_groups = BTreeMap::<i64, usize>::new();
    ids.clear();
    let mut schools: Vec<Fields> = Vec::new();
    let rows = json
        .get("schools")
        .and_then(Json::as_array)
        .context("missing school records")?;
    ensure!(rows.len() == 12, "invalid school count");
    for row in rows {
        let id = integer(row, "schoolID")?;
        let race = integer(row, "raceID")?;
        let name = integer(row, "schoolNameID")?;
        let description = integer(row, "descriptionID")?;
        let corp = integer(row, "corporationID")?;
        ensure!(
            ids.insert(id) && [1, 2, 4, 8].contains(&race),
            "invalid school association"
        );
        *school_groups.entry(race).or_default() += 1;
        schools.push(vec![
            (b"schoolID", Value::Int(id)),
            (b"raceID", Value::Int(race)),
            (b"schoolNameID", Value::Int(name)),
            (b"descriptionID", Value::Int(description)),
            (b"corporationID", Value::Int(corp)),
        ]);
    }
    ensure!(
        [1, 2, 4, 8]
            .iter()
            .all(|k| school_groups.get(k) == Some(&3)),
        "incomplete school groups"
    );
    Ok(Data {
        bloodlines,
        ancestries,
        schools,
    })
}

use crucysian_protocol::push;

// The target consumes objects by attribute; KeyVal and the dictionary split
// are project-selected compatible representations, not a historical descriptor.
fn response(groups: &[(&[u8], Vec<Fields>)], limits: Limits) -> Result<Graph> {
    let mut graph = Graph {
        root: 0,
        nodes: vec![Value::Bytes(b"util.KeyVal".to_vec())],
    };
    let mut result = Vec::new();
    for (name, rows) in groups {
        let key = push(&mut graph, Value::Bytes(name.to_vec()));
        let mut list = Vec::new();
        for row in rows {
            let mut fields = Vec::new();
            for (name, value) in row {
                let key = push(&mut graph, Value::Bytes(name.to_vec()));
                let value = push(&mut graph, value.clone());
                fields.push((key, value));
            }
            let state = push(&mut graph, Value::Dict(fields));
            list.push(push(&mut graph, Value::Instance { class: 0, state }));
        }
        let list = push(&mut graph, Value::List(list));
        result.push((key, list));
    }
    graph.root = push(&mut graph, Value::Dict(result));
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{decode, resolve_bytes};

    #[test]
    fn response_contains_attribute_records_in_mapping_lists() -> Result<()> {
        let row = vec![
            (b"ancestryID".as_slice(), Value::Int(7)),
            (b"bloodlineID".as_slice(), Value::Int(2)),
        ];
        let graph = response(&[(b"ancestries", vec![row])], Limits::default())?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Dict(groups) = &graph.nodes[graph.root] else {
            panic!("mapping")
        };
        assert_eq!(resolve_bytes(&graph, groups[0].0, &[])?, b"ancestries");
        let Value::List(rows) = &graph.nodes[groups[0].1] else {
            panic!("list")
        };
        let Value::Instance { class, state } = graph.nodes[rows[0]] else {
            panic!("record")
        };
        assert_eq!(resolve_bytes(&graph, class, &[])?, b"util.KeyVal");
        let Value::Dict(fields) = &graph.nodes[state] else {
            panic!("record fields")
        };
        assert_eq!(resolve_bytes(&graph, fields[0].0, &[])?, b"ancestryID");
        assert!(matches!(graph.nodes[fields[0].1], Value::Int(7)));
        assert_eq!(resolve_bytes(&graph, fields[1].0, &[])?, b"bloodlineID");
        assert!(matches!(graph.nodes[fields[1].1], Value::Int(2)));
        Ok(())
    }

    #[test]
    fn incomplete_receipts_never_produce_a_catalog() {
        assert!(parse_receipt(&serde_json::json!({})).is_err());
        assert!(
            parse_receipt(&serde_json::json!({
                "format": 1, "playable_bloodlines": {}, "ancestries": [], "schools": []
            }))
            .is_err()
        );
    }

    #[test]
    fn source_and_receipt_pins_fail_closed() -> Result<()> {
        assert!(verify_receipt(b"changed receipt").is_err());
        verify_source_pins(SOURCES.into_iter())?;
        assert!(verify_source_pins(SOURCES.into_iter().take(2)).is_err());
        let mut altered = SOURCES;
        altered[1].1 = "different";
        assert!(verify_source_pins(altered.into_iter()).is_err());
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("resLocalization.stuff"), b"changed")?;
        assert!(verify_localization(dir.path()).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires the private verified target client, catalog receipt, and published authority"]
    fn installed_catalog_preflight() -> Result<()> {
        let client = std::path::PathBuf::from(
            std::env::var_os("CRUCYSIAN_TEST_CLIENT").context("missing client path")?,
        );
        let db = std::path::PathBuf::from(
            std::env::var_os("CRUCYSIAN_TEST_DB").context("missing authority path")?,
        );
        let receipt = std::fs::read(
            std::env::var_os("CRUCYSIAN_TEST_CATALOG").context("missing receipt path")?,
        )?;
        let storage = crucysian_storage::Storage::open(db, 4)?;
        let profile = crate::bulk_publication::test_client_profile(&storage)?;
        let proof = Arc::new(crate::bulk_publication::verify_native_bulk(
            &storage,
            &client,
            Arc::clone(&profile),
        )?);
        let baseline = Arc::new(BulkBaseline::prepare_owned(Arc::clone(&proof))?);
        let strings: Arc<[Vec<u8>]> = profile.marshal_table().into();
        let catalog = CharacterCreationCatalog::prepare(
            Arc::clone(&baseline),
            &client,
            strings,
            &receipt,
            Limits::default(),
        )?;
        let first = decode(
            &encode_legacy(&catalog.first, Limits::default())?,
            Limits::default(),
        )?;
        let extra = decode(
            &encode_legacy(&catalog.extra, Limits::default())?,
            Limits::default(),
        )?;
        let Value::Dict(first_groups) = &first.nodes[first.root] else {
            panic!("first mapping")
        };
        let Value::List(bloodlines) = &first.nodes[first_groups[0].1] else {
            panic!("bloodlines")
        };
        assert_eq!(bloodlines.len(), 12);
        let source = proof.load_verified_source(3200002, 16 * 1024 * 1024)?;
        let mut matched = 0;
        for native in source.normalized_rows()? {
            let native = native?;
            let NormalizedCell::Integer(native_id) = native.cells[0] else {
                panic!("source identity")
            };
            let found = bloodlines.iter().find_map(|id| {
                let Value::Instance { state, .. } = first.nodes[*id] else {
                    return None;
                };
                let Value::Dict(fields) = &first.nodes[state] else {
                    return None;
                };
                matches!(first.nodes[fields[0].1], Value::Int(id) if id == native_id)
                    .then_some(fields)
            });
            let Some(fields) = found else { continue };
            assert_eq!(fields.len(), BLOODLINE_COLUMNS.len());
            for (i, ((key, val), (name, _))) in fields.iter().zip(BLOODLINE_COLUMNS).enumerate() {
                assert_eq!(resolve_bytes(&first, *key, &[])?, name.as_bytes());
                match (&first.nodes[*val], native.cells[i]) {
                    (Value::None, NormalizedCell::Null) => {}
                    (Value::Int(a), NormalizedCell::Integer(b)) => assert_eq!(*a, b),
                    (Value::Unicode(a), NormalizedCell::Text(b)) => assert_eq!(a.as_bytes(), b),
                    _ => panic!("bloodline field type mismatch"),
                }
            }
            matched += 1;
        }
        assert_eq!(matched, 12);
        drop(source);
        let Value::Dict(extra_groups) = &extra.nodes[extra.root] else {
            panic!("extra mapping")
        };
        assert_eq!(extra_groups.len(), 2);
        assert!(matches!(&extra.nodes[extra_groups[0].1], Value::List(rows) if rows.len() == 36));
        assert!(matches!(&extra.nodes[extra_groups[1].1], Value::List(rows) if rows.len() == 12));
        drop(catalog);
        drop(baseline);
        drop(proof);
        storage.shutdown()?;
        Ok(())
    }
}

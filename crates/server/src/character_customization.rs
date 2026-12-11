//! Source-shaped character customization validation.
//! No Python object is constructed and this is not a historical rules claim.
use crate::bulk_service::BulkBaseline;
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::{NativeRowset, NormalizedCell};
use crucysian_domain::compatibility::{
    EXPECTED_MARSHAL_STRING_TABLE_SHA256, matches_target_marshal_table,
};
use crucysian_protocol::{Graph, Limits, NodeId, Value, resolve_bytes};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const LIGHTS: [i64; 7] = [10866, 10742, 10743, 10744, 10745, 10746, 10747];
const LIGHT_COLORS: [i64; 7] = [10866, 10748, 10749, 10750, 10751, 10752, 10753];
const POSES: [&[u8]; 22] = [
    b"PortraitPoseNumber",
    b"HeadLookTarget",
    b"HeadTilt",
    b"OrientChar",
    b"BrowLeftCurl",
    b"BrowLeftTighten",
    b"BrowLeftUpDown",
    b"BrowRightCurl",
    b"BrowRightTighten",
    b"BrowRightUpDown",
    b"EyeClose",
    b"EyesLookVertical",
    b"EyesLookHorizontal",
    b"SquintLeft",
    b"SquintRight",
    b"JawSideways",
    b"JawUp",
    b"PuckerLips",
    b"FrownLeft",
    b"FrownRight",
    b"SmileLeft",
    b"SmileRight",
];

/// This explicit opt-in validates catalog membership and bounded field shapes;
/// target restriction-mask and historical server policy are not established.
#[derive(Clone, Copy, Debug)]
pub enum MembershipPolicy {
    MembershipOnly,
}

pub struct CharacterCustomizationCatalog {
    baseline: Arc<BulkBaseline>,
    strings: Arc<[Vec<u8>]>,
    modifier: BTreeSet<i64>,
    resource: BTreeMap<i64, (i64, Option<i64>)>,
    sculpt: BTreeSet<i64>,
    color: BTreeSet<i64>,
    names: BTreeSet<i64>,
    restrictions: BTreeSet<(i64, i64)>,
    bloodlines: BTreeSet<i64>,
    graphics: BTreeSet<i64>,
}
pub struct ValidatedCustomization {
    appearance: Vec<u8>,
    portrait: Vec<u8>,
    sha: [u8; 32],
    generation: u64,
    manifest: String,
    required_apparel: Vec<i64>,
}

/// Fully checked values recovered from the project's bounded CPP1 encoding.
pub(crate) struct StoredPortrait {
    pub position: [f64; 3],
    pub fov: f64,
    pub poi: [f64; 3],
    pub background: i64,
    pub light: i64,
    pub light_color: i64,
    pub intensity: f64,
    pub pose: BTreeMap<Vec<u8>, StoredPose>,
}
pub(crate) enum StoredPose {
    Scalar(f64),
    Vector([f64; 3]),
}

pub(crate) struct StoredAppearance {
    pub hair_darkness: f64,
    pub sculpts: Vec<StoredSculpt>,
    pub modifiers: Vec<StoredModifier>,
    pub colors: Vec<StoredColor>,
}
pub(crate) struct StoredSculpt {
    pub location_id: i64,
    pub weights: [Option<f64>; 3],
}
pub(crate) struct StoredModifier {
    pub location_id: i64,
    pub resource_id: i64,
    pub variation: Option<i64>,
}
pub(crate) struct StoredColor {
    pub color_id: i64,
    pub name_a: i64,
    pub name_bc: i64,
    pub weight: f64,
    pub gloss: f64,
}

struct PortraitReader<'a> {
    input: &'a [u8],
    offset: usize,
}
impl<'a> PortraitReader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(n)
            .context("portrait offset overflow")?;
        let value = self
            .input
            .get(self.offset..end)
            .context("truncated portrait encoding")?;
        self.offset = end;
        Ok(value)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn integer(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into()?))
    }
    fn float(&mut self) -> Result<f64> {
        let value = f64::from_bits(u64::from_le_bytes(self.take(8)?.try_into()?));
        ensure!(value.is_finite(), "non-finite stored portrait value");
        Ok(value)
    }
    fn vector(&mut self) -> Result<[f64; 3]> {
        Ok([self.float()?, self.float()?, self.float()?])
    }
    fn count(&mut self, max: usize) -> Result<usize> {
        let count = u32::from_le_bytes(self.take(4)?.try_into()?) as usize;
        ensure!(count <= max, "stored appearance row budget");
        Ok(count)
    }
    fn optional_float(&mut self) -> Result<Option<f64>> {
        match self.byte()? {
            0 => Ok(None),
            1 => Ok(Some(self.float()?)),
            _ => bail!("invalid stored optional float marker"),
        }
    }
    fn optional_integer(&mut self) -> Result<Option<i64>> {
        match self.byte()? {
            0 => Ok(None),
            1 => Ok(Some(self.integer()?)),
            _ => bail!("invalid stored optional integer marker"),
        }
    }
}

impl StoredAppearance {
    /// Reconstruct the write contract only for canonical revalidation. The CQ
    /// read projection separately handles its different names/null semantics.
    pub(crate) fn append_input_graph(&self, graph: &mut Graph) -> NodeId {
        use crucysian_protocol::push;
        fn named(graph: &mut Graph, name: &[u8], values: Vec<NodeId>) -> NodeId {
            let class = push(graph, Value::Global(name.to_vec()));
            let mut args = vec![class];
            args.extend(values);
            let args = push(graph, Value::Tuple(args));
            let data = push(graph, Value::Tuple(vec![args]));
            push(
                graph,
                Value::NewObj {
                    data,
                    list: vec![],
                    dict: vec![],
                },
            )
        }
        let hair = push(graph, Value::Float(self.hair_darkness));
        let appearance = named(graph, b"paperDoll.AppearanceRow", vec![hair]);
        let mut sculpts = Vec::with_capacity(self.sculpts.len());
        for row in &self.sculpts {
            let mut fields = vec![push(graph, Value::Int(row.location_id))];
            fields.extend(
                row.weights
                    .map(|v| push(graph, v.map_or(Value::None, Value::Float))),
            );
            sculpts.push(named(graph, b"paperDoll.SculptingRow", fields));
        }
        let sculpts = push(graph, Value::List(sculpts));
        let mut modifiers = Vec::with_capacity(self.modifiers.len());
        for row in &self.modifiers {
            let fields = vec![
                push(graph, Value::Int(row.location_id)),
                push(graph, Value::Int(row.resource_id)),
                push(graph, row.variation.map_or(Value::None, Value::Int)),
            ];
            modifiers.push(named(graph, b"paperDoll.ModifierRow", fields));
        }
        let modifiers = push(graph, Value::List(modifiers));
        let mut colors = Vec::with_capacity(self.colors.len());
        for row in &self.colors {
            let fields = vec![
                push(graph, Value::Int(row.color_id)),
                push(graph, Value::Int(row.name_a)),
                push(graph, Value::Int(row.name_bc)),
                push(graph, Value::Float(row.weight)),
                push(graph, Value::Float(row.gloss)),
            ];
            colors.push(named(graph, b"paperDoll.ColorSelectionRow", fields));
        }
        let colors = push(graph, Value::List(colors));
        let mut state = Vec::with_capacity(4);
        for (name, value) in [
            (b"appearance".as_slice(), appearance),
            (b"sculpts", sculpts),
            (b"modifiers", modifiers),
            (b"colors", colors),
        ] {
            let name = push(graph, Value::Bytes(name.to_vec()));
            state.push((name, value));
        }
        let state = push(graph, Value::Dict(state));
        let class = push(graph, Value::Bytes(b"util.KeyVal".to_vec()));
        push(graph, Value::Instance { class, state })
    }
}

impl StoredPortrait {
    fn as_input_graph(&self) -> (Graph, NodeId) {
        use crucysian_protocol::push;
        fn vector(graph: &mut Graph, values: [f64; 3]) -> NodeId {
            let items = values
                .into_iter()
                .map(|v| push(graph, Value::Float(v)))
                .collect();
            push(graph, Value::Tuple(items))
        }
        let mut graph = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        let position = vector(&mut graph, self.position);
        let fov = push(&mut graph, Value::Float(self.fov));
        let poi = vector(&mut graph, self.poi);
        let background = push(&mut graph, Value::Int(self.background));
        let light = push(&mut graph, Value::Int(self.light));
        let light_color = push(&mut graph, Value::Int(self.light_color));
        let intensity = push(&mut graph, Value::Float(self.intensity));
        let mut poses = Vec::new();
        for (name, value) in &self.pose {
            let key = push(&mut graph, Value::Bytes(name.clone()));
            let value = match value {
                StoredPose::Scalar(v) => push(&mut graph, Value::Float(*v)),
                StoredPose::Vector(v) => vector(&mut graph, *v),
            };
            poses.push((key, value));
        }
        let poses = push(&mut graph, Value::Dict(poses));
        let mut fields = Vec::new();
        for (name, value) in [
            (b"cameraPosition".as_slice(), position),
            (b"cameraFieldOfView".as_slice(), fov),
            (b"cameraPoi".as_slice(), poi),
            (b"backgroundID".as_slice(), background),
            (b"lightID".as_slice(), light),
            (b"lightColorID".as_slice(), light_color),
            (b"lightIntensity".as_slice(), intensity),
            (b"poseData".as_slice(), poses),
        ] {
            let key = push(&mut graph, Value::Bytes(name.to_vec()));
            fields.push((key, value));
        }
        let state = push(&mut graph, Value::Dict(fields));
        let class = push(&mut graph, Value::Bytes(b"util.KeyVal".to_vec()));
        let root = push(&mut graph, Value::Instance { class, state });
        graph.root = root;
        (graph, root)
    }
}
impl ValidatedCustomization {
    pub fn appearance(&self) -> &[u8] {
        &self.appearance
    }
    pub fn portrait(&self) -> &[u8] {
        &self.portrait
    }
    /// Transfer canonical blobs to storage without copying their allocations.
    pub fn into_blobs(self) -> (Vec<u8>, Vec<u8>) {
        (self.appearance, self.portrait)
    }
    pub fn canonical_sha256(&self) -> [u8; 32] {
        self.sha
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn manifest_sha256(&self) -> &str {
        &self.manifest
    }
    /// Associations from the pinned resource catalog, not proof of ownership.
    pub fn required_apparel(&self) -> &[i64] {
        &self.required_apparel
    }
}
fn integer(cell: NormalizedCell<'_>) -> Result<i64> {
    if let NormalizedCell::Integer(n) = cell {
        Ok(n)
    } else {
        bail!("invalid catalog integer")
    }
}
fn columns(rows: &NativeRowset, names: &[&str]) -> Result<()> {
    ensure!(
        rows.columns().len() == names.len()
            && rows.columns().iter().zip(names).all(|(c, n)| c.name == *n),
        "customization catalog descriptor mismatch"
    );
    ensure!(
        rows.source().rows <= 16_384,
        "customization catalog row budget"
    );
    Ok(())
}
impl CharacterCustomizationCatalog {
    /// Decode only canonical server-owned CCA1/CPP1. The existing creation
    /// validator remains the sole membership/range rule implementation.
    pub(crate) fn decode_stored_appearance(
        &self,
        appearance: &[u8],
        portrait: &[u8],
        gender: u8,
        bloodline: u64,
        limits: Limits,
    ) -> Result<StoredAppearance> {
        ensure!(
            appearance.len() <= 1024 * 1024 && appearance.len() <= limits.bytes,
            "stored appearance byte budget"
        );
        let portrait_value = self.decode_stored_portrait(portrait, limits)?;
        let mut reader = PortraitReader {
            input: appearance,
            offset: 0,
        };
        ensure!(
            reader.take(4)? == b"CCA1",
            "unsupported stored appearance format"
        );
        let hair_darkness = reader.float()?;
        let max_rows = limits.container_items.min(4096);
        let count = reader.count(max_rows)?;
        let mut sculpts = Vec::with_capacity(count);
        for _ in 0..count {
            sculpts.push(StoredSculpt {
                location_id: reader.integer()?,
                weights: [
                    reader.optional_float()?,
                    reader.optional_float()?,
                    reader.optional_float()?,
                ],
            });
        }
        let count = reader.count(max_rows)?;
        let mut modifiers = Vec::with_capacity(count);
        for _ in 0..count {
            modifiers.push(StoredModifier {
                location_id: reader.integer()?,
                resource_id: reader.integer()?,
                variation: reader.optional_integer()?,
            });
        }
        let count = reader.count(max_rows)?;
        let mut colors = Vec::with_capacity(count);
        for _ in 0..count {
            colors.push(StoredColor {
                color_id: reader.integer()?,
                name_a: reader.integer()?,
                name_bc: reader.integer()?,
                weight: reader.float()?,
                gloss: reader.float()?,
            });
        }
        ensure!(
            reader.offset == appearance.len(),
            "trailing stored appearance data"
        );
        let result = StoredAppearance {
            hair_darkness,
            sculpts,
            modifiers,
            colors,
        };
        let (mut graph, portrait_root) = portrait_value.as_input_graph();
        ensure!(
            graph.nodes.len()
                + 15
                + result.sculpts.len() * 8
                + result.modifiers.len() * 7
                + result.colors.len() * 9
                <= limits.nodes,
            "stored appearance graph budget"
        );
        let appearance_root = result.append_input_graph(&mut graph);
        let checked = self.validate(
            &graph,
            appearance_root,
            portrait_root,
            i64::from(gender),
            i64::try_from(bloodline)?,
            limits,
            MembershipPolicy::MembershipOnly,
        )?;
        ensure!(
            checked.appearance() == appearance && checked.portrait() == portrait,
            "noncanonical stored customization encoding"
        );
        Ok(result)
    }
    pub(crate) fn matches_baseline(&self, baseline: &Arc<BulkBaseline>) -> bool {
        Arc::ptr_eq(&self.baseline, baseline)
    }
    pub(crate) fn matches_strings(&self, strings: &Arc<[Vec<u8>]>) -> bool {
        Arc::ptr_eq(&self.strings, strings)
    }
    pub(crate) fn matches_storage(&self, storage: &crucysian_storage::Storage) -> Result<bool> {
        Ok(self.baseline.proof()?.uses_storage(storage))
    }
    pub(crate) fn publication(&self) -> (u64, &str) {
        (self.baseline.generation(), self.baseline.manifest_sha256())
    }
    pub(crate) fn supports_identity(&self, bloodline: u64, gender: u8) -> bool {
        gender <= 1 && i64::try_from(bloodline).is_ok_and(|id| self.bloodlines.contains(&id))
    }

    /// Decode only the project-owned CPP1 encoding and re-run the same source
    /// membership and range validation used at creation. No pickle is read.
    pub(crate) fn decode_stored_portrait(
        &self,
        input: &[u8],
        limits: Limits,
    ) -> Result<StoredPortrait> {
        ensure!(
            input.len() <= 1024 * 1024
                && input.len() <= limits.bytes
                && limits.nodes > 0
                && limits.bytes > 0
                && limits.container_items >= 8
                && limits.depth >= 8,
            "invalid stored portrait bounds"
        );
        let mut reader = PortraitReader { input, offset: 0 };
        ensure!(
            reader.take(4)? == b"CCP1",
            "unsupported stored portrait format"
        );
        let position = reader.vector()?;
        let fov = reader.float()?;
        let poi = reader.vector()?;
        let background = reader.integer()?;
        let light = reader.integer()?;
        let light_color = reader.integer()?;
        let intensity = reader.float()?;
        let count = u32::from_le_bytes(reader.take(4)?.try_into()?) as usize;
        ensure!(
            count <= POSES.len() && count <= limits.container_items,
            "stored pose count exceeds limit"
        );
        let mut pose = BTreeMap::new();
        for _ in 0..count {
            let len = reader.byte()? as usize;
            ensure!((1..=64).contains(&len), "invalid stored pose name");
            let name = reader.take(len)?;
            ensure!(POSES.contains(&name), "unknown stored pose name");
            let kind = reader.byte()?;
            let value = match (name, kind) {
                (b"HeadLookTarget", 1) => StoredPose::Vector(reader.vector()?),
                (name, 0) if name != b"HeadLookTarget" => StoredPose::Scalar(reader.float()?),
                _ => bail!("invalid stored pose type"),
            };
            ensure!(
                pose.insert(name.to_vec(), value).is_none(),
                "duplicate stored pose name"
            );
        }
        ensure!(
            reader.offset == input.len(),
            "trailing stored portrait data"
        );
        ensure!(
            matches!(
                pose.get(b"HeadLookTarget".as_slice()),
                Some(StoredPose::Vector(_))
            ),
            "stored portrait has no head-look target"
        );
        let result = StoredPortrait {
            position,
            fov,
            poi,
            background,
            light,
            light_color,
            intensity,
            pose,
        };
        let (graph, root) = result.as_input_graph();
        ensure!(
            graph.nodes.len() <= limits.nodes,
            "stored portrait graph exceeds limit"
        );
        ensure!(
            self.encode_portrait(&graph, root, limits)? == input,
            "noncanonical stored portrait encoding"
        );
        Ok(result)
    }
    /// Blocking. Verify every source again against the same pinned authority.
    pub fn prepare(baseline: Arc<BulkBaseline>, strings: Arc<[Vec<u8>]>) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "marshal table mismatch"
        );
        let proof = baseline.proof()?;
        let load = |id| -> Result<NativeRowset> {
            let r = proof.load_verified_source(id, 32 * 1024 * 1024)?;
            ensure!(
                r.source().string_table_sha256 == EXPECTED_MARSHAL_STRING_TABLE_SHA256,
                "source string table mismatch"
            );
            Ok(r)
        };
        let mut modifier = BTreeSet::new();
        let rows = load(2001600002)?;
        columns(
            &rows,
            &["modifierLocationID", "modifierKey", "variationKey"],
        )?;
        for row in rows.normalized_rows()? {
            let row = row?;
            let id = integer(row.cells[0])?;
            ensure!(id > 0 && modifier.insert(id), "invalid modifier ID");
        }
        drop(rows);
        let mut resource = BTreeMap::new();
        let rows = load(2001600003)?;
        columns(
            &rows,
            &[
                "paperdollResourceID",
                "resGender",
                "resPath",
                "restrictions",
                "typeID",
            ],
        )?;
        for row in rows.normalized_rows()? {
            let row = row?;
            let id = integer(row.cells[0])?;
            let gender = integer(row.cells[1])?;
            let _mask = integer(row.cells[3])?;
            let type_id = match row.cells[4] {
                NormalizedCell::Null => None,
                NormalizedCell::Integer(value) => Some(value),
                _ => bail!("invalid resource type ID"),
            };
            ensure!(
                id > 0
                    && (0..=1).contains(&gender)
                    && resource.insert(id, (gender, type_id)).is_none(),
                "invalid resource ID"
            );
        }
        drop(rows);
        let mut sculpt = BTreeSet::new();
        let rows = load(2001600004)?;
        columns(
            &rows,
            &["sculptLocationID", "weightKeyCategory", "weightKeyPrefix"],
        )?;
        for row in rows.normalized_rows()? {
            let row = row?;
            let id = integer(row.cells[0])?;
            ensure!(id > 0 && sculpt.insert(id), "invalid sculpt ID");
        }
        drop(rows);
        let mut color = BTreeSet::new();
        let rows = load(2001600005)?;
        columns(
            &rows,
            &[
                "colorID",
                "colorKey",
                "hasSecondary",
                "hasWeight",
                "hasGloss",
            ],
        )?;
        for row in rows.normalized_rows()? {
            let row = row?;
            let id = integer(row.cells[0])?;
            ensure!(id > 0 && color.insert(id), "invalid color ID");
        }
        drop(rows);
        let mut names = BTreeSet::new();
        let rows = load(2001600006)?;
        columns(&rows, &["colorNameID", "colorName"])?;
        for row in rows.normalized_rows()? {
            let row = row?;
            let id = integer(row.cells[0])?;
            ensure!(id > 0 && names.insert(id), "invalid color name ID");
        }
        drop(rows);
        let mut restrictions = BTreeSet::new();
        let rows = load(2001600007)?;
        columns(&rows, &["colorNameID", "gender", "restrictions"])?;
        for row in rows.normalized_rows()? {
            let row = row?;
            let id = integer(row.cells[0])?;
            let gender = integer(row.cells[1])?;
            let _mask = integer(row.cells[2])?;
            ensure!(
                names.contains(&id)
                    && (0..=1).contains(&gender)
                    && restrictions.insert((id, gender)),
                "invalid color restriction row"
            );
        }
        drop(rows);
        let mut bloodlines = BTreeSet::new();
        let rows = load(3200002)?;
        ensure!(
            rows.columns().len() == 20
                && rows.columns()[0].name == "bloodlineID"
                && rows.columns()[2].name == "raceID",
            "invalid bloodline descriptor"
        );
        for row in rows.normalized_rows()? {
            let row = row?;
            let id = integer(row.cells[0])?;
            let race = integer(row.cells[2])?;
            if [1, 2, 4, 8].contains(&race) {
                ensure!(id > 0 && bloodlines.insert(id), "invalid bloodline ID");
            }
        }
        drop(rows);
        ensure!(bloodlines.len() == 12, "unexpected playable bloodlines");
        let mut graphics = BTreeSet::new();
        let rows = load(2001800001)?;
        ensure!(
            rows.columns().len() == 19
                && rows.columns()[0].name == "graphicID"
                && rows.columns()[1].name == "graphicFile",
            "invalid graphics descriptor"
        );
        for row in rows.normalized_rows()? {
            let row = row?;
            let id = integer(row.cells[0])?;
            ensure!(id > 0 && graphics.insert(id), "invalid graphics ID");
        }
        drop(rows);
        ensure!(
            LIGHTS
                .iter()
                .chain(LIGHT_COLORS.iter())
                .all(|x| graphics.contains(x)),
            "portrait light graphics missing"
        );
        Ok(Self {
            baseline,
            strings,
            modifier,
            resource,
            sculpt,
            color,
            names,
            restrictions,
            bloodlines,
            graphics,
        })
    }
    /// Validate inert graphs only. Caller must separately validate the remaining
    /// five creation arguments and enforce this exact policy at the RPC.
    #[allow(clippy::too_many_arguments)] // Mirrors the explicitly reviewed adapter contract.
    pub fn validate(
        &self,
        graph: &Graph,
        char_info: NodeId,
        portrait_info: NodeId,
        gender: i64,
        bloodline: i64,
        limits: Limits,
        _policy: MembershipPolicy,
    ) -> Result<ValidatedCustomization> {
        ensure!(
            (0..=1).contains(&gender) && self.bloodlines.contains(&bloodline),
            "invalid gender or bloodline"
        );
        ensure!(
            limits.nodes > 0
                && graph.nodes.len() <= limits.nodes
                && limits.bytes > 0
                && limits.container_items >= 8
                && limits.depth >= 8,
            "invalid customization bounds"
        );
        let fields = keyval(
            graph,
            char_info,
            &self.strings,
            &[b"appearance", b"sculpts", b"colors", b"modifiers"],
        )?;
        let hair = row(
            graph,
            fields[b"appearance".as_slice()],
            &self.strings,
            b"paperDoll.AppearanceRow",
            1,
        )?;
        let hair = number(graph, hair[0], 1.0)?;
        ensure!(hair >= 0.0, "invalid hair darkness");
        let sculpts = sequence(
            graph,
            fields[b"sculpts".as_slice()],
            limits.container_items.min(4096),
        )?;
        let mut sculpt_rows = BTreeMap::new();
        for &id in sculpts {
            let r = row(graph, id, &self.strings, b"paperDoll.SculptingRow", 4)?;
            let key = int(graph, r[0])?;
            ensure!(self.sculpt.contains(&key), "unknown sculpt ID");
            let v = [
                optional_number(graph, r[1], 1.0)?,
                optional_number(graph, r[2], 1.0)?,
                optional_number(graph, r[3], 1.0)?,
            ];
            ensure!(sculpt_rows.insert(key, v).is_none(), "duplicate sculpt ID");
        }
        let mods = sequence(
            graph,
            fields[b"modifiers".as_slice()],
            limits.container_items.min(4096),
        )?;
        let mut mod_rows = BTreeMap::new();
        for &id in mods {
            let r = row(graph, id, &self.strings, b"paperDoll.ModifierRow", 3)?;
            let key = int(graph, r[0])?;
            let resource = int(graph, r[1])?;
            ensure!(
                self.modifier.contains(&key)
                    && self.resource.get(&resource).is_some_and(|v| v.0 == gender),
                "unknown or wrong-gender modifier resource"
            );
            let variation = optional_int(graph, r[2])?;
            ensure!(
                variation.is_none_or(|n| (0..=i32::MAX as i64).contains(&n)),
                "invalid variation"
            );
            ensure!(
                mod_rows.insert(key, (resource, variation)).is_none(),
                "duplicate modifier ID"
            );
        }
        let colors = sequence(
            graph,
            fields[b"colors".as_slice()],
            limits.container_items.min(4096),
        )?;
        let mut color_rows = BTreeMap::new();
        for &id in colors {
            let r = row(graph, id, &self.strings, b"paperDoll.ColorSelectionRow", 5)?;
            let key = int(graph, r[0])?;
            let a = int(graph, r[1])?;
            let bc = int(graph, r[2])?;
            ensure!(
                self.color.contains(&key)
                    && (a == 0 || self.names.contains(&a))
                    && (bc == 0 || self.names.contains(&bc)),
                "unknown color ID"
            );
            let weight = number(graph, r[3], 1.0)?;
            let gloss = number(graph, r[4], 1.0)?;
            ensure!(
                (0.0..=1.0).contains(&weight) && (0.0..=1.0).contains(&gloss),
                "invalid color weight"
            );
            ensure!(
                color_rows.insert(key, (a, bc, weight, gloss)).is_none(),
                "duplicate color ID"
            );
        }
        let required_apparel: Vec<i64> = mod_rows
            .values()
            .filter_map(|(resource, _)| self.resource.get(resource).and_then(|v| v.1))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut appearance = Vec::new();
        appearance.extend_from_slice(b"CCA1");
        put_float(&mut appearance, hair);
        put_count(&mut appearance, sculpt_rows.len())?;
        for (id, values) in sculpt_rows {
            put_int(&mut appearance, id);
            for n in values {
                put_option_float(&mut appearance, n)
            }
        }
        put_count(&mut appearance, mod_rows.len())?;
        for (id, (resource, variation)) in mod_rows {
            put_int(&mut appearance, id);
            put_int(&mut appearance, resource);
            put_option_int(&mut appearance, variation)
        }
        put_count(&mut appearance, color_rows.len())?;
        for (id, (a, b, weight, gloss)) in color_rows {
            put_int(&mut appearance, id);
            put_int(&mut appearance, a);
            put_int(&mut appearance, b);
            put_float(&mut appearance, weight);
            put_float(&mut appearance, gloss)
        }
        let portrait = self.encode_portrait(graph, portrait_info, limits)?;
        ensure!(
            appearance
                .len()
                .checked_add(portrait.len())
                .is_some_and(|n| n <= limits.bytes),
            "customization bytes exceed limit"
        );
        let mut digest = Sha256::new();
        digest.update(b"crucysian-customization-v1\0");
        digest.update(gender.to_le_bytes());
        digest.update(bloodline.to_le_bytes());
        digest.update((appearance.len() as u64).to_le_bytes());
        digest.update(&appearance);
        digest.update((portrait.len() as u64).to_le_bytes());
        digest.update(&portrait);
        let _ = &self.restrictions; // Loaded and pinned; nonzero mask semantics remain unproven.
        Ok(ValidatedCustomization {
            appearance,
            portrait,
            sha: digest.finalize().into(),
            generation: self.baseline.generation(),
            manifest: self.baseline.manifest_sha256().to_owned(),
            required_apparel,
        })
    }
    // Shared by input validation and the bounded stored-format decoder.
    fn encode_portrait(
        &self,
        graph: &Graph,
        portrait_info: NodeId,
        limits: Limits,
    ) -> Result<Vec<u8>> {
        let p = keyval(
            graph,
            portrait_info,
            &self.strings,
            &[
                b"cameraPosition",
                b"cameraFieldOfView",
                b"cameraPoi",
                b"backgroundID",
                b"lightID",
                b"lightColorID",
                b"lightIntensity",
                b"poseData",
            ],
        )?;
        let pos = vector(graph, p[b"cameraPosition".as_slice()])?;
        let poi = vector(graph, p[b"cameraPoi".as_slice()])?;
        let fov = number(
            graph,
            p[b"cameraFieldOfView".as_slice()],
            std::f64::consts::PI,
        )?;
        ensure!(fov > 0.0 && fov < std::f64::consts::PI, "invalid FOV");
        let background = int(graph, p[b"backgroundID".as_slice()])?;
        let light = int(graph, p[b"lightID".as_slice()])?;
        let light_color = int(graph, p[b"lightColorID".as_slice()])?;
        ensure!(
            (1..=81).contains(&background)
                && LIGHTS.contains(&light)
                && LIGHT_COLORS.contains(&light_color)
                && self.graphics.contains(&light)
                && self.graphics.contains(&light_color),
            "invalid portrait resource"
        );
        let intensity = number(graph, p[b"lightIntensity".as_slice()], 1000.0)?;
        ensure!(intensity >= 0.0, "invalid light intensity");
        let pose = dict(
            graph,
            p[b"poseData".as_slice()],
            &self.strings,
            POSES.len().min(limits.container_items),
        )?;
        ensure!(
            pose.contains_key(b"PortraitPoseNumber".as_slice()),
            "missing portrait pose"
        );
        ensure!(
            pose.contains_key(b"HeadLookTarget".as_slice()),
            "missing portrait head-look target"
        );
        let mut portrait = Vec::new();
        portrait.extend_from_slice(b"CCP1");
        for n in pos {
            put_float(&mut portrait, n)
        }
        put_float(&mut portrait, fov);
        for n in poi {
            put_float(&mut portrait, n)
        }
        put_int(&mut portrait, background);
        put_int(&mut portrait, light);
        put_int(&mut portrait, light_color);
        put_float(&mut portrait, intensity);
        put_count(&mut portrait, pose.len())?;
        for (name, id) in pose {
            ensure!(POSES.contains(&name), "unknown pose field");
            portrait.push(u8::try_from(name.len())?);
            portrait.extend_from_slice(name);
            if name == b"HeadLookTarget" {
                portrait.push(1);
                for n in vector(graph, id)? {
                    put_float(&mut portrait, n)
                }
            } else {
                portrait.push(0);
                let n = number(graph, id, 1_000_000.0)?;
                if name == b"PortraitPoseNumber" {
                    ensure!(
                        (0.0..6.0).contains(&n) && n.fract() == 0.0,
                        "invalid portrait pose"
                    );
                }
                put_float(&mut portrait, n);
            }
        }
        Ok(portrait)
    }
}
fn value(g: &Graph, id: NodeId) -> Result<&Value> {
    g.nodes.get(id).context("invalid customization node")
}
fn text<'a>(g: &'a Graph, id: NodeId, t: &'a [Vec<u8>]) -> Result<&'a [u8]> {
    match value(g, id)? {
        Value::Unicode(s) => Ok(s.as_bytes()),
        Value::Bytes(_) | Value::StringTable(_) => Ok(resolve_bytes(g, id, t)?),
        _ => bail!("expected text"),
    }
}
fn int(g: &Graph, id: NodeId) -> Result<i64> {
    crate::bulk_service::integer(value(g, id)?)
}
fn optional_int(g: &Graph, id: NodeId) -> Result<Option<i64>> {
    if matches!(value(g, id)?, Value::None) {
        Ok(None)
    } else {
        Ok(Some(int(g, id)?))
    }
}
fn number(g: &Graph, id: NodeId, abs: f64) -> Result<f64> {
    let n = match value(g, id)? {
        Value::Float(n) => *n,
        Value::Int(n) => *n as f64,
        _ => bail!("expected numeric field"),
    };
    ensure!(
        n.is_finite() && n.abs() <= abs,
        "numeric field out of bounds"
    );
    Ok(if n == 0.0 { 0.0 } else { n })
}
fn optional_number(g: &Graph, id: NodeId, abs: f64) -> Result<Option<f64>> {
    if matches!(value(g, id)?, Value::None) {
        Ok(None)
    } else {
        Ok(Some(number(g, id, abs)?))
    }
}
fn vector(g: &Graph, id: NodeId) -> Result<[f64; 3]> {
    let Value::Tuple(v) = value(g, id)? else {
        bail!("expected vector tuple")
    };
    ensure!(v.len() == 3, "invalid vector");
    Ok([
        number(g, v[0], 1_000_000.0)?,
        number(g, v[1], 1_000_000.0)?,
        number(g, v[2], 1_000_000.0)?,
    ])
}
fn sequence(g: &Graph, id: NodeId, max: usize) -> Result<&[NodeId]> {
    let Value::List(v) = value(g, id)? else {
        bail!("expected row list")
    };
    ensure!(v.len() <= max, "row budget");
    Ok(v)
}
fn dict<'a>(
    g: &'a Graph,
    id: NodeId,
    t: &'a [Vec<u8>],
    max: usize,
) -> Result<BTreeMap<&'a [u8], NodeId>> {
    let Value::Dict(v) = value(g, id)? else {
        bail!("expected dictionary")
    };
    ensure!(v.len() <= max, "dictionary budget");
    let mut out = BTreeMap::new();
    for &(k, v) in v {
        let key = text(g, k, t)?;
        ensure!(
            !key.is_empty() && key.len() <= 64 && key.is_ascii() && out.insert(key, v).is_none(),
            "invalid or duplicate field"
        );
    }
    Ok(out)
}
fn keyval<'a>(
    g: &'a Graph,
    id: NodeId,
    t: &'a [Vec<u8>],
    expected: &[&[u8]],
) -> Result<BTreeMap<&'a [u8], NodeId>> {
    let Value::Instance { class, state } = value(g, id)? else {
        bail!("expected KeyVal instance")
    };
    ensure!(
        text(g, *class, t)? == b"util.KeyVal",
        "unexpected instance class"
    );
    let v = dict(g, *state, t, expected.len())?;
    ensure!(
        v.len() == expected.len() && expected.iter().all(|k| v.contains_key(*k)),
        "invalid KeyVal fields"
    );
    Ok(v)
}
fn row<'a>(
    g: &'a Graph,
    id: NodeId,
    t: &[Vec<u8>],
    class: &[u8],
    count: usize,
) -> Result<&'a [NodeId]> {
    let Value::NewObj { data, list, dict } = value(g, id)? else {
        bail!("expected namedtuple")
    };
    ensure!(
        list.is_empty() && dict.is_empty(),
        "namedtuple has iterators"
    );
    let Value::Tuple(outer) = value(g, *data)? else {
        bail!("invalid namedtuple data")
    };
    ensure!(outer.len() == 1, "namedtuple state unsupported");
    let Value::Tuple(args) = value(g, outer[0])? else {
        bail!("invalid namedtuple arguments")
    };
    ensure!(args.len() == count + 1, "invalid namedtuple arity");
    let Value::Global(name) = value(g, args[0])? else {
        bail!("invalid namedtuple class")
    };
    ensure!(name == class, "unexpected namedtuple class");
    let _ = t;
    Ok(&args[1..])
}
fn put_count(b: &mut Vec<u8>, n: usize) -> Result<()> {
    b.extend_from_slice(&u32::try_from(n)?.to_le_bytes());
    Ok(())
}
fn put_int(b: &mut Vec<u8>, n: i64) {
    b.extend_from_slice(&n.to_le_bytes())
}
fn put_float(b: &mut Vec<u8>, n: f64) {
    b.extend_from_slice(&n.to_bits().to_le_bytes())
}
fn put_option_float(b: &mut Vec<u8>, n: Option<f64>) {
    match n {
        None => b.push(0),
        Some(n) => {
            b.push(1);
            put_float(b, n)
        }
    }
}
fn put_option_int(b: &mut Vec<u8>, n: Option<i64>) {
    match n {
        None => b.push(0),
        Some(n) => {
            b.push(1);
            put_int(b, n)
        }
    }
}

/// Source-shaped synthetic input with empty customization lists, used only by
/// local integration tests. This is not an observed native request fixture.
#[cfg(test)]
pub(crate) fn fixture_graph_with_target_ids() -> (Graph, NodeId, NodeId) {
    let (mut graph, appearance, portrait, _, _) = tests::sample();
    for node in &mut graph.nodes {
        if let Value::List(items) = node {
            items.clear();
        }
    }
    (graph, appearance, portrait)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "publish")]
    use crate::bulk_publication::tests::fixture_with_empty;
    use crucysian_protocol::push;
    fn kv(g: &mut Graph, fields: Vec<(&str, NodeId)>) -> NodeId {
        let mut pairs = Vec::new();
        for (key, id) in fields {
            let k = push(g, Value::Bytes(key.as_bytes().to_vec()));
            pairs.push((k, id));
        }
        let d = push(g, Value::Dict(pairs));
        let c = push(g, Value::Bytes(b"util.KeyVal".to_vec()));
        push(g, Value::Instance { class: c, state: d })
    }
    fn named(g: &mut Graph, name: &[u8], items: Vec<NodeId>) -> NodeId {
        let c = push(g, Value::Global(name.to_vec()));
        let mut a = vec![c];
        a.extend(items);
        let a = push(g, Value::Tuple(a));
        let data = push(g, Value::Tuple(vec![a]));
        push(
            g,
            Value::NewObj {
                data,
                list: vec![],
                dict: vec![],
            },
        )
    }
    pub(super) fn sample() -> (Graph, NodeId, NodeId, NodeId, NodeId) {
        let mut g = Graph {
            root: 0,
            nodes: vec![],
        };
        let zero = push(&mut g, Value::Float(-0.0));
        let none = push(&mut g, Value::None);
        let sculpt_id = push(&mut g, Value::Int(7));
        let hair = named(&mut g, b"paperDoll.AppearanceRow", vec![zero]);
        let sculpt = named(
            &mut g,
            b"paperDoll.SculptingRow",
            vec![sculpt_id, none, zero, none],
        );
        let sculpts = push(&mut g, Value::List(vec![sculpt]));
        let loc = push(&mut g, Value::Int(2));
        let res = push(&mut g, Value::Int(3));
        let m = named(&mut g, b"paperDoll.ModifierRow", vec![loc, res, none]);
        let mods = push(&mut g, Value::List(vec![m]));
        let cid = push(&mut g, Value::Int(4));
        let sentinel = push(&mut g, Value::Int(0));
        let col = named(
            &mut g,
            b"paperDoll.ColorSelectionRow",
            vec![cid, sentinel, sentinel, zero, zero],
        );
        let colors = push(&mut g, Value::List(vec![col]));
        let appearance = kv(
            &mut g,
            vec![
                ("appearance", hair),
                ("sculpts", sculpts),
                ("modifiers", mods),
                ("colors", colors),
            ],
        );
        let xyz = push(&mut g, Value::Tuple(vec![zero, zero, zero]));
        let fov = push(&mut g, Value::Float(0.3));
        let bg = push(&mut g, Value::Int(1));
        let light = push(&mut g, Value::Int(10866));
        let intensity = push(&mut g, Value::Float(0.5));
        let key = push(&mut g, Value::Bytes(b"PortraitPoseNumber".to_vec()));
        let head = push(&mut g, Value::Bytes(b"HeadLookTarget".to_vec()));
        let pose = push(&mut g, Value::Dict(vec![(key, zero), (head, xyz)]));
        let portrait = kv(
            &mut g,
            vec![
                ("cameraPosition", xyz),
                ("cameraFieldOfView", fov),
                ("cameraPoi", xyz),
                ("backgroundID", bg),
                ("lightID", light),
                ("lightColorID", light),
                ("lightIntensity", intensity),
                ("poseData", pose),
            ],
        );
        g.root = appearance;
        (g, appearance, portrait, zero, sculpts)
    }
    #[cfg(feature = "publish")]
    #[test]
    fn inert_namedtuples_are_bounded_and_canonical() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (storage, _, _, _, proof) = fixture_with_empty(temp.path())?;
        let baseline = Arc::new(BulkBaseline::prepare_owned(Arc::new(proof))?);
        let catalog = CharacterCustomizationCatalog {
            baseline,
            strings: vec![b"test".to_vec(); 195].into(),
            modifier: BTreeSet::from([2]),
            resource: BTreeMap::from([(3, (0, None))]),
            sculpt: BTreeSet::from([7]),
            color: BTreeSet::from([4]),
            names: BTreeSet::new(),
            restrictions: BTreeSet::new(),
            bloodlines: BTreeSet::from([1]),
            graphics: BTreeSet::from([10866]),
        };
        let (mut g, a, p, zero, sculpts) = sample();
        let limits = Limits {
            bytes: 1 << 20,
            nodes: 10000,
            depth: 32,
            container_items: 1000,
            shared: 10000,
        };
        let (fixture, fixture_appearance, fixture_portrait) = fixture_graph_with_target_ids();
        catalog.validate(
            &fixture,
            fixture_appearance,
            fixture_portrait,
            0,
            1,
            limits,
            MembershipPolicy::MembershipOnly,
        )?;
        let v = catalog.validate(
            &g,
            a,
            p,
            0,
            1,
            limits,
            MembershipPolicy::MembershipOnly,
        )?;
        assert!(v.appearance().starts_with(b"CCA1") && v.portrait().starts_with(b"CCP1"));
        let saved = v.appearance().to_vec();
        let recovered =
            catalog.decode_stored_appearance(v.appearance(), v.portrait(), 0, 1, limits)?;
        assert_eq!(recovered.sculpts[0].location_id, 7);
        assert_eq!(recovered.sculpts[0].weights, [None, Some(0.0), None]);
        assert_eq!(recovered.modifiers[0].variation, None);
        assert_eq!(v.appearance(), saved);
        let mut trailing = saved.clone();
        trailing.push(0);
        let mut bad_marker = saved.clone();
        bad_marker[24] = 2;
        let mut negative_zero = saved.clone();
        negative_zero[4..12].copy_from_slice(&(-0.0f64).to_le_bytes());
        let mut foreign_resource = saved.clone();
        foreign_resource[47..55].copy_from_slice(&999_i64.to_le_bytes());
        for invalid in [
            &saved[..saved.len() - 1],
            &trailing,
            &bad_marker,
            &negative_zero,
            &foreign_resource,
        ] {
            assert!(
                catalog
                    .decode_stored_appearance(invalid, v.portrait(), 0, 1, limits)
                    .is_err()
            );
        }
        assert!(
            catalog
                .decode_stored_appearance(&saved, v.portrait(), 1, 1, limits)
                .is_err()
        );
        let mut no_head = g.clone();
        let key = no_head
            .nodes
            .iter()
            .position(|node| matches!(node, Value::Bytes(name) if name == b"HeadLookTarget"))
            .expect("fixture has head-look target");
        for node in &mut no_head.nodes {
            if let Value::Dict(entries) = node {
                entries.retain(|(entry, _)| *entry != key);
            }
        }
        assert!(
            catalog
                .validate(
                    &no_head,
                    a,
                    p,
                    0,
                    1,
                    limits,
                    MembershipPolicy::MembershipOnly
                )
                .is_err()
        );
        let restored = catalog.decode_stored_portrait(v.portrait(), limits)?;
        assert_eq!(restored.position, [0.0; 3]);
        assert!(matches!(
            restored.pose.get(b"HeadLookTarget".as_slice()),
            Some(StoredPose::Vector([0.0, 0.0, 0.0]))
        ));
        let mut trailing = v.portrait().to_vec();
        trailing.push(0);
        assert!(catalog.decode_stored_portrait(&trailing, limits).is_err());
        assert!(
            catalog
                .decode_stored_portrait(&v.portrait()[..v.portrait().len() - 1], limits)
                .is_err()
        );
        let mut nonfinite = v.portrait().to_vec();
        nonfinite[4..12].copy_from_slice(&f64::NAN.to_bits().to_le_bytes());
        assert!(catalog.decode_stored_portrait(&nonfinite, limits).is_err());
        let mut duplicate = v.portrait().to_vec();
        let first_len = duplicate[96] as usize;
        let first_end = 96 + 1 + first_len + 1 + 24;
        let first = duplicate[96..first_end].to_vec();
        duplicate[92..96].copy_from_slice(&3u32.to_le_bytes());
        duplicate.extend_from_slice(&first);
        assert!(catalog.decode_stored_portrait(&duplicate, limits).is_err());
        let mut missing_head = v.portrait().to_vec();
        missing_head.drain(96..first_end);
        missing_head[92..96].copy_from_slice(&1u32.to_le_bytes());
        assert!(
            catalog
                .decode_stored_portrait(&missing_head, limits)
                .is_err()
        );
        g.nodes[zero] = Value::Float(0.0);
        let same = catalog.validate(
            &g,
            a,
            p,
            0,
            1,
            limits,
            MembershipPolicy::MembershipOnly,
        )?;
        assert_eq!(v.canonical_sha256(), same.canonical_sha256());
        let appearance_ptr = same.appearance().as_ptr();
        let portrait_ptr = same.portrait().as_ptr();
        let (appearance, portrait) = same.into_blobs();
        assert_eq!(appearance.as_ptr(), appearance_ptr);
        assert_eq!(portrait.as_ptr(), portrait_ptr);
        assert!(
            catalog
                .validate(
                    &g,
                    a,
                    p,
                    1,
                    1,
                    limits,
                    MembershipPolicy::MembershipOnly
                )
                .is_err()
        );
        let class = g
            .nodes
            .iter()
            .position(
                |node| matches!(node, Value::Global(name) if name == b"paperDoll.SculptingRow"),
            )
            .unwrap();
        let original = g.nodes[class].clone();
        g.nodes[class] = Value::Global(b"untrusted.Other".to_vec());
        assert!(
            catalog
                .validate(
                    &g,
                    a,
                    p,
                    0,
                    1,
                    limits,
                    MembershipPolicy::MembershipOnly
                )
                .is_err()
        );
        g.nodes[class] = original;
        let Value::Instance { state, .. } = g.nodes[a] else {
            unreachable!()
        };
        let Value::Dict(fields) = &mut g.nodes[state] else {
            unreachable!()
        };
        let original_key = fields[0].0;
        fields[0].0 = fields[1].0;
        assert!(
            catalog
                .validate(
                    &g,
                    a,
                    p,
                    0,
                    1,
                    limits,
                    MembershipPolicy::MembershipOnly
                )
                .is_err()
        );
        let Value::Dict(fields) = &mut g.nodes[state] else {
            unreachable!()
        };
        fields[0].0 = original_key;
        let bad = Limits {
            bytes: 16,
            ..limits
        };
        assert!(
            catalog
                .validate(
                    &g,
                    a,
                    p,
                    0,
                    1,
                    bad,
                    MembershipPolicy::MembershipOnly
                )
                .is_err()
        );
        g.nodes[zero] = Value::Float(f64::NAN);
        assert!(
            catalog
                .validate(
                    &g,
                    a,
                    p,
                    0,
                    1,
                    limits,
                    MembershipPolicy::MembershipOnly
                )
                .is_err()
        );
        g.nodes[zero] = Value::Float(0.0);
        let Value::List(rows) = &mut g.nodes[sculpts] else {
            unreachable!()
        };
        rows.push(rows[0]);
        assert!(
            catalog
                .validate(
                    &g,
                    a,
                    p,
                    0,
                    1,
                    limits,
                    MembershipPolicy::MembershipOnly
                )
                .is_err()
        );
        drop(catalog);
        storage.shutdown()?;
        Ok(())
    }
    #[test]
    #[ignore = "requires installed target client and local verified publication"]
    fn installed_publication_prepares_exact_customization_catalog() -> Result<()> {
        // A private online backup is mandatory: opening the real authority
        // would apply any newer schema migration to the user's database.
        let copy = std::env::var_os("CRUCYSIAN_PRIVATE_DB_COPY")
            .context("private database copy required")?;
        let copy = std::path::Path::new(&copy).canonicalize()?;
        let project = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .context("crate parent")?
            .parent()
            .context("workspace root")?;
        let root = project.join("_local").canonicalize()?;
        ensure!(copy.starts_with(root), "database copy must be private");
        let storage = crucysian_storage::Storage::open(copy, 1024)?;
        let client = project.join("../Client");
        let profile = crate::bulk_publication::test_client_profile(&storage)?;
        let proof = Arc::new(crate::bulk_publication::verify_native_bulk(
            &storage,
            &client,
            Arc::clone(&profile),
        )?);
        let baseline = Arc::new(BulkBaseline::prepare_owned(proof)?);
        let strings = profile.marshal_table();
        let catalog = CharacterCustomizationCatalog::prepare(baseline, strings.into())?;
        assert_eq!(catalog.modifier.len(), 40);
        assert_eq!(catalog.resource.len(), 1322);
        assert_eq!(catalog.sculpt.len(), 215);
        assert_eq!(catalog.color.len(), 54);
        assert_eq!(catalog.names.len(), 369);
        assert_eq!(catalog.restrictions.len(), 100);
        drop(catalog);
        storage.shutdown()?;
        Ok(())
    }
}

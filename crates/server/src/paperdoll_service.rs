//! Selected-character CQ appearance, public identity and durable doll lifecycle.
//! Read representations are project policy derived from build-360229 consumers;
//! native CQ interoperability remains unverified. No customization is synthesized.
use crate::{
    blocking_work::BlockingWork,
    character_customization::{CharacterCustomizationCatalog, StoredAppearance},
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::sha256_matches_hex;
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, encode_legacy, resolve_bytes, rpc::ServiceRequest,
};
use crucysian_storage::{
    CharacterStateSnapshot, Storage, character_appearance::CharacterAppearanceSnapshot,
};
use std::sync::Arc;

/// Register on paperDollServer only when the composition supports docked entry.
/// The separate charMgr adapter shares this backend and the same authority.
#[derive(Clone)]
pub struct PaperdollService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    catalog: Arc<CharacterCustomizationCatalog>,
    limits: Limits,
}
pub struct CharacterAppearanceService {
    backend: Arc<PaperdollService>,
}
#[derive(Clone, Copy)]
enum Method {
    Dna,
    /// Someone else's doll, which only that pilot's own session has at hand.
    NoDna,
    PublicInfo,
    State,
}
impl PaperdollService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        catalog: Arc<CharacterCustomizationCatalog>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            catalog.matches_storage(&storage)? && catalog.matches_strings(&strings),
            "appearance catalog authority or string table mismatch"
        );
        ensure!(
            limits.bytes > 0
                && limits.nodes > 0
                && limits.container_items >= 8
                && limits.depth >= 8,
            "invalid appearance service limits"
        );
        Ok(Self {
            storage,
            work,
            strings,
            catalog,
            limits,
        })
    }
    /// The adapter owns no additional character state. PublicInfo currently
    /// supports the owned selected character, not arbitrary public lookups.
    pub fn character_manager(self: &Arc<Self>) -> CharacterAppearanceService {
        CharacterAppearanceService {
            backend: Arc::clone(self),
        }
    }
    fn method(
        &self,
        request: &ServiceRequest,
        character: u64,
        char_manager: bool,
    ) -> Result<Method> {
        let graph = request.graph();
        let method = match graph.nodes.get(request.method()) {
            Some(Value::Unicode(text)) => text.as_bytes(),
            _ => resolve_bytes(graph, request.method(), &self.strings)?,
        };
        let method = match (char_manager, method) {
            (false, b"GetMyPaperDollData" | b"GetPaperDollData") => Method::Dna,
            (true, b"GetPublicInfo") => Method::PublicInfo,
            (true, b"GetPaperdollState") => Method::State,
            _ => bail!("unsupported appearance method"),
        };
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(kwargs), Some(Value::Dict(entries)) if entries.is_empty()),
                "appearance methods take no keyword arguments"
            );
        }
        let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
            bail!("invalid appearance arguments")
        };
        if matches!(method, Method::State) {
            ensure!(args.is_empty(), "doll state takes no arguments");
        } else {
            ensure!(
                args.len() == 1,
                "appearance lookup requires one character ID"
            );
            let id = crate::bulk_service::integer(
                graph
                    .nodes
                    .get(args[0])
                    .context("missing appearance character ID")?,
            )?;
            if matches!(method, Method::Dna) && id > 0 && id as u64 != character {
                // The client answers this with its own CharacterHasNoDNA (00615:62).
                return Ok(Method::NoDna);
            }
            ensure!(
                id > 0 && id as u64 == character,
                "appearance lookup is not the selected character"
            );
        }
        Ok(method)
    }
    fn prepare(&self, selected: &CharacterStateSnapshot, method: Method) -> Result<Graph> {
        let snapshot = self.storage.character_appearance_snapshot_docked(
            selected.account_id,
            selected.character_id,
            selected.context_revision,
        )?;
        ensure!(
            same_inventory_context(selected, &snapshot.profile),
            "appearance context no longer selected"
        );
        let (generation, manifest) = self.catalog.publication();
        ensure!(
            snapshot.profile.catalog_generation == generation
                && sha256_matches_hex(&snapshot.profile.catalog_manifest_sha256, manifest),
            "appearance publication differs from retained catalog"
        );
        match method {
            // Only the DNA answer reads the doll: decoding the stored appearance took
            // about 10 ms, which GetPublicInfo paid for six profile fields.
            Method::Dna => {
                let appearance = self.catalog.decode_stored_appearance(
                    &snapshot.customization.appearance_v1,
                    &snapshot.customization.portrait_v1,
                    snapshot.profile.gender_id,
                    snapshot.profile.bloodline_id,
                    self.limits,
                )?;
                project_dna(&appearance, self.limits)
            }
            Method::NoDna => Ok(Graph {
                root: 0,
                nodes: vec![Value::None],
            }),
            Method::PublicInfo => project_public_info(&snapshot, self.limits),
            Method::State => {
                let graph = Graph {
                    root: 0,
                    nodes: vec![Value::Int(i64::from(snapshot.paperdoll_state))],
                };
                encode_legacy(&graph, self.limits)?;
                Ok(graph)
            }
        }
    }
    async fn call_endpoint(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
        char_manager: bool,
    ) -> Result<Arc<Graph>> {
        ensure!(
            session.uses_storage(&self.storage),
            "appearance session authority mismatch"
        );
        let selected = session
            .selected_character()?
            .context("appearance requires a selected character")?;
        ensure!(
            selected.account_id == session.account().id,
            "appearance selected account mismatch"
        );
        let method = self.method(request, selected.character_id, char_manager)?;
        let retained = Arc::clone(&selected);
        let service = self.clone();
        let output = self
            .work
            .submit(move || service.prepare(&retained, method))?
            .await??;
        let current = session
            .selected_character()?
            .context("appearance selection ended")?;
        ensure!(
            Arc::ptr_eq(&selected, &current),
            "appearance selection changed during preparation"
        );
        Ok(Arc::new(output))
    }
}

// A shared Arc is intentional: both service names use exactly one prepared
// catalog/backend, rather than separate mutable caches or parallel authorities.
impl ServiceHandler for PaperdollService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(self.call_endpoint(session, request, false))
    }
}
impl ServiceHandler for CharacterAppearanceService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(self.backend.call_endpoint(session, request, true))
    }
}

use crucysian_protocol::push;
fn keyval(graph: &mut Graph, fields: &[(&[u8], Value)]) -> NodeId {
    let mut pairs = Vec::with_capacity(fields.len());
    for (name, value) in fields {
        let key = push(graph, Value::Bytes(name.to_vec()));
        let value = push(graph, value.clone());
        pairs.push((key, value));
    }
    let state = push(graph, Value::Dict(pairs));
    let class = push(graph, Value::Bytes(b"util.KeyVal".to_vec()));
    push(graph, Value::Instance { class, state })
}
fn project_public_info(snapshot: &CharacterAppearanceSnapshot, limits: Limits) -> Result<Graph> {
    ensure!(
        limits.nodes >= 15 && limits.container_items >= 6,
        "public identity graph budget"
    );
    let profile = &snapshot.profile;
    let mut graph = Graph {
        root: 0,
        nodes: Vec::with_capacity(15),
    };
    graph.root = keyval(
        &mut graph,
        &[
            (b"gender", Value::Int(i64::from(profile.gender_id))),
            (b"raceID", Value::Int(i64::try_from(profile.race_id)?)),
            (
                b"bloodlineID",
                Value::Int(i64::try_from(profile.bloodline_id)?),
            ),
            (b"schoolID", Value::Int(i64::try_from(profile.school_id)?)),
            (
                b"ancestryID",
                Value::Int(i64::try_from(profile.ancestry_id)?),
            ),
            (
                b"createDateTime",
                Value::Int(i64::try_from(profile.created_filetime)?),
            ),
        ],
    );
    encode_legacy(&graph, limits)?;
    Ok(graph)
}
fn project_dna(appearance: &StoredAppearance, limits: Limits) -> Result<Graph> {
    let node_count = 15
        + appearance.sculpts.len() * 11
        + appearance.modifiers.len() * 9
        + appearance.colors.len() * 13;
    ensure!(
        node_count <= limits.nodes
            && [
                appearance.sculpts.len(),
                appearance.modifiers.len(),
                appearance.colors.len(),
                4
            ]
            .into_iter()
            .all(|n| n <= limits.container_items),
        "appearance read graph budget"
    );
    let mut graph = Graph {
        root: 0,
        nodes: Vec::with_capacity(node_count),
    };
    let hair = keyval(
        &mut graph,
        &[(b"hairDarkness", Value::Float(appearance.hair_darkness))],
    );
    let mut sculpts = Vec::with_capacity(appearance.sculpts.len());
    for row in &appearance.sculpts {
        // CCA1 retains the write contract's None. Read-side None means a known
        // untouched axis, which the consumer's arithmetic requires as zero.
        sculpts.push(keyval(
            &mut graph,
            &[
                (b"sculptLocationID", Value::Int(row.location_id)),
                (b"weightUpDown", Value::Float(row.weights[0].unwrap_or(0.0))),
                (
                    b"weightLeftRight",
                    Value::Float(row.weights[1].unwrap_or(0.0)),
                ),
                (
                    b"weightForwardBack",
                    Value::Float(row.weights[2].unwrap_or(0.0)),
                ),
            ],
        ));
    }
    let sculpts = push(&mut graph, Value::List(sculpts));
    let mut modifiers = Vec::with_capacity(appearance.modifiers.len());
    for row in &appearance.modifiers {
        modifiers.push(keyval(
            &mut graph,
            &[
                (b"modifierLocationID", Value::Int(row.location_id)),
                (b"paperdollResourceID", Value::Int(row.resource_id)),
                (
                    b"paperdollResourceVariation",
                    Value::Int(row.variation.unwrap_or(0)),
                ),
            ],
        ));
    }
    let modifiers = push(&mut graph, Value::List(modifiers));
    let mut colors = Vec::with_capacity(appearance.colors.len());
    for row in &appearance.colors {
        colors.push(keyval(
            &mut graph,
            &[
                (b"colorID", Value::Int(row.color_id)),
                (b"colorNameA", Value::Int(row.name_a)),
                (b"colorNameBC", Value::Int(row.name_bc)),
                (b"weight", Value::Float(row.weight)),
                (b"gloss", Value::Float(row.gloss)),
            ],
        ));
    }
    let colors = push(&mut graph, Value::List(colors));
    // Reference existing nodes, rather than copying nested object graphs.
    let mut pairs = Vec::with_capacity(4);
    for (name, value) in [
        (b"appearance".as_slice(), hair),
        (b"sculpts", sculpts),
        (b"modifiers", modifiers),
        (b"colors", colors),
    ] {
        let key = push(&mut graph, Value::Bytes(name.to_vec()));
        pairs.push((key, value));
    }
    let state = push(&mut graph, Value::Dict(pairs));
    let class = push(&mut graph, Value::Bytes(b"util.KeyVal".to_vec()));
    graph.root = push(&mut graph, Value::Instance { class, state });
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::character_customization::{StoredColor, StoredModifier, StoredSculpt};
    use crucysian_protocol::decode;
    use std::collections::BTreeMap;

    fn attributes(graph: &Graph, node: NodeId) -> Result<BTreeMap<Vec<u8>, NodeId>> {
        let Value::Instance { class, state } = graph.nodes[node] else {
            bail!("attribute object")
        };
        assert_eq!(resolve_bytes(graph, class, &[])?, b"util.KeyVal");
        let Value::Dict(ref pairs) = graph.nodes[state] else {
            bail!("attribute dictionary")
        };
        pairs
            .iter()
            .map(|&(name, value)| Ok((resolve_bytes(graph, name, &[])?.to_vec(), value)))
            .collect()
    }
    fn first_row(graph: &Graph, node: NodeId) -> Result<BTreeMap<Vec<u8>, NodeId>> {
        let Value::List(ref rows) = graph.nodes[node] else {
            bail!("row collection")
        };
        assert_eq!(rows.len(), 1);
        attributes(graph, rows[0])
    }

    #[test]
    fn cq_wire_preserves_saved_values_and_projects_known_untouched_fields() -> Result<()> {
        let appearance = StoredAppearance {
            hair_darkness: 0.75,
            sculpts: vec![StoredSculpt {
                location_id: 7,
                weights: [None, Some(-0.25), Some(0.5)],
            }],
            modifiers: vec![StoredModifier {
                location_id: 2,
                resource_id: 3,
                variation: None,
            }],
            colors: vec![StoredColor {
                color_id: 4,
                name_a: 5,
                name_bc: 0,
                weight: 0.6,
                gloss: 0.3,
            }],
        };
        let limits = Limits::default();
        let encoded = encode_legacy(&project_dna(&appearance, limits)?, limits)?;
        let graph = decode(&encoded, limits)?;
        let outer = attributes(&graph, graph.root)?;
        assert_eq!(outer.len(), 4);
        let hair = attributes(&graph, outer[b"appearance".as_slice()])?;
        assert_eq!(
            graph.nodes[hair[b"hairDarkness".as_slice()]],
            Value::Float(0.75)
        );
        let sculpt = first_row(&graph, outer[b"sculpts".as_slice()])?;
        for (name, value) in [
            (b"weightUpDown".as_slice(), 0.0),
            (b"weightLeftRight", -0.25),
            (b"weightForwardBack", 0.5),
        ] {
            assert_eq!(graph.nodes[sculpt[name]], Value::Float(value));
        }
        let modifier = first_row(&graph, outer[b"modifiers".as_slice()])?;
        assert_eq!(
            graph.nodes[modifier[b"paperdollResourceID".as_slice()]],
            Value::Int(3)
        );
        assert_eq!(
            graph.nodes[modifier[b"paperdollResourceVariation".as_slice()]],
            Value::Int(0)
        );
        assert!(!modifier.contains_key(b"paperdollResourceVaraition".as_slice()));
        let color = first_row(&graph, outer[b"colors".as_slice()])?;
        assert_eq!(graph.nodes[color[b"colorNameBC".as_slice()]], Value::Int(0));
        assert_eq!(graph.nodes[color[b"gloss".as_slice()]], Value::Float(0.3));
        assert_eq!(appearance.sculpts[0].weights[0], None);
        assert_eq!(appearance.modifiers[0].variation, None);
        assert!(
            project_dna(
                &appearance,
                Limits {
                    nodes: 20,
                    ..limits
                }
            )
            .is_err()
        );
        assert!(project_dna(&appearance, Limits { bytes: 1, ..limits }).is_err());
        Ok(())
    }
}

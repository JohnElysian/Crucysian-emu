//! Attribute contracts consumed by the target's player Show Info and bounty UI.
//! Public reads are point-in-time snapshots, never private character detail rows.
use crate::{
    blocking_work::BlockingWork,
    bulk_service::BulkBaseline,
    character_details::CurrencyMinor,
    corporation_registry::NpcCorporationCatalog,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::compatibility::{matches_target_marshal_table, sha256_matches_hex};
use crucysian_protocol::{Graph, Limits, NodeId, Value, encode_legacy, rpc::ServiceRequest};
use crucysian_storage::{Storage, public_character::PublicCharacterSnapshot};
use std::sync::Arc;

pub const PUBLIC_CHARACTER_METHODS: &[&str] = &["GetPublicInfo3"];
pub const PUBLIC_SECURITY_METHODS: &[&str] = &["GetSecurityRating"];
pub const PUBLIC_CORPORATION_METHODS: &[&str] = &["GetCorporationIDForCharacter"];
pub struct PublicCharacterService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    limits: Limits,
    baseline: Arc<BulkBaseline>,
    corporations: Arc<NpcCorporationCatalog>,
}
impl PublicCharacterService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        baseline: Arc<BulkBaseline>,
        corporations: Arc<NpcCorporationCatalog>,
        strings: Arc<[Vec<u8>]>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings),
            "public character string table mismatch"
        );
        ensure!(
            corporations.matches_baseline(&baseline),
            "public corporation source mismatch"
        );
        Ok(Self {
            storage,
            work,
            strings,
            limits,
            baseline,
            corporations,
        })
    }
}
impl ServiceHandler for PublicCharacterService {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("public character reply requires selected publication") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "public character authority mismatch"
            );
            let selected = session.selected_character()?;
            let graph = request.graph();
            let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
                bail!("invalid public character arguments")
            };
            ensure!(args.len() == 1, "public character read takes one identity");
            if let Some(kwargs) = request.kwargs() {
                ensure!(
                    matches!(graph.nodes.get(kwargs),Some(Value::Dict(p)) if p.is_empty()),
                    "public character keywords unsupported"
                );
            }
            let target = crate::bulk_service::integer(
                graph
                    .nodes
                    .get(args[0])
                    .context("public character identity missing")?,
            )?;
            ensure!(
                (1..=i64::from(i32::MAX)).contains(&target),
                "public character identity exceeds target I4"
            );
            let method =
                crate::bulk_service::ascii(graph, request.method(), &self.strings)?.to_vec();
            match method.as_slice() {
                b"GetPublicInfo3" | b"GetSecurityRating" | b"GetCorporationIDForCharacter" => (),
                _ => bail!("unsupported public character method"),
            };
            let storage = self.storage.clone();
            let expected = selected.clone();
            let limits = self.limits;
            let baseline = Arc::clone(&self.baseline);
            let corporations = Arc::clone(&self.corporations);
            let (reply, guard, target_guard) = self
                .work
                .submit(move || -> Result<_> {
                    if method == b"GetCorporationIDForCharacter"
                        && let Some(corporation) =
                            corporations.corporation_for_character(target as u32)
                    {
                        // A public immutable NPC relation from the retained target
                        // publication needs no mutable selected-character fence.
                        return Ok((
                            Arc::new(Graph {
                                root: 0,
                                nodes: vec![Value::Int(i64::from(corporation))],
                            }),
                            None,
                            None,
                        ));
                    }
                    let facts = storage.public_character_snapshot(target as u64)?;
                    ensure!(
                        facts.profile.catalog_generation == baseline.generation()
                            && sha256_matches_hex(
                                &facts.profile.catalog_manifest_sha256,
                                baseline.manifest_sha256()
                            ),
                        "public character publication mismatch"
                    );
                    let reply = if method == b"GetCorporationIDForCharacter" {
                        Graph {
                            root: 0,
                            nodes: vec![Value::Int(i64::try_from(
                                facts.membership.corporation_id,
                            )?)],
                        }
                    } else if method == b"GetSecurityRating" {
                        Graph {
                            root: 0,
                            nodes: vec![Value::Float(facts.security_rating)],
                        }
                    } else {
                        public_info3(&facts, limits)?
                    };
                    encode_legacy(&reply, limits)?;
                    let target_is_caller = expected
                        .as_ref()
                        .is_some_and(|caller| caller.character_id == facts.profile.character_id);
                    let target_guard = if target_is_caller {
                        None
                    } else {
                        let (current, guard) = storage.reserve_character_publication(
                            facts.profile.account_id,
                            facts.profile.character_id,
                        )?;
                        ensure!(
                            same_inventory_context(&facts.profile, &current)
                                && facts.profile.data_revision == current.data_revision,
                            "public character target changed before publication"
                        );
                        Some(guard)
                    };
                    let guard = if let Some(expected) = expected {
                        let (current, guard) = storage.reserve_character_publication(
                            expected.account_id,
                            expected.character_id,
                        )?;
                        ensure!(
                            same_inventory_context(&expected, &current)
                                && (!target_is_caller
                                    || current.data_revision == facts.profile.data_revision),
                            "public character caller context changed"
                        );
                        Some(guard)
                    } else {
                        None
                    };
                    Ok((Arc::new(reply), guard, target_guard))
                })?
                .await??;
            let current = session.selected_character()?;
            ensure!(
                match (&selected, &current) {
                    (Some(old), Some(now)) => Arc::ptr_eq(old, now),
                    (None, None) => true,
                    _ => false,
                },
                "public character selection changed"
            );
            let mut reply = ServiceReply::graph(reply);
            if guard.is_some() || target_guard.is_some() {
                reply._hold = Some(Arc::new((guard, target_guard)));
            }
            Ok(reply)
        })
    }
}
use crucysian_protocol::push;
fn keyval(g: &mut Graph, fields: impl IntoIterator<Item = (Vec<u8>, Value)>) -> NodeId {
    let pairs = fields
        .into_iter()
        .map(|(name, value)| {
            let key = push(g, Value::Bytes(name));
            let value = push(g, value);
            (key, value)
        })
        .collect();
    let state = push(g, Value::Dict(pairs));
    let class = push(g, Value::Bytes(b"util.KeyVal".to_vec()));
    push(g, Value::Instance { class, state })
}
fn public_info3(s: &PublicCharacterSnapshot, limits: Limits) -> Result<Graph> {
    let bounty = CurrencyMinor {
        minor_units: s.bounty_minor_units,
        minor_units_per_unit: s.isk_minor_units_per_unit,
    }
    .display_amount()?;
    let mut g = Graph {
        root: 0,
        nodes: Vec::with_capacity(10),
    };
    let row = keyval(
        &mut g,
        [
            (b"description".to_vec(), Value::Unicode(s.biography.clone())),
            (
                b"startDateTime".to_vec(),
                Value::Int(i64::try_from(s.membership.start_filetime)?),
            ),
            (b"bounty".to_vec(), Value::Float(bounty)),
        ],
    );
    g.root = push(&mut g, Value::List(vec![row]));
    encode_legacy(&g, limits)?;
    Ok(g)
}

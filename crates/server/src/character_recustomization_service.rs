//! Force4 save for the target's preselection character-creation flow.
use crate::{
    blocking_work::BlockingWork,
    character_customization::{CharacterCustomizationCatalog, MembershipPolicy},
    login::LoginSession,
    service_registry::{HandlerFuture, ServiceHandler},
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::compatibility::sha256_matches_hex;
use crucysian_protocol::{Graph, Limits, Value, resolve_bytes, rpc::ServiceRequest};
use crucysian_storage::{Storage, character_recustomization::RecustomizationStage};
use std::{str::FromStr, sync::Arc};

/// Explicit operator request, not supplied by a client RPC. The operation ID
/// is the durable receipt identity and must be retained for retry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForceRecustomizationRequest {
    pub account_id: u64,
    pub character_id: u64,
    pub expected_revision: u64,
    pub operation: [u8; 16],
}
impl FromStr for ForceRecustomizationRequest {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        let parts = input.split(':').collect::<Vec<_>>();
        ensure!(
            parts.len() == 4,
            "expected ACCOUNT:CHARACTER:REVISION:32_HEX_DIGITS"
        );
        let positive = |part: &str| -> Result<u64> {
            ensure!(
                !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()),
                "expected a positive decimal ID or revision"
            );
            let value: u64 = part.parse()?;
            ensure!(
                (1..=i64::MAX as u64).contains(&value),
                "ID or revision outside SQLite range"
            );
            Ok(value)
        };
        let hex = parts[3].as_bytes();
        ensure!(
            hex.len() == 32 && hex.iter().all(u8::is_ascii_hexdigit),
            "operation must be exactly 32 hexadecimal digits"
        );
        let mut operation = [0u8; 16];
        for (out, pair) in operation.iter_mut().zip(hex.chunks_exact(2)) {
            *out = u8::from_str_radix(std::str::from_utf8(pair)?, 16)?;
        }
        ensure!(operation != [0; 16], "operation receipt must be nonzero");
        Ok(Self {
            account_id: positive(parts[0])?,
            character_id: positive(parts[1])?,
            expected_revision: positive(parts[2])?,
            operation,
        })
    }
}

#[derive(Clone)]
pub struct CharacterRecustomizationService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    catalog: Arc<CharacterCustomizationCatalog>,
    limits: Limits,
}
impl CharacterRecustomizationService {
    pub fn new(
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        catalog: Arc<CharacterCustomizationCatalog>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            catalog.matches_storage(&storage)? && catalog.matches_strings(&strings),
            "recustomization catalog authority mismatch"
        );
        ensure!(
            limits.bytes > 0
                && limits.nodes > 0
                && limits.container_items >= 8
                && limits.depth >= 8,
            "invalid recustomization limits"
        );
        Ok(Self {
            storage,
            work,
            strings,
            catalog,
            limits,
        })
    }
    /// Operator startup action. The host must call this only while it owns
    /// startup exclusively, before listeners and after old sessions close.
    /// The caller supplies the recorded pre-force revision for receipt replay.
    pub fn force_on_startup(
        &self,
        account: u64,
        character: u64,
        operation: [u8; 16],
        expected_revision: u64,
    ) -> Result<()> {
        let profile = self.storage.character_state_snapshot(account, character)?;
        ensure!(
            profile.delete_prepare_time.is_none_or(|v| v == 0),
            "character pending deletion"
        );
        let (generation, manifest) = self.catalog.publication();
        ensure!(
            profile.catalog_generation == generation
                && sha256_matches_hex(&profile.catalog_manifest_sha256, manifest),
            "recustomization catalog changed"
        );
        let old = self.storage.character_customization(account, character)?;
        self.catalog.decode_stored_appearance(
            &old.appearance_v1,
            &old.portrait_v1,
            profile.gender_id,
            profile.bloodline_id,
            self.limits,
        )?;
        self.storage.force_character_recustomization(
            account,
            character,
            operation,
            expected_revision,
            generation,
            profile.catalog_manifest_sha256,
        )?;
        Ok(())
    }
    fn stage(&self, account: u64, session: u64, request: &ServiceRequest) -> Result<Arc<Graph>> {
        let graph = request.graph();
        let method = match graph.nodes.get(request.method()) {
            Some(Value::Unicode(s)) => s.as_bytes(),
            _ => resolve_bytes(graph, request.method(), &self.strings)?,
        };
        ensure!(
            matches!(
                method,
                b"UpdateExistingCharacterFull" | b"UpdateExistingCharacterLimited"
            ),
            "unsupported recustomization method"
        );
        if let Some(kwargs) = request.kwargs() {
            ensure!(
                matches!(graph.nodes.get(kwargs),Some(Value::Dict(v)) if v.is_empty()),
                "recustomization takes no keywords"
            );
        }
        let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
            anyhow::bail!("invalid recustomization arguments")
        };
        ensure!(
            args.len() == 4,
            "full recustomization requires four arguments"
        );
        let character =
            crate::bulk_service::integer(graph.nodes.get(args[0]).context("missing character")?)?;
        ensure!(
            character > 0 && matches!(graph.nodes.get(args[3]), Some(Value::Bool(_))),
            "invalid recustomization arguments"
        );
        let limited = method == b"UpdateExistingCharacterLimited";
        // In Force4 the client deliberately sends dollExists=False, even for a
        // stored avatar. It is not an ownership or lifecycle assertion.
        let profile = self
            .storage
            .character_state_snapshot(account, character as u64)?;
        ensure!(
            profile.delete_prepare_time.is_none_or(|v| v == 0),
            "character pending deletion"
        );
        let (generation, manifest) = self.catalog.publication();
        ensure!(
            profile.catalog_generation == generation
                && sha256_matches_hex(&profile.catalog_manifest_sha256, manifest),
            "recustomization catalog changed"
        );
        let old = self
            .storage
            .character_customization(account, character as u64)?;
        let stored = self.catalog.decode_stored_appearance(
            &old.appearance_v1,
            &old.portrait_v1,
            profile.gender_id,
            profile.bloodline_id,
            self.limits,
        )?;
        // The target deliberately sends no sculpts in LIMITED mode (00755:90-94).
        // Preserve the authoritative face/body; only cosmetics and pose may change.
        let mut merged = graph.clone();
        if limited {
            let saved = stored.append_input_graph(&mut merged);
            let fields = |g: &Graph, root: usize| -> Result<Vec<(usize, usize)>> {
                let state = match g.nodes.get(root) {
                    Some(Value::Instance { state, .. }) => *state,
                    _ => root,
                };
                match g.nodes.get(state) {
                    Some(Value::Dict(fields)) => Ok(fields.clone()),
                    _ => anyhow::bail!("appearance attributes missing"),
                }
            };
            let sculpt = fields(&merged, saved)?
                .into_iter()
                .find_map(|(key, value)| {
                    (resolve_bytes(&merged, key, &self.strings).ok() == Some(b"sculpts".as_slice()))
                        .then_some(value)
                })
                .context("stored sculpts missing")?;
            let mut incoming = fields(&merged, args[1])?;
            let (_, value) = incoming
                .iter_mut()
                .find(|(key, _)| {
                    resolve_bytes(&merged, *key, &self.strings).ok() == Some(b"sculpts".as_slice())
                })
                .context("limited sculpts missing")?;
            ensure!(
                matches!(merged.nodes.get(*value), Some(Value::List(v) | Value::Tuple(v)) if v.is_empty()),
                "limited customization cannot change sculpts"
            );
            *value = sculpt;
            let state = match merged.nodes[args[1]] {
                Value::Instance { state, .. } => state,
                _ => args[1],
            };
            merged.nodes[state] = Value::Dict(incoming);
        }
        let value = self.catalog.validate(
            &merged,
            args[1],
            args[2],
            i64::from(profile.gender_id),
            profile.bloodline_id as i64,
            self.limits,
            MembershipPolicy::MembershipOnly,
        )?;
        ensure!(
            value.generation() == generation && value.manifest_sha256() == manifest,
            "recustomization publication changed"
        );
        let fingerprint = value.canonical_sha256();
        let required_apparel = value
            .required_apparel()
            .iter()
            .map(|&id| {
                ensure!(id > 0, "resource requires an unavailable apparel type");
                Ok(id as u64)
            })
            .collect::<Result<Vec<_>>>()?;
        let (appearance, portrait) = value.into_blobs();
        let stage = RecustomizationStage {
            account_id: account,
            character_id: character as u64,
            session_id: session,
            expected_revision: profile.data_revision,
            catalog_generation: generation,
            catalog_manifest: profile.catalog_manifest_sha256,
            fingerprint,
            appearance,
            portrait,
            required_apparel,
        };
        if limited {
            self.storage
                .stage_limited_character_recustomization(stage)?;
        } else {
            self.storage.stage_character_recustomization(stage)?;
        }
        Ok(Arc::new(Graph {
            root: 0,
            nodes: vec![Value::None],
        }))
    }
}
impl ServiceHandler for CharacterRecustomizationService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            ensure!(
                session.uses_storage(&self.storage),
                "recustomization authority mismatch"
            );
            let method =
                crate::bulk_service::ascii(request.graph(), request.method(), &self.strings)?;
            if method == b"UpdateExistingCharacterLimited" {
                let selected = session
                    .selected_character()?
                    .context("limited customization requires docking")?;
                let Some(Value::Tuple(args)) = request.graph().nodes.get(request.args()) else {
                    anyhow::bail!("customization arguments");
                };
                ensure!(
                    args.first()
                        .and_then(|id| request.graph().nodes.get(*id))
                        .and_then(|v| crate::bulk_service::integer(v).ok())
                        == Some(selected.character_id as i64),
                    "limited customization requires the selected character"
                );
            } else {
                ensure!(
                    session.selected_character()?.is_none(),
                    "full recustomization requires preselection"
                );
            }
            let portrait_lease = session.ensure_portrait_cleanup()?;
            let service = self.clone();
            let request = request.clone();
            let account = session.account().id;
            let permit = session.session_id();
            self.work
                .submit(move || {
                    let _portrait_lease = portrait_lease;
                    service.stage(account, permit, &request)
                })?
                .await?
        })
    }
}

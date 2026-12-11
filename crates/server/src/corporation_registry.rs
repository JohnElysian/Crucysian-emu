//! Selected NPC-corporation capabilities and the formal-war startup read.
//! Native corporation rows remain target DBRows; membership is current SQLite
//! authority. Missing world initialization is not an empty war list.
use crate::{
    bindings::{BoundService, CorporationBinding, SelectedContext, SessionBinding, WarBinding},
    blocking_work::BlockingWork,
    bound_objects::PendingBoundBatch,
    bulk_service::BulkBaseline,
    character_type_catalog::CharacterTypeCatalog,
    inventory_service::same_inventory_context,
    login::LoginSession,
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use crucysian_domain::{
    clock::filetime_now,
    compatibility::{matches_target_marshal_table, sha256_matches_hex},
};
use crucysian_protocol::{
    Graph, Limits, NodeId, Value, decode, encode_legacy, encode_legacy_overlay,
    exceptions::PublicError,
    object_refs::build_reference,
    pack_dbrow_literals,
    rpc::{ObjectRequest, ServiceRequest},
};
use crucysian_storage::{CharacterPublicationGuard, Storage};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, OnceLock},
};

pub const CORPORATION_REGISTRY_METHODS: &[&str] = &["MachoResolveObject", "MachoBindObject"];
pub const WAR_REGISTRY_METHODS: &[&str] = &["MachoResolveObject", "MachoBindObject"];
const MAX_NPCS: usize = 100_000;
#[derive(Clone, Debug, PartialEq, Eq)]
struct Member {
    id: u32,
    name: String,
    type_id: u32,
    gender: u8,
}
pub struct NpcCorporationCatalog {
    /// Members (players and NPCs) one roster holds (`[limits] corporation_members`).
    members: usize,
    types: Arc<CharacterTypeCatalog>,
    corporations: BTreeMap<u32, Arc<Graph>>,
    deleted: BTreeMap<u32, bool>,
    employees: BTreeMap<u32, Vec<Member>>,
    membership_index: Box<[(u32, u32)]>,
}
impl NpcCorporationCatalog {
    /// Cold preparation against the same retained target publication as owners.
    pub fn prepare(
        baseline: Arc<BulkBaseline>,
        types: Arc<CharacterTypeCatalog>,
        limits: Limits,
        members: usize,
    ) -> Result<Self> {
        ensure!(
            types.matches_baseline(&baseline),
            "corporation catalog publication mismatch"
        );
        ensure!(members > 0, "corporation member limit");
        let members_limit = members;
        let proof = baseline.proof()?;
        let rows = proof.load_verified_source(2_800_006, 64 * 1024 * 1024)?;
        ensure!(
            rows.source().rows > 0 && rows.source().rows <= 4096,
            "NPC corporation source bounds"
        );
        let column = |name: &str| -> Result<usize> {
            let found = rows
                .columns()
                .iter()
                .enumerate()
                .filter(|(_, c)| c.name == name)
                .collect::<Vec<_>>();
            ensure!(
                found.len() == 1,
                "corporation source column missing or ambiguous"
            );
            Ok(found[0].0)
        };
        let id_column = column("corporationID")?;
        let deleted_column = column("deleted")?;
        column("ceoID")?;
        let mut corporations = BTreeMap::new();
        let mut deleted = BTreeMap::new();
        let mut retained = 0_usize;
        for row in rows.normalized_rows()? {
            let row = row?;
            let id = positive(row.cells[id_column])?;
            let deleted_flag = match row.cells[deleted_column] {
                NormalizedCell::Integer(0) => false,
                NormalizedCell::Integer(1) => true,
                _ => bail!("NPC corporation deletion authority unknown"),
            };
            ensure!(
                deleted.insert(id, deleted_flag).is_none(),
                "duplicate NPC corporation deletion state"
            );
            let (base, extra, _) = rows
                .fragment(row.ordinal..row.ordinal + 1, 1)?
                .into_overlay();
            let Some(Value::NewObj { list, .. }) = extra.first() else {
                bail!("invalid native corporation fragment")
            };
            ensure!(list.len() == 1, "native corporation fragment shape");
            // Serializing only this root keeps its real descriptor and nullable
            // object fields, without copying the entire source rowset per reply.
            let wire = encode_legacy_overlay(base.graph(), &[], list[0], limits)?;
            let graph = Arc::new(decode(&wire, limits)?);
            ensure!(
                matches!(graph.nodes.get(graph.root), Some(Value::DbRow { .. })),
                "native corporation is not a DBRow"
            );
            retained = retained
                .checked_add(crate::cache_objects::graph_heap_bytes(&graph)?)
                .context("corporation catalog memory overflow")?;
            ensure!(
                retained <= 32 * 1024 * 1024,
                "corporation catalog memory limit"
            );
            ensure!(
                corporations.insert(id, graph).is_none(),
                "duplicate NPC corporation"
            );
        }
        drop(rows);
        let rows = proof.load_verified_source(3_200_016, 64 * 1024 * 1024)?;
        ensure!(
            rows.source().rows > 0 && rows.source().rows <= MAX_NPCS,
            "NPC employee source bounds"
        );
        let mut columns = Vec::new();
        for name in [
            "characterID",
            "characterName",
            "corporationID",
            "bloodlineID",
            "gender",
            "deleted",
        ] {
            let found = rows
                .columns()
                .iter()
                .enumerate()
                .filter(|(_, c)| c.name == name)
                .collect::<Vec<_>>();
            ensure!(found.len() == 1, "NPC employee source descriptor");
            columns.push(found[0].0);
        }
        let mut employees = BTreeMap::<u32, Vec<Member>>::new();
        let mut ids = std::collections::BTreeSet::new();
        for row in rows.normalized_rows()? {
            let row = row?;
            let cell = |n: usize| row.cells[columns[n]];
            match cell(5) {
                NormalizedCell::Integer(1) => continue,
                NormalizedCell::Integer(0) => (),
                _ => bail!("NPC employee deletion authority unknown"),
            }
            let id = positive(cell(0))?;
            let corp = positive(cell(2))?;
            ensure!(
                corporations.contains_key(&corp),
                "NPC employee corporation absent"
            );
            let NormalizedCell::Text(name) = cell(1) else {
                bail!("NPC employee name missing")
            };
            let name = std::str::from_utf8(name)?.to_owned();
            ensure!(
                !name.is_empty() && name.len() <= 1024 && !name.contains('\0'),
                "invalid NPC employee name"
            );
            let gender = match cell(4) {
                NormalizedCell::Integer(n @ 0..=1) => n as u8,
                _ => bail!("NPC employee gender missing"),
            };
            let type_id = types.type_for_bloodline(positive(cell(3))?)?;
            ensure!(
                ids.insert(id) && type_id <= i16::MAX as u32,
                "NPC employee identity/type invalid"
            );
            let member_limit = members_limit;
            let members = employees.entry(corp).or_default();
            ensure!(
                members.len() < member_limit,
                "NPC corporation roster limit"
            );
            members.push(Member {
                id,
                name,
                type_id,
                gender,
            });
        }
        for members in employees.values_mut() {
            members.sort_unstable_by_key(|m| m.id);
        }
        let mut membership_index = employees
            .iter()
            .flat_map(|(&corporation, members)| {
                members.iter().map(move |member| (member.id, corporation))
            })
            .collect::<Vec<_>>();
        membership_index.sort_unstable_by_key(|&(character, _)| character);
        Ok(Self {
            members,
            types,
            corporations,
            deleted,
            employees,
            membership_index: membership_index.into_boxed_slice(),
        })
    }
    pub fn len(&self) -> usize {
        self.corporations.len()
    }
    pub fn is_empty(&self) -> bool {
        self.corporations.is_empty()
    }
    pub(crate) fn corporation_deleted(&self, corporation_id: u64) -> Option<bool> {
        self.deleted
            .get(&u32::try_from(corporation_id).ok()?)
            .copied()
    }
    pub(crate) fn matches_baseline(&self, baseline: &Arc<BulkBaseline>) -> bool {
        self.types.matches_baseline(baseline)
    }
    pub(crate) fn corporation_for_character(&self, character: u32) -> Option<u32> {
        let index = self
            .membership_index
            .binary_search_by_key(&character, |row| row.0)
            .ok()?;
        Some(self.membership_index[index].1)
    }
}
fn positive(cell: NormalizedCell<'_>) -> Result<u32> {
    let NormalizedCell::Integer(value) = cell else {
        bail!("positive source integer missing")
    };
    ensure!(
        (1..=i64::from(i32::MAX)).contains(&value),
        "source integer exceeds positive I4"
    );
    Ok(value as u32)
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Corporation,
    War,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Context,
    Owners,
    CanLeave,
    CanKick(u64),
    Retire(u64),
}
struct CorporationPublication {
    _selected: CharacterPublicationGuard,
    _member: Option<CharacterPublicationGuard>,
}
fn guarded_corporation_graph(graph: Arc<Graph>, hold: CorporationPublication) -> ServiceReply {
    let mut reply = ServiceReply::graph(graph);
    reply._hold = Some(Arc::new(hold));
    reply
}
/// Each corporation's GetEveOwners rowset, built once per roster generation and
/// shared by every member who logs in (a school corporation's thousands of pilots
/// would otherwise each read and build the whole roster).
type Rosters = Arc<Mutex<HashMap<u32, (u64, Arc<Graph>)>>>;
struct Registry {
    kind: Kind,
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    catalog: Arc<NpcCorporationCatalog>,
    limits: Limits,
    rosters: Rosters,
    transitions: OnceLock<Arc<crate::corporation_transition_service::CorporationTransitions>>,
    domain: OnceLock<Arc<crate::rpc::Docked<crate::corporation_domain::CorporationDomain>>>,
    alliances: OnceLock<Arc<crate::rpc::Docked<crate::alliance_domain::AllianceDomain>>>,
}
pub struct CorporationRegistryService(Registry);
pub struct WarRegistryService(Registry);
impl Registry {
    fn new(
        kind: Kind,
        storage: Storage,
        work: BlockingWork,
        strings: Arc<[Vec<u8>]>,
        catalog: Arc<NpcCorporationCatalog>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&strings) && catalog.types.matches_storage(&storage)?,
            "corporation service authority mismatch"
        );
        Ok(Self {
            kind,
            storage,
            work,
            strings,
            limits: roster_limits(limits, catalog.members),
            catalog,
            rosters: Rosters::default(),
            transitions: OnceLock::new(),
            domain: OnceLock::new(),
            alliances: OnceLock::new(),
        })
    }
    fn binding(
        &self,
        session: &LoginSession,
        graph: &Graph,
        node: NodeId,
    ) -> Result<SessionBinding> {
        let context = SelectedContext::from_session(session)?;
        context.validate(session, &self.storage)?;
        let args = tuple(graph, node)?;
        ensure!(args.len() == 2, "corporate bind arity");
        let target = u64::try_from(integer(graph, args[0])?)?;
        ensure!(target > 0, "corporate bind owner");
        Ok(match self.kind {
            Kind::Corporation => {
                SessionBinding::Corporation(CorporationBinding { target, context })
            }
            Kind::War => SessionBinding::War(WarBinding { context }),
        })
    }
    /// A method the registry itself has no transition or projection for.
    async fn domain_call(
        &self,
        session: &LoginSession,
        target: u64,
        graph: &Graph,
        method: NodeId,
        args: NodeId,
        kwargs: Option<NodeId>,
    ) -> Result<ServiceReply> {
        let name = crate::bulk_service::ascii(graph, method, &self.strings)?;
        let name = String::from_utf8_lossy(name).into_owned();
        let args = crate::wire::Args::read(graph, args, kwargs, &self.strings)?;
        if name == "GetOffices" {
            return self.offices_reply(session, None).await;
        }
        // Wars and the alliance actions a corporation takes live with alliances.
        let alliance_method = self.kind == Kind::War
            || matches!(
                name.as_str(),
                "CreateAlliance"
                    | "ApplyToJoinAlliance"
                    | "GetAllianceApplications"
                    | "DeleteAllianceApplication"
                    | "RetractWar"
                    | "ChangeMutualWarFlag"
                    | "GetRecentKillsAndLosses"
            );
        if alliance_method {
            let Some(alliances) = self.alliances.get() else {
                return Ok(ServiceReply::public_error(PublicError::Unavailable));
            };
            return alliances.run(session, name, args, 0).await;
        }
        let Some(domain) = self.domain.get() else {
            return Ok(ServiceReply::public_error(PublicError::Unavailable));
        };
        let method = name.clone();
        domain
            .run(session, name, args, i64::try_from(target)?)
            .await
            .with_context(|| format!("{method} in the corporation domain"))
    }
    /// `util.SparseRowset` is `(header, serverRowset, length)`, where serverRowset is a
    /// bound object the client fetches rows from (00746:825-831).
    async fn offices_reply(
        &self,
        session: &LoginSession,
        moniker: Option<SessionBinding>,
    ) -> Result<ServiceReply> {
        let context = SelectedContext::from_session(session)?;
        context.validate(session, &self.storage)?;
        let corporation = context.profile().corporation_id as i64;
        let storage = self.storage.clone();
        let count = self
            .work
            .submit(move || {
                storage.read_rows(
                    crucysian_storage::player_corporations::queries::OFFICES,
                    vec![rusqlite::types::Value::Integer(corporation)],
                )
            })?
            .await??
            .len();
        let binding = crate::bindings::KeyedBinding {
            context,
            kind: crate::bindings::BoundServiceKind::Offices,
            key: corporation,
        };
        let mut pending = vec![session.bound_objects().reserve_cached(
            binding.cache_key(),
            Arc::new(SessionBinding::Keyed(binding)),
            session.next_bound_reference_id(filetime_now()?)?,
        )?];
        let wrapped = moniker.is_some();
        if let Some(moniker) = moniker {
            let key = match &moniker {
                SessionBinding::Corporation(held) => held.cache_key(),
                SessionBinding::War(held) => held.cache_key(),
                _ => bail!("offices moniker binding"),
            };
            pending.push(session.bound_objects().reserve_cached(
                key,
                Arc::new(moniker),
                session.next_bound_reference_id(filetime_now()?)?,
            )?);
        }
        let batch = PendingBoundBatch::new(pending)?;
        let mut graph = Graph {
            root: 0,
            nodes: Vec::new(),
        };
        let header = ["officeID", "stationID", "typeID"]
            .into_iter()
            .map(|name| push(&mut graph, Value::Bytes(name.as_bytes().to_vec())))
            .collect();
        let header = push(&mut graph, Value::List(header));
        let mut references = batch.references();
        let (id, reference) = references.next().context("offices reference")?;
        let object = push(&mut graph, Value::Bytes(id.to_string().into_bytes()));
        let reference = push(&mut graph, Value::Int(i64::try_from(reference)?));
        // `SparseRowsetProvider.__publicattributes__ = ['realRowCount']` (00746:538):
        // the client's `len()` of the rowset reads it straight off this reference.
        let name = push(&mut graph, Value::Bytes(b"realRowCount".to_vec()));
        let rows = push(&mut graph, Value::Int(i64::try_from(count)?));
        let attributes = push(&mut graph, Value::Dict(vec![(name, rows)]));
        let overlay = build_reference(
            &graph,
            object,
            Some(attributes),
            reference,
            &self.strings,
            self.limits,
            8,
        )?;
        graph.nodes.extend(overlay.nodes);
        let length = push(&mut graph, Value::Int(i64::try_from(count)?));
        let state = push(&mut graph, Value::Tuple(vec![header, overlay.root, length]));
        let class = push(&mut graph, Value::Bytes(b"util.SparseRowset".to_vec()));
        let rowset = push(&mut graph, Value::Instance { class, state });
        graph.root = rowset;
        if wrapped {
            let (id, reference) = references.next().context("corporate reference absent")?;
            let object = push(&mut graph, Value::Bytes(id.to_string().into_bytes()));
            let reference = push(&mut graph, Value::Int(i64::try_from(reference)?));
            let overlay = build_reference(
                &graph,
                object,
                None,
                reference,
                &self.strings,
                self.limits,
                8,
            )?;
            graph.nodes.extend(overlay.nodes);
            graph.root = push(&mut graph, Value::Tuple(vec![overlay.root, rowset]));
        }
        drop(references);
        encode_legacy(&graph, self.limits)?;
        ServiceReply::bound(Arc::new(graph), batch)
    }
    /// The moniker's first call may be one that changes the pilot's corporation, so the
    /// reply carries the reference as well as the result.
    fn transition_reply(
        &self,
        session: &LoginSession,
        binding: &SessionBinding,
        nested: bool,
    ) -> Result<(Arc<Graph>, Option<PendingBoundBatch<SessionBinding>>)> {
        let mut graph = Graph {
            root: 0,
            nodes: vec![Value::None],
        };
        if !nested {
            return Ok((Arc::new(graph), None));
        }
        let SessionBinding::Corporation(held) = binding else {
            bail!("corporation transition binding");
        };
        let fresh = CorporationBinding {
            target: held.target,
            context: SelectedContext::from_profile(held.context.profile_arc()),
        };
        let pending = session.bound_objects().reserve_cached(
            fresh.cache_key(),
            Arc::new(SessionBinding::Corporation(fresh)),
            session.next_bound_reference_id(filetime_now()?)?,
        )?;
        let batch = PendingBoundBatch::new(vec![pending])?;
        let (id, reference) = batch
            .references()
            .next()
            .context("corporation transition reference")?;
        let object = push(&mut graph, Value::Bytes(id.to_string().into_bytes()));
        let reference = push(&mut graph, Value::Int(i64::try_from(reference)?));
        let overlay = build_reference(
            &graph,
            object,
            None,
            reference,
            &self.strings,
            self.limits,
            8,
        )?;
        graph.nodes.extend(overlay.nodes);
        graph.root = push(&mut graph, Value::Tuple(vec![overlay.root, 0]));
        encode_legacy(&graph, self.limits)?;
        Ok((Arc::new(graph), Some(batch)))
    }
    /// Membership-changing methods, which must go through the ordered transition.
    /// Anything else returns None and continues down the ordinary path.
    async fn membership_call(
        &self,
        session: &LoginSession,
        binding: &SessionBinding,
        graph: &Graph,
        method: NodeId,
        args: NodeId,
        nested: bool,
    ) -> Result<Option<ServiceReply>> {
        if self.kind != Kind::Corporation {
            return Ok(None);
        }
        let name = crate::bulk_service::ascii(graph, method, &self.strings)?;
        let Some(transitions) = self.transitions.get() else {
            return Ok(None);
        };
        let context = self.context(binding)?;
        let args = crate::wire::Args::read(graph, args, None, &self.strings).with_context(|| {
            format!("{} arguments", String::from_utf8_lossy(name))
        })?;
        let rejected = crate::corporation_transition_service::membership_rejection;
        match name {
            b"AddCorporation" => {
                context.validate(session, &self.storage)?;
                let fields = crucysian_storage::player_corporations::NewCorporation {
                    name: args.opt_text(0).unwrap_or_default().trim().to_owned(),
                    ticker: args.opt_text(1).unwrap_or_default().trim().to_owned(),
                    description: args.opt_text(2).unwrap_or_default().to_owned(),
                    url: args.opt_text(3).unwrap_or_default().to_owned(),
                    tax_rate: args.float(4).unwrap_or(0.0),
                    shape: [args.opt_int(5), args.opt_int(6), args.opt_int(7)],
                    color: [args.opt_int(8), args.opt_int(9), args.opt_int(10)],
                    typeface: args.opt_int(11),
                    recruiting: args.len() < 13 || args.truth(12),
                };
                let (response, bound) = self.transition_reply(session, binding, nested)?;
                Ok(Some(
                    transitions
                        .found(session, fields, response, bound)
                        .await
                        .or_else(rejected)?,
                ))
            }
            b"KickOutMember" if args.id(0)? == context.profile().character_id => {
                context.validate(session, &self.storage)?;
                let (response, bound) = self.transition_reply(session, binding, nested)?;
                let player = crucysian_domain::ids::is_player_corporation(context.profile().corporation_id);
                let done = if player {
                    transitions.quit(session, response, bound).await
                } else {
                    transitions.retire(session, response, bound).await
                };
                Ok(Some(done.or_else(rejected)?))
            }
            b"ResignFromCEO" if args.get(0).is_none() => {
                // The last member resigning closes the corporation, which moves them out.
                let profile = context.profile();
                let storage = self.storage.clone();
                let (character, corporation) =
                    (profile.character_id, profile.corporation_id as i64);
                let alone = self
                    .work
                    .submit(move || storage.is_sole_ceo(character, corporation))?
                    .await??;
                if !alone {
                    return Ok(None);
                }
                let (response, bound) = self.transition_reply(session, binding, nested)?;
                Ok(Some(
                    transitions
                        .dissolve(session, response, bound)
                        .await
                        .or_else(rejected)?,
                ))
            }
            _ => Ok(None),
        }
    }
    fn context<'a>(&self, binding: &'a SessionBinding) -> Result<&'a SelectedContext> {
        match (self.kind, binding) {
            (Kind::Corporation, SessionBinding::Corporation(b)) => Ok(&b.context),
            (Kind::War, SessionBinding::War(b)) => Ok(&b.context),
            _ => bail!("wrong corporate bound capability"),
        }
    }
    async fn projected(
        &self,
        session: &LoginSession,
        binding: &SessionBinding,
        action: Action,
    ) -> Result<(Arc<Graph>, CorporationPublication)> {
        let context = self.context(binding)?;
        context.validate(session, &self.storage)?;
        let selected = context.profile_arc();
        let (storage, catalog, limits, rosters) = (
            self.storage.clone(),
            Arc::clone(&self.catalog),
            self.limits,
            Arc::clone(&self.rosters),
        );
        let result = self
            .work
            .submit(move || -> Result<_> {
                let corp = u32::try_from(selected.corporation_id)?;
                let member_profile: Option<crucysian_storage::CharacterStateSnapshot> = None;
                let (profile, graph) = match action {
                    Action::Owners => {
                        let generation = storage.corporation_roster_generation();
                        let shared = generation.and_then(|at| {
                            let rosters = rosters.lock().ok()?;
                            let (built, graph) = rosters.get(&corp)?;
                            (*built == at).then(|| Arc::clone(graph))
                        });
                        if let Some(graph) = shared {
                            let snapshot = storage.corporation_context_snapshot(
                                selected.account_id,
                                selected.character_id,
                                selected.context_revision,
                            )?;
                            ensure!(
                                u64::from(corp) == snapshot.membership.corporation_id,
                                "corporation changed before its roster was read"
                            );
                            (snapshot.profile, graph)
                        } else {
                            let snapshot = storage.corporation_roster_snapshot(
                                selected.account_id,
                                selected.character_id,
                                selected.context_revision,
                                catalog.members,
                            )?;
                            let mut members =
                                catalog.employees.get(&corp).cloned().unwrap_or_default();
                            for member in snapshot.players {
                                ensure!(
                                    member.catalog_generation == catalog.types.generation()
                                        && sha256_matches_hex(
                                            &member.catalog_manifest_sha256,
                                            catalog.types.manifest_sha256()
                                        ),
                                    "member source publication mismatch"
                                );
                                members.push(Member {
                                    id: member.character_id,
                                    name: member.name,
                                    type_id: catalog.types.type_for_bloodline(member.bloodline_id)?,
                                    gender: member.gender_id,
                                });
                            }
                            members.sort_unstable_by_key(|m| m.id);
                            ensure!(
                                members.windows(2).all(|w| w[0].id != w[1].id),
                                "colliding corporation members"
                            );
                            let graph = Arc::new(owners(&members, limits)?);
                            // Shared only if no roster changed while it was read.
                            if let Some(at) = generation
                                && storage.corporation_roster_generation() == Some(at)
                                && let Ok(mut rosters) = rosters.lock()
                            {
                                rosters.insert(corp, (at, Arc::clone(&graph)));
                            }
                            (snapshot.context.profile, graph)
                        }
                    }
                    Action::CanLeave | Action::CanKick(_) => {
                        let snapshot = storage.corporation_context_snapshot(
                            selected.account_id,
                            selected.character_id,
                            selected.context_revision,
                        )?;
                        use crate::wire::Out;
                        let value = match action {
                            Action::CanLeave => {
                                Out::Tuple(vec![Out::Bool(true), Out::None, Out::None])
                            }
                            Action::CanKick(target) => Out::Bool(
                                target == selected.character_id
                                    && snapshot.membership.affiliation.war_faction_id.is_some(),
                            ),
                            _ => unreachable!(),
                        };
                        (snapshot.profile, Arc::new(value.graph(limits)?))
                    }
                    Action::Retire(_) => bail!("membership mutation requires transition path"),
                    Action::Context => {
                        let snapshot = storage.corporation_context_snapshot(
                            selected.account_id,
                            selected.character_id,
                            selected.context_revision,
                        )?;
                        (
                            snapshot.profile,
                            Arc::new(Graph {
                                root: 0,
                                nodes: vec![Value::None],
                            }),
                        )
                    }
                };
                ensure!(
                    profile.catalog_generation == catalog.types.generation()
                        && sha256_matches_hex(
                            &profile.catalog_manifest_sha256,
                            catalog.types.manifest_sha256()
                        ),
                    "corporation source publication mismatch"
                );
                let member_guard = if let Some(member) = member_profile {
                    let (current, guard) = storage
                        .reserve_character_publication(member.account_id, member.character_id)?;
                    if !same_inventory_context(&member, &current)
                        || member.data_revision != current.data_revision
                    {
                        return Err(crucysian_storage::Error::PublicationBusy.into());
                    }
                    Some(guard)
                } else {
                    None
                };
                let (current, guard) = storage
                    .reserve_character_publication(selected.account_id, selected.character_id)?;
                ensure!(
                    same_inventory_context(&selected, &current)
                        && same_inventory_context(&profile, &current)
                        && profile.data_revision == current.data_revision,
                    "corporation facts changed before publication"
                );
                Ok((
                    graph,
                    CorporationPublication {
                        _selected: guard,
                        _member: member_guard,
                    },
                ))
            })?
            .await??;
        context.validate(session, &self.storage)?;
        Ok(result)
    }
    async fn retire(
        &self,
        session: &LoginSession,
        binding: &SessionBinding,
        target: u64,
        nested: bool,
    ) -> Result<ServiceReply> {
        let context = self.context(binding)?;
        context.validate(session, &self.storage)?;
        if self.kind != Kind::Corporation || target != context.profile().character_id {
            return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
        }
        let Some(transitions) = self.transitions.get() else {
            return Ok(ServiceReply::public_error(PublicError::Unavailable));
        };
        let (response, bound) = self.transition_reply(session, binding, nested)?;
        transitions
            .retire(session, response, bound)
            .await
            .or_else(crate::corporation_transition_service::membership_rejection)
    }
    async fn service(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> Result<ServiceReply> {
        let graph = request.graph();
        keywords(graph, request.kwargs())?;
        let args = tuple(graph, request.args())?;
        ensure!(args.len() == 2, "corporate binding arity");
        let binding = self.binding(session, graph, args[0])?;
        match crate::bulk_service::ascii(graph, request.method(), &self.strings)? {
            b"MachoResolveObject" => {
                ensure!(
                    matches!(integer(graph, args[1])?, 0 | 1),
                    "invalid corporate resolve query"
                );
                let (_, guard) = self.projected(session, &binding, Action::Context).await?;
                Ok(guarded_corporation_graph(
                    Arc::new(Graph {
                        root: 0,
                        nodes: vec![Value::Int(i64::try_from(session.proxy_node_id())?)],
                    }),
                    guard,
                ))
            }
            b"MachoBindObject" => {
                let action = match graph.nodes.get(args[1]) {
                    Some(Value::None) => Action::Context,
                    Some(_) => {
                        let nested = request.nested_call(args[1], &self.strings)?;
                        // Two references in one reply: the moniker's and the office list's.
                        if crate::bulk_service::ascii(
                            nested.graph(),
                            nested.method(),
                            &self.strings,
                        )? == b"GetOffices"
                        {
                            return self.offices_reply(session, Some(binding)).await;
                        }
                        if let Some(reply) = self
                            .membership_call(
                                session,
                                &binding,
                                nested.graph(),
                                nested.method(),
                                nested.args(),
                                true,
                            )
                            .await?
                        {
                            return Ok(reply);
                        }
                        match parse_action(
                            self.kind,
                            nested.graph(),
                            nested.method(),
                            nested.args(),
                            nested.kwargs(),
                            &self.strings,
                            self.context(&binding)?.profile().corporation_id,
                        ) {
                            Ok(action) => action,
                            Err(_) => {
                                let target = self.target_of(&binding)?;
                                let key = match &binding {
                                    SessionBinding::Corporation(b) => b.cache_key(),
                                    SessionBinding::War(b) => b.cache_key(),
                                    _ => unreachable!(),
                                };
                                let pending = session.bound_objects().reserve_cached(
                                    key,
                                    Arc::new(binding),
                                    session.next_bound_reference_id(filetime_now()?)?,
                                )?;
                                let batch = PendingBoundBatch::new(vec![pending])?;
                                let reply = self
                                    .domain_call(
                                        session,
                                        target,
                                        nested.graph(),
                                        nested.method(),
                                        nested.args(),
                                        nested.kwargs(),
                                    )
                                    .await?;
                                return reply.wrap_bound(
                                    batch,
                                    Arc::clone(&self.strings),
                                    self.limits,
                                );
                            }
                        }
                    }
                    None => bail!("corporate nested call missing"),
                };
                if let Action::Retire(target) = action {
                    return self.retire(session, &binding, target, true).await;
                }
                let (graph, guard) = self.projected(session, &binding, action).await?;
                let key = match &binding {
                    SessionBinding::Corporation(b) => b.cache_key(),
                    SessionBinding::War(b) => b.cache_key(),
                    _ => unreachable!(),
                };
                let pending = session.bound_objects().reserve_cached(
                    key,
                    Arc::new(binding),
                    session.next_bound_reference_id(filetime_now()?)?,
                )?;
                let batch = PendingBoundBatch::new(vec![pending])?;
                let mut graph = (*graph).clone();
                let nested = graph.root;
                let (id, reference) = batch
                    .references()
                    .next()
                    .context("corporate reference absent")?;
                let object = push(&mut graph, Value::Bytes(id.to_string().into_bytes()));
                let reference = push(&mut graph, Value::Int(i64::try_from(reference)?));
                let overlay = build_reference(
                    &graph,
                    object,
                    None,
                    reference,
                    &self.strings,
                    self.limits,
                    8,
                )?;
                graph.nodes.extend(overlay.nodes);
                graph.root = push(&mut graph, Value::Tuple(vec![overlay.root, nested]));
                encode_legacy(&graph, self.limits)?;
                let mut reply = ServiceReply::bound(Arc::new(graph), batch)?;
                reply._hold = Some(Arc::new(guard));
                Ok(reply)
            }
            _ => bail!("unsupported corporate service method"),
        }
    }
    async fn bound(
        &self,
        session: &LoginSession,
        binding: &SessionBinding,
        request: &ObjectRequest,
    ) -> Result<ServiceReply> {
        if let Some(reply) = self
            .membership_call(
                session,
                binding,
                request.graph(),
                request.method(),
                request.args(),
                false,
            )
            .await?
        {
            return Ok(reply);
        }
        let action = match parse_action(
            self.kind,
            request.graph(),
            request.method(),
            request.args(),
            request.kwargs(),
            &self.strings,
            self.context(binding)?.profile().corporation_id,
        ) {
            Ok(action) => action,
            Err(_) => {
                let target = self.target_of(binding)?;
                return self
                    .domain_call(
                        session,
                        target,
                        request.graph(),
                        request.method(),
                        request.args(),
                        request.kwargs(),
                    )
                    .await;
            }
        };
        if let Action::Retire(target) = action {
            return self.retire(session, binding, target, false).await;
        }
        let (graph, guard) = self.projected(session, binding, action).await?;
        Ok(guarded_corporation_graph(graph, guard))
    }
    fn target_of(&self, binding: &SessionBinding) -> Result<u64> {
        match binding {
            SessionBinding::Corporation(held) => Ok(held.target),
            _ => Ok(0),
        }
    }
}
macro_rules! service_impl {
    ($name:ident, $kind:expr) => {
        impl $name {
            pub fn new(
                storage: Storage,
                work: BlockingWork,
                strings: Arc<[Vec<u8>]>,
                catalog: Arc<NpcCorporationCatalog>,
                limits: Limits,
            ) -> Result<Self> {
                Ok(Self(Registry::new(
                    $kind, storage, work, strings, catalog, limits,
                )?))
            }
        }
        impl ServiceHandler for $name {
            fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
                Box::pin(async { bail!("corporate capability requires reply lifecycle") })
            }
            fn call_reply<'a>(
                &'a self,
                session: &'a LoginSession,
                request: &'a ServiceRequest,
            ) -> ReplyFuture<'a> {
                Box::pin(async move {
                    self.0
                        .service(session, request)
                        .await
                        .or_else(recoverable_error)
                })
            }
        }
        impl BoundService for $name {
            fn call_bound<'a>(
                &'a self,
                session: &'a LoginSession,
                binding: &'a SessionBinding,
                request: &'a ObjectRequest,
            ) -> ReplyFuture<'a> {
                Box::pin(async move {
                    self.0
                        .bound(session, binding, request)
                        .await
                        .or_else(recoverable_error)
                })
            }
        }
    };
}
service_impl!(CorporationRegistryService, Kind::Corporation);
impl CorporationRegistryService {
    pub(crate) fn install_domain(
        &self,
        value: Arc<crate::rpc::Docked<crate::corporation_domain::CorporationDomain>>,
        alliances: Arc<crate::rpc::Docked<crate::alliance_domain::AllianceDomain>>,
    ) -> Result<()> {
        self.0
            .domain
            .set(value)
            .map_err(|_| anyhow::anyhow!("corporation domain already installed"))?;
        self.0
            .alliances
            .set(alliances)
            .map_err(|_| anyhow::anyhow!("alliance domain already installed"))
    }
    pub(crate) fn install_transitions(
        &self,
        value: Arc<crate::corporation_transition_service::CorporationTransitions>,
    ) -> Result<()> {
        self.0
            .transitions
            .set(value)
            .map_err(|_| anyhow::anyhow!("corporation transitions already installed"))
    }
}

service_impl!(WarRegistryService, Kind::War);
impl WarRegistryService {
    pub(crate) fn install_alliances(
        &self,
        alliances: Arc<crate::rpc::Docked<crate::alliance_domain::AllianceDomain>>,
    ) -> Result<()> {
        self.0
            .alliances
            .set(alliances)
            .map_err(|_| anyhow::anyhow!("alliance domain already installed"))
    }
}

fn recoverable_error(error: anyhow::Error) -> Result<ServiceReply> {
    if matches!(
        error.downcast_ref::<crucysian_storage::Error>(),
        Some(
            crucysian_storage::Error::PublicationBusy
                | crucysian_storage::Error::PendingDogmaTransition
        )
    ) || matches!(
        error.downcast_ref::<crate::blocking_work::BlockingWorkError>(),
        Some(crate::blocking_work::BlockingWorkError::Busy)
    ) {
        // The shared dispatcher retains its ordered retry/backpressure policy.
        return Err(error);
    }
    // The client only sees "Service unavailable", so the real cause goes to the log.
    eprintln!("corporation call failed: {error:#}");
    Ok(ServiceReply::public_error(PublicError::Unavailable))
}

fn tuple(graph: &Graph, node: NodeId) -> Result<&[NodeId]> {
    match graph.nodes.get(node) {
        Some(Value::Tuple(values)) => Ok(values),
        _ => bail!("expected tuple"),
    }
}
fn integer(graph: &Graph, node: NodeId) -> Result<i64> {
    match graph.nodes.get(node) {
        Some(value @ (Value::Int(_) | Value::Long(_))) => crate::bulk_service::integer(value),
        _ => bail!("expected integer"),
    }
}
fn keywords(graph: &Graph, node: Option<NodeId>) -> Result<()> {
    if let Some(node) = node {
        ensure!(
            matches!(graph.nodes.get(node), Some(Value::Dict(values)) if values.is_empty()),
            "corporate methods take no keywords"
        );
    }
    Ok(())
}
fn player_corporation(corporation: u64) -> bool {
    crucysian_domain::ids::is_player_corporation(corporation)
}
fn parse_action(
    kind: Kind,
    graph: &Graph,
    method: NodeId,
    args: NodeId,
    kwargs: Option<NodeId>,
    strings: &[Vec<u8>],
    corporation: u64,
) -> Result<Action> {
    keywords(graph, kwargs)?;
    let args = tuple(graph, args)?;
    match (kind, crate::bulk_service::ascii(graph, method, strings)?) {
        (Kind::Corporation, b"CanLeaveCurrentCorporation")
            if args.is_empty() && !player_corporation(corporation) =>
        {
            Ok(Action::CanLeave)
        }
        (Kind::Corporation, b"CanBeKickedOut")
            if args.len() == 1 && !player_corporation(corporation) =>
        {
            Ok(Action::CanKick(u64::try_from(integer(graph, args[0])?)?))
        }
        (Kind::Corporation, b"KickOutMember")
            if args.len() == 1 && !player_corporation(corporation) =>
        {
            Ok(Action::Retire(u64::try_from(integer(graph, args[0])?)?))
        }
        (Kind::Corporation, b"GetEveOwners") if args.is_empty() => Ok(Action::Owners),
        _ => bail!("unsupported corporate capability method or arguments"),
    }
}
use crucysian_protocol::push;
fn descriptor(graph: &mut Graph, columns: &[(&[u8], i64)]) -> NodeId {
    let class = push(graph, Value::Global(b"blue.DBRowDescriptor".to_vec()));
    let mut fields = Vec::new();
    for &(name, kind) in columns {
        let name = push(graph, Value::Bytes(name.to_vec()));
        let kind = push(graph, Value::Int(kind));
        fields.push(push(graph, Value::Tuple(vec![name, kind])));
    }
    let fields = push(graph, Value::Tuple(fields));
    let args = push(graph, Value::Tuple(vec![fields]));
    let data = push(graph, Value::Tuple(vec![class, args]));
    push(
        graph,
        Value::Reduce {
            data,
            list: vec![],
            dict: vec![],
        },
    )
}
/// The registry's reply budget, raised as far as a full roster needs: one owner row
/// (a DbRow and its name) per member, names at most `MAX_NAME_UNITS` UTF-16 units.
fn roster_limits(limits: Limits, members: usize) -> Limits {
    let row_bytes = crucysian_domain::character_names::MAX_NAME_UNITS * 3 + 32;
    Limits {
        bytes: limits.bytes.max(members.saturating_mul(row_bytes)),
        nodes: limits.nodes.max(members.saturating_mul(2).saturating_add(64)),
        container_items: limits.container_items.max(members),
        ..limits
    }
}
fn owners(members: &[Member], limits: Limits) -> Result<Graph> {
    ensure!(
        !members.is_empty()
            && members.len() <= limits.container_items
            && members.len() <= limits.container_items
            && members
                .len()
                .checked_mul(2)
                .and_then(|n| n.checked_add(30))
                .is_some_and(|n| n <= limits.nodes),
        "corporation roster reply budget"
    );
    let mut graph = Graph {
        root: 0,
        nodes: vec![],
    };
    let descriptor = descriptor(
        &mut graph,
        &[
            (b"ownerID", 3),
            (b"ownerName", 130),
            (b"typeID", 2),
            (b"gender", 2),
        ],
    );
    let class = push(&mut graph, Value::Global(b"dbutil.CRowset".to_vec()));
    let class = push(&mut graph, Value::Tuple(vec![class]));
    let header = push(&mut graph, Value::Bytes(b"header".to_vec()));
    let state = push(&mut graph, Value::Dict(vec![(header, descriptor)]));
    let data = push(&mut graph, Value::Tuple(vec![class, state]));
    let mut list = Vec::with_capacity(members.len());
    for member in members {
        ensure!(
            member.id > 0
                && member.id <= i32::MAX as u32
                && member.type_id > 0
                && member.type_id <= i16::MAX as u32
                && member.gender <= 1
                && !member.name.is_empty()
                && member.name.len() <= 1024
                && !member.name.contains('\0'),
            "invalid corporation owner"
        );
        let mut raw = [0_u8; 9];
        raw[0..4].copy_from_slice(&(member.id as i32).to_le_bytes());
        raw[4..6].copy_from_slice(&(member.type_id as i16).to_le_bytes());
        raw[6..8].copy_from_slice(&i16::from(member.gender).to_le_bytes());
        let name = push(&mut graph, Value::Unicode(member.name.clone()));
        list.push(push(
            &mut graph,
            Value::DbRow {
                descriptor,
                packed: pack_dbrow_literals(&raw, limits.bytes)?,
                objects: vec![name],
            },
        ));
    }
    graph.root = push(
        &mut graph,
        Value::NewObj {
            data,
            list,
            dict: vec![],
        },
    );
    encode_legacy(&graph, limits)?;
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crucysian_protocol::{DbCell, dbrow_cells, resolve_bytes};

    #[test]
    fn roster_is_the_four_real_owner_fields_and_wars_are_an_indexed_typed_domain() -> Result<()> {
        let member = Member {
            id: 90_000_001,
            name: "Station Pilot".into(),
            type_id: 1373,
            gender: 0,
        };
        let graph = owners(std::slice::from_ref(&member), Limits::default())?;
        let graph = decode(
            &encode_legacy(&graph, Limits::default())?,
            Limits::default(),
        )?;
        let Value::NewObj { list, dict, .. } = &graph.nodes[graph.root] else {
            bail!("not CRowset")
        };
        assert!(dict.is_empty());
        assert_eq!(list.len(), 1);
        let (columns, cells) = dbrow_cells(&graph, list[0])?;
        assert_eq!(
            columns
                .iter()
                .map(|c| Ok((resolve_bytes(&graph, c.name, &[])?, c.db_type)))
                .collect::<crucysian_protocol::Result<Vec<_>>>()?,
            vec![
                (b"ownerID".as_slice(), 3),
                (b"ownerName".as_slice(), 130),
                (b"typeID".as_slice(), 2),
                (b"gender".as_slice(), 2)
            ]
        );
        assert_eq!(cells[0], DbCell::Signed(i64::from(member.id)));
        let DbCell::Object(name) = cells[1] else {
            bail!("owner name is not object column")
        };
        assert_eq!(graph.nodes[name], Value::Unicode(member.name.clone()));
        assert_eq!(&cells[2..], &[DbCell::Signed(1373), DbCell::Signed(0)]);

        assert!(owners(&[], Limits::default()).is_err());
        assert!(
            owners(
                &[Member {
                    type_id: u32::MAX,
                    ..member
                }],
                Limits::default()
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn selected_corporation_capability_rejects_foreign_scopes_and_cross_service_calls() -> Result<()>
    {
        let mut graph = Graph {
            root: 2,
            nodes: vec![
                Value::Int(1_000_168),
                Value::Int(1),
                Value::Tuple(vec![0, 1]),
            ],
        };
        let args = push(&mut graph, Value::Tuple(vec![]));
        let owners = push(&mut graph, Value::Bytes(b"GetEveOwners".to_vec()));
        assert_eq!(
            parse_action(
                Kind::Corporation,
                &graph,
                owners,
                args,
                None,
                &[],
                1_000_168
            )?,
            Action::Owners
        );
        assert!(parse_action(Kind::War, &graph, owners, args, None, &[], 1_000_168).is_err());
        Ok(())
    }
    #[test]
    fn transient_authority_and_worker_backpressure_preserve_dispatch_policy() {
        for reason in [
            crucysian_storage::Error::PublicationBusy,
            crucysian_storage::Error::PendingDogmaTransition,
        ] {
            let error =
                recoverable_error(anyhow::Error::new(reason).context("corporate read preparation"))
                    .err()
                    .expect("typed retry must reach dispatcher");
            assert!(matches!(
                error.downcast_ref::<crucysian_storage::Error>(),
                Some(
                    crucysian_storage::Error::PublicationBusy
                        | crucysian_storage::Error::PendingDogmaTransition
                )
            ));
        }
        let error = recoverable_error(anyhow::Error::new(
            crate::blocking_work::BlockingWorkError::Busy,
        ))
        .err()
        .expect("bounded worker admission remains busy");
        assert_eq!(
            error.downcast_ref::<crate::blocking_work::BlockingWorkError>(),
            Some(&crate::blocking_work::BlockingWorkError::Busy)
        );
        assert!(matches!(
            recoverable_error(anyhow::anyhow!("unsupported corporate call"))
                .expect("fixed rejection")
                .body,
            crate::service_registry::ReplyBody::PublicError(PublicError::Unavailable)
        ));
    }
}

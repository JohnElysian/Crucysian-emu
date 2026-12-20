//! Authenticated development commands through the target slash.SlashCmd RPC.
//! Unsupported commands fail with fixed recoverable public errors. No command
//! creates an account, bypasses selected ownership, or manufactures a success.
use crate::{
    blocking_work::BlockingWork,
    bulk_service::BulkBaseline,
    character_details::CurrencyMinor,
    development_catalog::DevelopmentCatalog,
    docked_relocation_service::DockedRelocationService,
    inventory_descriptor::InventoryDescriptorService,
    login::LoginSession,
    outbound::{OutboundHub, OutboundIdentity, SelectedEvent, SelectedIdentity},
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    skills_service::SkillService,
    static_catalog::InventoryTypeCatalog,
};
use anyhow::{Context, Result, ensure};
use crucysian_domain::{
    compatibility::{matches_target_marshal_table, sha256_matches_hex},
    roles::{ROLE_ADMIN, ROLE_GMH, ROLE_GML, ROLE_GMS, ROLE_WORLDMOD, RoleMask},
    skills::SkillRules,
};
use crucysian_protocol::{
    Graph, Limits, Value, encode_legacy,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    resolve_bytes,
    rpc::ServiceRequest,
};
use crucysian_storage::{
    Storage,
    accounts::AccountAccess,
    bulk_inventory::PreparedBulkGrant,
    development_commands::{
        CommandError, CommandKind, DevelopmentCommand, DevelopmentReceipt, ItemGrant,
        POLICY_VERSION,
    },
    gm_hangar_clear::{Hangar, HangarClear},
};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub const SLASH_METHODS: &[&str] = &["SlashCmd"];
/// The longest slash command, in the client's units (UTF-16).
const MAX_COMMAND_UNITS: usize = 1024;
const MAX_MINOR: i64 = (1_i64 << 53) - 1;

pub struct SlashServiceConfig {
    pub storage: Storage,
    pub work: BlockingWork,
    pub strings: Arc<[Vec<u8>]>,
    pub baseline: Arc<BulkBaseline>,
    pub types: Arc<InventoryTypeCatalog>,
    pub descriptor: Arc<InventoryDescriptorService>,
    pub skills: Arc<SkillService>,
    pub relocation: Arc<DockedRelocationService>,
    pub rules: Arc<SkillRules>,
    pub outbound: Arc<OutboundHub>,
    pub development_enabled: bool,
    pub limits: Limits,
    /// `/raven` and `/apoc` fit what they issue through the fitting service.
    pub dogma: Arc<crate::dogma_service::DogmaService>,
    /// `/dummy`, `/heal` and `/god` act on the pilot's ship in space.
    pub space: Option<Arc<crate::space::SpaceService>>,
    /// The most targets one `/dummy` places.
    pub dummy_max: u32,
}
pub struct SlashService {
    storage: Storage,
    work: BlockingWork,
    strings: Arc<[Vec<u8>]>,
    types: Arc<InventoryTypeCatalog>,
    descriptor: Arc<InventoryDescriptorService>,
    skills: Arc<SkillService>,
    relocation: Arc<DockedRelocationService>,
    outbound: Arc<OutboundHub>,
    development_enabled: bool,
    generation: u64,
    manifest: [u8; 32],
    limits: Limits,
    _baseline: Arc<BulkBaseline>,
    development_catalog: DevelopmentCatalog,
    dogma: Arc<crate::dogma_service::DogmaService>,
    space: Option<Arc<crate::space::SpaceService>>,
    dummy_max: u32,
}
/// The space GM commands' answers.
const USE_IN_SPACE: &str = "Use this in space.";
const NO_SUCH_SHIP: &str = "No published ship type matches that name or type ID.";
const TOO_MANY_DUMMIES: &str = "That is more dummy targets than one command may place.";
const TELE_USAGE: &str = "Use /tele NAME or /tele ID to move to an object in this system. Use /solar SYSTEM to change systems.";
impl SlashService {
    /// Source and policy preparation, before registration. No player writes.
    pub fn prepare(config: SlashServiceConfig) -> Result<Self> {
        ensure!(
            matches_target_marshal_table(&config.strings),
            "slash marshal table mismatch"
        );
        ensure!(
            config.baseline.proof()?.uses_storage(&config.storage)
                && config.types.matches_baseline(&config.baseline)
                && config.rules.generation() == config.baseline.generation()
                && sha256_matches_hex(
                    config.rules.manifest_sha256(),
                    config.baseline.manifest_sha256()
                ),
            "slash catalog authority mismatch"
        );
        let development_catalog = DevelopmentCatalog::prepare(&config.baseline, &config.types)?;
        Ok(Self {
            storage: config.storage,
            work: config.work,
            strings: config.strings,
            types: config.types,
            descriptor: config.descriptor,
            skills: config.skills,
            relocation: config.relocation,
            outbound: config.outbound,
            development_enabled: config.development_enabled,
            generation: config.rules.generation(),
            manifest: *config.rules.manifest_sha256(),
            limits: config.limits,
            _baseline: config.baseline,
            development_catalog,
            dogma: config.dogma,
            space: config.space,
            dummy_max: config.dummy_max,
        })
    }
    /// `/dummy`, `/heal`, `/god`: GM helpers on the pilot's ship in
    /// space. Docked, they answer "Use this in space.".
    async fn space_command(
        &self,
        selected: &crucysian_storage::CharacterStateSnapshot,
        command: &ParsedCommand,
    ) -> std::result::Result<ServiceReply, Failure> {
        let space = self.space.as_ref().ok_or(Failure(PublicError::Unavailable))?;
        let text = match command {
            ParsedCommand::Npc(request) => match space.npc_command(selected, request).await.map_err(internal)? {
                Ok(text) => text,
                Err(args) => return slash_error(args),
            },
            ParsedCommand::Heal => match space.heal(selected).await.map_err(internal)? {
                None | Some(false) => return slash_error(UserErrorArgs::Reason(USE_IN_SPACE)),
                Some(true) => "Ship repaired: shield, armor, structure and capacitor are full.".to_owned(),
            },
            ParsedCommand::God => match space.god(selected).await.map_err(internal)? {
                None | Some(None) => return slash_error(UserErrorArgs::Reason(USE_IN_SPACE)),
                Some(Some(true)) => "God mode on.".to_owned(),
                Some(Some(false)) => "God mode off.".to_owned(),
            },
            ParsedCommand::Dummy { query, count } => {
                if *count > self.dummy_max {
                    return slash_error(UserErrorArgs::Reason(TOO_MANY_DUMMIES));
                }
                let catalog = &self.development_catalog;
                let chosen = match query {
                    Some(query) => catalog.dummy_ship(query),
                    None => {
                        // A uniformly random published ship.
                        let ships = catalog.published_ships();
                        let index = (getrandom::u64().map_err(internal)?
                            % ships.len().max(1) as u64)
                            as usize;
                        catalog.published_ships().nth(index)
                    }
                };
                let Some((type_id, name)) = chosen else { return slash_error(UserErrorArgs::Reason(NO_SUCH_SHIP)) };
                let name = name.to_owned();
                let types = (0..*count).map(|_| (type_id, name.clone())).collect();
                match space.spawn_dummies(selected, types).await.map_err(internal)? {
                    None | Some(None) => return slash_error(UserErrorArgs::Reason(USE_IN_SPACE)),
                    Some(Some(placed)) => format!("Placed {placed} {name} dummy target(s)."),
                }
            }
            _ => return Err(Failure(PublicError::BadRequest)),
        };
        self.text_reply(text)
    }
    async fn execute(
        &self,
        session: &LoginSession,
        request: &ServiceRequest,
    ) -> std::result::Result<ServiceReply, Failure> {
        if !permitted(self.development_enabled, session.roles()) {
            return Err(Failure(PublicError::PermissionDenied));
        }
        if !session.uses_storage(&self.storage) {
            return Err(Failure(PublicError::PermissionDenied));
        }
        let command =
            parse_request(request, &self.strings).map_err(|_| Failure(PublicError::BadRequest))?;
        let selected = session
            .selected_character()
            .map_err(internal)?
            .ok_or(Failure(PublicError::Unavailable))?;
        if selected.account_id != session.account().id
            || selected.catalog_generation != self.generation
            || selected.catalog_manifest_sha256 != self.manifest
        {
            return Err(Failure(PublicError::Unavailable));
        }
        if matches!(command, ParsedCommand::Help) {
            return self.help(session, selected.is_in_space());
        }
        if matches!(command, ParsedCommand::TeleportUsage) {
            admin(session)?;
            return self.text_reply(TELE_USAGE.to_owned());
        }
        if let ParsedCommand::Ship { name } = &command {
            admin(session)?;
            if selected.station_id.is_none() {
                return slash_error(UserErrorArgs::Reason("Dock first. /ship delivers the hull to your station hangar."));
            }
            let Some(type_id) = self.development_catalog.ship_type(name) else {
                return slash_error(UserErrorArgs::Reason("No matching ship. Use /ship NAME or /ship TYPEID."));
            };
            return self.issue_packaged_ship(session, &selected, type_id).await;
        }
        if let ParsedCommand::Access {
            username,
            access,
            reason,
        } = &command
        {
            admin(session)?;
            return self
                .set_account_access(session, username.clone(), *access, reason.clone())
                .await;
        }
        if let ParsedCommand::FittedHull(spec) = &command {
            admin(session)?;
            return self.fitted_hull(session, &selected, spec).await;
        }
        if let ParsedCommand::ClearHangar(hangar) = command {
            admin(session)?;
            return self.clear_hangar(session, &selected, hangar).await;
        }
        if matches!(command, ParsedCommand::Dummy { .. } | ParsedCommand::Heal | ParsedCommand::God | ParsedCommand::Npc(_)) {
            admin(session)?;
            return self.space_command(&selected, &command).await;
        }
        if let ParsedCommand::LoyaltyPoints { amount } = &command {
            admin(session)?;
            return self.grant_loyalty_points(session, &selected, *amount).await;
        }
        if let ParsedCommand::DockedRelocation { target } = &command {
            admin(session)?;
            if selected.station_id.is_none() {
                return slash_error(UserErrorArgs::Reason("Dock before using /dsolar. Use /solar SYSTEM while in space."));
            }
            return self
                .relocation
                .relocate(session, target.clone())
                .await
                .map_err(relocation_error);
        }
        if let ParsedCommand::SolarRelocation { target } = &command {
            admin(session)?;
            let space = self.space.as_ref().ok_or(Failure(PublicError::Unavailable))?;
            return space.relocate(session, &selected, target).await.map_err(relocation_error);
        }
        if let ParsedCommand::TravelTo { target } = command {
            admin(session)?;
            let space = self.space.as_ref().ok_or(Failure(PublicError::Unavailable))?;
            return space.travel_to(session, &selected, target).await.map_err(relocation_error);
        }
        let nonce = nonce()?;
        let operation = skill_operation(&command, session, &selected, &nonce, &self.manifest);
        let text = match command {
            ParsedCommand::MaxStandings => {
                admin(session)?;
                let request = crate::missions::request(&selected);
                let storage = self.storage.clone();
                let hub = Arc::clone(&self.outbound);
                let limits = self.limits;
                let identity = session.outbound_identity();
                let space = self.space.clone();
                let system = selected.is_in_space().then_some(selected.solar_system_id);
                let count = self.work.submit(move || -> Result<usize> {
                    let at = i64::try_from(crucysian_domain::clock::filetime_now()?)?;
                    let who = SelectedIdentity { character_id: request.character_id, context_revision: request.expected_context_revision };
                    let (changes,pending) = storage.prepare_max_agent_standings(request,at,move|changes|{
                        use crate::wire::Out;
                        if changes.is_empty() { return Ok(None); }
                        // One stock five-field modification per standing, batched
                        // into one event. 1.0 closes the full distance to +10.
                        let rows = changes.iter().map(|s| Out::Tuple(vec![
                            i64::from(s.from_id).into(), request.character_id.into(),
                            1.0.into(), (-1.0).into(), 1.0.into()
                        ])).collect();
                        let event=crate::missions::event("OnStandingsModified",vec![Out::List(rows)],limits)
                            .map_err(|_|crucysian_storage::Error::Invalid("GM standing notification"))?;
                        hub.try_reserve_selected_at(identity,who,&[event]).map(Some)
                            .map_err(|_|crucysian_storage::Error::PublicationBusy)
                    })?;
                    if let Some(pending)=pending {pending.commit();}
                    if let (Some(space),Some(system))=(space,system) {
                        space.refresh_agent_factions(system,request.character_id,&changes);
                    }
                    Ok(changes.len())
                }).map_err(internal)?.await.map_err(internal)?.map_err(internal)?;
                format!("Mission standings at +10.00. Updated {count} personal standings. Security status is unchanged.")
            }
            ParsedCommand::AllSkills => {
                admin(session)?;
                let snapshot = self
                    .skills
                    .grant_all_resolved(session, operation)
                    .await
                    .map_err(skill_command_error)?;
                format!(
                    "All resolved skills are at level V ({} owned skills).",
                    snapshot.skills.len()
                )
            }
            ParsedCommand::GmSkills => {
                admin(session)?;
                self.skills
                    .grant_gm_skills(session, operation)
                    .await
                    .map_err(skill_command_error)?;
                "All source-defined unpublished skills are at level V.".into()
            }
            ParsedCommand::GiveSkill { type_id, level } => {
                admin(session)?;
                if self
                    .types
                    .classify(u64::from(type_id))
                    .map_err(|_| Failure(PublicError::BadRequest))?
                    .category_id
                    != 16
                {
                    return Err(Failure(PublicError::BadRequest));
                }
                let snapshot = self
                    .skills
                    .grant_one(session, operation, type_id, level)
                    .await
                    .map_err(skill_command_error)?;
                let actual = snapshot
                    .skills
                    .iter()
                    .find(|skill| skill.type_id == type_id)
                    .ok_or(Failure(PublicError::InternalError))?;
                format!("Skill {type_id} is at level {}.", actual.level)
            }
            ParsedCommand::GmItems { repeat } | ParsedCommand::GmWeapons { repeat } => {
                admin(session)?;
                let unpublished = matches!(command, ParsedCommand::GmWeapons { .. });
                let command = DevelopmentCommand {
                    server_nonce: nonce,
                    account_id: session.account().id,
                    character_id: selected.character_id,
                    expected_context_revision: selected.context_revision,
                    actor_roles: session.roles(),
                    catalog_generation: self.generation,
                    catalog_manifest_sha256: self.manifest,
                    effective_filetime: crate::clock::filetime_now().map_err(internal)?,
                    kind: CommandKind::GrantItems {
                        items: if unpublished {
                            self.development_catalog.unpublished_equipment.to_vec()
                        } else {
                            self.development_catalog.equipment.to_vec()
                        },
                    },
                };
                let (count, reused) = self.grant_bulk(session, command, repeat).await?;
                let (name, command) = if unpublished {
                    ("Unpublished equipment and charges", "/gmweapons")
                } else {
                    ("Equipment", "/gmitems")
                };
                if reused {
                    format!(
                        "{name} package ({count} item types) was already issued. Use {command} again to issue another package."
                    )
                } else {
                    format!(
                        "{name} package is complete: {count} item types issued. Use {command} again to issue another package."
                    )
                }
            }
            command => {
                let kind = match command {
                    ParsedCommand::Isk { minor_units } => CommandKind::GrantIsk { minor_units },
                    ParsedCommand::Aur { minor_units } => CommandKind::GrantAur { minor_units },
                    ParsedCommand::GmShips => CommandKind::GrantItems {
                        items: self.development_catalog.ships.to_vec(),
                    },
                    ParsedCommand::Items {
                        type_id,
                        quantity,
                        station,
                        worldmod,
                    } => {
                        if worldmod && !session.roles().contains_any(ROLE_ADMIN | ROLE_WORLDMOD) {
                            return Err(Failure(PublicError::PermissionDenied));
                        }
                        if station.is_some_and(|station| Some(station) != selected.station_id) {
                            return Err(Failure(PublicError::BadRequest));
                        }
                        self.types
                            .classify(u64::from(type_id))
                            .map_err(|_| Failure(PublicError::BadRequest))?;
                        CommandKind::GrantItems {
                            items: vec![ItemGrant {
                                type_id,
                                quantity,
                                assembled: false,
                            }],
                        }
                    }
                    _ => return Err(Failure(PublicError::BadRequest)),
                };
                let identity = OutboundIdentity {
                    session_id: session.session_id(),
                    client_id: session.client_id(),
                    account_id: session.account().id,
                };
                let expected = SelectedIdentity {
                    character_id: selected.character_id,
                    context_revision: selected.context_revision,
                };
                let command = DevelopmentCommand {
                    server_nonce: nonce,
                    account_id: identity.account_id,
                    character_id: expected.character_id,
                    expected_context_revision: expected.context_revision,
                    actor_roles: session.roles(),
                    catalog_generation: self.generation,
                    catalog_manifest_sha256: self.manifest,
                    effective_filetime: crate::clock::filetime_now().map_err(internal)?,
                    kind,
                };
                let storage = self.storage.clone();
                let outbound = Arc::clone(&self.outbound);
                let descriptor = Arc::clone(&self.descriptor);
                let types = Arc::clone(&self.types);
                let limits = self.limits;
                let receipt = self
                    .work
                    .submit(move || {
                        let execution =
                            storage.execute_development_command(command, move |receipt| {
                                if let Some(aur) = receipt.aur {
                                    return outbound
                                        .try_reserve_account_selected(
                                            identity.account_id,
                                            (identity, expected),
                                            |selected| aur_event(selected.character_id, aur),
                                        )
                                        .map_err(|_| CommandError::PublicationUnavailable);
                                }
                                let events = notifications(receipt, &descriptor, &types, limits)
                                    .map_err(|_| CommandError::PublicationUnavailable)?;
                                outbound
                                    .reserve_selected_at(identity, expected, &events)
                                    .map_err(|_| CommandError::PublicationUnavailable)
                            })?;
                        if let Some(publication) = execution.publication {
                            publication.commit();
                        }
                        Ok::<_, CommandError>(execution.receipt)
                    })
                    .map_err(internal)?
                    .await
                    .map_err(internal)?
                    .map_err(command_error)?;
                if receipt.replayed {
                    "Command was already applied.".into()
                } else if let Some(wallet) = receipt.wallet {
                    format!(
                        "Granted {} ISK. Balance: {} ISK.",
                        isk_text(wallet.delta_minor_units),
                        isk_text(wallet.balance_after)
                    )
                } else if let Some(aur) = receipt.aur {
                    format!(
                        "Adjusted AUR by {}. Balance: {} AUR.",
                        isk_text(aur.delta_minor_units),
                        isk_text(aur.balance_after)
                    )
                } else {
                    format!(
                        "Created {} item(s) in your station hangar.",
                        receipt.items_granted
                    )
                }
            }
        };
        let current = session
            .selected_character()
            .map_err(internal)?
            .ok_or(Failure(PublicError::Unavailable))?;
        if !Arc::ptr_eq(&selected, &current) {
            return Err(Failure(PublicError::Unavailable));
        }
        self.text_reply(text)
    }

    /// Plan the kit with the fitting rules, then commit the grant, fit and cargo
    /// together in the pilot's hangar.
    async fn fitted_hull(
        &self,
        session: &LoginSession,
        selected: &Arc<crucysian_storage::CharacterStateSnapshot>,
        spec: &'static crate::fitting::gm::HullFit,
    ) -> std::result::Result<ServiceReply, Failure> {
        if selected.station_id.is_none() {
            return slash_error(UserErrorArgs::Reason(spec.dock_first));
        }
        let identity = OutboundIdentity {
            session_id: session.session_id(),
            client_id: session.client_id(),
            account_id: session.account().id,
        };
        let expected = SelectedIdentity {
            character_id: selected.character_id,
            context_revision: selected.context_revision,
        };
        let (server_nonce, actor_roles) = (nonce()?, session.roles());
        let (generation, manifest) = (self.generation, self.manifest);
        let (dogma, profile) = (Arc::clone(&self.dogma), Arc::clone(selected));
        let (storage, outbound, descriptor, types, limits) = (
            self.storage.clone(),
            Arc::clone(&self.outbound),
            Arc::clone(&self.descriptor),
            Arc::clone(&self.types),
            self.limits,
        );
        let text = self
            .work
            .submit(move || -> Result<String> {
                let mut timer = crate::phase_timer::PhaseTimer::start(format!("{} for {}", spec.command, profile.character_id));
                let deps = dogma.dependencies();
                let at_sim = deps.clock.now()?;
                let snapshot = dogma.kit_snapshot(&profile, at_sim)?;
                timer.mark("snapshot");
                let kit = match crate::fitting::gm::plan_kit(deps, dogma.requirements(), &snapshot, spec, at_sim, &mut timer) {
                    Ok(kit) => kit,
                    Err(error) => match error.downcast::<crate::fitting::gm::KitRefusal>() {
                        Ok(refused) => return Ok(format!("{} was not built. {refused}", spec.name)),
                        Err(error) => return Err(error),
                    },
                };
                let command = DevelopmentCommand {
                    server_nonce, account_id: identity.account_id, character_id: expected.character_id,
                    expected_context_revision: expected.context_revision, actor_roles,
                    catalog_generation: generation, catalog_manifest_sha256: manifest,
                    effective_filetime: snapshot.skills.as_of_filetime,
                    kind: CommandKind::GrantItems { items: kit.grants },
                };
                let execution = storage.commit_parked_kit(command, kit.fitting, move |receipt, moves| {
                    let mut events = notifications(receipt, &descriptor, &types, limits)
                        .map_err(|_| CommandError::PublicationUnavailable)?;
                    events.extend(crate::item_move_service::move_events(moves, &descriptor, &types, limits)
                        .map_err(|_| CommandError::PublicationUnavailable)?);
                    outbound
                        .reserve_selected_at(identity, expected, &events)
                        .map_err(|_| CommandError::PublicationUnavailable)
                })?;
                if let Some(publication) = execution.publication {
                    publication.commit();
                }
                timer.mark("commit");
                timer.finish();
                Ok(kit.report.text(spec))
            })
            .map_err(internal)?
            .await
            .map_err(internal)?
            .map_err(|error| match error.downcast::<CommandError>() {
                Ok(error) => command_error(error),
                Err(error) => internal(error),
            })?;
        self.text_reply(text)
    }
    /// `/shipclear` and `/itemclear`: empty one hangar in this station, a bounded
    /// turn at a time, each turn's removal notice reserved before it commits.
    async fn clear_hangar(
        &self,
        session: &LoginSession,
        selected: &Arc<crucysian_storage::CharacterStateSnapshot>,
        hangar: Hangar,
    ) -> std::result::Result<ServiceReply, Failure> {
        let (what, dock_first) = match hangar {
            Hangar::Ships => ("ship", "Dock first: /shipclear empties your ship hangar in this station."),
            Hangar::Items => ("item", "Dock first: /itemclear empties your item hangar in this station."),
        };
        if selected.station_id.is_none() {
            return slash_error(UserErrorArgs::Reason(dock_first));
        }
        let identity = session.outbound_identity();
        let expected = SelectedIdentity {
            character_id: selected.character_id,
            context_revision: selected.context_revision,
        };
        let operation = nonce()?;
        let (mut turn, mut removed, mut destroyed) = (0_u32, 0_usize, 0_usize);
        loop {
            if self.outbound.live_selected(identity) != Some(expected) {
                return Err(Failure(PublicError::Busy));
            }
            let request = HangarClear {
                account_id: identity.account_id,
                character_id: expected.character_id,
                expected_context_revision: expected.context_revision,
                hangar,
                operation,
                turn,
                at_sim: self.dogma.dependencies().clock.now().map_err(internal)?,
                now_filetime: crate::clock::filetime_now().map_err(internal)?,
            };
            let capacity = self.outbound.capacity_revision();
            let (storage, outbound, descriptor, types, limits) = (
                self.storage.clone(),
                Arc::clone(&self.outbound),
                Arc::clone(&self.descriptor),
                Arc::clone(&self.types),
                self.limits,
            );
            let cleared = self
                .work
                .submit(move || {
                    let (cleared, publication) = storage.clear_hangar_turn(request, move |cleared| {
                        let events = crate::inventory_trash_service::removal_events(
                            &cleared.removed, cleared.station_id, &descriptor, &types, limits,
                        )
                        .map_err(|_| crucysian_storage::Error::PublicationBusy)?;
                        outbound
                            .reserve_selected_at(identity, expected, &events)
                            .map_err(|_| crucysian_storage::Error::PublicationBusy)
                    })?;
                    if let Some(publication) = publication {
                        publication.commit();
                    }
                    Ok::<_, crucysian_storage::Error>(cleared)
                })
                .map_err(internal)?
                .await
                .map_err(internal)?;
            let cleared = match cleared {
                Ok(cleared) => cleared,
                // The client's notice queue is full: wait for it to drain, then
                // run the same turn again (nothing of it committed).
                Err(crucysian_storage::Error::PublicationBusy) => {
                    tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        self.outbound.wait_capacity_change(capacity),
                    )
                    .await
                    .map_err(|_| Failure(PublicError::Busy))?;
                    continue;
                }
                Err(error) => return Err(internal(error)),
            };
            removed += cleared.removed.len();
            destroyed += cleared.destroyed;
            if !cleared.more {
                break;
            }
            turn += 1;
            tokio::task::yield_now().await;
        }
        let inside = destroyed - removed;
        let kept = if hangar == Hangar::Ships { " Your boarded ship is untouched." } else { "" };
        self.text_reply(format!(
            "Cleared your {what} hangar here: {removed} {what}{} destroyed, with {inside} item{} inside them.{kept}",
            if removed == 1 { "" } else { "s" },
            if inside == 1 { "" } else { "s" },
        ))
    }
    /// A GM bans, deactivates or restores another account. A ban or deactivation
    /// also ends the account's live sessions, each told why first.
    async fn set_account_access(
        &self,
        session: &LoginSession,
        username: String,
        access: AccountAccess,
        reason: String,
    ) -> std::result::Result<ServiceReply, Failure> {
        if username == session.account().username {
            return self.text_reply("You cannot ban or deactivate your own account.".into());
        }
        let now = crucysian_domain::clock::filetime_now().map_err(internal)?;
        let (storage, actor, name) = (self.storage.clone(), session.account().id, username.clone());
        let changed = self
            .work
            .submit(move || storage.set_account_access(actor, name, access, reason, now))
            .map_err(internal)?
            .await
            .map_err(internal)?;
        let text = match changed {
            Ok(account) => match access {
                AccountAccess::Banned => {
                    self.outbound.revoke_account(account, true);
                    format!("Account '{username}' is banned; its sessions are being closed.")
                }
                AccountAccess::Inactive => {
                    self.outbound.revoke_account(account, false);
                    format!("Account '{username}' is deactivated; its sessions are being closed.")
                }
                AccountAccess::Active => format!("Account '{username}' is active again."),
            },
            Err(crucysian_storage::Error::Conflict("no such account")) => {
                format!("There is no account named '{username}'.")
            }
            Err(error) => return Err(internal(error)),
        };
        self.text_reply(text)
    }
    /// The commands available to this pilot in their current context.
    fn help(&self, session: &LoginSession, in_space: bool) -> std::result::Result<ServiceReply, Failure> {
        let roles = session.roles();
        let mut groups = vec!["/help, /addisk AMOUNT (/isk), /aur AMOUNT".to_owned()];
        if !in_space {
            groups.push("/gmships, /load me TYPEID QUANTITY".to_owned());
            if roles.contains_any(ROLE_ADMIN | ROLE_WORLDMOD) {
                groups.push("/create TYPEID QUANTITY".to_owned());
            }
        }
        if roles.contains_all(ROLE_ADMIN) {
            groups.push("/allskills, /gmskills, /giveskill me TYPEID LEVEL, /maxstandings".to_owned());
            groups.push("/ban ACCOUNT, /unban ACCOUNT, /deactivate ACCOUNT, /activate ACCOUNT".to_owned());
            if in_space {
                if let Some(space) = &self.space {
                    groups.push(format!("/npc [NAME] [COUNT], /mnpc COUNT (1 to {}), /fleetnpc [FACTION] [COUNT], /wave COUNT", space.npc_spawn_limit()));
                    groups.push("/solar SYSTEM, /tele OBJECT (/tp), /dummy [SHIP] [COUNT], /god, /heal, /clear, /clearwrecks, /nuke, /concord, /speed MULTIPLIER, /boom".to_owned());
                }
            } else {
                groups.push("/ship NAME or TYPEID, /caracal [navy], /apoc, /raven [torp|navy], /snowballs, /shipclear, /itemclear, /dsolar SYSTEM, /lp AMOUNT, /gmitems, /gmweapons".to_owned());
            }
        }
        self.text_reply(groups.join(" | "))
    }

    /// A command's answer, shown in the GM's chat.
    fn text_reply(&self, text: String) -> std::result::Result<ServiceReply, Failure> {
        let graph = Graph {
            root: 0,
            nodes: vec![Value::Unicode(text)],
        };
        encode_legacy(&graph, self.limits).map_err(internal)?;
        Ok(ServiceReply::graph(Arc::new(graph)))
    }

    /// Add points with the docked station's owner, so that store can spend them.
    async fn grant_loyalty_points(
        &self,
        session: &LoginSession,
        selected: &crucysian_storage::CharacterStateSnapshot,
        amount: u32,
    ) -> std::result::Result<ServiceReply, Failure> {
        let request = crucysian_storage::station_services::StationServiceRequest {
            account_id: selected.account_id,
            character_id: selected.character_id,
            expected_context_revision: selected.context_revision,
            station_id: selected
                .docked_station()
                .map_err(|_| Failure(PublicError::BadRequest))?,
            now_filetime: crate::clock::filetime_now().map_err(internal)?,
        };
        let identity = session.outbound_identity();
        let selected_identity = SelectedIdentity {
            character_id: selected.character_id,
            context_revision: selected.context_revision,
        };
        let (storage, hub, limits) = (
            self.storage.clone(),
            Arc::clone(&self.outbound),
            self.limits,
        );
        let outcome = self
            .work
            .submit(move || {
                storage
                    .grant_loyalty_points(request, i64::from(amount), move |corporation| {
                        let event = crate::loyalty_service::lp_change_event(corporation, limits)
                            .map_err(|_| {
                                crucysian_storage::Error::Invalid("loyalty point event")
                            })?;
                        hub.try_reserve_selected_at(identity, selected_identity, &[event])
                            .map_err(|_| crucysian_storage::Error::PublicationBusy)
                    })
                    .map(|(corporation, total, reservation)| {
                        reservation.commit();
                        (corporation, total)
                    })
            })
            .map_err(|_| Failure(PublicError::Busy))?
            .await
            .map_err(internal)?;
        let (corporation, total) = match outcome {
            Ok(result) => result,
            Err(
                crucysian_storage::Error::PublicationBusy
                | crucysian_storage::Error::PendingDogmaTransition,
            ) => return Err(Failure(PublicError::Busy)),
            Err(crucysian_storage::Error::Invalid(_)) => {
                return Err(Failure(PublicError::BadRequest));
            }
            Err(error) => return Err(internal(error)),
        };
        let graph = Graph {
            root: 0,
            nodes: vec![Value::Unicode(format!(
                "Added {amount} LP with corporation {corporation}. Balance: {total} LP."
            ))],
        };
        encode_legacy(&graph, self.limits).map_err(internal)?;
        Ok(ServiceReply::graph(Arc::new(graph)))
    }
    /// Add one packaged hull to the station hangar. The pilot assembles and boards
    /// it through the stock client flow, which keeps client Dogma's active ship in
    /// step: forcing a session change from here leaves the client on its old hull.
    async fn issue_packaged_ship(
        &self,
        session: &LoginSession,
        selected: &Arc<crucysian_storage::CharacterStateSnapshot>,
        type_id: u32,
    ) -> std::result::Result<ServiceReply, Failure> {
        let identity = session.outbound_identity();
        let expected = SelectedIdentity {
            character_id: selected.character_id,
            context_revision: selected.context_revision,
        };
        let command = DevelopmentCommand {
            server_nonce: nonce()?,
            account_id: identity.account_id,
            character_id: expected.character_id,
            expected_context_revision: expected.context_revision,
            actor_roles: session.roles(),
            catalog_generation: self.generation,
            catalog_manifest_sha256: self.manifest,
            effective_filetime: crate::clock::filetime_now().map_err(internal)?,
            kind: CommandKind::GrantItems {
                items: vec![ItemGrant {
                    type_id,
                    quantity: 1,
                    assembled: false,
                }],
            },
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut attempts = 0;
        let ship = loop {
            attempts += 1;
            if attempts > 16
                || tokio::time::Instant::now() >= deadline
                || self.outbound.live_selected(identity) != Some(expected)
            {
                return Err(Failure(PublicError::Busy));
            }
            let (storage, outbound, descriptor, types, limits) = (
                self.storage.clone(),
                Arc::clone(&self.outbound),
                Arc::clone(&self.descriptor),
                Arc::clone(&self.types),
                self.limits,
            );
            let command = command.clone();
            let job = self
                .work
                .submit(move || {
                    let execution =
                        storage.execute_development_command(command, move |receipt| {
                            if receipt.new_items.len() != 1 || receipt.items_granted != 1 {
                                return Err(CommandError::Storage(
                                    crucysian_storage::Error::Invalid("issued ship count differs"),
                                ));
                            }
                            let ship = receipt.new_items[0].item.id;
                            let events = notifications(receipt, &descriptor, &types, limits)
                                .map_err(|error| {
                                    eprintln!(
                                        "ship issuance notification preparation failed: {error:#}"
                                    );
                                    CommandError::PublicationUnavailable
                                })?;
                            outbound
                                .reserve_selected_at(identity, expected, &events)
                                .map(|publication| (ship, publication))
                                .map_err(|error| {
                                    eprintln!(
                                        "ship issuance notification reservation failed: {error:?}"
                                    );
                                    CommandError::PublicationUnavailable
                                })
                        })?;
                    let (ship, publication) =
                        execution.publication.ok_or(CommandError::Storage(
                            crucysian_storage::Error::Conflict("ship issuance nonce was replayed"),
                        ))?;
                    publication.commit();
                    Ok::<_, CommandError>(ship)
                })
                .map_err(internal)?;
            // An admitted issuance may commit; observe its outcome before
            // returning so a timeout cannot conceal a successfully issued ship.
            let attempted = job.await.map_err(internal)?;
            match attempted {
                Ok(ship) => break ship,
                Err(CommandError::Storage(crucysian_storage::Error::PendingDogmaTransition)) => {
                    if !self
                        .skills
                        .wait_for_frontier(identity, expected, deadline)
                        .await
                        .map_err(internal)?
                    {
                        return Err(Failure(PublicError::Busy));
                    }
                }
                Err(error) => return Err(command_error(error)),
            }
        };
        let graph = Graph {
            root: 0,
            nodes: vec![Value::Unicode(format!(
                "Added packaged ship {ship} to your ship hangar."
            ))],
        };
        encode_legacy(&graph, self.limits).map_err(internal)?;
        Ok(ServiceReply::graph(Arc::new(graph)))
    }

    async fn grant_bulk(
        &self,
        session: &LoginSession,
        command: DevelopmentCommand,
        repeat: bool,
    ) -> std::result::Result<(u32, bool), Failure> {
        let identity = OutboundIdentity {
            session_id: session.session_id(),
            client_id: session.client_id(),
            account_id: session.account().id,
        };
        let selected = SelectedIdentity {
            character_id: command.character_id,
            context_revision: command.expected_context_revision,
        };
        let storage = self.storage.clone();
        let plan = self
            .work
            .submit(move || {
                storage.adopt_or_resume_development_bulk(PreparedBulkGrant::new(command)?, repeat)
            })
            .map_err(internal)?
            .await
            .map_err(internal)?
            .map_err(command_error)?;
        let mut chunk = 0;
        while chunk < plan.chunk_count() {
            if self.outbound.live_selected(identity) != Some(selected) {
                return Err(Failure(PublicError::Unavailable));
            }
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let capacity = self.outbound.capacity_revision();
                let (storage, prepared, hub, descriptor, types, limits) = (
                    self.storage.clone(),
                    Arc::clone(&plan),
                    Arc::clone(&self.outbound),
                    Arc::clone(&self.descriptor),
                    Arc::clone(&self.types),
                    self.limits,
                );
                let result =
                    self.work
                        .submit(move || {
                            let mut result = storage.execute_development_bulk_chunk(
                                prepared,
                                chunk,
                                move |receipt| {
                                    let events =
                                        notifications(receipt, &descriptor, &types, limits)
                                            .map_err(|_| CommandError::PublicationUnavailable)?;
                                    hub.try_reserve_selected_ack(identity, selected, &events)
                                        .map_err(|_| CommandError::PublicationUnavailable)
                                },
                            )?;
                            // After durable SQL, publish in this admitted worker even
                            // if the awaiting RPC has already been cancelled.
                            let written = result.execution.publication.take().map(
                                |(publication, written)| {
                                    publication.commit();
                                    written
                                },
                            );
                            Ok::<_, CommandError>((result, written))
                        })
                        .map_err(internal)?
                        .await
                        .map_err(internal)?;
                match result {
                    Err(CommandError::PublicationUnavailable) => {
                        if self.outbound.live_selected(identity) != Some(selected) {
                            return Err(Failure(PublicError::Unavailable));
                        }
                        tokio::time::timeout_at(
                            deadline,
                            self.outbound.wait_capacity_change(capacity),
                        )
                        .await
                        .map_err(|_| Failure(PublicError::Busy))?;
                    }
                    Err(error) => return Err(command_error(error)),
                    Ok((result, written)) => {
                        if let Some(written) = written {
                            let written = tokio::time::timeout_at(deadline, written)
                                .await
                                .map_err(|_| Failure(PublicError::Busy))?
                                .map_err(|_| Failure(PublicError::Unavailable))?;
                            if !written {
                                return Err(Failure(PublicError::Unavailable));
                            }
                        }
                        chunk = result.next_chunk;
                        break;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
        let storage = self.storage.clone();
        let completed = Arc::clone(&plan);
        self.work
            .submit(move || storage.finish_development_bulk(completed))
            .map_err(internal)?
            .await
            .map_err(internal)?
            .map_err(command_error)?;
        Ok((plan.total_lines(), plan.reused_completed()))
    }
}
#[derive(Clone, Copy)]
struct Failure(PublicError);
fn internal(error: impl std::fmt::Display) -> Failure {
    eprintln!("slash command failed: {error}");
    Failure(PublicError::InternalError)
}
fn skill_command_error(error: anyhow::Error) -> Failure {
    use crucysian_domain::skills::SkillRejection;
    if matches!(
        error.downcast_ref::<crucysian_storage::Error>(),
        Some(
            crucysian_storage::Error::PendingDogmaTransition
                | crucysian_storage::Error::SkillRejected(
                    SkillRejection::StaleSnapshot | SkillRejection::EventBackpressure
                )
        )
    ) {
        return Failure(PublicError::Busy);
    }
    eprintln!("slash skill grant failed: {error:#}");
    Failure(PublicError::InternalError)
}
fn relocation_error(error: anyhow::Error) -> Failure {
    use crucysian_storage::Error;
    if error
        .downcast_ref::<crate::character_control::StationPresenceUnavailable>()
        .is_some()
    {
        return Failure(PublicError::Unavailable);
    }
    if let Some(error) = error.downcast_ref::<Error>() {
        return Failure(match error {
            Error::Invalid(_) | Error::NotFound => PublicError::BadRequest,
            Error::Conflict(_) | Error::PublicationBusy | Error::PendingDogmaTransition => {
                PublicError::Busy
            }
            Error::IncompleteCharacterProfile | Error::IncompleteAccountProfile => {
                PublicError::Unavailable
            }
            _ => PublicError::InternalError,
        });
    }
    if error
        .downcast_ref::<crate::character_control::StationPresenceBusy>()
        .is_some()
        || matches!(
            error.downcast_ref::<crate::outbound::SelectedReserveError>(),
            Some(
                crate::outbound::SelectedReserveError::Full
                    | crate::outbound::SelectedReserveError::Transition
                    | crate::outbound::SelectedReserveError::Stale
            )
        )
    {
        return Failure(PublicError::Busy);
    }
    Failure(PublicError::InternalError)
}
fn command_error(error: CommandError) -> Failure {
    use crucysian_storage::Error;
    eprintln!("development command failed: {error:#}");
    Failure(match error {
        CommandError::PublicationUnavailable => PublicError::Busy,
        CommandError::Storage(Error::Invalid(_)) => PublicError::BadRequest,
        CommandError::Storage(Error::Conflict(_) | Error::PendingDogmaTransition) => {
            PublicError::Busy
        }
        CommandError::Storage(
            Error::IncompleteCharacterProfile | Error::IncompleteAccountProfile | Error::NotFound,
        ) => PublicError::Unavailable,
        _ => PublicError::InternalError,
    })
}
fn admin(session: &LoginSession) -> std::result::Result<(), Failure> {
    if session.roles().contains_all(ROLE_ADMIN) {
        Ok(())
    } else {
        Err(Failure(PublicError::PermissionDenied))
    }
}
fn slash_error(args: UserErrorArgs) -> std::result::Result<ServiceReply, Failure> {
    Ok(ServiceReply::user_error(UserError::new(UserErrorCode::SlashError, args).map_err(internal)?))
}
impl ServiceHandler for SlashService {
    fn call<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> HandlerFuture<'a> {
        let _ = (session, request);
        Box::pin(async { anyhow::bail!("slash requires reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            Ok(match self.execute(session, request).await {
                Ok(reply) => reply,
                // The chat box rethrows whatever a slash call raises (00451:952),
                // so anything but a UserError lands in the client's traceback log.
                Err(Failure(error)) => ServiceReply::user_error(UserError::new(
                    UserErrorCode::SlashError,
                    UserErrorArgs::Reason(match error {
                        PublicError::BadRequest => "Unknown command or bad arguments.",
                        PublicError::PermissionDenied => "You are not allowed to use that command.",
                        PublicError::Unavailable => "That command is not available here.",
                        PublicError::Busy => "The server is busy. Try again.",
                        PublicError::InternalError => "The command failed on the server.",
                    }),
                )?),
            })
        })
    }
}
#[derive(Debug, Clone, PartialEq)]
enum ParsedCommand {
    Help,
    TeleportUsage,
    SolarRelocation {
        target: String,
    },
    DockedRelocation {
        target: String,
    },
    TravelTo {
        target: u64,
    },
    /// `/ban`, `/deactivate`, `/unban`, `/activate`: another account's access.
    Access {
        username: String,
        access: AccountAccess,
        reason: String,
    },
    Ship {
        name: String,
    },
    Isk {
        minor_units: i64,
    },
    Aur {
        minor_units: i64,
    },
    LoyaltyPoints {
        amount: u32,
    },
    AllSkills,
    MaxStandings,
    GmSkills,
    GmShips,
    /// `/dummy [typeID|name] [count]`: dummy targets around the pilot's ship;
    /// no name is a random published ship.
    Dummy {
        query: Option<String>,
        count: u32,
    },
    /// `/heal`: the pilot's ship to full.
    Heal,
    /// `/god`: toggle the pilot's ship's invulnerability.
    God,
    Npc(crate::space::NpcRequest),
    /// `/raven`, `/raven torp`, `/apoc`, `/snowballs`: a fitted hull in the hangar.
    FittedHull(&'static crate::fitting::gm::HullFit),
    /// `/shipclear`, `/itemclear`: empty one hangar in this station.
    ClearHangar(Hangar),
    GmItems {
        repeat: bool,
    },
    GmWeapons {
        repeat: bool,
    },
    GiveSkill {
        type_id: u32,
        level: u8,
    },
    Items {
        type_id: u32,
        quantity: u32,
        station: Option<u64>,
        worldmod: bool,
    },
}
fn parse_request(request: &ServiceRequest, strings: &[Vec<u8>]) -> Result<ParsedCommand> {
    let graph = request.graph();
    let method = match graph.nodes.get(request.method()) {
        Some(Value::Unicode(text)) => text.as_bytes(),
        _ => resolve_bytes(graph, request.method(), strings)?,
    };
    ensure!(method == b"SlashCmd", "unsupported slash RPC");
    if let Some(kwargs) = request.kwargs() {
        ensure!(
            matches!(graph.nodes.get(kwargs),Some(Value::Dict(items)) if items.is_empty()),
            "slash takes no keyword arguments"
        );
    }
    let Some(Value::Tuple(args)) = graph.nodes.get(request.args()) else {
        anyhow::bail!("invalid slash arguments")
    };
    ensure!(args.len() == 1, "slash takes one command string");
    parse(&crate::wire::client_text(graph, args[0], strings)?)
}
fn parse(text: &str) -> Result<ParsedCommand> {
    ensure!(
        crucysian_domain::text::utf16_len(text) <= MAX_COMMAND_UNITS
            && !text.chars().any(char::is_control),
        "slash command text exceeds policy"
    );
    // Pilot, system and item names may be in any script.
    let words = text.split_whitespace().collect::<Vec<_>>();
    use crate::space::NpcRequest;
    if let Some(command) = words.first().map(|word| word.to_ascii_lowercase()) {
        let npc = match command.as_str() {
            "/npc" | "/mnpc" | "/fleetnpc" => Some(NpcRequest::Spawn {
                subject: words[1..].join(" "), mix: command == "/mnpc", fleet: command == "/fleetnpc",
            }),
            "/tp" | "/tele" if words.len() >= 2 => Some(NpcRequest::Teleport(words[1..].join(" "))),
            "/wave" if words.len() == 2 => Some(NpcRequest::Wave(words[1].parse()?)),
            "/speed" if words.len() == 2 => {
                let speed = if words[1].eq_ignore_ascii_case("off") { 1.0 } else { words[1].parse::<f64>()? };
                ensure!((0.1..=100.0).contains(&speed), "speed multiplier outside range");
                Some(NpcRequest::Speed(speed))
            }
            "/concord" if words.len() == 1 => Some(NpcRequest::Concord),
            "/clear" if words.len() == 1 => Some(NpcRequest::Clear),
            "/clearwrecks" if words.len() == 1 => Some(NpcRequest::ClearWrecks),
            "/nuke" if words.len() == 1 => Some(NpcRequest::Nuke),
            "/boom" if words.len() == 1 => Some(NpcRequest::Boom),
            _ => None,
        };
        if let Some(npc) = npc { return Ok(ParsedCommand::Npc(npc)); }
    }
    if words.first().is_some_and(|word| word.eq_ignore_ascii_case("/solar")) {
        ensure!(words.len() >= 2, "solar system missing");
        return Ok(ParsedCommand::SolarRelocation {
            target: words[1..].join(" "),
        });
    }
    if words.first().is_some_and(|word| word.eq_ignore_ascii_case("/tr"))
        && words.get(1).is_some_and(|word| word.eq_ignore_ascii_case("me"))
    {
        let [_, _, target] = words.as_slice() else {
            anyhow::bail!("TR requires an object ID");
        };
        let target = target.parse::<u64>()?;
        ensure!((1..=i64::MAX as u64).contains(&target), "invalid TR object ID");
        return Ok(ParsedCommand::TravelTo { target });
    }
    if words.first().is_some_and(|word| {
        ["/dsolar", "/tr"]
            .iter()
            .any(|alias| word.eq_ignore_ascii_case(alias))
    }) {
        ensure!(words.len() >= 2, "solar system missing");
        return Ok(ParsedCommand::DockedRelocation {
            target: words[1..].join(" "),
        });
    }
    let access = words.first().and_then(|word| {
        [
            ("/ban", AccountAccess::Banned),
            ("/deactivate", AccountAccess::Inactive),
            ("/unban", AccountAccess::Active),
            ("/activate", AccountAccess::Active),
        ]
        .into_iter()
        .find_map(|(name, access)| word.eq_ignore_ascii_case(name).then_some(access))
    });
    if let Some(access) = access {
        ensure!(words.len() >= 2, "account name missing");
        let reason = words[2..].join(" ");
        ensure!(
            reason.chars().count() <= crucysian_storage::accounts::MAX_ACCESS_REASON,
            "access reason too long"
        );
        return Ok(ParsedCommand::Access {
            username: words[1].to_owned(),
            access,
            reason,
        });
    }
    if words.first().is_some_and(|word| word.eq_ignore_ascii_case("/dummy")) {
        // A trailing whole number after a name (or after a type ID) is the count.
        let mut rest = &words[1..];
        let mut count = 1;
        if rest.len() >= 2 && let Some(last) = rest.last().and_then(|w| w.parse::<u32>().ok()) {
            ensure!(last > 0, "zero dummy count");
            count = last;
            rest = &rest[..rest.len() - 1];
        }
        let query = (!rest.is_empty()).then(|| rest.join(" "));
        return Ok(ParsedCommand::Dummy { query, count });
    }
    if words
        .first()
        .is_some_and(|word| word.eq_ignore_ascii_case("/ship"))
    {
        ensure!(words.len() >= 2, "ship type missing");
        return Ok(ParsedCommand::Ship {
            name: words[1..].join(" "),
        });
    }
    ensure!(
        !words.is_empty() && words.len() <= 5,
        "invalid slash command"
    );
    let command = words[0].to_ascii_lowercase();
    let number = |text: &str| -> Result<u32> {
        ensure!(
            !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()),
            "invalid slash integer"
        );
        let number = text.parse()?;
        ensure!(number > 0, "zero slash integer");
        Ok(number)
    };
    Ok(match (command.as_str(), words.as_slice()) {
        ("/help", [_]) => ParsedCommand::Help,
        ("/tp" | "/tele", [_]) => ParsedCommand::TeleportUsage,
        ("/isk" | "/addisk", [_, amount]) => ParsedCommand::Isk {
            minor_units: parse_isk(amount)?,
        },
        ("/addisk", [_, who, amount]) if who.eq_ignore_ascii_case("me") => {
            ParsedCommand::Isk { minor_units: parse_isk(amount)? }
        }
        ("/addisk", [_, amount, who]) if who.eq_ignore_ascii_case("me") => {
            ParsedCommand::Isk { minor_units: parse_isk(amount)? }
        }
        ("/aur", [_, amount]) => {
            let (negative, magnitude) = if let Some(rest) = amount.strip_prefix('-') {
                (true, rest)
            } else {
                (false, amount.strip_prefix('+').unwrap_or(amount))
            };
            let amount = parse_isk(magnitude)?;
            ParsedCommand::Aur {
                minor_units: if negative { -amount } else { amount },
            }
        }
        ("/lp", [_, amount]) => ParsedCommand::LoyaltyPoints {
            amount: number(amount)?,
        },
        ("/allskills", [_]) => ParsedCommand::AllSkills,
        ("/maxstandings", [_]) => ParsedCommand::MaxStandings,
        ("/caracal", [_]) => ParsedCommand::FittedHull(&crate::fitting::gm::CARACAL),
        ("/caracal", [_, model]) if model.eq_ignore_ascii_case("navy") => {
            ParsedCommand::FittedHull(&crate::fitting::gm::CARACAL_NAVY)
        }
        ("/gmskills", [_]) => ParsedCommand::GmSkills,
        ("/gmships", [_]) => ParsedCommand::GmShips,
        ("/heal", [_]) => ParsedCommand::Heal,
        ("/god", [_]) => ParsedCommand::God,
        ("/raven", [_]) => ParsedCommand::FittedHull(&crate::fitting::gm::RAVEN),
        ("/raven", [_, model]) if model.eq_ignore_ascii_case("navy") => {
            ParsedCommand::FittedHull(&crate::fitting::gm::RAVEN_NAVY)
        }
        ("/raven", [_, torp]) if torp.eq_ignore_ascii_case("torp") => {
            ParsedCommand::FittedHull(&crate::fitting::gm::RAVEN_TORPEDO)
        }
        ("/apoc", [_]) => ParsedCommand::FittedHull(&crate::fitting::gm::APOCALYPSE),
        ("/shipclear", [_]) => ParsedCommand::ClearHangar(Hangar::Ships),
        ("/itemclear", [_]) => ParsedCommand::ClearHangar(Hangar::Items),
        ("/snowballs", [_]) => ParsedCommand::FittedHull(&crate::fitting::gm::SNOWBALLS),
        ("/gmitems", [_]) => ParsedCommand::GmItems { repeat: false },
        ("/gmweapons", [_]) => ParsedCommand::GmWeapons { repeat: false },
        ("/gmweapons", [_, again]) if again.eq_ignore_ascii_case("again") => {
            ParsedCommand::GmWeapons { repeat: true }
        }
        ("/gmitems", [_, again]) if again.eq_ignore_ascii_case("again") => {
            ParsedCommand::GmItems { repeat: true }
        }
        ("/giveskill", [_, who, ty, level]) if who.eq_ignore_ascii_case("me") => {
            let level = u8::try_from(number(level)?)?;
            ensure!((1..=5).contains(&level), "invalid skill level");
            ParsedCommand::GiveSkill {
                type_id: number(ty)?,
                level,
            }
        }
        ("/load", [_, who, ty, quantity]) if who.eq_ignore_ascii_case("me") => {
            ParsedCommand::Items {
                type_id: number(ty)?,
                quantity: number(quantity)?,
                station: None,
                worldmod: false,
            }
        }
        ("/create", [_, ty, quantity]) => ParsedCommand::Items {
            type_id: number(ty)?,
            quantity: number(quantity)?,
            station: None,
            worldmod: true,
        },
        ("/create", [_, ty, quantity, station]) => ParsedCommand::Items {
            type_id: number(ty)?,
            quantity: number(quantity)?,
            station: Some(u64::from(number(station)?)),
            worldmod: true,
        },
        _ => anyhow::bail!("unknown or unsupported slash command"),
    })
}
fn parse_isk(text: &str) -> Result<i64> {
    let mut pieces = text.split('.');
    let whole = pieces.next().unwrap_or_default();
    let fraction = pieces.next();
    ensure!(
        pieces.next().is_none()
            && !whole.is_empty()
            && whole.bytes().all(|byte| byte.is_ascii_digit()),
        "invalid ISK amount"
    );
    let cents = match fraction {
        None => 0,
        Some(value) if value.len() == 1 && value.bytes().all(|byte| byte.is_ascii_digit()) => {
            value.parse::<i64>()? * 10
        }
        Some(value) if value.len() == 2 && value.bytes().all(|byte| byte.is_ascii_digit()) => {
            value.parse()?
        }
        _ => anyhow::bail!("ISK amount requires at most two decimal places"),
    };
    let amount = whole
        .parse::<i64>()?
        .checked_mul(100)
        .and_then(|whole| whole.checked_add(cents))
        .context("ISK amount overflow")?;
    ensure!(
        (1..=MAX_MINOR).contains(&amount),
        "ISK grant is outside display range"
    );
    Ok(amount)
}
fn isk_text(minor: i64) -> String {
    let amount = minor.unsigned_abs();
    format!(
        "{}{}.{:02}",
        if minor < 0 { "-" } else { "" },
        amount / 100,
        amount % 100
    )
}
fn permitted(enabled: bool, roles: RoleMask) -> bool {
    enabled && roles.contains_any(ROLE_ADMIN | ROLE_GMH | ROLE_GML | ROLE_GMS)
}
fn nonce() -> std::result::Result<[u8; 16], Failure> {
    for _ in 0..16 {
        let mut value = [0; 16];
        getrandom::fill(&mut value).map_err(internal)?;
        if value != [0; 16] {
            return Ok(value);
        }
    }
    Err(Failure(PublicError::InternalError))
}
fn skill_operation(
    command: &ParsedCommand,
    session: &LoginSession,
    profile: &crucysian_storage::CharacterStateSnapshot,
    nonce: &[u8; 16],
    manifest: &[u8; 32],
) -> String {
    let mut digest = Sha256::new();
    digest.update(b"crucysian-slash-skills-v1\0");
    digest.update(POLICY_VERSION.to_le_bytes());
    for id in [
        session.account().id,
        profile.character_id,
        profile.context_revision,
    ] {
        digest.update(id.to_le_bytes());
    }
    digest.update(manifest);
    digest.update(format!("{command:?}"));
    digest.update(nonce);
    format!(
        "slash-v1:{}",
        base16ct::lower::encode_string(&digest.finalize())
    )
}
fn notifications(
    receipt: &DevelopmentReceipt,
    descriptor: &InventoryDescriptorService,
    types: &InventoryTypeCatalog,
    limits: Limits,
) -> Result<Vec<Arc<SelectedEvent>>> {
    ensure!(
        !receipt.replayed,
        "receipt replay cannot publish old inventory or balances"
    );
    let mut events = Vec::new();
    if let Some(wallet) = receipt.wallet {
        events.push(wallet_event(receipt.character_id, wallet)?);
    }
    if !receipt.new_items.is_empty() {
        let mut graph = descriptor.rowset(types, &receipt.new_items, limits)?;
        let items = graph.root;
        let location = graph.nodes.len();
        graph.nodes.push(Value::Int(3));
        let flag = graph.nodes.len();
        graph.nodes.push(Value::Int(4));
        let absent = graph.nodes.len();
        graph.nodes.push(Value::None);
        let change = graph.nodes.len();
        graph
            .nodes
            .push(Value::Dict(vec![(location, absent), (flag, absent)]));
        graph.root = graph.nodes.len();
        graph.nodes.push(Value::Tuple(vec![items, change]));
        encode_legacy(&graph, limits)?;
        events.push(Arc::new(SelectedEvent {
            name: "OnItemsChanged",
            arguments: Arc::new(graph),
        }));
    }
    ensure!(
        !events.is_empty(),
        "development issuance produced no actual notification"
    );
    Ok(events)
}
fn wallet_event(
    character_id: u64,
    wallet: crucysian_storage::development_commands::WalletGrant,
) -> Result<Arc<SelectedEvent>> {
    cash_change_event(character_id, wallet.balance_after)
}
/// `OnAccountChange` for a pilot's wallet: its new balance, in ISK.
pub(crate) fn cash_change_event(character_id: u64, balance_minor: i64) -> Result<Arc<SelectedEvent>> {
    ensure!(character_id > 0, "wallet notification has no owner");
    let balance = CurrencyMinor {
        minor_units: balance_minor,
        minor_units_per_unit: 100,
    }
    .display_amount()?;
    Ok(Arc::new(SelectedEvent {
        name: "OnAccountChange",
        arguments: Arc::new(Graph {
            root: 3,
            nodes: vec![
                Value::Bytes(b"cash".to_vec()),
                Value::Int(i64::try_from(character_id)?),
                Value::Float(balance),
                Value::Tuple(vec![0, 1, 2]),
            ],
        }),
    }))
}
fn aur_event(
    character_id: u64,
    wallet: crucysian_storage::development_commands::WalletGrant,
) -> Result<Arc<SelectedEvent>> {
    ensure!(character_id > 0, "AUR notification has no owner");
    let balance = CurrencyMinor {
        minor_units: wallet.balance_after,
        minor_units_per_unit: crucysian_storage::character_services::AUR_MINOR_UNITS_PER_UNIT,
    }
    .display_amount()?;
    Ok(Arc::new(SelectedEvent {
        name: "OnAccountChange",
        arguments: Arc::new(Graph {
            root: 3,
            nodes: vec![
                Value::Bytes(b"AURUM".to_vec()),
                Value::Int(i64::try_from(character_id)?),
                Value::Float(balance),
                Value::Tuple(vec![0, 1, 2]),
            ],
        }),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::character_service::tests::request;
    use crucysian_domain::roles::{ROLE_LOGIN, ROLE_PLAYER, development_game_master};
    use crucysian_protocol::{
        decode,
        macho::{Body, Packet},
    };
    use crucysian_storage::development_commands::WalletGrant;

    #[test]
    fn space_gm_commands_parse_names_ids_and_counts() -> Result<()> {
        let dummy = |text| match parse(text) {
            Ok(ParsedCommand::Dummy { query, count }) => Some((query, count)),
            _ => None,
        };
        assert_eq!(dummy("/dummy"), Some((None, 1)));
        assert_eq!(dummy("/dummy 587"), Some((Some("587".into()), 1)));
        assert_eq!(dummy("/dummy 587 3"), Some((Some("587".into()), 3)));
        assert_eq!(dummy("/dummy Raven Navy Issue 2"), Some((Some("Raven Navy Issue".into()), 2)));
        assert_eq!(dummy("/DUMMY Рифтер"), Some((Some("Рифтер".into()), 1)));
        assert!(parse("/dummy rifter 0").is_err());
        assert!(matches!(parse("/heal")?, ParsedCommand::Heal));
        assert!(matches!(parse("/god")?, ParsedCommand::God));
        assert!(parse("/god now").is_err());
        Ok(())
    }
    #[test]
    fn aur_command_parses_exact_signed_hundredths_and_emits_owned_notification() -> Result<()> {
        assert_eq!(
            parse("/aur 12.34")?,
            ParsedCommand::Aur { minor_units: 1234 }
        );
        assert_eq!(parse("/aur -0.05")?, ParsedCommand::Aur { minor_units: -5 });
        assert!(parse("/aur 0").is_err());
        assert!(parse("/aur 1.001").is_err());
        let event = aur_event(
            90000001,
            WalletGrant {
                delta_minor_units: -5,
                balance_before: 1005,
                balance_after: 1000,
            },
        )?;
        assert_eq!(event.name, "OnAccountChange");
        assert_eq!(event.arguments.nodes[0], Value::Bytes(b"AURUM".to_vec()));
        assert_eq!(event.arguments.nodes[1], Value::Int(90000001));
        assert_eq!(event.arguments.nodes[2], Value::Float(10.0));
        Ok(())
    }

    #[test]
    fn exact_stock_and_project_commands_parse_cent_amounts_and_reject_ambiguous_or_unsupported_input()
    -> Result<()> {
        for (text, expected) in [
            (
                "/solar New Caldari",
                ParsedCommand::SolarRelocation {
                    target: "New Caldari".into(),
                },
            ),
            (
                "/dsolar Amarr",
                ParsedCommand::DockedRelocation {
                    target: "Amarr".into(),
                },
            ),
            (
                "/DSOLAR Target System",
                ParsedCommand::DockedRelocation {
                    target: "Target System".into(),
                },
            ),
            (
                "/tr 30000142",
                ParsedCommand::DockedRelocation {
                    target: "30000142".into(),
                },
            ),
            ("/tr me 60003760", ParsedCommand::TravelTo { target: 60003760 }),
            ("/TR Me 50001248", ParsedCommand::TravelTo { target: 50001248 }),
            ("/isk 0.01", ParsedCommand::Isk { minor_units: 1 }),
            (" /ISK 12.3 ", ParsedCommand::Isk { minor_units: 1230 }),
            ("/addisk 99999999999", ParsedCommand::Isk { minor_units: 9_999_999_999_900 }),
            ("/addisk me 9999", ParsedCommand::Isk { minor_units: 999_900 }),
            ("/addisk 999 me", ParsedCommand::Isk { minor_units: 99_900 }),
            ("/tele", ParsedCommand::TeleportUsage),
            ("/help", ParsedCommand::Help),
            ("/allskills", ParsedCommand::AllSkills),
            ("/maxstandings", ParsedCommand::MaxStandings),
            ("/caracal", ParsedCommand::FittedHull(&crate::fitting::gm::CARACAL)),
            ("/caracal NAVY", ParsedCommand::FittedHull(&crate::fitting::gm::CARACAL_NAVY)),
            ("/raven navy", ParsedCommand::FittedHull(&crate::fitting::gm::RAVEN_NAVY)),
            ("/gmskills", ParsedCommand::GmSkills),
            ("/gmships", ParsedCommand::GmShips),
            ("/gmweapons", ParsedCommand::GmWeapons { repeat: false }),
            (
                "/GmWeapons AGAIN",
                ParsedCommand::GmWeapons { repeat: true },
            ),
            (
                "/ship Polaris Centurion",
                ParsedCommand::Ship {
                    name: "Polaris Centurion".into(),
                },
            ),
            (
                "/ship 9858",
                ParsedCommand::Ship {
                    name: "9858".into(),
                },
            ),
            (
                "/giveskill me 3300 5",
                ParsedCommand::GiveSkill {
                    type_id: 3300,
                    level: 5,
                },
            ),
            (
                "/create 34 100",
                ParsedCommand::Items {
                    type_id: 34,
                    quantity: 100,
                    station: None,
                    worldmod: true,
                },
            ),
            (
                "/create 34 100 60003760",
                ParsedCommand::Items {
                    type_id: 34,
                    quantity: 100,
                    station: Some(60003760),
                    worldmod: true,
                },
            ),
            (
                "/load me 34 100",
                ParsedCommand::Items {
                    type_id: 34,
                    quantity: 100,
                    station: None,
                    worldmod: false,
                },
            ),
        ] {
            assert_eq!(parse(text)?, expected);
            assert_eq!(
                parse_request(
                    &request("SlashCmd", vec![Value::Unicode(text.into())], false)?,
                    &[]
                )?,
                expected
            );
        }
        for text in [
            "/isk 0",
            "/isk -1",
            "/isk 1.001",
            "/isk 1e9",
            "/isk 1,000",
            "/isk .1",
            "/isk 1.",
            "/isk 9999999999999999999999",
            "/allskills 5",
            "/maxstandings other",
            "/caracal 2",
            "/gmweapons more",
            "/ship",
            "/dsolar",
            "/solar",
            "/tr me",
            "/tr me 0",
            "/tr me 60003760 extra",
            "/addisk other 9999",
            "/giveskill me 3300 6",
            "/giveskill other 3300 5",
            "/load 34 1",
            "/create 0 1",
            "/create 34 0",
            "/unknown",
            "/isk 1\n/gmships",
            "/isk 1\0",
        ] {
            assert!(parse(text).is_err(), "accepted {text:?}");
        }
        for query in [
            request(
                "OtherMethod",
                vec![Value::Bytes(b"/gmships".to_vec())],
                false,
            )?,
            request("SlashCmd", vec![Value::Int(1)], false)?,
            request("SlashCmd", vec![Value::Bytes(b"/gmships".to_vec())], true)?,
        ] {
            assert!(parse_request(&query, &[]).is_err());
        }
        assert_eq!(isk_text(-1), "-0.01");
        assert_eq!(isk_text(12345), "123.45");
        Ok(())
    }
    #[test]
    fn development_authority_is_explicit_and_wallet_notice_uses_exact_authenticated_cash_contract()
    -> Result<()> {
        assert!(!permitted(false, development_game_master()));
        assert!(!permitted(true, ROLE_LOGIN | ROLE_PLAYER));
        assert!(permitted(true, ROLE_ADMIN));
        assert!(permitted(true, ROLE_GML));
        let event = wallet_event(
            90_000_001,
            WalletGrant {
                delta_minor_units: 12345,
                balance_before: 0,
                balance_after: 12345,
            },
        )?;
        assert_eq!(event.name, "OnAccountChange");
        let prepared = crate::broadcast::PreparedBroadcast::new(
            event.name,
            Arc::clone(&event.arguments),
            42,
            Arc::from([]),
            Limits::default(),
        )?;
        let wire = prepared.encode(10_000_000_042, 1, Limits::default())?;
        let packet = decode(&wire, Limits::default())?;
        let packet_view = Packet::view(&packet, packet.root, &[])?;
        let Body::Notification {
            payload: Some(payload),
        } = packet_view.body
        else {
            anyhow::bail!("cash notification")
        };
        let Value::Tuple(envelope) = &packet.nodes[payload] else {
            anyhow::bail!("envelope")
        };
        let Value::Stream(bytes) = &packet.nodes[envelope[1]] else {
            anyhow::bail!("stream")
        };
        let inner = decode(bytes, Limits::default())?;
        let Value::Tuple(service) = &inner.nodes[inner.root] else {
            anyhow::bail!("service")
        };
        let Value::Tuple(broadcast) = &inner.nodes[service[1]] else {
            anyhow::bail!("broadcast")
        };
        let Value::Tuple(args) = &inner.nodes[broadcast[1]] else {
            anyhow::bail!("cash args")
        };
        assert_eq!(args.len(), 3);
        assert_eq!(inner.nodes[args[0]], Value::Bytes(b"cash".to_vec()));
        assert_eq!(inner.nodes[args[1]], Value::Int(90_000_001));
        assert_eq!(inner.nodes[args[2]], Value::Float(123.45));
        assert!(
            wallet_event(
                0,
                WalletGrant {
                    delta_minor_units: 1,
                    balance_before: 0,
                    balance_after: 1
                }
            )
            .is_err()
        );
        Ok(())
    }
}

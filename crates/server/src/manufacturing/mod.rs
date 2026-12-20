//! Build 360229 personal manufacturing. Ordinary players and companion
//! clients use the exact same unbound services, selected session and ledger.
mod request;
mod response;
use crate::{
    blocking_work::BlockingWork,
    inventory_descriptor::InventoryDescriptorService,
    login::LoginSession,
    outbound::{OutboundHub, OutboundIdentity, SelectedIdentity},
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler, ServiceReply},
    skills_service::SkillUpdateWake,
    static_catalog::InventoryTypeCatalog,
    wire::{Args, Out},
};
use anyhow::{Context, Result, bail, ensure};
use crucysian_domain::{
    clock::{FILETIME_MINUTE, filetime_now},
    simulation_clock::SimulationClock,
    skills::SkillRules,
};
use crucysian_protocol::{
    Limits,
    exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode},
    rpc::ServiceRequest,
};
use crucysian_storage::{
    Error as StorageError, Storage,
    manufacturing::{Actor, Catalog, Change, Install},
};
use request::Action;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

pub(crate) const RAM: &[&str] = &[
    "AssemblyLinesSelectPublic",
    "AssemblyLinesSelectCorp",
    "AssemblyLinesSelectPrivate",
    "AssemblyLinesSelectAlliance",
    "AssemblyLinesGet",
    "GetRelevantCharSkills",
    "GetJobs2",
    "InstallJob",
    "CompleteJob",
];
pub(crate) const FACTORY: &[&str] = &["GetBlueprintAttributes", "GetMaterialsForTypeWithActivity"];

struct Ticket {
    selected: SelectedIdentity,
    request: Install,
    cost: i64,
    until: u64,
}
#[derive(Default)]
pub(crate) struct Quotes(Mutex<HashMap<(u64, i64), Ticket>>);
impl Quotes {
    fn remember(
        &self,
        session: u64,
        selected: SelectedIdentity,
        request: Install,
        cost: i64,
        now: u64,
    ) {
        let mut quotes = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if quotes.len() >= 1024 {
            quotes.retain(|_, t| t.until >= now);
        }
        if quotes.len() < 16_384 {
            quotes.insert(
                (session, request.blueprint),
                Ticket {
                    selected,
                    request,
                    cost,
                    until: now.saturating_add(5 * FILETIME_MINUTE),
                },
            );
        }
    }
    // Even stacked originals must not create two jobs for a repeated click.
    // Never hold this lock across a storage transaction.
    fn take(
        &self,
        session: u64,
        selected: SelectedIdentity,
        r: Install,
        cost: i64,
        now: u64,
    ) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(session, r.blueprint))
            .is_some_and(|t| {
                t.until >= now
                    && selected == t.selected
                    && cost == t.cost
                    && r.station == t.request.station
                    && r.line == t.request.line
                    && r.runs == t.request.runs
                    && r.latest_start == t.request.latest_start
            })
    }
}

#[derive(Clone)]
pub(crate) struct Manufacturing {
    pub storage: Storage,
    pub work: BlockingWork,
    pub catalog: Arc<Catalog>,
    pub skills: Arc<SkillRules>,
    pub clock: Arc<SimulationClock>,
    pub updates: Arc<dyn SkillUpdateWake>,
    pub hub: Arc<OutboundHub>,
    pub descriptor: Arc<InventoryDescriptorService>,
    pub types: Arc<InventoryTypeCatalog>,
    pub strings: Arc<[Vec<u8>]>,
    pub limits: Limits,
    pub quotes: Arc<Quotes>,
}

fn notice(message: &'static str) -> Result<ServiceReply> {
    Ok(ServiceReply::user_error(UserError::new(
        UserErrorCode::CustomInfo,
        UserErrorArgs::Info(message),
    )?))
}
fn result(reply: Result<ServiceReply>) -> Result<ServiceReply> {
    let Err(e) = reply else { return reply };
    match e.downcast_ref::<StorageError>() {
        Some(StorageError::Invalid(s) | StorageError::Conflict(s)) => notice(s),
        Some(StorageError::NotFound) => {
            notice("The selected job or blueprint is no longer available here.")
        }
        Some(StorageError::NotDocked) => notice("Dock at the factory to manage this job."),
        Some(StorageError::InsufficientIsk {
            balance_minor,
            amount_minor,
        }) => Ok(ServiceReply::user_error(UserError::new(
            UserErrorCode::NotEnoughMoney,
            UserErrorArgs::InsufficientIsk {
                balance_minor: *balance_minor,
                amount_minor: *amount_minor,
            },
        )?)),
        Some(StorageError::PendingDogmaTransition | StorageError::PublicationBusy) => {
            Ok(ServiceReply::public_error(PublicError::Busy))
        }
        _ => Err(e),
    }
}
impl Manufacturing {
    pub(crate) async fn prints(
        &self,
        p: &crucysian_storage::CharacterStateSnapshot,
        station: Option<i64>,
    ) -> Result<ServiceReply> {
        let actor = Actor {
            account: p.account_id,
            character: p.character_id,
            revision: p.context_revision,
            now: filetime_now()?,
            sim: self.clock.now()?,
        };
        let this = self.clone();
        result(
            self.work
                .submit(move || {
                    let prints = this.storage.station_prints(actor, station, &this.catalog)?;
                    this.reply(response::prints(actor.character, station, prints))
                })?
                .await?,
        )
    }
    fn reply(&self, out: Out) -> Result<ServiceReply> {
        Ok(ServiceReply::graph(Arc::new(out.graph(self.limits)?)))
    }
    fn execute(
        &self,
        who: OutboundIdentity,
        selected: SelectedIdentity,
        region: i64,
        a: Action,
    ) -> Result<ServiceReply> {
        let actor = Actor {
            account: who.account_id,
            character: selected.character_id,
            revision: selected.context_revision,
            now: filetime_now()?,
            sim: self.clock.now()?,
        };
        let db = &self.storage;
        let c = &self.catalog;
        let hub = self.hub.clone();
        let descriptor = self.descriptor.clone();
        let types = self.types.clone();
        let limits = self.limits;
        let publish = move |change: &Change| {
            let mut events =
                crate::item_move_service::move_events(&change.moves, &descriptor, &types, limits)
                    .map_err(|e| StorageError::Integrity(format!("Factory inventory: {e}")))?;
            if let Some(balance) = change.balance {
                events.push(
                    crate::wallet_transfer_service::balance_event(actor.character, balance, limits)
                        .map_err(|e| StorageError::Integrity(format!("Factory fee: {e}")))?,
                );
            }
            let publication = hub
                .try_reserve_selected_at(who, selected, &events)
                .map_err(|_| StorageError::PublicationBusy)?;
            Ok((change.job, publication))
        };
        let out = match a {
            Action::Facilities(public) => response::facilities(c, public.then_some(region)),
            Action::Lines(station) => {
                if !c.facilities.contains_key(&station) {
                    return self.reply(response::lines(
                        c,
                        station,
                        actor.now as i64,
                        &Default::default(),
                    ));
                }
                let busy = db.manufacturing_lines(station, actor.now as i64)?;
                response::lines(c, station, actor.now as i64, &busy)
            }
            Action::Skills => {
                let levels = db.industrial_skills(actor, self.skills.clone())?;
                self.updates.wake_selected(who, selected);
                response::skills(&levels)
            }
            Action::Jobs {
                completed,
                personal,
            } => {
                let jobs = if personal {
                    db.manufacturing_jobs(actor, completed)?
                } else {
                    vec![]
                };
                response::jobs(c, &jobs)?
            }
            Action::Print(item) => {
                let print = db.industrial_print(actor, item)?;
                let recipe = c.recipes.get(&print.ty).ok_or(StorageError::NotFound)?;
                response::attributes(recipe, print)
            }
            Action::Materials(ty) => c
                .recipes
                .get(&ty)
                .map(response::materials)
                .unwrap_or_else(|| Out::Dict(vec![])),
            Action::Quote(req) => {
                let q = db.manufacturing_quote(actor, req, c, self.skills.clone())?;
                self.updates.wake_selected(who, selected);
                self.quotes
                    .remember(who.session_id, selected, req, q.cost_minor, actor.now);
                response::quote(&q)
            }
            Action::Confirm(req, cost) => {
                if !self
                    .quotes
                    .take(who.session_id, selected, req, cost, actor.now)
                {
                    return notice("Request a fresh quote for this blueprint before accepting.");
                }
                let (id, publication) = db.install_manufacturing(
                    actor,
                    req,
                    cost,
                    c.clone(),
                    self.skills.clone(),
                    publish,
                )?;
                publication.commit();
                self.updates.wake_selected(who, selected);
                Out::Int(id)
            }
            Action::Complete {
                station,
                job,
                cancel,
            } => {
                let (_, publication) =
                    db.complete_manufacturing(actor, station, job, cancel, publish)?;
                publication.commit();
                Out::None
            }
        };
        self.reply(out)
    }
}
impl ServiceHandler for Manufacturing {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("Manufacturing requires the reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a LoginSession,
        request: &'a ServiceRequest,
    ) -> ReplyFuture<'a> {
        Box::pin(async move {
            let Some(profile) = session.selected_character()? else {
                return Ok(ServiceReply::public_error(PublicError::PermissionDenied));
            };
            let who = OutboundIdentity {
                account_id: session.account().id,
                session_id: session.session_id(),
                client_id: session.client_id(),
            };
            let selected = SelectedIdentity {
                character_id: profile.character_id,
                context_revision: profile.context_revision,
            };
            let method =
                crate::bulk_service::ascii(request.graph(), request.method(), &self.strings)?;
            let args = Args::read(
                request.graph(),
                request.args(),
                request.kwargs(),
                &self.strings,
            )?;
            let Ok(a) = request::parse(
                method,
                &args,
                profile.character_id as i64,
                profile.corporation_id as i64,
            ) else {
                return notice(
                    "Choose a personal blueprint and a manufacturing line at your station.",
                );
            };
            let this = self.clone();
            let region = profile.region_id as i64;
            result(
                self.work
                    .submit(move || this.execute(who, selected, region, a))?
                    .await?,
            )
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_quote_belongs_to_one_character_one_session_and_one_install() {
        let quotes = Quotes::default();
        let selected = SelectedIdentity {
            character_id: 2,
            context_revision: 3,
        };
        let request = Install {
            station: 6,
            line: 16,
            blueprint: 90,
            runs: 2,
            latest_start: 3,
        };
        quotes.remember(4, selected, request, 1100, 1);
        assert!(!quotes.take(5, selected, request, 1100, 2));
        assert!(quotes.take(4, selected, request, 1100, 2));
        assert!(!quotes.take(4, selected, request, 1100, 2));
        quotes.remember(4, selected, request, 1100, 1);
        assert!(!quotes.take(4, selected, Install { runs: 4, ..request }, 1100, 2));
        quotes.remember(4, selected, request, 1100, 1);
        assert!(!quotes.take(4, selected, request, 1100, 6 * FILETIME_MINUTE));
    }
}

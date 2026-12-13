//! Ordered selected-character corporation transitions. Enlistment, corporation
//! joins and departure share this path; they supply their own admission policy.
use crate::{
    bindings::SelectedContext, blocking_work::BlockingWork,
    character_control::PendingCharacterSwitch,
    bound_objects::PendingBoundBatch,
    bindings::SessionBinding,
    character_session_notification::{attribute_change_graph, AttributeChange},
    inventory_service::same_inventory_context, login::LoginSession,
    outbound::{OutboundHub, OutboundIdentity, SelectedIdentity, SelectedTransition},
    service_registry::{ReplyCommit, ServiceReply}, skills_service::SkillUpdateWake,
};
use anyhow::{Result, ensure};
use crucysian_domain::clock::filetime_now;
use crucysian_protocol::{Graph, Limits, encode_legacy, exceptions::PublicError};
use crucysian_storage::{Storage, CharacterPublicationGuard,
    character_publication::TransitionPublication,
    corporation_transitions::{MembershipRequest, MembershipBefore},
    character_services::CurrentMembership};
use std::{sync::Arc, time::Duration};

#[derive(Clone)]
enum MembershipAction {
    Enlist { destination:u64, faction:u64, letter:Option<u64> },
    Retire,
    Quit { destination:u64 },
    Dissolve { destination:u64 },
    Found { destination:u64, fields:crucysian_storage::player_corporations::NewCorporation },
}

pub(crate) struct CorporationTransitions {
    storage: Storage,
    work: BlockingWork,
    hub: Arc<OutboundHub>,
    updates: Arc<dyn SkillUpdateWake>,
    limits: Limits,
    descriptor:Arc<crate::inventory_descriptor::InventoryDescriptorService>,
    types:Arc<crate::static_catalog::InventoryTypeCatalog>,
}
impl CorporationTransitions {
    pub(crate) fn new(storage: Storage, work: BlockingWork, hub: Arc<OutboundHub>,
        updates: Arc<dyn SkillUpdateWake>, limits: Limits,
        descriptor:Arc<crate::inventory_descriptor::InventoryDescriptorService>,
        types:Arc<crate::static_catalog::InventoryTypeCatalog>) -> Self {
        Self { storage, work, hub, updates, limits, descriptor, types }
    }
    /// Destination and response are server-authorized, never a client-chosen
    /// replacement profile. All fallible response preparation precedes SQL commit.
    pub(crate) async fn change(&self, session: &LoginSession,
        destination: u64, faction: u64, letter:Option<u64>, response: Arc<Graph>) -> Result<ServiceReply> {
        self.transition(session,MembershipAction::Enlist{destination,faction,letter},response,None).await
    }
    pub(crate) async fn retire(&self,session:&LoginSession,response:Arc<Graph>,
        bound:Option<PendingBoundBatch<SessionBinding>>) -> Result<ServiceReply> {
        self.transition(session,MembershipAction::Retire,response,bound).await
    }
    /// Found a corporation. The founder's identity is allocated here, on the writer's
    /// own data, and `AddCorporation` refuses it if a rule says no.
    pub(crate) async fn found(&self,session:&LoginSession,fields:crucysian_storage::player_corporations::NewCorporation,
        response:Arc<Graph>,bound:Option<PendingBoundBatch<SessionBinding>>) -> Result<ServiceReply> {
        let storage=self.storage.clone();
        let destination=self.work.submit(move || storage.next_corporation_id())?.await??;
        self.transition(session,MembershipAction::Found{destination,fields},response,bound).await
    }
    pub(crate) async fn quit(&self,session:&LoginSession,response:Arc<Graph>,
        bound:Option<PendingBoundBatch<SessionBinding>>) -> Result<ServiceReply> {
        let destination=self.home_corporation(session).await?;
        self.transition(session,MembershipAction::Quit{destination},response,bound).await
    }
    pub(crate) async fn dissolve(&self,session:&LoginSession,response:Arc<Graph>,
        bound:Option<PendingBoundBatch<SessionBinding>>) -> Result<ServiceReply> {
        let destination=self.home_corporation(session).await?;
        self.transition(session,MembershipAction::Dissolve{destination},response,bound).await
    }
    async fn home_corporation(&self,session:&LoginSession) -> Result<u64> {
        let context=SelectedContext::from_session(session)?;
        let bloodline=context.profile().bloodline_id;
        let storage=self.storage.clone();
        Ok(self.work.submit(move || storage.bloodline_corporation(bloodline))?.await??)
    }
    async fn transition(&self,session:&LoginSession,action:MembershipAction,response:Arc<Graph>,
        bound:Option<PendingBoundBatch<SessionBinding>>) -> Result<ServiceReply> {
        let context = SelectedContext::from_session(session)?;
        context.validate(session, &self.storage)?;
        let selected = context.profile_arc();
        let storage = self.storage.clone();
        let expected = Arc::clone(&selected);
        let looked_up = action.clone();
        let (current,destination) = self.work.submit(move || -> Result<_> {
            let snapshot=|destination:u64|->Result<_> {Ok((storage.character_state_snapshot(expected.account_id,expected.character_id)?,destination))};
            let (current,destination)=match looked_up {
                MembershipAction::Enlist{destination,..}|MembershipAction::Quit{destination}
                |MembershipAction::Dissolve{destination}|MembershipAction::Found{destination,..}=>snapshot(destination)?,
                MembershipAction::Retire=>storage.militia_retirement_destination(expected.account_id,expected.character_id,expected.context_revision)?,
            };
            ensure!(same_inventory_context(&expected, &current), "corporation context changed");
            Ok((current,destination))
        })?.await??;
        if destination == current.corporation_id {
            return Ok(ServiceReply::public_error(PublicError::BadRequest));
        }
        let identity = session.outbound_identity();
        let old = SelectedIdentity { character_id: current.character_id,
            context_revision: current.context_revision };
        let barrier = self.hub.begin_selected_transition(identity, old)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let version = self.hub.capacity_revision();
            if barrier.try_seal()? { break; }
            if tokio::time::timeout_at(deadline, self.hub.wait_capacity_change(version)).await.is_err() {
                return Ok(ServiceReply::public_error(PublicError::Busy));
            }
        }
        let control = session.character_control().begin_ship_switch(&selected)?;
        let mut operation = [0u8; 16];
        getrandom::fill(&mut operation)?;
        let request = MembershipRequest {
            operation,
            account_id: current.account_id,
            character_id: current.character_id,
            expected_context_revision: current.context_revision,
            expected_data_revision: current.data_revision,
            destination_corporation_id: destination, now_filetime: filetime_now()? };
        let (sid, client, account, proxy) = (session.session_id(), session.client_id(),
            session.account().id, session.proxy_node_id());
        let storage = self.storage.clone();
        let hub = Arc::clone(&self.hub);
        let updates = Arc::clone(&self.updates);
        let limits = self.limits;
        let descriptor=Arc::clone(&self.descriptor);
        let types=Arc::clone(&self.types);
        let execution = self.work.submit(move || {
            let prepare=move |profile:&crucysian_storage::CharacterStateSnapshot,
                before:&MembershipBefore,membership:&CurrentMembership| {
                let mut control = control;
                control.set_corporation_profile(Arc::new(profile.clone()))
                    .map_err(|_| crucysian_storage::Error::Conflict("corporation lease changed"))?;
                let changes = session_changes(before, membership, profile.station_id)?;
                let notification = attribute_change_graph(sid, client, account, proxy, &changes, limits)
                    .map_err(|_| crucysian_storage::Error::Invalid("corporation notification encoding"))?;
                encode_legacy(&response, limits)
                    .map_err(|_| crucysian_storage::Error::Invalid("corporation reply encoding"))?;
                let new = SelectedIdentity { character_id: profile.character_id,
                    context_revision: profile.context_revision };
                let wake = updates.reserve_retarget(identity, new)
                    .map_err(|_| crucysian_storage::Error::PublicationBusy)?;
                let item_publication=if let Some(letter)=&before.consumed_letter {
                    use crate::item_packaging_service::{item_event,IX_LOCATION,IX_FLAG,IX_STACK_SIZE};
                    let changes=if letter.item.item.location_id!=letter.previous_location {
                        vec![(IX_LOCATION,Some(i64::try_from(letter.previous_location).map_err(|_|crucysian_storage::Error::Invalid("letter location overflow"))?)),
                            (IX_FLAG,Some(i64::from(letter.previous_flag)))]
                    } else {vec![(IX_STACK_SIZE,Some(i64::try_from(letter.previous_quantity).map_err(|_|crucysian_storage::Error::Invalid("letter quantity overflow"))?))]};
                    let event=item_event(std::slice::from_ref(&letter.item),&changes,&descriptor,&types,limits)
                        .map_err(|_|crucysian_storage::Error::Invalid("letter notification encoding"))?;
                    Some(barrier.reserve_after(&[event]).map_err(|_|crucysian_storage::Error::PublicationBusy)?)
                } else {None};
                let references=bound.as_ref().map(|b|b.references().map(|(id,n)|(id.to_string(),n)).collect()).unwrap_or_default();
                Ok(MembershipPublication { control, barrier: Some(barrier), hub, wake: Some(wake),
                    bound, references, item_publication,
                    identity, old, new: SelectedIdentity { character_id: profile.character_id,
                        context_revision: profile.context_revision }, response,
                    notification: Arc::new(notification), guard: None, armed: false, done: false })
            };
            match action {
                MembershipAction::Enlist{faction,letter,..}=>storage.enlist_in_militia(request,faction,letter,prepare),
                MembershipAction::Retire=>storage.retire_from_militia(request,prepare),
                MembershipAction::Quit{..}=>storage.quit_corporation(request,prepare),
                MembershipAction::Dissolve{..}=>storage.dissolve_corporation(request,prepare),
                MembershipAction::Found{fields,..}=>storage.found_corporation(request,fields,prepare),
            }
        })?.await??;
        // Colleagues on both sides see the roster change, and the pilot sees it through
        // their own session change.
        let mover = current.character_id;
        let (from, to) = (current.corporation_id, execution.profile.corporation_id);
        let (storage, hub, limits) = (self.storage.clone(), Arc::clone(&self.hub), self.limits);
        let _ = self.work.submit(move || {
            let mut colleagues = Vec::new();
            for corporation in [from, to] {
                if let Ok(rows) = storage.read_rows(
                    crucysian_storage::player_corporations::queries::MEMBER_IDS,
                    vec![rusqlite::types::Value::Integer(corporation as i64)],
                ) {
                    colleagues.extend(rows.into_iter().filter_map(|row| match row.first() {
                        Some(rusqlite::types::Value::Integer(id)) if *id as u64 != mover => Some(*id as u64),
                        _ => None,
                    }));
                }
            }
            let change = crate::wire::change(vec![("corporationID", (from as i64).into(), (to as i64).into())]);
            let event = crate::wire::Out::Tuple(vec![(mover as i64).into(), change]);
            match event.graph(limits) {
                Ok(graph) => hub.notify_online(
                    &crate::wire::distinct(colleagues),
                    &Arc::new(crate::outbound::SelectedEvent {
                        name: "OnCorporationMemberChanged",
                        arguments: Arc::new(graph),
                    }),
                ),
                Err(error) => eprintln!("member change encoding: {error:#}"),
            }
        });
        let mut publication = execution.prepared;
        publication.guard = Some(execution.publication);
        let references=publication.references.clone();
        let mut reply=ServiceReply::session_transition(Arc::clone(&publication.response),
            Arc::clone(&publication.notification), Box::new(publication));
        reply.object_references=references;
        Ok(reply)
    }
}
impl CorporationTransitions {
    /// Apply membership facts another session committed for this pilot: a kick, a role
    /// edit, an alliance joining. Runs on this session's own turn, so the client sees
    /// the change in order. Returns the frame to write and what to commit after it.
    /// The caller must keep publishing this session's queued traffic while this runs:
    /// the transition can only seal once that queue has drained.
    pub(crate) async fn external_change(
        &self,
        session: &LoginSession,
        changes: Vec<AttributeChange>,
    ) -> Result<Option<ExternalChange>> {
        let Some(selected) = session.selected_character()? else {
            return Ok(None);
        };
        let original = changes.clone();
        let storage = self.storage.clone();
        let expected = Arc::clone(&selected);
        let current = self
            .work
            .submit_when_available(move || {
                storage.character_state_snapshot(expected.account_id, expected.character_id)
            })
            .await?
            .await??;
        let visible: Vec<AttributeChange> =
            changes.into_iter().filter(|change| change.1 != change.2).collect();
        let notification = if visible.is_empty() {
            None
        } else {
            Some(attribute_change_graph(
                session.session_id(),
                session.client_id(),
                session.account().id,
                session.proxy_node_id(),
                &visible,
                self.limits,
            )?)
        };
        if current.context_revision == selected.context_revision {
            return Ok(Some(ExternalChange::Apply(notification, Box::new(NothingToCommit))));
        }
        let identity = session.outbound_identity();
        let old = SelectedIdentity {
            character_id: selected.character_id,
            context_revision: selected.context_revision,
        };
        let new = SelectedIdentity {
            character_id: current.character_id,
            context_revision: current.context_revision,
        };
        let barrier = self.hub.begin_selected_transition(identity, old)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let version = self.hub.capacity_revision();
            if barrier.try_seal()? {
                break;
            }
            if tokio::time::timeout_at(deadline, self.hub.wait_capacity_change(version))
                .await
                .is_err()
            {
                // Dropping the barrier releases held traffic; the change is retried later.
                return Ok(Some(ExternalChange::Retry(original)));
            }
        }
        let mut control = session.character_control().begin_ship_switch(&selected)?;
        control.set_external_profile(Arc::new(current))?;
        let wake = self.updates.reserve_retarget(identity, new)?;
        Ok(Some(ExternalChange::Apply(
            notification,
            Box::new(ExternalPublication {
                control,
                barrier: Some(barrier),
                hub: Arc::clone(&self.hub),
                wake: Some(wake),
                identity,
                old,
                new,
                done: false,
            }),
        )))
    }
}
/// What an external membership change asks of the session loop.
pub(crate) enum ExternalChange {
    /// Write the notification, if any, then commit.
    Apply(Option<Graph>, Box<dyn ReplyCommit>),
    /// The session's queue did not drain in time: restore these changes and retry
    /// at the next idle point. The session stays up.
    Retry(Vec<AttributeChange>),
}
struct NothingToCommit;
impl ReplyCommit for NothingToCommit {
    fn commit(self: Box<Self>) {}
}
struct ExternalPublication {
    control: PendingCharacterSwitch,
    barrier: Option<SelectedTransition>,
    hub: Arc<OutboundHub>,
    wake: Option<Box<dyn ReplyCommit>>,
    identity: OutboundIdentity,
    old: SelectedIdentity,
    new: SelectedIdentity,
    done: bool,
}
impl ReplyCommit for ExternalPublication {
    fn commit(mut self: Box<Self>) {
        if self.control.commit_switch().is_ok()
            && self.barrier.take().is_some_and(|barrier| barrier.commit(self.new).is_ok())
        {
            if let Some(wake) = self.wake.take() {
                wake.commit();
            }
            self.done = true;
        }
    }
}
impl Drop for ExternalPublication {
    fn drop(&mut self) {
        // The change is already durable. A session that cannot show it must end.
        if !self.done {
            self.hub.close_selected_at(self.identity, self.old);
            self.hub.close_selected_at(self.identity, self.new);
        }
    }
}
fn session_changes(before: &MembershipBefore, after: &CurrentMembership, station: Option<u64>)
    -> crucysian_storage::Result<Vec<AttributeChange>> {
    let number = |v:u64| i64::try_from(v)
        .map_err(|_| crucysian_storage::Error::Invalid("corporation session value overflow"));
    let optional = |v:Option<u64>| v.map(number).transpose();
    let old = &before.membership;
    let old_role = crate::corporation_domain::corprole(&old.roles, station, before.hq_id, before.base_id);
    let new_role = crate::corporation_domain::corprole(&after.roles, station, before.new_hq_id, None);
    Ok(vec![
        (b"corpid", Some(number(old.corporation_id)?), Some(number(after.corporation_id)?)),
        (b"allianceid", optional(old.affiliation.alliance_id)?, optional(after.affiliation.alliance_id)?),
        (b"warfactionid", optional(old.affiliation.war_faction_id)?, optional(after.affiliation.war_faction_id)?),
        (b"rolesAtAll", Some(number(old.roles.roles)?), Some(number(after.roles.roles)?)),
        (b"rolesAtHQ", Some(number(old.roles.roles_at_hq)?), Some(number(after.roles.roles_at_hq)?)),
        (b"rolesAtBase", Some(number(old.roles.roles_at_base)?), Some(number(after.roles.roles_at_base)?)),
        (b"rolesAtOther", Some(number(old.roles.roles_at_other)?), Some(number(after.roles.roles_at_other)?)),
        (b"corprole", Some(old_role), Some(new_role)),
        (b"hqID", optional(before.hq_id)?, optional(before.new_hq_id)?),
        (b"baseID", optional(before.base_id)?, None),
        (
            b"corpAccountKey",
            Some(i64::from(before.account_key)),
            Some(crucysian_domain::ids::MASTER_ACCOUNT_KEY),
        ),
    ])
}
struct MembershipPublication {
    control: PendingCharacterSwitch,
    barrier: Option<SelectedTransition>,
    hub: Arc<OutboundHub>,
    wake: Option<Box<dyn ReplyCommit>>,
    bound: Option<PendingBoundBatch<SessionBinding>>,
    references: Vec<(String,u64)>,
    item_publication:Option<Box<dyn crate::chat::ChatPublication>>,
    identity: OutboundIdentity,
    old: SelectedIdentity,
    new: SelectedIdentity,
    response: Arc<Graph>,
    notification: Arc<Graph>,
    guard: Option<CharacterPublicationGuard>,
    armed: bool,
    done: bool,
}
impl TransitionPublication for MembershipPublication {
    fn committed(&mut self) {
        self.armed = true;
        if let Some(items)=self.item_publication.take() {items.commit();}
    }
}
impl ReplyCommit for MembershipPublication {
    fn commit(mut self: Box<Self>) {
        if self.control.commit_switch().is_ok()
            && self.barrier.take().is_some_and(|barrier| barrier.commit(self.new).is_ok()) {
            if let Some(bound)=self.bound.take() {Box::new(bound).commit();}
            if let Some(wake) = self.wake.take() { wake.commit(); }
            self.done = true;
        }
    }
}
impl Drop for MembershipPublication {
    fn drop(&mut self) {
        if self.armed && !self.done {
            self.hub.close_selected_at(self.identity, self.old);
            self.hub.close_selected_at(self.identity, self.new);
        }
    }
}


pub(crate) fn membership_rejection(error:anyhow::Error)->Result<ServiceReply> {
    match error.downcast_ref::<crucysian_storage::Error>() {
        Some(crucysian_storage::Error::MilitiaRejected(reason))=>Ok(ServiceReply::user_error(
            crucysian_protocol::exceptions::UserError::new(
                crucysian_protocol::exceptions::UserErrorCode::CustomInfo,
                crucysian_protocol::exceptions::UserErrorArgs::Info(reason.public_message()))?)),
        Some(crucysian_storage::Error::Conflict(_))=>Ok(ServiceReply::public_error(PublicError::Busy)),
        _=>Err(error),
    }
}

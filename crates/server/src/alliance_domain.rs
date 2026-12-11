//! `allianceRegistry` and `warRegistry`, bound or remote. Shapes are those
//! the client reads.
use crate::{
    bindings::{BoundServiceKind, BoundService, SessionBinding},
    character_session_notification::AttributeChange,
    corporation_domain::refusal,
    login::LoginSession,
    rpc::{Answer, Call, Docked, DockedService, unavailable},
    service_registry::{HandlerFuture, ReplyFuture, ServiceHandler},
    wire::{Args, Columns, In, Kind, Out, change, rows, sql_cells},
};
use anyhow::{Result, bail};
use crucysian_domain::clock::filetime_now;
use crucysian_protocol::rpc::{ObjectRequest, ServiceRequest};
use crucysian_storage::{
    Storage,
    alliances::{self as domain, queries as q},
    combat_history as kills,
    player_corporations::queries as corp_q,
};
use rusqlite::types::Value;
use std::sync::Arc;

use Kind::{Int, Text, Time};

pub const ALLIANCE_REGISTRY_METHODS: &[&str] = &[
    "MachoResolveObject", "MachoBindObject", "GetAlliance", "GetRankedAlliances", "GetEmploymentRecord",
    "GetAllianceMembers",
];
const ALLIANCE_COLUMNS: Columns = &[
    ("allianceID", Int), ("allianceName", Text), ("shortName", Text), ("executorCorpID", Int),
    ("creatorCorpID", Int), ("creatorCharID", Int), ("startDate", Time), ("url", Text),
    ("description", Text), ("dictatorial", Int), ("deleted", Int),
];
const RANKED_COLUMNS: Columns = &[
    ("allianceID", Int), ("allianceName", Text), ("shortName", Text), ("executorCorpID", Int),
    ("startDate", Time), ("memberCount", Int),
];
const MEMBER_COLUMNS: Columns = &[("allianceID", Int), ("corporationID", Int), ("chosenExecutorID", Int)];
const APPLICATION_COLUMNS: Columns = &[
    ("allianceID", Int), ("corporationID", Int), ("applicationText", Text), ("state", Int),
];
const RELATIONSHIP_COLUMNS: Columns = &[("toID", Int), ("relationship", Int)];
const BILL_COLUMNS: Columns = &[
    ("billID", Int), ("billTypeID", Int), ("amount", crate::wire::Kind::Float), ("dueDateTime", Time),
    ("debtorID", Int), ("creditorID", Int), ("interest", crate::wire::Kind::Float), ("externalID", Int), ("externalID2", Int),
];
const EMPLOYMENT_COLUMNS: Columns = &[("allianceID", Int), ("startDate", Time), ("deleted", Int)];
const CORPORATION_ID_COLUMNS: Columns = &[("corporationID", Int)];
/// The client builds its own pseudo rows with nine columns, in this order (00453:239).
const WAR_COLUMNS: Columns = &[
    ("warID", Int), ("declaredByID", Int), ("againstID", Int), ("timeDeclared", Time),
    ("timeFinished", Time), ("retracted", Time), ("retractedBy", Int), ("billID", Int), ("mutual", Int),
];
const BULLETIN_COLUMNS: Columns = &[
    ("bulletinID", Int), ("ownerID", Int), ("title", Text), ("body", Text), ("editDateTime", Time),
    ("editCharacterID", Int),
];
const CONTACT_COLUMNS: Columns = &[("contactID", Int), ("relationshipID", Kind::Float), ("labelMask", Int)];
const LABEL_COLUMNS: Columns = &[("labelID", Int), ("name", Text), ("color", Int)];

fn sql(values: impl IntoIterator<Item = i64>) -> Vec<Value> {
    values.into_iter().map(Value::Integer).collect()
}
fn int_of(value: &Value) -> i64 {
    match value {
        Value::Integer(value) => *value,
        _ => 0,
    }
}
fn now() -> Result<u64> {
    Ok(filetime_now()?)
}

pub(crate) struct AllianceDomain {
    pub(crate) storage: Storage,
}
/// A corporation joining an alliance: the whole member row, as an add (MEMBER_COLUMNS).
pub(crate) fn member_joined(alliance: i64, corporation: i64) -> Out {
    Out::Tuple(vec![alliance.into(), corporation.into(), change(vec![
        ("allianceID", Out::None, alliance.into()),
        ("corporationID", Out::None, corporation.into()),
        ("chosenExecutorID", Out::None, Out::None),
    ])])
}
impl AllianceDomain {
    fn corporation_members(&self, corporation: i64) -> Result<Vec<u64>> {
        Ok(self
            .storage
            .read_rows(corp_q::MEMBER_IDS, sql([corporation]))?
            .into_iter()
            .map(|row| int_of(&row[0]) as u64)
            .collect())
    }
    fn alliance_members(&self, alliance: i64) -> Result<Vec<u64>> {
        Ok(self
            .storage
            .read_rows(q::ALLIANCE_ONLINE_CORPORATION_MEMBERS, sql([alliance]))?
            .into_iter()
            .map(|row| int_of(&row[0]) as u64)
            .collect())
    }
    /// Tell every member of a corporation its alliance changed, on their own sessions.
    fn alliance_context(&self, call: &mut Call<'_>, corporation: i64, old: Option<i64>, new: Option<i64>) -> Result<()> {
        let changes: Vec<AttributeChange> = vec![(b"allianceid", old, new)];
        for member in self.corporation_members(corporation)? {
            call.change_context(member, changes.clone());
        }
        Ok(())
    }
    fn war_changed(&self, call: &mut Call<'_>, war: i64, declared_by: i64, against: i64, pairs: Vec<(&'static str, Out, Out)>) -> Result<()> {
        let mut recipients = Vec::new();
        for owner in [declared_by, against] {
            if crucysian_domain::ids::is_alliance(owner) {
                recipients.extend(self.alliance_members(owner)?);
            } else {
                recipients.extend(self.corporation_members(owner)?);
            }
        }
        call.notify("OnWarChanged", vec![war.into(), declared_by.into(), against.into(), change(pairs)], recipients);
        Ok(())
    }
    /// Tell both sides, whichever way the war came about.
    pub(crate) fn war_declared(&self, call: &mut Call<'_>, war: i64, declared_by: i64, against: i64, stamp: i64) -> Result<()> {
        self.war_changed(call, war, declared_by, against, vec![
            ("warID", Out::None, war.into()),
            ("declaredByID", Out::None, declared_by.into()),
            ("againstID", Out::None, against.into()),
            ("timeDeclared", Out::None, stamp.into()),
            ("timeFinished", Out::None, Out::None),
            ("retracted", Out::None, Out::None),
            ("retractedBy", Out::None, Out::None),
            ("billID", Out::None, Out::None),
            ("mutual", Out::None, 0_i64.into()),
        ])
    }
    fn serve_inner(&self, call: &mut Call<'_>) -> Result<Answer> {
        let character = call.character();
        let corporation = call.corporation() as i64;
        let method = call.method.to_owned();
        let args = call.args.clone();
        let own = self.storage.corporation_alliance(corporation)?;
        let bound = if call.key > 0 { Some(call.key) } else { own };
        let value = |out: Out| -> Result<Answer> { Ok(Answer::Value(out)) };
        match method.as_str() {
            // Corporation-side methods.
            "CreateAlliance" => {
                let (name, short) = (args.text(0)?.trim().to_owned(), args.text(1)?.trim().to_owned());
                let (description, url) = (
                    args.opt_text(2).unwrap_or_default().to_owned(),
                    args.opt_text(3).unwrap_or_default().to_owned(),
                );
                let (alliance, founder) = self.storage.create_alliance(character, name, short, description, url, now()?)?;
                self.alliance_context(call, founder, None, Some(alliance))?;
                value(Out::None)
            }
            "ApplyToJoinAlliance" => {
                let (alliance, text) = (args.int(0)?, args.opt_text(1).unwrap_or_default().to_owned());
                let applicant = self.storage.apply_to_alliance(character, alliance, text.clone(), now()?)?;
                let recipients = self.alliance_members(alliance)?.into_iter().chain(self.corporation_members(applicant)?);
                call.notify("OnAllianceApplicationChanged", vec![alliance.into(), applicant.into(), change(vec![
                    ("allianceID", Out::None, alliance.into()),
                    ("corporationID", Out::None, applicant.into()),
                    ("applicationText", Out::None, text.into()),
                    ("state", Out::None, domain::APPLICATION_NEW.into()),
                ])], recipients);
                value(Out::None)
            }
            "GetAllianceApplications" => {
                let found = self.storage.read_rows(q::CORPORATION_APPLICATIONS, sql([corporation]))?;
                value(Out::Indexed(APPLICATION_COLUMNS, "allianceID", sql_cells(found)))
            }
            "DeleteAllianceApplication" => {
                self.storage.delete_alliance_application(character, args.int(0)?)?;
                value(Out::None)
            }
            "RetractWar" => {
                let done = self.storage.retract_war(character, args.int(0)?, now()?)?;
                // The whole row. Only a change with an existing old value updates the
                // client's list; one whose olds are all None adds a new row (00453:146).
                let (war, by, against) = (done.war, done.declared_by, done.against);
                self.war_changed(call, war, by, against, vec![
                    ("warID", war.into(), war.into()),
                    ("declaredByID", by.into(), by.into()),
                    ("againstID", against.into(), against.into()),
                    ("timeDeclared", done.declared.into(), done.declared.into()),
                    ("timeFinished", Out::None, done.finished.into()),
                    ("retracted", Out::None, done.retracted.into()),
                    ("retractedBy", Out::None, done.retracted_by.into()),
                    ("billID", done.bill.map_or(Out::None, Out::from), done.bill.map_or(Out::None, Out::from)),
                    ("mutual", done.mutual.into(), done.mutual.into()),
                ])?;
                value(Out::None)
            }
            "ChangeMutualWarFlag" => {
                let mutual = args.truth(1);
                let done = self.storage.change_war_mutual(character, args.int(0)?, mutual)?;
                self.war_changed(call, done.war, done.declared_by, done.against, vec![
                    ("mutual", i64::from(!mutual).into(), i64::from(mutual).into()),
                ])?;
                value(Out::None)
            }
            "GetRecentKillsAndLosses" => {
                let limit = args.int(0)?.clamp(1, i64::from(kills::MAX_PAGE));
                let before = args.opt_int(1).map_or(Value::Null, Value::Integer);
                let found = self.storage.read_rows(
                    kills::queries::CORPORATION_REPORTS,
                    vec![Value::Integer(corporation), before, Value::Integer(limit)],
                )?;
                value(Out::List(sql_cells(found).into_iter().map(|row| {
                    Out::KeyVal(kills::queries::REPORT_FIELDS.into_iter().zip(row.into_iter().map(Out::from)).collect())
                }).collect()))
            }
            // The alliance itself.
            "GetAlliance" => {
                let target = args.opt_int(0).or(bound).unwrap_or(0);
                let found = self.storage.read_rows(q::ALLIANCE, sql([target]))?;
                match sql_cells(found).into_iter().next() {
                    Some(cells) => value(Out::Row(ALLIANCE_COLUMNS, cells)),
                    None => unavailable(),
                }
            }
            "UpdateAlliance" => {
                let (description, url) = (
                    args.opt_text(0).unwrap_or_default().to_owned(),
                    args.opt_text(1).unwrap_or_default().to_owned(),
                );
                let (alliance, old_description, old_url) =
                    self.storage.update_alliance(character, description.clone(), url.clone())?;
                let members = self.alliance_members(alliance)?;
                // Real olds, or the client reads the change as an add (00325:43).
                call.notify("OnAllianceChanged", vec![alliance.into(), change(vec![
                    ("allianceID", alliance.into(), alliance.into()),
                    ("description", old_description.into(), description.into()),
                    ("url", old_url.into(), url.into()),
                ])], members);
                value(Out::None)
            }
            "GetRankedAlliances" => {
                let limit = args.opt_int(0).filter(|n| *n > 0).unwrap_or(i64::MAX);
                let found = self.storage.read_rows(q::RANKED, sql([limit]))?;
                value(rows(RANKED_COLUMNS, sql_cells(found)))
            }
            "GetEmploymentRecord" => {
                let found = self.storage.read_rows(q::EMPLOYMENT, sql([args.int(0)?]))?;
                value(Out::List(sql_cells(found).into_iter().map(|cells| Out::Row(EMPLOYMENT_COLUMNS, cells)).collect()))
            }
            "GetAllianceMembers" => {
                let found = self.storage.read_rows(q::MEMBER_CORPORATIONS, sql([args.int(0)?]))?;
                value(rows(CORPORATION_ID_COLUMNS, sql_cells(found)))
            }
            "GetMembers" => {
                let found = self.storage.read_rows(q::MEMBERS, sql([bound.unwrap_or(0)]))?;
                value(Out::Indexed(MEMBER_COLUMNS, "corporationID", sql_cells(found)))
            }
            "GetApplications" => {
                let found = self.storage.read_rows(q::APPLICATIONS, sql([bound.unwrap_or(0)]))?;
                value(Out::Indexed(APPLICATION_COLUMNS, "corporationID", sql_cells(found)))
            }
            "UpdateApplication" => {
                let (applicant, text, state) = (args.int(0)?, args.opt_text(1).unwrap_or_default().to_owned(), args.int(2)?);
                let alliance = self.storage.answer_alliance_application(character, applicant, text, state, now()?)?;
                let recipients = self.alliance_members(alliance)?.into_iter().chain(self.corporation_members(applicant)?);
                call.notify("OnAllianceApplicationChanged", vec![alliance.into(), applicant.into(), change(vec![
                    ("state", domain::APPLICATION_NEW.into(), state.into()),
                ])], recipients);
                value(Out::None)
            }
            "DeclareExecutorSupport" => {
                let chosen = args.int(0)?;
                let support = self.storage.declare_executor_support(character, chosen)?;
                let (alliance, supporter) = (support.alliance, support.supporter);
                let members = self.alliance_members(alliance)?;
                call.notify("OnAllianceMemberChanged", vec![alliance.into(), supporter.into(), change(vec![
                    ("corporationID", supporter.into(), supporter.into()),
                    ("chosenExecutorID", support.old_chosen.into(), chosen.into()),
                ])], members.iter().copied());
                if support.executor != support.old_executor {
                    call.notify("OnAllianceChanged", vec![alliance.into(), change(vec![
                        ("allianceID", alliance.into(), alliance.into()),
                        ("executorCorpID", support.old_executor.into(), support.executor.into()),
                    ])], members);
                }
                value(Out::None)
            }
            "DeleteMember" => {
                let target = args.int(0)?;
                let alliance = self.storage.remove_alliance_member(character, target, now()?)?;
                self.alliance_context(call, target, Some(alliance), None)?;
                let members = self.alliance_members(alliance)?;
                call.notify("OnAllianceMemberChanged", vec![alliance.into(), target.into(), change(vec![
                    ("corporationID", target.into(), Out::None),
                ])], members);
                value(Out::None)
            }
            "GetRelationships" => {
                let found = self.storage.read_rows(q::RELATIONSHIPS, sql([bound.unwrap_or(0)]))?;
                value(Out::Indexed(RELATIONSHIP_COLUMNS, "toID", sql_cells(found)))
            }
            "SetRelationship" => {
                let (relationship, to) = (args.int(0)?, args.int(1)?);
                let (alliance, previous) = self.storage.set_alliance_relationship(character, to, Some(relationship))?;
                let members = self.alliance_members(alliance)?;
                // A new relationship is an add of the whole row; changing one is an update.
                let old_to: Out = previous.map(|_| to).into();
                call.notify("OnAllianceRelationshipChanged", vec![alliance.into(), to.into(), change(vec![
                    ("toID", old_to, to.into()),
                    ("relationship", previous.into(), relationship.into()),
                ])], members);
                value(Out::None)
            }
            "DeleteRelationship" => {
                let to = args.int(0)?;
                let (alliance, _) = self.storage.set_alliance_relationship(character, to, None)?;
                let members = self.alliance_members(alliance)?;
                call.notify("OnAllianceRelationshipChanged", vec![alliance.into(), to.into(), change(vec![
                    ("toID", to.into(), Out::None),
                ])], members);
                value(Out::None)
            }
            "DeclareWarAgainst" => {
                let against = args.int(0)?;
                let stamp = now()?;
                let (war, declared_by) = self.storage.declare_war(character, against, stamp)?;
                self.war_declared(call, war, declared_by, against, stamp as i64)?;
                value(Out::None)
            }
            "GetBills" | "GetBillsReceivable" => {
                let statement = if method == "GetBills" {
                    crucysian_storage::bills::queries::BILLS_OWED
                } else {
                    crucysian_storage::bills::queries::BILLS_RECEIVABLE
                };
                let found = self.storage.read_rows(statement, sql([bound.unwrap_or(0)]))?;
                value(rows(BILL_COLUMNS, sql_cells(found)))
            }
            "GetBillBalance" => {
                let found = self.storage.read_rows(crucysian_storage::bills::queries::BILL_AMOUNT, sql([args.int(0)?]))?;
                let cells = sql_cells(found);
                value(match cells.first().and_then(|row| row.first()) {
                    Some(crate::wire::Cell::Float(amount)) => Out::Float(*amount),
                    _ => Out::Float(0.0),
                })
            }
            // An alliance's bills come out of its executor's accounts.
            "PayBill" => {
                let key = args
                    .opt_int(1)
                    .unwrap_or(crucysian_domain::ids::MASTER_ACCOUNT_KEY);
                let name = crucysian_domain::ids::cash_balance_name(key)
                    .ok_or_else(|| anyhow::anyhow!("bill paid from non-cash key {key}"))?;
                let paid = self.storage.pay_corporation_bill(
                    character as i64,
                    corporation,
                    bound.unwrap_or(0),
                    args.int(0)?,
                    key,
                    now()? as i64,
                )?;
                let members = self.corporation_members(corporation)?;
                call.notify("OnAccountChange", vec![name.into(), corporation.into(), (paid.debtor_after as f64 / 100.0).into()], members);
                value(Out::None)
            }
            "GetBulletins" => {
                let found = self.storage.read_rows(corp_q::BULLETINS, sql([bound.unwrap_or(0)]))?;
                value(rows(BULLETIN_COLUMNS, sql_cells(found)))
            }
            "AddBulletin" => {
                let (title, body) = (args.text(0)?.to_owned(), args.text(1)?.to_owned());
                let existing = args.keyword("bulletinID").and_then(In::as_int).or(args.opt_int(2));
                let seen = args.keyword("editDateTime").and_then(In::as_int).or(args.opt_int(3));
                self.storage.add_bulletin(character, bound.unwrap_or(0), title, body, existing, seen, now()?)?;
                value(Out::None)
            }
            "DeleteBulletin" => {
                self.storage.delete_bulletin(character, bound.unwrap_or(0), args.int(0)?)?;
                value(Out::None)
            }
            "GetAllianceContacts" => {
                let found = self.storage.read_rows(corp_q::CONTACTS, sql([bound.unwrap_or(0)]))?;
                value(Out::Indexed(CONTACT_COLUMNS, "contactID", sql_cells(found)))
            }
            "AddAllianceContact" | "EditAllianceContact" => {
                self.storage.set_owner_contacts(bound.unwrap_or(0), vec![args.int(0)?], Some(args.float(1)?))?;
                value(Out::None)
            }
            "RemoveAllianceContacts" => {
                let ids = args.ids(0)?.into_iter().map(|id| id as i64).collect();
                self.storage.set_owner_contacts(bound.unwrap_or(0), ids, None)?;
                value(Out::None)
            }
            "EditContactsRelationshipID" => {
                let ids = args.ids(0)?.into_iter().map(|id| id as i64).collect();
                self.storage.set_owner_contacts(bound.unwrap_or(0), ids, Some(args.float(1)?))?;
                value(Out::None)
            }
            "GetLabels" => {
                let found = self.storage.read_rows(corp_q::LABELS, sql([bound.unwrap_or(0)]))?;
                value(Out::Indexed(LABEL_COLUMNS, "labelID", sql_cells(found)))
            }
            "CreateLabel" => {
                let color = args.opt_int(1).or(args.keyword("color").and_then(In::as_int)).unwrap_or(0);
                value(self.storage.create_owner_label(bound.unwrap_or(0), args.text(0)?.to_owned(), color)?.into())
            }
            "DeleteLabel" => {
                self.storage.delete_owner_label(bound.unwrap_or(0), args.int(0)?)?;
                value(Out::None)
            }
            "EditLabel" => {
                let name = args.opt_text(1).map(str::to_owned).or(args.keyword("name").and_then(In::as_text).map(str::to_owned));
                let color = args.opt_int(2).or(args.keyword("color").and_then(In::as_int));
                self.storage.edit_owner_label(bound.unwrap_or(0), args.int(0)?, name, color)?;
                value(Out::None)
            }
            "AssignLabels" | "RemoveLabels" => {
                let ids = args.ids(0)?.into_iter().map(|id| id as i64).collect();
                self.storage.assign_owner_labels(bound.unwrap_or(0), ids, args.int(1)?, method == "AssignLabels")?;
                value(Out::None)
            }
            "AddToVoiceChat" => value(Out::Bool(false)),
            // War registry.
            "GetWars" => match args.opt_int(0) {
                Some(owner) => {
                    let found = self.storage.read_rows(q::WARS, sql([owner]))?;
                    value(Out::Indexed(WAR_COLUMNS, "warID", sql_cells(found)))
                }
                None => value(Out::Indexed(WAR_COLUMNS, "warID", Vec::new())),
            },
            "GetCostOfWarAgainst" => value(Out::Float(domain::WAR_COST_MINOR as f64 / 100.0)),
            _ => unavailable(),
        }
    }
}
impl DockedService for AllianceDomain {
    fn serve(&self, call: &mut Call<'_>) -> Result<Answer> {
        match self.serve_inner(call) {
            Ok(answer) => Ok(answer),
            Err(error) => refusal(error),
        }
    }
}

/// `allianceRegistry` reached either way: a moniker bound to one alliance, or remotely.
pub(crate) struct AllianceRegistry(pub(crate) Arc<Docked<AllianceDomain>>);
impl ServiceHandler for AllianceRegistry {
    fn call<'a>(&'a self, _: &'a LoginSession, _: &'a ServiceRequest) -> HandlerFuture<'a> {
        Box::pin(async { bail!("alliance registry answers through the reply lifecycle") })
    }
    fn call_reply<'a>(&'a self, session: &'a LoginSession, request: &'a ServiceRequest) -> ReplyFuture<'a> {
        Box::pin(async move {
            let graph = request.graph();
            let name = crate::bulk_service::ascii(graph, request.method(), self.0.strings())?;
            if matches!(name, b"MachoResolveObject" | b"MachoBindObject") {
                return self
                    .0
                    .moniker(session, request, BoundServiceKind::Alliance, |key| match key {
                        In::List(parts) => parts
                            .first()
                            .and_then(In::as_int)
                            .ok_or_else(|| anyhow::anyhow!("alliance moniker key")),
                        other => other.as_int().ok_or_else(|| anyhow::anyhow!("alliance moniker key")),
                    })
                    .await;
            }
            let name = String::from_utf8_lossy(name).into_owned();
            let args = Args::read(graph, request.args(), request.kwargs(), self.0.strings())?;
            self.0.run(session, name, args, 0).await
        })
    }
}
impl BoundService for AllianceRegistry {
    fn call_bound<'a>(&'a self, session: &'a LoginSession, binding: &'a SessionBinding, request: &'a ObjectRequest) -> ReplyFuture<'a> {
        self.0.call_bound(session, binding, request)
    }
}

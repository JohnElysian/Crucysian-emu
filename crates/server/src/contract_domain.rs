//! `contractProxy`, `trademgr` and its sessions, and `billMgr`. Shapes are those
//! the client reads.
use crate::{
    inventory_descriptor::InventoryDescriptorService,
    item_move_service::move_events,
    rpc::{Answer, Call, DockedService, unavailable},
    static_catalog::InventoryTypeCatalog,
    wire::{self, Cell, Columns, In, Kind, Out, rows, sql_cells},
};
use anyhow::{Result, bail, ensure};
use crucysian_domain::{
    clock::filetime_now,
    ids::{MASTER_ACCOUNT_KEY, cash_balance_name},
};
use crucysian_protocol::exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode};
use crucysian_storage::{
    Error, Storage,
    bills::{self, queries as bq},
    item_moves::MoveReceipt,
    player_contracts::{ContractOutcome, NewContract, queries as q},
    player_corporations::queries as corp_q,
    trades::OfferChange,
};
use rusqlite::types::Value;
use std::sync::Arc;

use Kind::{Float, Int, Text, Time};

pub(crate) const CONTRACT_METHODS: &[&str] = &[
    "GetLoginInfo",
    "GetContract",
    "AcceptContract",
    "DeleteContract",
    "CompleteContract",
    "CreateContract",
    "PlaceBid",
    "FinishAuction",
    "NumOutstandingContracts",
    "SplitStack",
    "GetItemsInContainer",
    "GetItemsInStation",
    "DeleteNotification",
    "CollectMyPageInfo",
    "GetMyExpiredContractList",
    "GetMyBids",
    "GetMyCurrentContractList",
    "GetContractListForOwner",
    "GetCourierContractFromItemID",
    "SearchContracts",
];
pub(crate) const TRADE_METHODS: &[&str] =
    &["InitiateTrade", "MachoResolveObject", "MachoBindObject"];
pub(crate) const BILL_METHODS: &[&str] = &[
    "CharGetBills",
    "CharGetBillsReceivable",
    "CharPayBill",
    "GetAutomaticPaySettings",
    "GetCorporationBills",
    "GetCorporationBillsReceivable",
    "PayCorporationBill",
    "SendAutomaticPaySettings",
];
const CONTRACT_COLUMNS: Columns = &[
    ("contractID", Int),
    ("type", Int),
    ("issuerID", Int),
    ("issuerCorpID", Int),
    ("forCorp", Int),
    ("availability", Int),
    ("assigneeID", Int),
    ("acceptorID", Int),
    ("issuerWalletKey", Int),
    ("acceptorWalletKey", Int),
    ("dateIssued", Time),
    ("dateExpired", Time),
    ("dateAccepted", Time),
    ("dateCompleted", Time),
    ("numDays", Int),
    ("startStationID", Int),
    ("startSolarSystemID", Int),
    ("startRegionID", Int),
    ("endStationID", Int),
    ("endSolarSystemID", Int),
    ("endRegionID", Int),
    ("price", Float),
    ("reward", Float),
    ("collateral", Float),
    ("title", Text),
    ("status", Int),
    ("volume", Float),
];
const ITEM_COLUMNS: Columns = &[
    ("itemID", Int),
    ("itemTypeID", Int),
    ("quantity", Int),
    ("inCrate", Int),
    ("parentID", Int),
    ("flagID", Int),
    ("copy", Int),
    ("licensedProductionRunsRemaining", Int),
    ("materialLevel", Int),
    ("productivityLevel", Int),
    ("damage", Float),
];
const BID_COLUMNS: Columns = &[("amount", Float), ("bidderID", Int)];
const ASSIGNED_COLUMNS: Columns = &[("contractID", Int), ("issuerID", Int)];
const ATTENTION_COLUMNS: Columns = &[("contractID", Int), ("forCorp", Int)];
const IN_PROGRESS_COLUMNS: Columns = &[
    ("contractID", Int),
    ("startStationID", Int),
    ("endStationID", Int),
    ("expires", Time),
];
const OUTSTANDING_COLUMNS: Columns = &[
    ("issuerID", Int),
    ("issuerCorpID", Int),
    ("assigneeID", Int),
    ("type", Int),
];
const CRATE_COLUMNS: Columns = &[("contractID", Int)];
const BILL_COLUMNS: Columns = &[
    ("billID", Int),
    ("billTypeID", Int),
    ("amount", Float),
    ("dueDateTime", Time),
    ("debtorID", Int),
    ("creditorID", Int),
    ("interest", Float),
    ("externalID", Int),
    ("externalID2", Int),
];
const PAGE: i64 = 100;
const MAX_SEARCH: i64 = 1000;
const FIELDS: &str = domain_fields();
const fn domain_fields() -> &'static str {
    q::CONTRACT_FIELDS
}
/// The names `ConBidTooLow` may read its figure under. The client hands the whole dict
/// to its message, so a name it does not use costs nothing (00178:517).
const BID_FLOOR_NAMES: &[&str] = &[
    "minimumBid",
    "minBid",
    "minimum",
    "min",
    "bid",
    "amount",
    "price",
    "currentBid",
    "highBid",
];

fn now() -> Result<i64> {
    Ok(filetime_now()? as i64)
}
fn sql(values: impl IntoIterator<Item = i64>) -> Vec<Value> {
    values.into_iter().map(Value::Integer).collect()
}
fn int_of(value: &Value) -> i64 {
    match value {
        Value::Integer(value) => *value,
        Value::Real(value) => *value as i64,
        _ => 0,
    }
}
fn answer(out: Out) -> Result<Answer> {
    Ok(Answer::Value(out))
}
fn none() -> Result<Answer> {
    answer(Out::None)
}
fn keyword_or(args: &wire::Args, index: usize, name: &str) -> Option<i64> {
    args.opt_int(index)
        .or(args.keyword(name).and_then(In::as_int))
}
/// A corporation's owner events go to everyone in it, and a pilot's only to them.
fn audience(storage: &Storage, owner: i64) -> Result<Vec<u64>> {
    if crucysian_domain::ids::is_player_organisation(owner) {
        let found = storage.read_rows(corp_q::MEMBER_IDS, sql([owner]))?;
        Ok(found.iter().map(|row| int_of(&row[0]) as u64).collect())
    } else {
        Ok(vec![owner as u64])
    }
}
fn refusal(error: anyhow::Error) -> Result<Answer> {
    match error.downcast_ref::<Error>() {
        Some(Error::ContractLimit { maximum, internal }) => Ok(Answer::User(UserError::new(
            UserErrorCode::Named(if *internal {
                "ConTooManyContractsMax"
            } else {
                "ConTooManyContracts"
            }),
            UserErrorArgs::Count {
                name: "max",
                value: *maximum,
            },
        )?)),
        Some(Error::Refused(code)) => Ok(Answer::User(UserError::new(
            UserErrorCode::Named(code),
            UserErrorArgs::None,
        )?)),
        Some(Error::InsufficientIsk {
            balance_minor,
            amount_minor,
        }) => Ok(Answer::User(UserError::new(
            UserErrorCode::NotEnoughMoney,
            UserErrorArgs::InsufficientIsk {
                balance_minor: *balance_minor,
                amount_minor: *amount_minor,
            },
        )?)),
        Some(Error::NotFound | Error::Invalid(_)) => Ok(Answer::Public(PublicError::BadRequest)),
        _ => Err(error),
    }
}

pub(crate) struct ContractDomain {
    pub(crate) index: Arc<crate::item_index::ItemIndex>,
    pub(crate) storage: Storage,
    pub(crate) descriptor: Arc<InventoryDescriptorService>,
    pub(crate) types: Arc<InventoryTypeCatalog>,
}
impl ContractDomain {
    fn bundle_parts(&self, contract: i64) -> Result<(Out, Out)> {
        let items = self.storage.read_rows(q::CONTRACT_ITEMS, sql([contract]))?;
        let bids = self.storage.read_rows(q::CONTRACT_BIDS, sql([contract]))?;
        Ok((
            rows(ITEM_COLUMNS, sql_cells(items)),
            rows(BID_COLUMNS, sql_cells(bids)),
        ))
    }
    /// `{contracts, items, bids}` for rows selected by a statement over `CONTRACT_FIELDS`.
    fn contract_list(&self, statement: String, values: Vec<Value>) -> Result<Out> {
        let (found, all_items, all_bids) = self.storage.contract_page(statement, values)?;
        let mut grouped_items = std::collections::BTreeMap::<i64, Vec<Vec<Value>>>::new();
        let mut grouped_bids = std::collections::BTreeMap::<i64, Vec<Vec<Value>>>::new();
        for mut row in all_items {
            let id = int_of(&row.remove(0));
            grouped_items.entry(id).or_default().push(row);
        }
        for mut row in all_bids {
            let id = int_of(&row.remove(0));
            grouped_bids.entry(id).or_default().push(row);
        }
        let (mut items, mut bids) = (
            Vec::with_capacity(found.len()),
            Vec::with_capacity(found.len()),
        );
        for row in &found {
            let contract = int_of(&row[0]);
            items.push((
                contract.into(),
                rows(
                    ITEM_COLUMNS,
                    sql_cells(grouped_items.remove(&contract).unwrap_or_default()),
                ),
            ));
            bids.push((
                contract.into(),
                rows(
                    BID_COLUMNS,
                    sql_cells(grouped_bids.remove(&contract).unwrap_or_default()),
                ),
            ));
        }
        Ok(Out::KeyVal(vec![
            ("contracts", rows(CONTRACT_COLUMNS, sql_cells(found))),
            ("items", Out::Dict(items)),
            ("bids", Out::Dict(bids)),
        ]))
    }
    /// Tell everyone concerned what a settled step did: money, goods, then the event
    /// that makes their client read the contract again.
    fn publish(&self, call: &mut Call<'_>, outcome: ContractOutcome) -> Result<i64> {
        for (owner, key, after) in &outcome.balances {
            // Key 0 is a pilot's own wallet in a contract outcome.
            let key = if *key == 0 { MASTER_ACCOUNT_KEY } else { *key };
            let name = cash_balance_name(key)
                .ok_or_else(|| anyhow::anyhow!("contract balance on non-cash key {key}"))?;
            call.notify(
                "OnAccountChange",
                vec![name.into(), (*owner).into(), (*after as f64 / 100.0).into()],
                audience(&self.storage, *owner)?,
            );
        }
        for (owner, receipt) in &outcome.items {
            self.publish_items(call, *owner, receipt)?;
        }
        for (event, who) in outcome.notices {
            call.notify(
                event,
                vec![outcome.contract.into()],
                audience(&self.storage, who)?,
            );
        }
        Ok(outcome.contract)
    }
    fn publish_items(&self, call: &mut Call<'_>, owner: i64, receipt: &MoveReceipt) -> Result<()> {
        let events = move_events(receipt, &self.descriptor, &self.types, call.limits())?;
        let recipients = audience(&self.storage, owner)?;
        for event in events {
            call.publish(recipients.clone(), event);
        }
        Ok(())
    }
    fn serve_inner(&self, call: &mut Call<'_>) -> Result<Answer> {
        let character = call.character() as i64;
        let corporation = call.corporation() as i64;
        let args = call.args.clone();
        let method = call.method.to_owned();
        match method.as_str() {
            "GetLoginInfo" => {
                let stamp = now()?;
                let assigned = self
                    .storage
                    .read_rows(q::ASSIGNED_TO, sql([character, corporation, stamp]))?;
                let attention = self
                    .storage
                    .read_rows(q::NEEDS_ATTENTION, sql([character, stamp]))?;
                let progress = self.storage.read_rows(q::IN_PROGRESS, sql([character]))?;
                answer(Out::KeyVal(vec![
                    ("assignedToMe", rows(ASSIGNED_COLUMNS, sql_cells(assigned))),
                    (
                        "needsAttention",
                        rows(ATTENTION_COLUMNS, sql_cells(attention)),
                    ),
                    ("inProgress", rows(IN_PROGRESS_COLUMNS, sql_cells(progress))),
                ]))
            }
            "GetContract" => {
                let contract = args.int(0)?;
                let found = self.storage.read_rows(q::CONTRACT_ONE, sql([contract]))?;
                let Some(cells) = sql_cells(found).into_iter().next() else {
                    return none();
                };
                let (items, bids) = self.bundle_parts(contract)?;
                answer(Out::KeyVal(vec![
                    ("contract", wire::row(CONTRACT_COLUMNS, cells)),
                    ("items", items),
                    ("bids", bids),
                ]))
            }
            "AcceptContract" => {
                let contract = args.int(0)?;
                let outcome =
                    self.storage
                        .accept_contract(character, contract, args.truth(1), now()?)?;
                self.publish(call, outcome)?;
                let found = self.storage.read_rows(q::CONTRACT_ONE, sql([contract]))?;
                match sql_cells(found).into_iter().next() {
                    Some(cells) => answer(wire::row(CONTRACT_COLUMNS, cells)),
                    None => unavailable(),
                }
            }
            "DeleteContract" => {
                let outcome = self
                    .storage
                    .delete_contract(character, args.int(0)?, now()?)?;
                self.publish(call, outcome)?;
                answer(Out::Bool(true))
            }
            "CompleteContract" => {
                let outcome = self.storage.complete_contract(
                    character,
                    args.int(0)?,
                    args.int(1)?,
                    now()?,
                )?;
                self.publish(call, outcome)?;
                answer(Out::Bool(true))
            }
            "CreateContract" => {
                let list = |name: &str| -> Result<Vec<(i64, i64)>> {
                    let entries = match args.keyword(name) {
                        None => return Ok(Vec::new()),
                        Some(In::List(entries)) => entries,
                        _ => bail!("invalid contract item list"),
                    };
                    ensure!(entries.len() <= 200, "contract item list too large");
                    let mut seen = std::collections::BTreeSet::new();
                    entries
                        .iter()
                        .map(|entry| {
                            let In::List(parts) = entry else {
                                bail!("invalid contract item entry")
                            };
                            let [In::Int(id), In::Int(quantity)] = parts.as_slice() else {
                                bail!("invalid contract item pair")
                            };
                            ensure!(
                                *id > 0 && *quantity > 0 && seen.insert(*id),
                                "invalid or repeated contract item"
                            );
                            Ok((*id, *quantity))
                        })
                        .collect()
                };
                let isk = |index: usize| -> Result<i64> {
                    args.get(index)
                        .map(In::isk_minor)
                        .transpose()
                        .map(|v| v.unwrap_or(0))
                };
                let new = NewContract {
                    character,
                    kind: args.int(0)?,
                    private: args.truth(1),
                    assignee: args.opt_int(2).unwrap_or(0),
                    expire_minutes: args.int(3)?,
                    duration_days: args.opt_int(4).unwrap_or(1),
                    start_station: args.int(5)?,
                    end_station: args.opt_int(6).unwrap_or(0),
                    price_minor: isk(7)?,
                    reward_minor: isk(8)?,
                    collateral_minor: isk(9)?,
                    title: args.opt_text(10).unwrap_or_default().to_owned(),
                    description: args.opt_text(11).unwrap_or_default().to_owned(),
                    items: list("itemList")?,
                    flag: args.keyword("flag").and_then(In::as_int).unwrap_or(4),
                    requested: list("requestItemTypeList")?,
                    for_corp: args
                        .keyword("forCorp")
                        .is_some_and(|value| value.as_int().unwrap_or(0) != 0),
                    now: now()?,
                };
                let outcome = self.storage.create_contract(new)?;
                let contract = self.publish(call, outcome)?;
                answer(contract.into())
            }
            "PlaceBid" => {
                let contract = args.int(0)?;
                let bid = args
                    .get(1)
                    .ok_or_else(|| anyhow::anyhow!("bid amount missing"))?
                    .isk_minor()?;
                match self
                    .storage
                    .place_bid(character, contract, bid, args.truth(2), now()?)?
                {
                    Ok(outcome) => {
                        self.publish(call, outcome)?;
                        answer(Out::Bool(true))
                    }
                    Err(floor) => Ok(Answer::User(UserError::new(
                        UserErrorCode::Named("ConBidTooLow"),
                        UserErrorArgs::Amount {
                            names: BID_FLOOR_NAMES,
                            minor: floor,
                        },
                    )?)),
                }
            }
            "FinishAuction" => {
                let is_issuer = args.truth(1)
                    || args
                        .keyword("isIssuer")
                        .is_some_and(|v| v.as_int().unwrap_or(0) != 0);
                let outcome =
                    self.storage
                        .finish_auction(character, args.int(0)?, is_issuer, now()?)?;
                self.publish(call, outcome)?;
                answer(Out::Bool(true))
            }
            "NumOutstandingContracts" => {
                let mine = self
                    .storage
                    .read_rows(q::COUNT_ISSUED, sql([character, corporation]))?;
                let corporate = self
                    .storage
                    .read_rows(q::COUNT_ISSUED_CORP, sql([corporation, corporation]))?;
                answer(Out::KeyVal(vec![
                    ("myCharTotal", int_of(&mine[0][0]).into()),
                    ("nonCorpForMyChar", int_of(&mine[0][1]).into()),
                    ("myCorpTotal", int_of(&corporate[0][0]).into()),
                    ("nonCorpForMyCorp", int_of(&corporate[0][1]).into()),
                ]))
            }
            "CollectMyPageInfo" => {
                let stamp = now()?;
                let mine = self
                    .storage
                    .read_rows(q::COUNT_ISSUED, sql([character, corporation]))?;
                let corporate = self
                    .storage
                    .read_rows(q::COUNT_ISSUED_CORP, sql([corporation, corporation]))?;
                let outstanding = self
                    .storage
                    .read_rows(q::OUTSTANDING_FOR, sql([character, corporation, stamp]))?;
                let attention = self
                    .storage
                    .read_rows(q::NEEDS_ATTENTION, sql([character, stamp]))?;
                let count = |statement: &'static str, owner: i64| -> Result<i64> {
                    Ok(self
                        .storage
                        .read_rows(statement, sql([owner]))?
                        .first()
                        .map_or(0, |row| int_of(&row[0])))
                };
                let total = int_of(&mine[0][0]);
                let foreign = int_of(&mine[0][1]);
                answer(Out::KeyVal(vec![
                    ("numOutstandingContractsNonCorp", foreign.into()),
                    (
                        "numOutstandingContractsForCorp",
                        int_of(&corporate[0][0]).into(),
                    ),
                    ("numOutstandingContracts", (total - foreign).into()),
                    (
                        "outstandingContracts",
                        rows(OUTSTANDING_COLUMNS, sql_cells(outstanding)),
                    ),
                    ("numRequiresAttention", (attention.len() as i64).into()),
                    ("numRequiresAttentionCorp", 0_i64.into()),
                    ("numBiddingOn", count(q::COUNT_BIDDING, character)?.into()),
                    (
                        "numInProgress",
                        count(q::COUNT_IN_PROGRESS, character)?.into(),
                    ),
                    (
                        "numBiddingOnCorp",
                        count(q::COUNT_BIDDING, corporation)?.into(),
                    ),
                    (
                        "numInProgressCorp",
                        count(q::COUNT_IN_PROGRESS, corporation)?.into(),
                    ),
                ]))
            }
            "GetMyExpiredContractList" => {
                let owner = if args.truth(0) {
                    corporation
                } else {
                    character
                };
                let stamp = now()?;
                answer(self.contract_list(
                    format!(
                        "SELECT {FIELDS} FROM player_contracts c WHERE
                         ((issuer_id=?1 AND for_corp=0) OR (issuer_corp_id=?1 AND for_corp=1) OR acceptor_id=?1
                          OR contract_id IN (SELECT contract_id FROM player_contract_bids WHERE bidder_id=?1))
                         AND ((status=0 AND date_expired<=?2) OR status IN (2,3,6) OR (status=1 AND ?2>date_accepted+num_days*864000000000))
                         AND NOT EXISTS(SELECT 1 FROM player_contract_dismissed d WHERE d.contract_id=c.contract_id AND d.owner_id=?1)
                         ORDER BY contract_id DESC LIMIT 100"
                    ),
                    sql([owner, stamp]),
                )?)
            }
            "GetMyBids" => {
                let owner = if args.truth(0) {
                    corporation
                } else {
                    character
                };
                answer(self.contract_list(
                    format!(
                        "SELECT {FIELDS} FROM player_contracts WHERE status=0 AND contract_id IN
                         (SELECT contract_id FROM player_contract_bids WHERE bidder_id=?1) ORDER BY contract_id DESC LIMIT 100"
                    ),
                    sql([owner]),
                )?)
            }
            "GetMyCurrentContractList" => {
                let owner = if args.truth(1) {
                    corporation
                } else {
                    character
                };
                let side = if args.truth(0) {
                    "acceptor_id=?1"
                } else {
                    "((issuer_id=?1 AND for_corp=0) OR (issuer_corp_id=?1 AND for_corp=1))"
                };
                answer(self.contract_list(
                    format!("SELECT {FIELDS} FROM player_contracts WHERE status=1 AND {side} ORDER BY contract_id DESC LIMIT 100"),
                    sql([owner]),
                )?)
            }
            "GetContractListForOwner" => {
                let owner = args.int(0)?;
                let num = keyword_or(&args, 4, "num").unwrap_or(PAGE).clamp(1, PAGE);
                let side = match args.get(3).map(|value| value.as_int().unwrap_or(0) != 0) {
                    Some(true) => "(assignee_id=?1 OR acceptor_id=?1)",
                    Some(false) => {
                        "((issuer_id=?1 AND for_corp=0) OR (issuer_corp_id=?1 AND for_corp=1))"
                    }
                    None => {
                        "(issuer_id=?1 OR issuer_corp_id=?1 OR assignee_id=?1 OR acceptor_id=?1)"
                    }
                };
                let mut values = vec![
                    Value::Integer(owner),
                    Value::Integer(args.opt_int(1).unwrap_or(0)),
                ];
                let mut statement =
                    format!("SELECT {FIELDS} FROM player_contracts WHERE status=?2 AND {side}");
                if let Some(kind) = args.opt_int(2) {
                    values.push(Value::Integer(kind));
                    statement += &format!(" AND type=?{}", values.len());
                }
                if let Some(start) = keyword_or(&args, 5, "startContractID") {
                    values.push(Value::Integer(start));
                    statement += &format!(" AND contract_id<?{}", values.len());
                }
                statement += &format!(" ORDER BY contract_id DESC LIMIT {num}");
                answer(self.contract_list(statement, values)?)
            }
            "GetItemsInStation" => {
                let items =
                    self.storage
                        .contract_candidates(character, args.int(0)?, args.truth(1))?;
                Ok(Answer::Rows(self.index.prepare_items(items)?))
            }
            "GetItemsInContainer" => {
                let items =
                    self.storage
                        .contract_candidates(character, args.int(1)?, args.truth(2))?;
                Ok(Answer::Rows(self.index.prepare_items(items)?))
            }
            "SplitStack" => {
                let flag = args.opt_int(4).unwrap_or(4);
                let (owner, receipt) = self.storage.split_for_contract(
                    character,
                    args.int(0)?,
                    args.int(1)?,
                    args.int(2)?,
                    args.truth(3),
                    flag,
                )?;
                self.publish_items(call, owner, &receipt)?;
                answer(Out::Bool(true))
            }
            "DeleteNotification" => {
                let owner = if args.truth(1) {
                    corporation
                } else {
                    character
                };
                self.storage.dismiss_contract(args.int(0)?, owner)?;
                answer(Out::Bool(true))
            }
            "GetCourierContractFromItemID" => {
                let found = self
                    .storage
                    .read_rows(q::COURIER_FOR_CRATE, sql([args.int(0)?]))?;
                match sql_cells(found).into_iter().next() {
                    Some(cells) => answer(wire::row(CRATE_COLUMNS, cells)),
                    None => none(),
                }
            }
            "SearchContracts" => self.search(&args, character, corporation),
            _ => unavailable(),
        }
    }
    fn search(&self, args: &wire::Args, character: i64, corporation: i64) -> Result<Answer> {
        let number = |name: &str| args.keyword(name).and_then(In::as_int);
        let truth = |name: &str| {
            args.keyword(name)
                .is_some_and(|value| value.as_int().unwrap_or(0) != 0)
        };
        let mut values = vec![Value::Integer(now()?)];
        let mut clauses = vec!["status=0".to_owned(), "date_expired>?1".to_owned()];
        let mut bind = |value: Value| {
            values.push(value);
            format!("?{}", values.len())
        };
        // `availability`: public, or whichever of my own the search asks for.
        match number("availability").unwrap_or(0) {
            0 => clauses.push("availability=0".to_owned()),
            1 => clauses.push(format!("assignee_id={}", bind(Value::Integer(character)))),
            2 => clauses.push(format!("assignee_id={}", bind(Value::Integer(corporation)))),
            _ => clauses.push("availability<>0".to_owned()),
        }
        match number("contractType") {
            Some(10) | None => clauses.push("type IN (1,2)".to_owned()),
            Some(kind) => clauses.push(format!("type={}", bind(Value::Integer(kind)))),
        }
        if let Some(location) = number("locationID") {
            let place = bind(Value::Integer(location));
            clauses.push(format!("(start_station={place} OR start_system={place} OR start_constellation={place} OR start_region={place})"));
        }
        if let Some(location) = number("endLocationID") {
            let place = bind(Value::Integer(location));
            clauses.push(format!(
                "(end_station={place} OR end_system={place} OR end_region={place})"
            ));
        }
        if let Some(issuer) = number("issuerID") {
            clauses.push(format!("issuer_id={}", bind(Value::Integer(issuer))));
        }
        for (column, low, high) in [
            ("price_minor", "minPrice", "maxPrice"),
            ("reward_minor", "minReward", "maxReward"),
            ("collateral_minor", "minCollateral", "maxCollateral"),
        ] {
            if let Some(minimum) = number(low) {
                clauses.push(format!(
                    "{column}>={}",
                    bind(Value::Integer(minimum.saturating_mul(100)))
                ));
            }
            if let Some(maximum) = number(high) {
                clauses.push(format!(
                    "{column}<={}",
                    bind(Value::Integer(maximum.saturating_mul(100)))
                ));
            }
        }
        if let Some(minimum) = number("minVolume") {
            clauses.push(format!("volume>={}", bind(Value::Integer(minimum))));
        }
        if let Some(maximum) = number("maxVolume") {
            clauses.push(format!("volume<={}", bind(Value::Integer(maximum))));
        }
        if truth("excludeTrade") {
            clauses.push("NOT EXISTS(SELECT 1 FROM player_contract_items w WHERE w.contract_id=c.contract_id AND w.in_crate=0)".to_owned());
        }
        if truth("excludeMultiple") {
            clauses.push("(SELECT COUNT(DISTINCT type_id) FROM player_contract_items w WHERE w.contract_id=c.contract_id)<=1".to_owned());
        }
        if truth("excludeNoBuyout") {
            clauses.push("collateral_minor>0".to_owned());
        }
        if let Some(In::List(classes)) = args.keyword("securityClasses") {
            let wanted: Vec<String> = classes
                .iter()
                .filter_map(In::as_int)
                .map(|class| class.to_string())
                .collect();
            if !wanted.is_empty() {
                // Target `securityClasses`: 0 null, 1 low, 2 high.
                let bands = wanted
                    .iter()
                    .map(|class| match class.as_str() {
                        "2" => "s.security>=0.45",
                        "1" => "(s.security>0.0 AND s.security<0.45)",
                        _ => "s.security<=0.0",
                    })
                    .collect::<Vec<_>>()
                    .join(" OR ");
                clauses.push(format!(
                    "EXISTS(SELECT 1 FROM static_cache_1400011 s WHERE s.solarSystemID=c.start_system AND ({bands}))"
                ));
            }
        }
        let mut item_tests = Vec::new();
        match args.keyword("itemTypes") {
            Some(In::List(types)) => {
                let wanted: Vec<String> = types
                    .iter()
                    .filter_map(In::as_int)
                    .map(|id| id.to_string())
                    .collect();
                if !wanted.is_empty() {
                    item_tests.push(format!("w.type_id IN ({})", wanted.join(",")));
                }
            }
            Some(In::Dict(types)) => {
                let wanted: Vec<String> = types
                    .iter()
                    .filter_map(|(key, _)| key.as_int())
                    .map(|id| id.to_string())
                    .collect();
                if !wanted.is_empty() {
                    item_tests.push(format!("w.type_id IN ({})", wanted.join(",")));
                }
            }
            _ => {}
        }
        if let Some(name) = args.keyword("itemTypeName").and_then(In::as_text) {
            item_tests.push(format!(
                "t.typeName LIKE {}",
                bind(Value::Text(format!("%{name}%")))
            ));
        }
        if let Some(group) = number("itemGroupID") {
            item_tests.push(format!("t.groupID={}", bind(Value::Integer(group))));
        }
        if let Some(category) = number("itemCategoryID") {
            item_tests.push(format!("g.categoryID={}", bind(Value::Integer(category))));
        }
        if let Some(hint) = number("searchHint").filter(|v| matches!(v, 1 | 2)) {
            item_tests.push(format!(
                "g.categoryID=9 AND w.singleton{}2",
                if hint == 2 { "=" } else { "<>" }
            ));
        }
        if !item_tests.is_empty() {
            clauses.push(format!(
                "EXISTS(SELECT 1 FROM player_contract_items w JOIN static_cache_600004 t ON t.typeID=w.type_id
                 JOIN static_cache_600002 g ON g.groupID=t.groupID WHERE w.contract_id=c.contract_id AND w.in_crate=1 AND {})",
                item_tests.join(" AND ")
            ));
        }
        let order = match number("sortBy").unwrap_or(0) {
            1 => "price_minor",
            2 => "date_expired",
            3 => "start_station",
            4 => "start_system",
            5 => "start_region",
            6 => "start_constellation",
            7 => "type",
            8 => "reward_minor",
            9 => "collateral_minor",
            10 => "volume",
            11 => "assignee_id",
            _ => "contract_id",
        };
        let direction = if number("sortDir").unwrap_or(0) == 0 {
            "ASC"
        } else {
            "DESC"
        };
        let start = number("startNum").unwrap_or(0).clamp(0, MAX_SEARCH);
        let filter = clauses.join(" AND ");
        let count = self
            .storage
            .read_built(format!("SELECT COUNT(*) FROM (SELECT 1 FROM player_contracts c WHERE {filter} LIMIT {MAX_SEARCH})"), values.clone())?;
        let found = self.storage.read_built(
            format!("SELECT {FIELDS} FROM player_contracts c WHERE {filter} ORDER BY {order} {direction} LIMIT {PAGE} OFFSET {start}"),
            values,
        )?;
        let mut contracts = Vec::with_capacity(found.len());
        for row in &found {
            let contract = int_of(&row[0]);
            let (items, bids) = self.bundle_parts(contract)?;
            let bid_count = self
                .storage
                .read_rows(q::CONTRACT_BIDS, sql([contract]))?
                .len() as i64;
            let cells: Vec<Cell> = row.iter().cloned().map(wire::cell).collect();
            contracts.push(Out::KeyVal(vec![
                ("contract", wire::row(CONTRACT_COLUMNS, cells)),
                ("items", items),
                ("bids", bids),
                ("numBids", bid_count.into()),
            ]));
        }
        answer(Out::KeyVal(vec![
            ("contracts", Out::List(contracts)),
            (
                "numFound",
                count.first().map_or(0, |row| int_of(&row[0])).into(),
            ),
            ("searchTime", 0_i64.into()),
            ("maxResults", MAX_SEARCH.into()),
        ]))
    }
}
impl DockedService for ContractDomain {
    fn serve(&self, call: &mut Call<'_>) -> Result<Answer> {
        match self.serve_inner(call) {
            Ok(answer) => Ok(answer),
            Err(error) => refusal(error),
        }
    }
}

/// `trademgr` and the session object it hands each side (00323, 00787).
/// Target const.billType*: a pilot can only owe a market fine; a corporation any of them.
const PILOT_BILL_TYPES: &[i64] = &[1];
const CORPORATION_BILL_TYPES: &[i64] = &[1, 2, 3, 4, 5, 6];
/// Target const.typeTradeSession.
const TYPE_TRADE_SESSION: u64 = 53;
pub(crate) struct TradeDomain {
    pub(crate) storage: Storage,
    pub(crate) descriptor: Arc<InventoryDescriptorService>,
    pub(crate) types: Arc<InventoryTypeCatalog>,
}
impl TradeDomain {
    fn offer_changed(&self, call: &mut Call<'_>, change: &OfferChange) -> Result<()> {
        let events = move_events(
            &change.receipt,
            &self.descriptor,
            &self.types,
            call.limits(),
        )?;
        for event in events {
            call.publish(
                change.traders.iter().map(|who| *who as u64).collect(),
                event,
            );
        }
        Ok(())
    }
    fn serve_inner(&self, call: &mut Call<'_>) -> Result<Answer> {
        let character = call.character() as i64;
        let container = call.key;
        let args = call.args.clone();
        let method = call.method.to_owned();
        match method.as_str() {
            "InitiateTrade" => {
                let other = args.id(0)?;
                if !call.is_online(other) {
                    return crate::rpc::refuse(UserErrorCode::Named("TradeCancel"));
                }
                let station = call.profile.docked_station()?;
                let new = self
                    .storage
                    .begin_trade(character, other as i64, station as i64)?;
                let moniker = Out::Moniker {
                    service: "trademgr",
                    node: call.node(),
                    key: new,
                };
                call.notify(
                    "OnTrade",
                    vec!["Initiate".into(), character.into(), moniker.clone()],
                    [other],
                );
                answer(moniker)
            }
            "List" => {
                let view = self.storage.trade_view(character, container)?;
                answer(Out::KeyVal(vec![
                    ("tradeContainerID", view.container.into()),
                    (
                        "traders",
                        Out::List(view.traders.iter().map(|who| Out::Int(*who)).collect()),
                    ),
                    (
                        "items",
                        Out::Prepared(Arc::new(self.descriptor.rowset(
                            &self.types,
                            &view.items,
                            call.limits(),
                        )?)),
                    ),
                ]))
            }
            // An offer window treats the session as an inventory (00804:259, 665).
            "GetItemID" => answer(container.into()),
            "GetItem" => {
                let item = crucysian_storage::inventory::InventoryItem {
                    item: crucysian_storage::Item {
                        id: container as u64,
                        type_id: TYPE_TRADE_SESSION,
                        owner_id: character as u64,
                        location_id: call.profile.docked_station()?,
                        quantity: 1,
                    },
                    flag_id: 0,
                    encoded_singleton: 1,
                };
                answer(Out::Prepared(Arc::new(self.descriptor.item(&self.types, &item, call.limits())?)))
            }
            "IsCEOTrade" => answer(Out::Bool(false)),
            "GetStationIDs" => answer(Out::List(Vec::new())),
            "RemoveStationID" => none(),
            "Abort" => {
                let change = self.storage.trade_abort(character, container)?;
                self.offer_changed(call, &change)?;
                call.notify(
                    "OnTrade",
                    vec!["Cancel".into(), container.into()],
                    change.traders.iter().map(|who| *who as u64),
                );
                none()
            }
            "OfferMoney" => {
                let minor = args
                    .get(0)
                    .ok_or_else(|| anyhow::anyhow!("trade amount missing"))?
                    .isk_minor()?;
                let (traders, money) = self.storage.trade_money(character, container, minor)?;
                call.notify(
                    "OnTrade",
                    vec![
                        "MoneyOffer".into(),
                        container.into(),
                        Out::List(
                            money
                                .iter()
                                .map(|side| Out::Float(*side as f64 / 100.0))
                                .collect(),
                        ),
                    ],
                    traders.iter().map(|who| *who as u64),
                );
                none()
            }
            "Add" | "MultiAdd" => {
                let items: Vec<(i64, Option<i64>)> = if method == "Add" {
                    let quantity = args.keyword("qty").and_then(In::as_int).or(args.opt_int(2));
                    vec![(args.int(0)?, quantity)]
                } else {
                    args.ids(0)?
                        .into_iter()
                        .map(|id| (id as i64, None))
                        .collect()
                };
                let ship = call.profile.ship_item_id as i64;
                let change =
                    self.storage
                        .trade_add(character, container, items, args.int(1)?, ship)?;
                self.offer_changed(call, &change)?;
                call.notify(
                    "OnTrade",
                    vec![
                        "StateToggle".into(),
                        container.into(),
                        Out::List(vec![Out::Bool(false), Out::Bool(false)]),
                    ],
                    change.traders.iter().map(|who| *who as u64),
                );
                none()
            }
            "ToggleAccept" => {
                let force = args.truth(1)
                    || args
                        .keyword("forceTrade")
                        .is_some_and(|v| v.as_int().unwrap_or(0) != 0);
                let settled = self.storage.trade_toggle(
                    character,
                    container,
                    args.truth(0),
                    force,
                    now()?,
                )?;
                let traders: Vec<u64> = settled.traders.iter().map(|who| *who as u64).collect();
                call.notify(
                    "OnTrade",
                    vec![
                        "StateToggle".into(),
                        container.into(),
                        Out::List(settled.accept.iter().map(|side| Out::Bool(*side)).collect()),
                    ],
                    traders.clone(),
                );
                if settled.completed {
                    for (who, balance) in &settled.balances {
                        call.notify(
                            "OnAccountChange",
                            vec![
                                "cash".into(),
                                (*who).into(),
                                (*balance as f64 / 100.0).into(),
                            ],
                            [*who as u64],
                        );
                    }
                    let events = move_events(
                        &settled.receipt,
                        &self.descriptor,
                        &self.types,
                        call.limits(),
                    )?;
                    for event in events {
                        call.publish(traders.clone(), event);
                    }
                    call.notify(
                        "OnTrade",
                        vec!["TradeComplete".into(), container.into()],
                        traders,
                    );
                }
                none()
            }
            _ => unavailable(),
        }
    }
}
impl DockedService for TradeDomain {
    fn serve(&self, call: &mut Call<'_>) -> Result<Answer> {
        match self.serve_inner(call) {
            Ok(answer) => Ok(answer),
            Err(error) => refusal(error),
        }
    }
}

/// `billMgr` (00105). Corporate bills need an accountant, as the client also checks.
pub(crate) struct BillDomain {
    pub(crate) storage: Storage,
    pub(crate) maintenance_wake: Arc<tokio::sync::Notify>,
}
const ROLE_BILL_READERS: i64 = crucysian_storage::player_corporations::ROLE_DIRECTOR
    | crucysian_storage::player_corporations::ROLE_ACCOUNTANT
    | crucysian_storage::player_corporations::ROLE_JUNIOR_ACCOUNTANT;
impl BillDomain {
    fn may_see_corporate(&self, character: u64) -> Result<bool> {
        let facts = self.storage.corporation_session_facts(character)?;
        Ok(facts.roles.roles as i64 & ROLE_BILL_READERS != 0)
    }
    fn serve_inner(&self, call: &mut Call<'_>) -> Result<Answer> {
        let character = call.character() as i64;
        let corporation = call.corporation() as i64;
        let args = call.args.clone();
        let method = call.method.to_owned();
        match method.as_str() {
            "CharGetBills" => {
                let found = self.storage.read_rows(bq::BILLS_OWED, sql([character]))?;
                answer(rows(BILL_COLUMNS, sql_cells(found)))
            }
            "CharGetBillsReceivable" => {
                let found = self
                    .storage
                    .read_rows(bq::BILLS_RECEIVABLE, sql([character]))?;
                answer(rows(BILL_COLUMNS, sql_cells(found)))
            }
            "GetCorporationBills" | "GetCorporationBillsReceivable" => {
                if !self.may_see_corporate(call.character())? {
                    return answer(rows(BILL_COLUMNS, Vec::new()));
                }
                let statement = if method == "GetCorporationBills" {
                    bq::BILLS_OWED
                } else {
                    bq::BILLS_RECEIVABLE
                };
                let found = self.storage.read_rows(statement, sql([corporation]))?;
                answer(rows(BILL_COLUMNS, sql_cells(found)))
            }
            "CharPayBill" => {
                let paid = self
                    .storage
                    .pay_character_bill(character, args.int(0)?, now()?)?;
                call.notify(
                    "OnAccountChange",
                    vec![
                        "cash".into(),
                        character.into(),
                        (paid.debtor_after as f64 / 100.0).into(),
                    ],
                    [character as u64],
                );
                none()
            }
            "PayCorporationBill" => {
                if !self.may_see_corporate(call.character())? {
                    return crate::rpc::refuse(UserErrorCode::Named("CrpAccessDenied"));
                }
                let key = args.opt_int(1).unwrap_or(MASTER_ACCOUNT_KEY);
                let name = cash_balance_name(key)
                    .ok_or_else(|| anyhow::anyhow!("bill paid from non-cash key {key}"))?;
                let paid = self.storage.pay_corporation_bill(
                    character,
                    corporation,
                    corporation,
                    args.int(0)?,
                    key,
                    now()?,
                )?;
                call.notify(
                    "OnAccountChange",
                    vec![
                        name.into(),
                        corporation.into(),
                        (paid.debtor_after as f64 / 100.0).into(),
                    ],
                    audience(&self.storage, corporation)?,
                );
                none()
            }
            "GetAutomaticPaySettings" => {
                // The window draws one checkbox per bill type listed here (00105:1326), so
                // each type an owner can owe is present whether it is switched on or not.
                let mut owners = Vec::new();
                let player_corporation = crucysian_domain::ids::is_player_corporation(corporation);
                let mut askers: Vec<(i64, &[i64])> = vec![(character, PILOT_BILL_TYPES)];
                if player_corporation {
                    askers.push((corporation, CORPORATION_BILL_TYPES));
                }
                for (owner, kinds) in askers {
                    let found = self.storage.read_rows(bq::AUTOPAY, sql([owner]))?;
                    let stored = |setting: i64| {
                        found.iter().find(|row| int_of(&row[0]) == setting).map(|row| int_of(&row[1]))
                    };
                    let mut entries: Vec<(Out, Out)> = kinds
                        .iter()
                        .map(|kind| (Out::Int(*kind), Out::Bool(stored(*kind).unwrap_or(0) != 0)))
                        .collect();
                    if let Some(division) = stored(bills::AUTOPAY_DIVISION) {
                        entries.push((Out::from("divisionID"), Out::Int(division)));
                    }
                    owners.push((Out::Int(owner), Out::Dict(entries)));
                }
                answer(Out::Dict(owners))
            }
            "SendAutomaticPaySettings" => {
                if let Some(In::Dict(owners)) = args.get(0) {
                    for (owner, settings) in owners {
                        let Some(owner) = owner
                            .as_int()
                            .filter(|owner| [character, corporation].contains(owner))
                        else {
                            continue;
                        };
                        let In::Dict(entries) = settings else {
                            continue;
                        };
                        let parsed = entries
                            .iter()
                            .filter_map(|(key, value)| match (key.as_text(), key.as_int()) {
                                (Some("divisionID"), _) => {
                                    Some((bills::AUTOPAY_DIVISION, value.as_int()?))
                                }
                                (_, Some(bill_type)) => Some((bill_type, value.as_int()?)),
                                _ => None,
                            })
                            .collect();
                        self.storage.set_autopay(character, owner, parsed)?;
                        self.maintenance_wake.notify_one();
                    }
                }
                none()
            }
            _ => unavailable(),
        }
    }
}
impl DockedService for BillDomain {
    fn serve(&self, call: &mut Call<'_>) -> Result<Answer> {
        match self.serve_inner(call) {
            Ok(answer) => Ok(answer),
            Err(error) => refusal(error),
        }
    }
}

/// `trademgr` reached either way: a remote `InitiateTrade`, or the session's moniker.
pub(crate) struct TradeRegistry(pub(crate) Arc<crate::rpc::Docked<TradeDomain>>);
impl crate::service_registry::ServiceHandler for TradeRegistry {
    fn call<'a>(
        &'a self,
        _: &'a crate::login::LoginSession,
        _: &'a crucysian_protocol::rpc::ServiceRequest,
    ) -> crate::service_registry::HandlerFuture<'a> {
        Box::pin(async { anyhow::bail!("trade manager answers through the reply lifecycle") })
    }
    fn call_reply<'a>(
        &'a self,
        session: &'a crate::login::LoginSession,
        request: &'a crucysian_protocol::rpc::ServiceRequest,
    ) -> crate::service_registry::ReplyFuture<'a> {
        Box::pin(async move {
            let graph = request.graph();
            let name = crate::bulk_service::ascii(graph, request.method(), self.0.strings())?;
            if matches!(name, b"MachoResolveObject" | b"MachoBindObject") {
                return self
                    .0
                    .moniker(
                        session,
                        request,
                        crate::bindings::BoundServiceKind::Trade,
                        |key| {
                            key.as_int()
                                .ok_or_else(|| anyhow::anyhow!("trade moniker key"))
                        },
                    )
                    .await;
            }
            let name = String::from_utf8_lossy(name).into_owned();
            let args = wire::Args::read(graph, request.args(), request.kwargs(), self.0.strings())?;
            self.0.run(session, name, args, 0).await
        })
    }
}
impl crate::bindings::BoundService for TradeRegistry {
    fn call_bound<'a>(
        &'a self,
        session: &'a crate::login::LoginSession,
        binding: &'a crate::bindings::SessionBinding,
        request: &'a crucysian_protocol::rpc::ObjectRequest,
    ) -> crate::service_registry::ReplyFuture<'a> {
        self.0.call_bound(session, binding, request)
    }
}

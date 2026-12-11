//! The small docked methods that have no domain of their own. Each answer is the shape
//! the client reads. Features that only exist with space or sovereignty answer empty, and
//! the client renders that as nothing to show.
use crate::{
    row,
    rpc::{Answer, Call, DockedService, unavailable},
    wire::{Args, Cell, Columns, In, Kind, Out, rows, sql_cells},
};
use anyhow::Result;
use crucysian_domain::{clock::filetime_now, ids};
use crucysian_protocol::exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode};
use crucysian_storage::{
    CharacterStateSnapshot, Error, Storage,
    alliances::queries as alliance_q,
    misc_records::{self as records, NewBookmark, PetitionDraft, queries as q},
};
use crate::space::SpaceService;
use rusqlite::types::Value;
use std::sync::{Arc, OnceLock, Weak};

use Kind::{Float, Int, Text, Time};

/// Which service asks for which method. `native_host` adds these to the service's own
/// registration, or makes one when the service has nothing else yet.
pub(crate) const SERVICES: &[(&str, &[&str])] = &[
    ("LPSvc", &["ExchangeConcordLP"]),
    ("LSC", &["SetChannelLanguageRestriction", "VoiceStatus"]),
    ("agentMgr", &["GetMyEpicJournalDetails"]),
    (
        "authentication",
        &["AccruedTime", "AmUnderage", "SetLanguageID"],
    ),
    ("calendarMgr", &["GetResponsesToEvent"]),
    ("charMgr", &["GetImageServerLink", "GetPrivateInfo"]),
    ("charUnboundMgr", &["GetCharacterInfo"]),
    ("clientStatLogger", &["LogString"]),
    (
        "config",
        &[
            "GetCelestialStatistic",
            "GetMapConnections",
            "GetMapLandmarks",
            "GetMapOffices",
            "SetMapLandmarks",
        ],
    ),
    (
        "devIndexManager",
        &["GetAllDevelopmentIndices", "GetDevelopmentIndicesForSystem"],
    ),
    ("dungeonExplorationMgr", &["GetMyEscalatingPathDetails"]),
    ("epicArcStatus", &["AgentHasEpicMissionsForCharacter"]),
    (
        "facWarMgr",
        &[
            "CheckForRankChange",
            "GetFactionalWarStatus",
            "JoinFactionAsAlliance",
            "JoinFactionAsCorporation",
            "LeaveFactionAsAlliance",
            "LeaveFactionAsCorporation",
            "RefreshCorps",
            "WithdrawJoinFactionAsAlliance",
            "WithdrawJoinFactionAsCorporation",
            "WithdrawLeaveFactionAsAlliance",
            "WithdrawLeaveFactionAsCorporation",
        ],
    ),
    ("infoGatheringMgr", &["LogInfoEventsFromClient"]),
    ("machoNet", &["GetClusterSessionStatistics"]),
    (
        "map",
        &[
            "GetAllianceBeacons",
            "GetAllianceJumpBridges",
            "GetBeaconCount",
            "GetCurrentSovData",
            "GetDeadspaceAgentsMap",
            "GetDeadspaceComplexMap",
            "GetIncursionGlobalReport",
            "GetLinkableJumpArrays",
            "GetMyExtraMapInfo",
            "GetMyExtraMapInfoAgents",
            "GetRecentSovActivity",
            "GetSolarSystemVisits",
            "GetStationCount",
            "GetSystemsInIncursions",
            "GetSystemsInIncursionsGM",
            "GetVictoryPoints",
        ],
    ),
    ("onlineStatus", &["GetOnlineStatus"]),
    (
        "petitioner",
        &[
            "AddPetitionRating",
            "CancelPetition",
            "ClaimPetition",
            "ClosePetition",
            "CreatePetition",
            "DeletePetition",
            "EscalatePetition",
            "GetCategories",
            "GetCategoryHierarchicalInfo",
            "GetCategoryProperties",
            "GetClaimedPetitions",
            "GetClientPickerInfo",
            "GetEvents",
            "GetLog",
            "GetMyPetitionsEx",
            "GetPetitionMessages",
            "GetPetitionQueue",
            "GetQueues",
            "GetUnreadMessages",
            "GetUserCatalogCountry",
            "MarkAsRead",
            "MayPetition",
            "PetitioneeChat",
            "PetitionerChat",
            "PropertyPopulationInfo",
            "UnClaimPetition",
            "UpdatePetitionRating",
        ],
    ),
    ("planetMgr", &["GetMyLaunchesDetails", "GetPlanetsForChar"]),
    (
        "rewardMgr",
        &[
            "GetDelayedRewardsByGroupIDs",
            "GetRewardData",
            "GetRewardLPLogs",
        ],
    ),
    (
        "standing2",
        &["GetCorpStandings", "GetStandingCompositions"],
    ),
    (
        "stationSvc",
        &[
            "GetAllianceSystems",
            "GetStationsByRegion",
            "GetSystemsForAlliance",
        ],
    ),
    (
        "userSvc",
        &[
            "ClaimRedeemTokens",
            "ConvertETCToPilotLicence",
            "ReportBot",
            "ReportISKSpammer",
            "ReverseRedeem",
        ],
    ),
    ("voiceMgr", &["CreateAccount", "GetPassword"]),
];

const SOV_COLUMNS: Columns = &[
    ("locationID", Int),
    ("allianceID", Int),
    ("stationCount", Int),
    ("militaryPoints", Int),
    ("industrialPoints", Int),
    ("claimedFor", Int),
];
const AGENT_RANK_COLUMNS: Columns = &[("fromID", Int), ("rank", Float)];
const CELESTIAL_COLUMNS: Columns = &[("celestialID", Int), ("radius", Float)];
const OFFICE_COLUMNS: Columns = &[("stationID", Int), ("corporationID", Int)];
const STANDING_COLUMNS: Columns = &[("fromID", Int), ("standing", Float)];
const COMPOSITION_COLUMNS: Columns = &[("ownerID", Int), ("standing", Float)];
const STATION_COLUMNS: Columns = &[
    ("stationID", Int),
    ("stationName", Text),
    ("x", Float),
    ("y", Float),
    ("z", Float),
];
const PRIVATE_COLUMNS: Columns = &[
    ("characterID", Int),
    ("gender", Int),
    ("raceID", Int),
    ("bloodlineID", Int),
    ("createDateTime", Time),
];
const CHARACTER_COLUMNS: Columns = &[("characterID", Int), ("characterName", Text)];
const PETITION_COLUMNS: Columns = &[
    ("petitionID", Int),
    ("petitionerID", Int),
    ("categoryID", Int),
    ("createDate", Time),
    ("touchDate", Time),
    ("subject", Text),
    ("petition", Text),
    ("claimed", Int),
    ("updated", Int),
    ("closed", Int),
    ("deleted", Int),
    ("responseTimeRating", Int),
    ("helpfulnessRating", Int),
    ("attitudeRating", Int),
    ("ratingDateTime", Time),
    ("email", Text),
    ("escalatesTo", Int),
    ("rateable", Int),
];
const PETITION_CATEGORY_COLUMNS: Columns = &[("categoryID", Int), ("displayName", Text)];
const PETITION_PROPERTY_COLUMNS: Columns = &[
    ("propertyID", Int),
    ("propertyName", Text),
    ("required", Int),
    ("descriptionID", Int),
    ("inputType", Text),
    ("inputInfo", Text),
];
const PETITION_MESSAGE_COLUMNS: Columns = &[
    ("senderID", Int),
    ("text", Text),
    ("messageID", Int),
    ("sentDate", Time),
    ("comment", Int),
];
const PETITION_UNREAD_COLUMNS: Columns = &[("petitionID", Int), ("text", Text), ("messageID", Int)];
const PETITION_LOG_COLUMNS: Columns = &[
    ("logDateTime", Time),
    ("characterID", Int),
    ("userName", Text),
    ("eventID", Int),
];
const PETITION_EVENT_COLUMNS: Columns = &[("eventID", Int), ("eventText", Text)];
const PETITION_QUEUE_COLUMNS: Columns = &[("queueID", Int), ("queueName", Text)];
const RESPONSE_COLUMNS: Columns = &[("status", Int), ("characterID", Int)];
const CONCORD: i64 = 1_000_125;
/// The four militia factions, which the star map asks about unconditionally (00350:1917).
const WAR_FACTIONS: [i64; 4] = [500_001, 500_002, 500_003, 500_004];
/// One queue is enough for a server whose only GMs are its developers.
const PETITION_QUEUE: i64 = 1;
/// Petition categories are server data the client does not carry. These names are ours.
const PETITION_PARENT: i64 = 1;
const PETITION_CATEGORIES: [(i64, &str, &str); 5] = [
    (
        10,
        "Stuck or lost",
        "You, your ship or your items are somewhere they should not be.",
    ),
    (
        11,
        "Bug report",
        "Something in the game is not working as it should.",
    ),
    (
        12,
        "Exploit or cheating",
        "Another player may be breaking the rules.",
    ),
    (13, "Harassment", "Another player is abusing you."),
    (
        14,
        "Everything else",
        "Anything that fits none of the others.",
    ),
];

pub(crate) struct MiscDomain {
    pub(crate) storage: Storage,
    pub(crate) image_server_url: String,
}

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
fn empty_list() -> Result<Answer> {
    Ok(Answer::Value(Out::List(Vec::new())))
}
fn empty_dict() -> Result<Answer> {
    Ok(Answer::Value(Out::Dict(Vec::new())))
}
fn none() -> Result<Answer> {
    Ok(Answer::Value(Out::None))
}
fn answer(out: Out) -> Result<Answer> {
    Ok(Answer::Value(out))
}
fn refusal(error: anyhow::Error) -> Result<Answer> {
    match error.downcast_ref::<Error>() {
        Some(Error::Refused(code)) => Ok(Answer::User(UserError::new(
            UserErrorCode::Named(code),
            UserErrorArgs::None,
        )?)),
        Some(Error::NotFound | Error::Invalid(_)) => Ok(Answer::Public(PublicError::BadRequest)),
        _ => Err(error),
    }
}

impl MiscDomain {
    fn serve_inner(&self, call: &mut Call<'_>) -> Result<Answer> {
        let character = call.character() as i64;
        let args = call.args.clone();
        let method = call.method.to_owned();
        match method.as_str() {
            // Maps of things that only exist in space or under sovereignty.
            "GetAllianceBeacons"
            | "GetAllianceJumpBridges"
            | "GetIncursionGlobalReport"
            | "GetLinkableJumpArrays"
            | "GetRecentSovActivity"
            | "GetSolarSystemVisits"
            | "GetAllDevelopmentIndices"
            | "GetAllianceSystems"
            | "GetSystemsForAlliance"
            | "GetMyEpicJournalDetails"
            | "GetMyEscalatingPathDetails"
            | "GetMyLaunchesDetails"
            | "GetPlanetsForChar"
            | "GetRewardLPLogs"
            | "GetMapLandmarks"
            | "GetMapConnections"
            // (solarSystemID, sceneType) pairs (00616:984). No incursion is running.
            | "GetSystemsInIncursions"
            | "GetSystemsInIncursionsGM" => empty_list(),
            "GetBeaconCount" | "GetDevelopmentIndicesForSystem" | "GetDelayedRewardsByGroupIDs" => {
                empty_dict()
            }
            "GetDeadspaceAgentsMap" | "GetDeadspaceComplexMap" | "GetMyExtraMapInfo" => none(),
            "GetMyExtraMapInfoAgents" => answer(rows(AGENT_RANK_COLUMNS, Vec::new())),
            "GetCurrentSovData" => {
                let found = match args.opt_int(0) {
                    None => self.storage.read_rows(q::ALL_REGIONS, Vec::new())?,
                    Some(id) if (20_000_000..30_000_000).contains(&id) => self
                        .storage
                        .read_rows(q::SYSTEMS_OF_CONSTELLATION, sql([id]))?,
                    Some(id) => self
                        .storage
                        .read_rows(q::CONSTELLATIONS_OF_REGION, sql([id]))?,
                };
                let lines = found
                    .iter()
                    .map(|row| {
                        row![
                            int_of(&row[0]),
                            None::<i64>,
                            int_of(&row[1]),
                            0_i64,
                            0_i64,
                            0_i64
                        ]
                    })
                    .collect();
                answer(rows(SOV_COLUMNS, lines))
            }
            "GetStationCount" => {
                let found = self.storage.read_rows(q::STATION_COUNTS, Vec::new())?;
                answer(Out::List(
                    found
                        .iter()
                        .map(|row| Out::Tuple(vec![int_of(&row[0]).into(), int_of(&row[1]).into()]))
                        .collect(),
                ))
            }
            "GetVictoryPoints" => answer(Out::Dict(
                WAR_FACTIONS
                    .iter()
                    .map(|faction| {
                        (
                            Out::Int(*faction),
                            Out::Dict(vec![
                                ("attacking".into(), Out::List(Vec::new())),
                                ("defending".into(), Out::List(Vec::new())),
                            ]),
                        )
                    })
                    .collect(),
            )),
            // Reads of static and owned facts.
            "GetCelestialStatistic" => {
                let found = self.storage.read_rows(
                    "SELECT celestialID,radius FROM static_celestials WHERE celestialID=?1",
                    sql([args.int(0)?]),
                )?;
                answer(rows(CELESTIAL_COLUMNS, sql_cells(found)))
            }
            "GetMapOffices" => {
                let found = self
                    .storage
                    .read_rows(q::MAP_OFFICES, sql([args.int(0)?]))?;
                answer(rows(OFFICE_COLUMNS, sql_cells(found)))
            }
            "SetMapLandmarks"
            | "SetChannelLanguageRestriction"
            | "VoiceStatus"
            | "SetLanguageID"
            | "LogString"
            | "ReportBot"
            | "ReportISKSpammer"
            | "ClaimRedeemTokens"
            | "ReverseRedeem"
            | "ConvertETCToPilotLicence" => none(),
            "GetCorpStandings" => {
                let cutoff = now()? - 7 * (crucysian_domain::clock::FILETIME_DAY as i64);
                let found = self.storage.read_rows("SELECT s.from_id,AVG(s.standing) FROM character_npc_standings s JOIN current_corporation_memberships m USING(character_id) WHERE m.corporation_id=?1 AND m.start_filetime<=?2 GROUP BY s.from_id ORDER BY s.from_id", sql([call.corporation() as i64,cutoff]))?;
                answer(rows(STANDING_COLUMNS, sql_cells(found)))
            }
            "GetStandingCompositions" => {
                let (source, target) = (args.int(0)?, args.int(1)?);
                let cutoff = now()? - 7 * (crucysian_domain::clock::FILETIME_DAY as i64);
                let found = self.storage.read_rows("SELECT s.character_id,s.standing FROM character_npc_standings s JOIN current_corporation_memberships m USING(character_id) WHERE s.from_id=?1 AND m.corporation_id=?2 AND m.start_filetime<=?3 ORDER BY s.character_id", sql([source,target,cutoff]))?;
                let mut cells = sql_cells(found);
                if !cells.is_empty() {
                    let total: f64 = cells
                        .iter()
                        .filter_map(|r| match r.get(1) {
                            Some(Cell::Float(v)) => Some(*v),
                            _ => None,
                        })
                        .sum();
                    cells.insert(
                        0,
                        vec![Cell::Int(source), Cell::Float(total / cells.len() as f64)],
                    );
                }
                answer(rows(COMPOSITION_COLUMNS, cells))
            }
            "GetStationsByRegion" => {
                let found = self
                    .storage
                    .read_rows(q::STATIONS_IN_REGION, sql([args.int(0)?]))?;
                answer(rows(STATION_COLUMNS, sql_cells(found)))
            }
            "GetPrivateInfo" => {
                let found = self
                    .storage
                    .read_rows(q::PRIVATE_INFO, sql([args.int(0)?]))?;
                match sql_cells(found).into_iter().next() {
                    Some(cells) => answer(crate::wire::row(PRIVATE_COLUMNS, cells)),
                    None => unavailable(),
                }
            }
            "GetImageServerLink" => answer(Out::from(self.image_server_url.as_str())),
            "GetCharacterInfo" => {
                let found = self
                    .storage
                    .read_rows(q::ACCOUNT_CHARACTERS, sql([call.account() as i64]))?;
                answer(rows(CHARACTER_COLUMNS, sql_cells(found)))
            }
            "AccruedTime" => answer(Out::Int(0)),
            "AmUnderage" | "AgentHasEpicMissionsForCharacter" | "CreateAccount" => {
                answer(Out::Bool(false))
            }
            "GetPassword" => answer(Out::from("")),
            "GetResponsesToEvent" => answer(rows(RESPONSE_COLUMNS, Vec::new())),
            "GetOnlineStatus" => answer(Out::Bool(call.is_online(args.id(0)?))),
            "GetClusterSessionStatistics" => answer(Out::Tuple(vec![
                Out::Dict(Vec::new()),
                Out::Dict(Vec::new()),
                Out::Int(1),
            ])),
            "LogInfoEventsFromClient" => {
                // Every event type is accepted; zero tells the client to keep reporting.
                let statuses = match args.get(0) {
                    Some(In::Dict(pairs)) => pairs
                        .iter()
                        .filter_map(|(key, _)| key.as_int())
                        .map(|key| (Out::Int(key), Out::Int(0)))
                        .collect(),
                    _ => Vec::new(),
                };
                answer(Out::Dict(statuses))
            }
            "GetRewardData" => answer(Out::KeyVal(vec![
                ("immediateRewards", Out::Dict(Vec::new())),
                ("delayedRewards", Out::Dict(Vec::new())),
            ])),
            "ExchangeConcordLP" => {
                let (corporation, amount) = (args.int(0)?, args.int(1)?);
                let (_left, _total) = self.storage.exchange_concord_loyalty(
                    character,
                    corporation,
                    amount,
                    CONCORD,
                )?;
                call.notify("OnLPChange", vec![CONCORD.into()], [character as u64]);
                call.notify("OnLPChange", vec![corporation.into()], [character as u64]);
                none()
            }
            // A corporation or alliance in a militia.
            "GetFactionalWarStatus" => {
                let corporation = call.corporation() as i64;
                self.settle_militia(call, corporation)?;
                let enrolled = self
                    .storage
                    .read_rows(alliance_q::MILITIA_ENROLLMENT, sql([corporation]))?;
                let facts = self.storage.corporation_session_facts(call.character())?;
                let faction = facts
                    .war_faction
                    .map_or(Out::None, |id| Out::Int(id as i64));
                answer(match enrolled.first() {
                    Some(row) => Out::KeyVal(vec![
                        ("factionID", int_of(&row[0]).into()),
                        ("startDate", int_of(&row[1]).into()),
                        ("status", int_of(&row[2]).into()),
                    ]),
                    None => Out::KeyVal(vec![
                        ("factionID", faction),
                        ("startDate", Out::None),
                        ("status", Out::None),
                    ]),
                })
            }
            "JoinFactionAsCorporation" | "JoinFactionAsAlliance" => {
                self.storage.join_militia(
                    call.character(),
                    args.int(0)?,
                    method.ends_with("Alliance"),
                    now()? as u64,
                )?;
                none()
            }
            "LeaveFactionAsCorporation" | "LeaveFactionAsAlliance" => {
                self.storage.leave_militia(
                    call.character(),
                    method.ends_with("Alliance"),
                    now()? as u64,
                )?;
                none()
            }
            "WithdrawJoinFactionAsCorporation" | "WithdrawJoinFactionAsAlliance" => {
                self.storage.withdraw_militia(
                    call.character(),
                    true,
                    method.ends_with("Alliance"),
                    now()? as u64,
                )?;
                none()
            }
            "WithdrawLeaveFactionAsCorporation" | "WithdrawLeaveFactionAsAlliance" => {
                self.storage.withdraw_militia(
                    call.character(),
                    false,
                    method.ends_with("Alliance"),
                    now()? as u64,
                )?;
                none()
            }
            // Rank follows standing, and nothing raises militia standing until space.
            "CheckForRankChange" | "RefreshCorps" => none(),
            // Petitions.
            "GetCategories" => answer(rows(
                PETITION_CATEGORY_COLUMNS,
                PETITION_CATEGORIES
                    .iter()
                    .map(|(id, name, _)| row![*id, *name])
                    .collect(),
            )),
            "GetCategoryHierarchicalInfo" => {
                // The language of these English names, as the client's own languageID: it
                // keeps only entries matching GetLanguageID(), which maps MLS 'EN' to
                // 'en-us' (01006:1462, 00686:7).
                const LANGUAGE: &str = "en-us";
                let pair = |name: &str| Out::Tuple(vec![name.into(), LANGUAGE.into()]);
                answer(Out::Tuple(vec![
                    Out::Dict(vec![(Out::Int(PETITION_PARENT), pair("Game support"))]),
                    Out::Dict(vec![(
                        Out::Int(PETITION_PARENT),
                        Out::Dict(
                            PETITION_CATEGORIES
                                .iter()
                                .map(|(id, name, _)| (Out::Int(*id), pair(name)))
                                .collect(),
                        ),
                    )]),
                    Out::Dict(
                        PETITION_CATEGORIES
                            .iter()
                            .map(|(id, _, text)| (Out::Int(*id), (*text).into()))
                            .collect(),
                    ),
                    Out::Dict(Vec::new()),
                ]))
            }
            "GetUserCatalogCountry" => answer(Out::from("")),
            "MayPetition" => answer(Out::Int(1)),
            "GetCategoryProperties" => answer(rows(PETITION_PROPERTY_COLUMNS, Vec::new())),
            "PropertyPopulationInfo" | "GetClientPickerInfo" => empty_list(),
            "CreatePetition" => {
                let at = |index: usize, name: &str| {
                    args.opt_text(index)
                        .or(args.keyword(name).and_then(In::as_text))
                        .map(str::to_owned)
                };
                let draft = PetitionDraft {
                    character,
                    subject: args.text(0)?.to_owned(),
                    petition: args.text(1)?.to_owned(),
                    category: args.int(2)?,
                    chat_log: at(5, "chatLog"),
                    combat_log: at(6, "combatLog"),
                    now: now()?,
                };
                let petition = self.storage.create_petition(draft)?;
                call.notify(
                    "OnNewPetition",
                    vec![petition.into()],
                    self.online_gms(call),
                );
                answer(Out::Bool(true))
            }
            "GetMyPetitionsEx" => {
                let found = self
                    .storage
                    .read_rows(q::PETITION_COLUMNS_MINE, sql([character]))?;
                answer(petition_rows(found))
            }
            "GetPetitionQueue" => {
                let found = self.storage.read_rows(
                    q::PETITIONS_QUEUE,
                    sql([args.opt_int(0).unwrap_or(PETITION_QUEUE)]),
                )?;
                answer(petition_rows(found))
            }
            "GetClaimedPetitions" => {
                let found = self
                    .storage
                    .read_rows(q::PETITIONS_CLAIMED, sql([character]))?;
                answer(petition_rows(found))
            }
            "GetQueues" => answer(rows(
                PETITION_QUEUE_COLUMNS,
                vec![row![PETITION_QUEUE, "All petitions"]],
            )),
            "GetEvents" => answer(rows(
                PETITION_EVENT_COLUMNS,
                vec![
                    row![records::PETITION_CREATED, "Created"],
                    row![records::PETITION_CLAIMED, "Claimed"],
                    row![records::PETITION_UNCLAIMED, "Unclaimed"],
                    row![records::PETITION_ESCALATED, "Escalated"],
                    row![records::PETITION_CLOSED, "Closed"],
                    row![records::PETITION_CANCELLED, "Cancelled"],
                ],
            )),
            "GetLog" => {
                let found = self
                    .storage
                    .read_rows(q::PETITION_LOG, sql([args.int(0)?]))?;
                answer(rows(PETITION_LOG_COLUMNS, sql_cells(found)))
            }
            "GetPetitionMessages" => {
                let found = self
                    .storage
                    .read_rows(q::PETITION_MESSAGES, sql([args.int(0)?]))?;
                answer(rows(PETITION_MESSAGE_COLUMNS, sql_cells(found)))
            }
            "GetUnreadMessages" => {
                let found = self
                    .storage
                    .read_rows(q::PETITION_UNREAD, sql([character]))?;
                answer(rows(PETITION_UNREAD_COLUMNS, sql_cells(found)))
            }
            "MarkAsRead" => {
                self.storage
                    .mark_petition_message_read(character, args.int(0)?, now()?)?;
                none()
            }
            "PetitionerChat" | "PetitioneeChat" => {
                let (petition, text) = (args.int(0)?, args.text(1)?.to_owned());
                let comment = method == "PetitioneeChat" && args.truth(2);
                let (message, petitioner, claimed) = self.storage.add_petition_message(
                    petition,
                    character,
                    text.clone(),
                    comment,
                    now()?,
                )?;
                if !comment {
                    let others = [petitioner, claimed.unwrap_or(petitioner)]
                        .into_iter()
                        .filter(|who| *who != character)
                        .map(|who| who as u64);
                    call.notify(
                        "OnPetitionMessage",
                        vec![
                            petition.into(),
                            character.into(),
                            text.into(),
                            message.into(),
                        ],
                        others,
                    );
                }
                none()
            }
            "CancelPetition" => {
                self.storage.set_petition_state(
                    args.int(0)?,
                    character,
                    records::PETITION_CANCELLED,
                    true,
                    now()?,
                )?;
                none()
            }
            "DeletePetition" => {
                self.storage.delete_petition(args.int(0)?, character)?;
                none()
            }
            "ClaimPetition" => {
                let petition = args.int(0)?;
                let petitioner = self.storage.set_petition_state(
                    petition,
                    character,
                    records::PETITION_CLAIMED,
                    false,
                    now()?,
                )?;
                call.notify(
                    "OnAssignPetition",
                    vec![petition.into(), character.into()],
                    [petitioner as u64],
                );
                answer(Out::Int(1))
            }
            "UnClaimPetition" | "ClosePetition" | "EscalatePetition" => {
                let event = match method.as_str() {
                    "UnClaimPetition" => records::PETITION_UNCLAIMED,
                    "ClosePetition" => records::PETITION_CLOSED,
                    _ => records::PETITION_ESCALATED,
                };
                let petition = args.int(0)?;
                let petitioner =
                    self.storage
                        .set_petition_state(petition, character, event, false, now()?)?;
                if event == records::PETITION_CLOSED {
                    call.notify(
                        "OnClosePetition",
                        vec![petition.into()],
                        [petitioner as u64],
                    );
                }
                none()
            }
            "AddPetitionRating" | "UpdatePetitionRating" => {
                let ratings = [args.int(1)?, args.int(2)?, args.int(3)?];
                let comment = args.opt_text(4).unwrap_or_default().to_owned();
                self.storage
                    .rate_petition(args.int(0)?, character, ratings, comment, now()?)?;
                none()
            }
            _ => unavailable(),
        }
    }
    /// When a corporation's day of notice has passed, its members' sessions change.
    fn settle_militia(&self, call: &mut Call<'_>, corporation: i64) -> Result<()> {
        if let Some(settled) = self.storage.settle_militia(corporation, now()?)? {
            let members = self
                .storage
                .read_rows(q::MEMBERS_OF_CORPORATION, sql([settled.corporation]))?;
            for row in members {
                call.change_context(
                    int_of(&row[0]) as u64,
                    vec![(b"warfactionid", settled.old, settled.new)],
                );
            }
        }
        Ok(())
    }
    /// Who sees a new petition: on this server every development account is a GM.
    fn online_gms(&self, call: &Call<'_>) -> Vec<u64> {
        vec![call.character()]
    }
}
/// Rows for the petition list, with the fields no statement can supply filled in.
fn petition_rows(found: Vec<Vec<Value>>) -> Out {
    let lines = found
        .into_iter()
        .map(|row| {
            let closed = int_of(&row[9]);
            let mut cells: Vec<Cell> = row.into_iter().map(crate::wire::cell).collect();
            // `claimed` is a yes or no to the client, though the record names who.
            if let Cell::Int(_) = cells[7] {
                cells[7] = Cell::Int(1);
            } else {
                cells[7] = Cell::Int(0);
            }
            cells.push(Cell::Text(String::new()));
            cells.push(Cell::Null);
            cells.push(Cell::Int(closed));
            cells
        })
        .collect();
    rows(PETITION_COLUMNS, lines)
}
impl DockedService for MiscDomain {
    fn serve(&self, call: &mut Call<'_>) -> Result<Answer> {
        match self.serve_inner(call) {
            Ok(answer) => Ok(answer),
            Err(error) => refusal(error),
        }
    }
}

/// `bookmark` and `corpBookmarkMgr`: the same records, owned by a pilot or by their
/// corporation. Their replies differ only in shape (00650:36-41).
pub(crate) const BOOKMARK_METHODS: &[&str] = &[
    "GetBookmarks",
    "BookmarkLocation",
    "BookmarkScanResult",
    "DeleteBookmarks",
    "DeleteFolder",
    "CreateFolder",
    "UpdateFolder",
    "MoveBookmarksToFolder",
    "CopyBookmarks",
];
pub(crate) const CORPORATE_BOOKMARK_METHODS: &[&str] = &[
    "GetBookmarks",
    "DeleteBookmarks",
    "DeleteFolder",
    "CreateFolder",
    "UpdateFolder",
    "MoveBookmarksToFolder",
    "CopyBookmarks",
    "UpdateBookmark",
    "UpdatePlayerBookmark",
    "MoveFoldersToDB",
];
const ROLE_CHAT_MANAGER: i64 = crucysian_storage::player_corporations::ROLE_CHAT_MANAGER;
const BOOKMARK_MOVE_COLUMNS: Columns = &[("bookmarkID", Int), ("folderID", Int)];
const BOOKMARK_ID_COLUMNS: Columns = &[("bookmarkID", Int)];

/// `const.typeSolarSystem`.
const TYPE_SOLAR_SYSTEM: i64 = 5;
pub(crate) struct BookmarkDomain {
    pub(crate) storage: Storage,
    pub(crate) corporate: bool,
    /// Where a pilot in space is, once space is installed.
    pub(crate) space: Arc<OnceLock<Weak<SpaceService>>>,
}
fn bookmark_row(row: &[Value]) -> Out {
    let int = |at: usize| int_of(&row[at]);
    let optional = |at: usize| match &row[at] {
        Value::Null => Out::None,
        value => Out::Int(int_of(value)),
    };
    let real = |at: usize| match &row[at] {
        Value::Real(value) => Out::Float(*value),
        value => Out::Float(int_of(value) as f64),
    };
    let text = |at: usize| match &row[at] {
        Value::Text(value) => Out::Text(value.clone()),
        _ => Out::Text(String::new()),
    };
    Out::KeyVal(vec![
        ("bookmarkID", int(0).into()),
        ("ownerID", int(1).into()),
        ("itemID", optional(2)),
        ("typeID", int(3).into()),
        ("flag", Out::None),
        ("memo", text(4)),
        ("created", int(5).into()),
        ("x", real(6)),
        ("y", real(7)),
        ("z", real(8)),
        ("locationID", int(9).into()),
        ("note", text(10)),
        ("folderID", optional(11)),
        ("creatorID", int(12).into()),
    ])
}
fn folder_row(row: &[Value]) -> Out {
    let name = match &row[2] {
        Value::Text(value) => value.clone(),
        _ => String::new(),
    };
    Out::KeyVal(vec![
        ("folderID", int_of(&row[0]).into()),
        ("ownerID", int_of(&row[1]).into()),
        ("folderName", name.into()),
        ("creatorID", int_of(&row[3]).into()),
    ])
}
/// Where a thing to bookmark is.
enum Spot {
    /// One of the map's own bodies.
    Map,
    Here(records::BookmarkPlace),
    /// Not in the pilot's view.
    Unseen,
}
impl BookmarkDomain {
    /// The client bookmarks its own ship or solar system for the spot it is at
    /// (00613:291-311, 00803:254), and anything on its grid. Only the map's own
    /// bodies last, so the rest are kept as a spot: the solar system's ID and type
    /// with a position, as the client reads one (00803:2079, 00773:484).
    fn spot(&self, pilot: &CharacterStateSnapshot, item: i64) -> Result<Spot> {
        if ids::CELESTIALS.contains(&item) || ids::is_station(item) || !pilot.is_in_space() {
            return Ok(Spot::Map);
        }
        let Some(space) = self.space.get().and_then(Weak::upgrade) else { return Ok(Spot::Unseen) };
        let (system, ship) = (i64::try_from(pilot.solar_system_id)?, i64::try_from(pilot.ship_item_id)?);
        let ball = if item == system { ship } else { item };
        let seen = space.seen_blocking(pilot.solar_system_id, pilot.ship_item_id, ball)?;
        Ok(seen.map_or(Spot::Unseen, |[x, y, z]| Spot::Here(records::BookmarkPlace {
            item_id: system, type_id: TYPE_SOLAR_SYSTEM, x, y, z, location_id: system,
        })))
    }
    fn owner(&self, call: &Call<'_>) -> i64 {
        (if self.corporate {
            call.corporation()
        } else {
            call.character()
        }) as i64
    }
    fn folder_argument(args: &Args, index: usize) -> Option<i64> {
        args.opt_int(index)
            .or(args.keyword("folderID").and_then(In::as_int))
            .filter(|id| *id > 0)
    }
    /// Non-moderators only touch what they made themselves.
    fn creator_limit(&self, call: &Call<'_>) -> Result<Option<i64>> {
        if !self.corporate {
            return Ok(None);
        }
        let facts = self.storage.corporation_session_facts(call.character())?;
        let moderator = facts.roles.roles as i64
            & (ROLE_CHAT_MANAGER | crucysian_storage::player_corporations::ROLE_DIRECTOR)
            != 0;
        Ok((!moderator).then_some(call.character() as i64))
    }
    fn tell_colleagues(
        &self,
        call: &mut Call<'_>,
        name: &'static str,
        argument: Out,
    ) -> Result<()> {
        if !self.corporate {
            return Ok(());
        }
        let found = self
            .storage
            .read_rows(q::MEMBERS_OF_CORPORATION, sql([call.corporation() as i64]))?;
        let me = call.character();
        call.notify(
            name,
            vec![argument],
            found
                .iter()
                .map(|row| int_of(&row[0]) as u64)
                .filter(|who| *who != me),
        );
        Ok(())
    }
    fn serve_inner(&self, call: &mut Call<'_>) -> Result<Answer> {
        let owner = self.owner(call);
        let character = call.character() as i64;
        let args = call.args.clone();
        match call.method {
            "GetBookmarks" => {
                let bookmarks = self.storage.read_rows(q::BOOKMARKS, sql([owner]))?;
                let folders = self.storage.read_rows(q::BOOKMARK_FOLDERS, sql([owner]))?;
                answer(if self.corporate {
                    Out::Tuple(vec![
                        Out::Dict(
                            bookmarks
                                .iter()
                                .map(|row| (Out::Int(int_of(&row[0])), bookmark_row(row)))
                                .collect(),
                        ),
                        Out::Dict(
                            folders
                                .iter()
                                .map(|row| (Out::Int(int_of(&row[0])), folder_row(row)))
                                .collect(),
                        ),
                    ])
                } else {
                    Out::Tuple(vec![
                        Out::List(bookmarks.iter().map(|row| bookmark_row(row)).collect()),
                        Out::List(folders.iter().map(|row| folder_row(row)).collect()),
                    ])
                })
            }
            "BookmarkLocation" => {
                let target_owner = args.int(1)?;
                if target_owner != character && target_owner != call.corporation() as i64 {
                    return Ok(Answer::Public(PublicError::BadRequest));
                }
                let item = args.int(0)?;
                let spot = match self.spot(&call.profile, item)? {
                    Spot::Map => None,
                    Spot::Here(place) => Some(place),
                    Spot::Unseen => return Ok(Answer::Public(PublicError::BadRequest)),
                };
                let (bookmark, place) = self.storage.add_bookmark(NewBookmark {
                    owner: target_owner,
                    creator: character,
                    item,
                    spot,
                    memo: args.opt_text(2).unwrap_or_default().to_owned(),
                    note: args.opt_text(3).unwrap_or_default().to_owned(),
                    folder: Self::folder_argument(&args, 4),
                    now: now()?,
                })?;
                if target_owner != character {
                    let row = self.storage.read_rows(q::BOOKMARK, sql([bookmark]))?;
                    if let Some(row) = row.first() {
                        let colleagues = BookmarkDomain {
                            storage: self.storage.clone(),
                            corporate: true,
                            space: Arc::clone(&self.space),
                        };
                        colleagues.tell_colleagues(call, "OnBookmarkAdded", bookmark_row(row))?;
                    }
                }
                answer(Out::Tuple(vec![
                    bookmark.into(),
                    place.item_id.into(),
                    place.type_id.into(),
                    place.x.into(),
                    place.y.into(),
                    place.z.into(),
                    place.location_id.into(),
                ]))
            }
            // A scan result needs a scan, and scanning arrives with space.
            "BookmarkScanResult" => unavailable(),
            "DeleteBookmarks" => {
                let wanted = args.ids(0)?.into_iter().map(|id| id as i64).collect();
                let limit = self.creator_limit(call)?;
                let gone = self.storage.delete_bookmarks(owner, wanted, limit)?;
                for bookmark in &gone {
                    self.tell_colleagues(call, "OnBookmarkDeleted", (*bookmark).into())?;
                }
                answer(rows(
                    BOOKMARK_ID_COLUMNS,
                    gone.into_iter().map(|id| row![id]).collect(),
                ))
            }
            "DeleteFolder" => {
                let folder = args.int(0)?;
                let listed = if self.corporate {
                    Some(args.ids(1)?.into_iter().map(|id| id as i64).collect())
                } else {
                    None
                };
                let limit = self.creator_limit(call)?;
                let (gone, removed) = self
                    .storage
                    .delete_bookmark_folder(owner, folder, listed, limit)?;
                for bookmark in &removed {
                    self.tell_colleagues(call, "OnBookmarkDeleted", (*bookmark).into())?;
                }
                let removed = rows(
                    BOOKMARK_ID_COLUMNS,
                    removed.into_iter().map(|id| row![id]).collect(),
                );
                answer(if self.corporate {
                    Out::Tuple(vec![gone.into(), removed])
                } else {
                    removed
                })
            }
            "CreateFolder" => {
                let name = args.text(0)?.to_owned();
                let folder = self
                    .storage
                    .create_bookmark_folder(owner, character, name.clone())?;
                answer(Out::KeyVal(vec![
                    ("folderID", folder.into()),
                    ("ownerID", owner.into()),
                    ("folderName", name.into()),
                    ("creatorID", character.into()),
                ]))
            }
            "UpdateFolder" => answer(Out::Bool(self.storage.rename_bookmark_folder(
                owner,
                args.int(0)?,
                args.text(1)?.to_owned(),
            )?)),
            "MoveBookmarksToFolder" => {
                let folder = args.opt_int(0).filter(|id| *id > 0);
                let wanted = args.ids(1)?.into_iter().map(|id| id as i64).collect();
                let moved = self
                    .storage
                    .move_bookmarks_to_folder(owner, folder, wanted)?;
                answer(rows(
                    BOOKMARK_MOVE_COLUMNS,
                    moved.into_iter().map(|id| row![id, folder]).collect(),
                ))
            }
            "CopyBookmarks" => {
                let wanted = args.ids(0)?.into_iter().map(|id| id as i64).collect();
                let folder = args.opt_int(1).filter(|id| *id > 0);
                let visible = [character, call.corporation() as i64];
                let created = self.storage.copy_bookmarks(
                    owner,
                    character,
                    folder,
                    wanted,
                    visible,
                    now()?,
                )?;
                let mut copies = Vec::with_capacity(created.len());
                for bookmark in created {
                    if let Some(row) = self
                        .storage
                        .read_rows(q::BOOKMARK, sql([bookmark]))?
                        .first()
                    {
                        copies.push((Out::Int(bookmark), bookmark_row(row)));
                    }
                }
                answer(Out::Tuple(vec![Out::Dict(copies), Out::None]))
            }
            "UpdateBookmark" | "UpdatePlayerBookmark" => {
                let target_owner = args.int(1)?;
                if target_owner != character && target_owner != call.corporation() as i64 {
                    return Ok(Answer::Public(PublicError::BadRequest));
                }
                self.storage.update_bookmark(
                    args.int(0)?,
                    target_owner,
                    args.opt_text(2).unwrap_or_default().to_owned(),
                    args.opt_text(3).unwrap_or_default().to_owned(),
                    args.opt_int(4).filter(|id| *id > 0),
                )?;
                none()
            }
            // Folders kept only in a client's settings, from before they were records.
            "MoveFoldersToDB" => {
                let mut moved = Vec::new();
                let mut folders = Vec::new();
                if let Some(In::List(groups)) = args.get(0) {
                    for group in groups {
                        let In::List(parts) = group else { continue };
                        let (Some(In::List(ids)), Some(name)) =
                            (parts.first(), parts.get(1).and_then(In::as_text))
                        else {
                            continue;
                        };
                        let folder = self.storage.create_bookmark_folder(
                            character,
                            character,
                            name.to_owned(),
                        )?;
                        let wanted = ids.iter().filter_map(In::as_int).collect();
                        for id in self.storage.move_bookmarks_to_folder(
                            character,
                            Some(folder),
                            wanted,
                        )? {
                            moved.push(row![id, folder]);
                        }
                        folders.push((
                            Out::Int(folder),
                            Out::KeyVal(vec![
                                ("folderID", folder.into()),
                                ("ownerID", character.into()),
                                ("folderName", name.into()),
                                ("creatorID", character.into()),
                            ]),
                        ));
                    }
                }
                answer(Out::Tuple(vec![
                    rows(BOOKMARK_MOVE_COLUMNS, moved),
                    Out::Dict(folders),
                ]))
            }
            _ => unavailable(),
        }
    }
}
impl DockedService for BookmarkDomain {
    fn serve(&self, call: &mut Call<'_>) -> Result<Answer> {
        match self.serve_inner(call) {
            Ok(answer) => Ok(answer),
            Err(error) => refusal(error),
        }
    }
}

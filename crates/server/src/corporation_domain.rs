//! Everything `corpRegistry`, `corpmgr` and `corporationSvc` answer about a player
//! corporation beyond the membership transition itself. Shapes and rules are
//! the client's own.
use crate::{
    character_session_notification::AttributeChange,
    row,
    rpc::{Answer, Call, DockedService, unavailable},
    wire::{self, Args, Cell, Columns, In, Kind, Out, change, rows, sql_cells},
};
use anyhow::Result;
use crucysian_domain::{
    clock::filetime_now,
    ids::{MASTER_ACCOUNT_KEY, OFFICE_TYPE_ID},
};
use crucysian_protocol::exceptions::{PublicError, UserError, UserErrorArgs, UserErrorCode};
use crucysian_storage::{
    Error, Storage,
    character_services::CorporationRoles,
    player_corporations::{
        self as domain, MemberEdit, MemberEdited, ResignOutcome, TitleEdit, VoteOption,
        queries as q,
    },
};
use rusqlite::types::Value;
use std::sync::Arc;

use Kind::{Float, Int, Text, Time};

pub(crate) const CORPORATION_COLUMNS: Columns = &[
    ("corporationID", Int),
    ("corporationName", Text),
    ("tickerName", Text),
    ("description", Text),
    ("url", Text),
    ("ceoID", Int),
    ("creatorID", Int),
    ("stationID", Int),
    ("shares", Int),
    ("memberCount", Int),
    ("memberLimit", Int),
    ("allowedMemberRaceIDs", Int),
    ("taxRate", Float),
    ("isRecruiting", Int),
    ("allianceID", Int),
    ("shape1", Int),
    ("shape2", Int),
    ("shape3", Int),
    ("color1", Int),
    ("color2", Int),
    ("color3", Int),
    ("typeface", Int),
    ("division1", Text),
    ("division2", Text),
    ("division3", Text),
    ("division4", Text),
    ("division5", Text),
    ("division6", Text),
    ("division7", Text),
    ("walletDivision2", Text),
    ("walletDivision3", Text),
    ("walletDivision4", Text),
    ("walletDivision5", Text),
    ("walletDivision6", Text),
    ("walletDivision7", Text),
    ("deleted", Int),
    ("iconID", Int),
    ("factionID", Int),
    ("solarSystemID", Int),
    ("mainActivityID", Int),
    ("secondaryActivityID", Int),
    ("size", Text),
    ("extent", Text),
    ("friendID", Int),
    ("enemyID", Int),
    ("publicShares", Int),
    ("initialPrice", Int),
    ("minSecurity", Float),
    ("scattered", Int),
    ("fringe", Int),
    ("corridor", Int),
    ("hub", Int),
    ("border", Int),
    ("sizeFactor", Float),
    ("stationCount", Int),
    ("stationSystemCount", Int),
    ("raceID", Int),
    ("hasPlayerPersonnelManager", Int),
    ("sendCharTerminationMessage", Int),
    ("minimumJoinStanding", Float),
    ("uniqueName", Int),
    ("corporationNameID", Int),
    ("descriptionID", Int),
    ("dataID", Int),
];
/// NPC and player corporations share one column set, because the client copies later
/// rows by the names in the first it saw. NPC facts come from the client's own table.
/// The client data has no creatorID for NPC corporations, but Home > Details reads it as
/// an owner with no None guard (00771:369), so TQ sent one. UNVERIFIED choice: the CEO.
const NPC_CORPORATION: &str = "SELECT c.corporationID,c.corporationName,c.tickerName,c.description,c.url,c.ceoID,c.ceoID,c.stationID,c.shares,
    (SELECT COUNT(*) FROM current_corporation_memberships m WHERE m.corporation_id=c.corporationID),c.memberLimit,c.allowedMemberRaceIDs,c.taxRate,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,
    '','','','','','','','','','','','','',c.deleted,c.iconID,c.factionID,c.solarSystemID,c.mainActivityID,c.secondaryActivityID,c.size,c.extent,c.friendID,c.enemyID,c.publicShares,c.initialPrice,c.minSecurity,c.scattered,c.fringe,c.corridor,c.hub,c.border,c.sizeFactor,c.stationCount,c.stationSystemCount,c.raceID,c.hasPlayerPersonnelManager,c.sendCharTerminationMessage,c.minimumJoinStanding,c.uniqueName,c.corporationNameID,c.descriptionID,c.dataID
    FROM static_cache_2800006 c WHERE c.corporationID=?1";
const MEMBER_COLUMNS: Columns = &[
    ("characterID", Int),
    ("corporationID", Int),
    ("title", Text),
    ("divisionID", Int),
    ("squadronID", Int),
    ("roles", Int),
    ("grantableRoles", Int),
    ("rolesAtHQ", Int),
    ("grantableRolesAtHQ", Int),
    ("rolesAtBase", Int),
    ("grantableRolesAtBase", Int),
    ("rolesAtOther", Int),
    ("grantableRolesAtOther", Int),
    ("baseID", Int),
    ("titleMask", Int),
    ("blockRoles", Int),
    ("startDateTime", Time),
];
const TITLE_COLUMNS: Columns = &[
    ("titleID", Int),
    ("titleName", Text),
    ("roles", Int),
    ("grantableRoles", Int),
    ("rolesAtHQ", Int),
    ("grantableRolesAtHQ", Int),
    ("rolesAtBase", Int),
    ("grantableRolesAtBase", Int),
    ("rolesAtOther", Int),
    ("grantableRolesAtOther", Int),
];
const SHARE_COLUMNS: Columns = &[("corporationID", Int), ("shares", Int)];
const SHAREHOLDER_COLUMNS: Columns = &[
    ("shareholderID", Int),
    ("shareholderCorporationID", Int),
    ("corporationID", Int),
    ("shares", Int),
];
const APPLICATION_COLUMNS: Columns = &[
    ("corporationID", Int),
    ("characterID", Int),
    ("applicationText", Text),
    ("status", Int),
    ("applicationDateTime", Time),
];
const BULLETIN_COLUMNS: Columns = &[
    ("bulletinID", Int),
    ("ownerID", Int),
    ("title", Text),
    ("body", Text),
    ("editDateTime", Time),
    ("editCharacterID", Int),
];
const CONTACT_COLUMNS: Columns = &[
    ("contactID", Int),
    ("relationshipID", Float),
    ("labelMask", Int),
];
const LABEL_COLUMNS: Columns = &[("labelID", Int), ("name", Text), ("color", Int)];
const VOTE_CASE_COLUMNS: Columns = &[
    ("voteCaseID", Int),
    ("corporationID", Int),
    ("voteType", Int),
    ("voteCaseText", Text),
    ("description", Text),
    ("startDateTime", Time),
    ("endDateTime", Time),
];
const VOTE_OPTION_COLUMNS: Columns = &[
    ("optionID", Int),
    ("optionText", Text),
    ("parameter", Int),
    ("parameter1", Int),
    ("parameter2", Int),
    // A float, our reading: the closed-vote view divides it by the total in Python 2
    // (00455:1365) and shows the share to one decimal place (message 251900), which an
    // int floors to 0. The stock label then prints the counts as '900.00/1000.00'.
    ("votesFor", Float),
];
const VOTE_COLUMNS: Columns = &[("characterID", Int), ("optionID", Int)];
const SANCTIONED_COLUMNS: Columns = &[
    ("voteCaseID", Int),
    ("voteType", Int),
    ("optionID", Int),
    ("parameter", Int),
    ("parameter1", Int),
    ("parameter2", Int),
    ("expires", Time),
    ("actedUpon", Int),
    ("inEffect", Int),
    ("timeActedUpon", Time),
    ("timeRescended", Time),
];
const AD_COLUMNS: Columns = &[
    ("adID", Int),
    ("corporationID", Int),
    ("allianceID", Int),
    ("typeMask", Int),
    ("title", Text),
    ("description", Text),
    ("channelID", Int),
    ("createDateTime", Time),
    ("expiryDateTime", Time),
];
const AD_SEARCH_COLUMNS: Columns = &[
    ("adID", Int),
    ("corporationID", Int),
    ("allianceID", Int),
    ("typeMask", Int),
    ("title", Text),
    ("description", Text),
    ("channelID", Int),
    ("createDateTime", Time),
    ("expiryDateTime", Time),
    ("memberCount", Int),
];
const LOCKED_COLUMNS: Columns = &[
    ("itemID", Int),
    ("typeID", Int),
    ("ownerID", Int),
    ("locationID", Int),
    ("flagID", Int),
];
const TRACKING_COLUMNS: Columns = &[
    ("characterID", Int),
    ("corporationID", Int),
    ("roles", Int),
    ("grantableRoles", Int),
    ("baseID", Int),
    ("title", Text),
    ("startDateTime", Time),
    ("lastOnline", Float),
    ("shipTypeID", Int),
    ("locationID", Int),
    ("logonDateTime", Time),
    ("logoffDateTime", Time),
];
const ROLE_COLUMNS: Columns = &[
    ("roleIID", Int),
    ("roleID", Int),
    ("roleName", Text),
    ("shortDescriptionID", Int),
    ("descriptionID", Int),
];
const ROLE_GROUP_COLUMNS: Columns = &[
    ("roleGroupID", Int),
    ("roleMask", Int),
    ("roleGroupName", Text),
    ("roleGroupNameID", Int),
    ("isDivisional", Int),
    ("appliesTo", Text),
    ("appliesToGrantable", Text),
];
const DIVISION_COLUMNS: Columns = &[("key", Int), ("balance", Float)];
const AUDIT_COLUMNS: Columns = &[
    ("eventDateTime", Time),
    ("eventTypeID", Int),
    ("corporationID", Int),
];
const ROLE_HISTORY_COLUMNS: Columns = &[
    ("changeTime", Time),
    ("oldRoles", Int),
    ("newRoles", Int),
    ("issuerID", Int),
    ("charID", Int),
    ("corporationID", Int),
    ("grantable", Int),
];
/// What `corporationSvc`, `corpmgr` and an unbound `corpStationMgr` take to this domain.
pub(crate) const CORPORATION_SVC_METHODS: &[&str] = &[
    "GetRecruitmentAdRegistryData",
    "GetRecruitmentAdsByCriteria",
    "CreateMedal",
    "GetAllCorpMedals",
    "GetMedalDetails",
    "GetMedalStatuses",
    "GetRecipientsOfMedal",
    "GiveMedalToCharacters",
];
pub(crate) const CORPMGR_METHODS: &[&str] = &[
    "GetCorporations",
    "GetPublicInfo",
    "AuditMember",
    "GetCorporationStations",
    "GetAssetInventory",
    "GetAssetInventoryForLocation",
    "SearchAssets",
    "GetCorporationWallet",
];
pub(crate) const CORP_STATION_REMOTE_METHODS: &[&str] =
    &["GetStationServiceStates", "GetImprovementStaticData"];
pub(crate) const ACCOUNT_METHODS: &[&str] = &["GetWalletDivisionsInfo", "GiveCashFromCorpAccount"];
/// Directors, accountants, and whoever can take from a division can see its books.
const WALLET_READ_ROLES: i64 =
    domain::ROLE_DIRECTOR | domain::ROLE_ACCOUNTANT | domain::ROLE_JUNIOR_ACCOUNTANT | (0x7F << 27);
const DAY_FILETIME: i64 = crucysian_domain::clock::FILETIME_DAY as i64;
const JOURNAL_COLUMNS: Columns = &[
    ("transactionID", Int),
    ("transactionDate", Time),
    ("entryTypeID", Int),
    ("ownerID1", Int),
    ("ownerID2", Int),
    ("referenceID", Int),
    ("amount", Float),
    ("balance", Float),
    ("description", Text),
    ("currency", Int),
];
const LOCATION_COLUMNS: Columns = &[("locationID", Int)];
const IMPROVEMENT_COLUMNS: Columns = &[
    ("typeID", Int),
    ("raceID", Int),
    ("requiredImprovementTypeID", Int),
    ("requiredAssemblyLineTypeID", Int),
];
const IMPROVEMENT_BENEFIT_COLUMNS: Columns = &[("improvementTypeID", Int)];
// The client fills in each name and description from its IDs (00069:981), writing to the
// row, so the text columns must exist.
const AD_TYPE_COLUMNS: Columns = &[
    ("typeMask", Int),
    ("typeName", Text),
    ("typeNameID", Int),
    ("description", Text),
    ("descriptionID", Int),
    ("groupID", Int),
];
const AD_GROUP_COLUMNS: Columns = &[
    ("groupID", Int),
    ("groupName", Text),
    ("groupNameID", Int),
    ("description", Text),
    ("descriptionID", Int),
];
/// `(groupID, name, description)`. The IDs are hard-coded in corp_ui_recruitment.py and
/// the text is in the client's own messages 59656-59666.
const AD_GROUPS: [(i64, i64, i64); 5] = [
    (6, 59662, 59656),
    (8, 59663, 59657),
    (10, 59664, 59658),
    (11, 59665, 59659),
    (12, 59666, 59660),
];
/// `(mask, name, description, groupID)`. The four empire areas' masks are the client's own
/// (`DEFAULT_AREA_OF_OPERATIONS`, 00962:16), which fixes area at bits 12 to 18. CCP's other
/// bits are server data the client never compares by value, so they are our layout, kept
/// clear of its reserved `AREA_NO_SPECIFIC_MASK` (bit 36). Time zones ascend because the
/// client sorts its picker by mask. Message IDs and groupings come from the client's text.
const AD_TYPES: [(i64, i64, i64, i64); 27] = [
    (1 << 0, 59678, 59659, 11),  // Trade & Industry
    (1 << 1, 59679, 59659, 11),  // Mission Running
    (1 << 2, 59680, 59659, 11),  // Alliance Warfare
    (1 << 3, 59681, 59659, 11),  // Exploration
    (1 << 4, 59682, 59659, 11),  // Mining
    (1 << 5, 59683, 59659, 11),  // Faction Warfare
    (1 << 6, 59684, 59659, 11),  // Piracy
    (1 << 7, 59685, 59659, 11),  // Small-Scale Gangs
    (1 << 8, 59695, 59659, 11),  // New-Pilot Friendly
    (1 << 9, 59686, 59667, 12),  // Casual
    (1 << 10, 59687, 59668, 12), // Hardcore
    (1 << 12, 59688, 59656, 6),  // Amarr High Sec
    (1 << 13, 59689, 59656, 6),  // Caldari High Sec
    (1 << 14, 59690, 59656, 6),  // Gallente High Sec
    (1 << 15, 59691, 59656, 6),  // Minmatar High Sec
    (1 << 16, 59692, 59656, 6),  // Lowsec
    (1 << 17, 59693, 59656, 6),  // 0.0 Sec
    (1 << 18, 59694, 59656, 6),  // Wormhole Space
    (1 << 19, 59696, 59669, 8),  // 0:00, US and Canada evenings
    (1 << 20, 59699, 59672, 8),  // 6:00, Eastern Australia and New Zealand
    (1 << 21, 59697, 59670, 8),  // 12:00, China and Western Australia
    (1 << 22, 59698, 59671, 8),  // 18:00, Iceland and Western Europe
    (1 << 23, 59673, 59658, 10), // English
    (1 << 24, 59674, 59658, 10), // German
    (1 << 25, 59675, 59658, 10), // Spanish
    (1 << 26, 59676, 59658, 10), // Russian
    (1 << 27, 59677, 59658, 10), // French
];
const MEDAL_COLUMNS: Columns = &[
    ("medalID", Int),
    ("title", Text),
    ("description", Text),
    ("date", Time),
    ("creatorID", Int),
    ("noRecepients", Int),
];
const MEDAL_PART_COLUMNS: Columns = &[
    ("medalID", Int),
    ("part", Int),
    ("graphic", Text),
    ("color", Int),
];
const MEDAL_RECIPIENT_COLUMNS: Columns = &[
    ("recepientID", Int),
    ("issuerID", Int),
    ("date", Time),
    ("reason", Text),
    ("status", Int),
];
const MEDAL_STATUS_COLUMNS: Columns = &[("statusID", Int), ("statusName", Text)];
const MEDAL_INFO_COLUMNS: Columns = &[
    ("ownerID", Int),
    ("numberOfRecipients", Int),
    ("title", Text),
    ("description", Text),
];
/// What renting costs here. The client only displays the quote it is given, and the real
/// figure varied by station, so this is a reconstruction rather than evidence.
const OFFICE_RENT_MINOR: i64 = 10_000_000_00;
const IMPOUND_RELEASE_MINOR: i64 = 5_000_000_00;
const MEDAL_CREATION_MINOR: i64 = 5_000_000_00;
const MEDAL_AWARD_MINOR: i64 = 500_000_00;
const TICKER_COLUMNS: Columns = &[("tickerName", Text)];
const SHORT_NAME_COLUMNS: Columns = &[("shortName", Text)];

/// The client's 48 role bits, in the order of its own description messages:
/// short names start at `ROLE_SHORT_NAME_MESSAGE` and long descriptions at
/// `ROLE_DESCRIPTION_MESSAGE`. The third column is the client's English text of the
/// short-name message.
const ROLES: [(&str, i64, &str); 48] = [
    ("roleDirector", 1, "Director"),
    ("rolePersonnelManager", 128, "Personnel Manager"),
    ("roleAccountant", 256, "Accountant"),
    ("roleSecurityOfficer", 512, "Security Officer"),
    ("roleFactoryManager", 1024, "Factory Manager"),
    ("roleStationManager", 2048, "Station Manager"),
    ("roleAuditor", 4096, "Auditor"),
    ("roleHangarCanTake1", 1 << 13, "Hangar Take [1]"),
    ("roleHangarCanTake2", 1 << 14, "Hangar Take [2]"),
    ("roleHangarCanTake3", 1 << 15, "Hangar Take [3]"),
    ("roleHangarCanTake4", 1 << 16, "Hangar Take [4]"),
    ("roleHangarCanTake5", 1 << 17, "Hangar Take [5]"),
    ("roleHangarCanTake6", 1 << 18, "Hangar Take [6]"),
    ("roleHangarCanTake7", 1 << 19, "Hangar Take [7]"),
    ("roleHangarCanQuery1", 1 << 20, "Hangar Query [1]"),
    ("roleHangarCanQuery2", 1 << 21, "Hangar Query [2]"),
    ("roleHangarCanQuery3", 1 << 22, "Hangar Query [3]"),
    ("roleHangarCanQuery4", 1 << 23, "Hangar Query [4]"),
    ("roleHangarCanQuery5", 1 << 24, "Hangar Query [5]"),
    ("roleHangarCanQuery6", 1 << 25, "Hangar Query [6]"),
    ("roleHangarCanQuery7", 1 << 26, "Hangar Query [7]"),
    ("roleAccountCanTake1", 1 << 27, "Account Take [1]"),
    ("roleAccountCanTake2", 1 << 28, "Account Take [2]"),
    ("roleAccountCanTake3", 1 << 29, "Account Take [3]"),
    ("roleAccountCanTake4", 1 << 30, "Account Take [4]"),
    ("roleAccountCanTake5", 1 << 31, "Account Take [5]"),
    ("roleAccountCanTake6", 1 << 32, "Account Take [6]"),
    ("roleAccountCanTake7", 1 << 33, "Account Take [7]"),
    ("roleDiplomat", 1 << 34, "Diplomat"),
    ("roleEquipmentConfig", 1 << 41, "Config Equipment"),
    ("roleContainerCanTake1", 1 << 42, "Container Take [1]"),
    ("roleContainerCanTake2", 1 << 43, "Container Take [2]"),
    ("roleContainerCanTake3", 1 << 44, "Container Take [3]"),
    ("roleContainerCanTake4", 1 << 45, "Container Take [4]"),
    ("roleContainerCanTake5", 1 << 46, "Container Take [5]"),
    ("roleContainerCanTake6", 1 << 47, "Container Take [6]"),
    ("roleContainerCanTake7", 1 << 48, "Container Take [7]"),
    ("roleCanRentOffice", 1 << 49, "Rent Office"),
    ("roleCanRentFactorySlot", 1 << 50, "Rent Factory Slot"),
    ("roleCanRentResearchSlot", 1 << 51, "Rent Research Slot"),
    ("roleJuniorAccountant", 1 << 52, "Junior Accountant"),
    ("roleStarbaseConfig", 1 << 53, "Config Starbase Equipment"),
    ("roleTrader", 1 << 54, "Trader"),
    ("roleChatManager", 1 << 55, "Communications Officer"),
    ("roleContractManager", 1 << 56, "Contract Manager"),
    ("roleInfrastructureTacticalOfficer", 1 << 57, "Starbase Defense Operator"),
    ("roleStarbaseCaretaker", 1 << 58, "Starbase Fuel Technician"),
    ("roleFittingManager", 1 << 59, "Fitting Manager"),
];
const ROLE_SHORT_NAME_MESSAGE: i64 = 60174;
const ROLE_DESCRIPTION_MESSAGE: i64 = 60126;
/// The `{rolelist}` of the stasis prompts: the held roles' names, comma separated. The
/// prompts take it as plain text; this wording is our reading.
fn role_list(held: u64) -> String {
    ROLES
        .iter()
        .filter(|(_, bit, _)| held & *bit as u64 != 0)
        .map(|(_, _, name)| *name)
        .collect::<Vec<_>>()
        .join(", ")
}
const HANGAR_ROLES: i64 = (0x7F << 13) | (0x7F << 20);
const CONTAINER_ROLES: i64 = 0x7F << 42;
const ACCOUNT_ROLES: i64 = 0x7F << 27;

fn sql(values: impl IntoIterator<Item = i64>) -> Vec<Value> {
    values.into_iter().map(Value::Integer).collect()
}
fn now() -> Result<u64> {
    Ok(filetime_now()?)
}
fn opt(value: Option<u64>) -> Option<i64> {
    value.map(|v| v as i64)
}
/// The eight role-mask columns of member and title rows, in `masks_of` order.
const ROLE_MASK_COLUMNS: [&str; 8] = [
    "roles",
    "grantableRoles",
    "rolesAtHQ",
    "grantableRolesAtHQ",
    "rolesAtBase",
    "grantableRolesAtBase",
    "rolesAtOther",
    "grantableRolesAtOther",
];
fn masks_of(roles: &CorporationRoles) -> [i64; 8] {
    [
        roles.roles as i64,
        roles.grantable_roles as i64,
        roles.roles_at_hq as i64,
        roles.grantable_roles_at_hq as i64,
        roles.roles_at_base as i64,
        roles.grantable_roles_at_base as i64,
        roles.roles_at_other as i64,
        roles.grantable_roles_at_other as i64,
    ]
}
/// The session value of `corprole`, by the rule the client applies itself.
pub(crate) fn corprole(
    roles: &CorporationRoles,
    station: Option<u64>,
    hq: Option<u64>,
    base: Option<u64>,
) -> i64 {
    let extra = match station {
        Some(station) if Some(station) == hq => roles.roles_at_hq,
        Some(station) if Some(station) == base => roles.roles_at_base,
        _ => roles.roles_at_other,
    };
    (roles.roles | extra) as i64
}
/// What a selecting session is told about its corporation. Zero and absent values are
/// left out, so a pilot in an NPC corporation enters exactly as before.
pub(crate) fn session_attributes(
    facts: &domain::CorporationSessionFacts,
    station: Option<u64>,
) -> Vec<(&'static [u8], i64)> {
    let roles = &facts.roles;
    // In space the client's corprole is rolesAtAll | rolesAtOther (00582:110-130).
    let role = corprole(roles, station, facts.hq, facts.base);
    let mut out: Vec<(&'static [u8], i64)> = Vec::new();
    for (name, value) in [
        (
            b"allianceid".as_slice(),
            facts.alliance.map_or(0, |v| v as i64),
        ),
        (b"warfactionid", facts.war_faction.map_or(0, |v| v as i64)),
        (b"corprole", role),
        (b"rolesAtAll", roles.roles as i64),
        (b"rolesAtHQ", roles.roles_at_hq as i64),
        (b"rolesAtBase", roles.roles_at_base as i64),
        (b"rolesAtOther", roles.roles_at_other as i64),
        (b"hqID", facts.hq.map_or(0, |v| v as i64)),
        (b"baseID", facts.base.map_or(0, |v| v as i64)),
    ] {
        if value != 0 {
            out.push((name, value));
        }
    }
    if crucysian_domain::ids::is_player_corporation(facts.corporation) {
        out.push((b"corpAccountKey", facts.account_key));
    }
    out
}
/// A member row from the shared query, with its role blob opened into columns.
fn member_cells(row: Vec<Value>) -> Result<Vec<Cell>> {
    let mut fields = row.into_iter();
    let mut next = || fields.next().unwrap_or(Value::Null);
    let (character, corporation, title, division, squadron, masks, base, title_mask, block, start) = (
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
        next(),
    );
    let Value::Blob(masks) = masks else {
        anyhow::bail!("member role masks");
    };
    anyhow::ensure!(masks.len() == 80, "member role mask size");
    // Stored as ten masks: roles, at-all, HQ, base, other, then the same five grantable.
    let mask = |index: usize| -> i64 {
        i64::from_le_bytes(masks[index * 8..index * 8 + 8].try_into().unwrap_or([0; 8]))
    };
    let title_mask = match title_mask {
        Value::Blob(bytes) if bytes.len() == 8 => {
            i64::from_le_bytes(bytes.try_into().unwrap_or([0; 8]))
        }
        _ => 0,
    };
    Ok(vec![
        wire::cell(character),
        wire::cell(corporation),
        wire::cell(title),
        wire::cell(division),
        wire::cell(squadron),
        mask(0).into(),
        mask(5).into(),
        mask(2).into(),
        mask(7).into(),
        mask(3).into(),
        mask(8).into(),
        mask(4).into(),
        mask(9).into(),
        wire::cell(base),
        title_mask.into(),
        wire::cell(block),
        wire::cell(start),
    ])
}
/// Session attributes an edit changed for that member.
pub(crate) fn member_session_changes(edit: &MemberEdited) -> Vec<AttributeChange> {
    // The session carries roles with titles folded in.
    let mut changes = role_changes(&edit.old_effective, &edit.new_effective);
    changes.push((b"baseID", edit.old_base, edit.new_base));
    changes
}
/// Everything a corporation move changes in the mover's session, from their facts
/// before and after, with real olds: the client's chat engine leaves ('corpid', old).
fn corporation_move_changes(
    from: i64,
    to: i64,
    before: &domain::CorporationSessionFacts,
    after: &domain::CorporationSessionFacts,
) -> Vec<AttributeChange> {
    let mut changes = role_changes(&before.roles, &after.roles);
    changes.extend([
        (b"corpid".as_slice(), Some(from), Some(to)),
        (b"hqID", opt(before.hq), opt(after.hq)),
        (b"allianceid", opt(before.alliance), opt(after.alliance)),
        (b"warfactionid", opt(before.war_faction), opt(after.war_faction)),
        (b"baseID", opt(before.base), opt(after.base)),
        (b"corpAccountKey", Some(before.account_key), Some(after.account_key)),
    ]);
    changes
}

pub(crate) struct CorporationDomain {
    pub(crate) storage: Storage,
    pub(crate) index: Arc<crate::item_index::ItemIndex>,
    pub(crate) logins: crate::login::LoginRegistry,
    pub(crate) maintenance_wake: std::sync::Arc<tokio::sync::Notify>,
    /// Offices one station has to let. The same setting answers the rental window.
    pub(crate) office_capacity: u32,
}
impl CorporationDomain {
    fn members(&self, corporation: i64) -> Result<Vec<u64>> {
        Ok(self
            .storage
            .read_rows(q::MEMBER_IDS, sql([corporation]))?
            .into_iter()
            .filter_map(|row| match row.first() {
                Some(Value::Integer(id)) => Some(*id as u64),
                _ => None,
            })
            .collect())
    }
    /// One corporation's row, player or NPC, in the one column set.
    pub(crate) fn corporation(&self, corporation: i64) -> Result<Option<Out>> {
        let sql_text = if crucysian_domain::ids::is_player_corporation(corporation) {
            q::CORPORATION
        } else {
            NPC_CORPORATION
        };
        let found = self.storage.read_rows(sql_text, sql([corporation]))?;
        let Some(row) = found.into_iter().next() else {
            return Ok(None);
        };
        let mut cells: Vec<Cell> = row.into_iter().map(wire::cell).collect();
        cells.resize(CORPORATION_COLUMNS.len(), Cell::Null);
        Ok(Some(wire::row(CORPORATION_COLUMNS, cells)))
    }
    fn member_rows(&self, sql_text: &'static str, values: Vec<Value>) -> Result<Vec<Vec<Cell>>> {
        self.storage
            .read_rows(sql_text, values)?
            .into_iter()
            .map(member_cells)
            .collect()
    }
    fn member_row(&self, character: i64) -> Result<Option<Vec<Cell>>> {
        Ok(self
            .member_rows(q::MEMBER, sql([character]))?
            .into_iter()
            .next())
    }
    fn balance_key(key: i64) -> Result<Out> {
        crucysian_domain::ids::cash_balance_name(key)
            .map(Out::from)
            .ok_or_else(|| anyhow::anyhow!("account key {key} is not a cash division"))
    }
    fn after_member_edit(&self, call: &mut Call<'_>, edit: &MemberEdited) -> Result<()> {
        let (old, new) = (masks_of(&edit.old), masks_of(&edit.new));
        let mut pairs = Vec::new();
        for (index, name) in ROLE_MASK_COLUMNS.into_iter().enumerate() {
            if old[index] != new[index] {
                pairs.push((name, Out::Int(old[index]), Out::Int(new[index])));
            }
        }
        if edit.old_base != edit.new_base {
            pairs.push(("baseID", edit.old_base.into(), edit.new_base.into()));
        }
        if let Some(title) = &edit.title {
            pairs.push(("title", edit.old_title.as_str().into(), title.as_str().into()));
        }
        if let Some(mask) = edit.title_mask {
            pairs.push(("titleMask", edit.old_title_mask.into(), mask.into()));
        }
        if let Some(block) = edit.block_roles {
            pairs.push((
                "blockRoles",
                i64::from(edit.old_block_roles).into(),
                i64::from(block).into(),
            ));
        }
        // The member's own ID marks this as an update of that row, never an add (00325:43).
        pairs.push(("characterID", edit.character.into(), edit.character.into()));
        let members = self.members(edit.corporation)?;
        call.notify(
            "OnCorporationMemberChanged",
            vec![edit.character.into(), change(pairs)],
            members,
        );
        call.change_context(edit.character as u64, member_session_changes(edit));
        Ok(())
    }
    /// The named corporation-row columns as they are now, read before an update so its
    /// OnCorporationChanged carries real old values. With None for every old value the
    /// client classifies the change as an ADD of a whole row and drops it (00325:43).
    fn previous(&self, corporation: i64, names: &[&'static str]) -> Result<Vec<Out>> {
        let row = self
            .storage
            .read_rows(q::CORPORATION, sql([corporation]))?
            .into_iter()
            .next()
            .unwrap_or_default();
        names
            .iter()
            .map(|name| {
                let index = CORPORATION_COLUMNS
                    .iter()
                    .position(|(column, _)| column == name)
                    .ok_or_else(|| anyhow::anyhow!("corporation column {name}"))?;
                Ok(row
                    .get(index)
                    .cloned()
                    .map(wire::cell)
                    .map_or(Out::None, cell_out))
            })
            .collect()
    }
    /// One live recruitment ad's row in AD_COLUMNS order.
    fn ad_row(&self, corporation: i64, ad: i64) -> Result<Vec<Cell>> {
        self.storage
            .read_rows(q::ADS, sql([corporation, now()? as i64]))?
            .into_iter()
            .find(|row| row.first().is_some_and(|id| int_of(id) == ad))
            .map(|row| row.into_iter().map(wire::cell).collect())
            .ok_or_else(|| anyhow::anyhow!("recruitment ad {ad} not live"))
    }
    fn corporation_changed(
        &self,
        call: &mut Call<'_>,
        corporation: i64,
        pairs: Vec<(&'static str, Out, Out)>,
    ) -> Result<()> {
        let members = self.members(corporation)?;
        call.notify(
            "OnCorporationChanged",
            vec![corporation.into(), change(pairs)],
            members,
        );
        Ok(())
    }
    /// Remove a member, who may be online, back to their bloodline's corporation.
    fn kick(&self, call: &mut Call<'_>, target: u64) -> Result<()> {
        let facts = self.storage.character_identity_snapshot_public(target)?;
        let destination = self.storage.bloodline_corporation(facts)?;
        let stamp = now()?;
        let before = self.storage.corporation_session_facts(target)?;
        let from = self
            .storage
            .kick_member(call.character(), target, destination, stamp)?;
        let members = self.members(from)?;
        call.notify(
            "OnCorporationMemberChanged",
            vec![
                (target as i64).into(),
                change(vec![(
                    "corporationID",
                    from.into(),
                    (destination as i64).into(),
                )]),
            ],
            members.into_iter().chain([target]),
        );
        let after = self.storage.corporation_session_facts(target)?;
        call.change_context(
            target,
            corporation_move_changes(from, destination as i64, &before, &after),
        );
        Ok(())
    }
    fn serve_inner(&self, call: &mut Call<'_>) -> Result<Answer> {
        let corporation = call.corporation() as i64;
        let character = call.character();
        let method = call.method.to_owned();
        let args = call.args.clone();
        let value = |out: Out| -> Result<Answer> { Ok(Answer::Value(out)) };
        match method.as_str() {
            "GetCorporations" | "GetPublicInfo" => match self.corporation(args.int(0)?)? {
                Some(row) => value(row),
                None => unavailable(),
            },
            // Bound-object methods of the corporation's office list.
            "Fetch" | "FetchByKey" | "SelectByUniqueColumnValues" => {
                let lines: Vec<Vec<Cell>> =
                    sql_cells(self.storage.read_rows(q::OFFICES, sql([call.key]))?);
                let line = |cells: &Vec<Cell>| -> Out {
                    Out::List(
                        cells
                            .iter()
                            .map(|cell| match cell {
                                Cell::Int(value) => Out::Int(*value),
                                _ => Out::None,
                            })
                            .collect(),
                    )
                };
                let pk = |cells: &Vec<Cell>| -> i64 {
                    match cells.first() {
                        Some(Cell::Int(value)) => *value,
                        _ => 0,
                    }
                };
                match method.as_str() {
                    "Fetch" => {
                        let (start, count) =
                            (args.int(0)?.max(0) as usize, args.int(1)?.max(0) as usize);
                        value(Out::List(
                            lines
                                .iter()
                                .skip(start)
                                .take(count)
                                .map(|cells| Out::Tuple(vec![pk(cells).into(), line(cells)]))
                                .collect(),
                        ))
                    }
                    "FetchByKey" => {
                        let wanted = args.ids(0)?;
                        value(Out::List(
                            lines
                                .iter()
                                .enumerate()
                                .filter(|(_, cells)| wanted.contains(&(pk(cells) as u64)))
                                .map(|(index, cells)| {
                                    Out::Tuple(vec![
                                        pk(cells).into(),
                                        (index as i64).into(),
                                        line(cells),
                                    ])
                                })
                                .collect(),
                        ))
                    }
                    _ => {
                        let column = ["officeID", "stationID", "typeID"]
                            .iter()
                            .position(|name| Some(*name) == args.opt_text(0))
                            .unwrap_or(0);
                        let wanted = args.ids(1)?;
                        value(Out::List(lines.iter().enumerate()
                            .filter(|(_, cells)| matches!(cells.get(column), Some(Cell::Int(v)) if wanted.contains(&(*v as u64))))
                            .map(|(index, cells)| Out::Tuple(vec![pk(cells).into(), (index as i64).into(), line(cells)]))
                            .collect()))
                    }
                }
            }
            // Stations a corporation owns are outposts, which arrive with sovereignty.
            "GetStations" | "GetCorporationStations" => value(Out::List(vec![])),
            "GetStationServiceStates" => value(Out::Dict(vec![])),
            "GetImprovementStaticData" => value(Out::KeyVal(vec![
                ("improvementTypes", rows(IMPROVEMENT_COLUMNS, Vec::new())),
                (
                    "typeBenefits",
                    rows(IMPROVEMENT_BENEFIT_COLUMNS, Vec::new()),
                ),
                (
                    "quantityBenefits",
                    rows(IMPROVEMENT_BENEFIT_COLUMNS, Vec::new()),
                ),
                (
                    "typeQuantityBenefits",
                    rows(IMPROVEMENT_BENEFIT_COLUMNS, Vec::new()),
                ),
                (
                    "reprEffBenefits",
                    rows(IMPROVEMENT_BENEFIT_COLUMNS, Vec::new()),
                ),
                (
                    "officeSlotBenefits",
                    rows(IMPROVEMENT_BENEFIT_COLUMNS, Vec::new()),
                ),
                (
                    "serviceBenefits",
                    rows(IMPROVEMENT_BENEFIT_COLUMNS, Vec::new()),
                ),
            ])),
            "GetQuoteForRentingAnOffice" => value(Out::Float(OFFICE_RENT_MINOR as f64 / 100.0)),
            "RentOffice" => {
                let station = call.profile.docked_station()?;
                let (target, office, folder) = self.storage.rent_office(
                    character,
                    station,
                    OFFICE_RENT_MINOR,
                    self.office_capacity,
                    now()?,
                )?;
                self.maintenance_wake.notify_one();
                let recipients = self.members(target)?;
                call.notify(
                    "OnOfficeRentalChanged",
                    vec![target.into(), office.into(), folder.into()],
                    recipients,
                );
                call.notify("OnBillReceived", vec![], self.members(target)?);
                for (character, event) in office_row_events(
                    &self.storage,
                    &self.logins,
                    target,
                    office,
                    station as i64,
                    true,
                    call.limits(),
                )? {
                    call.publish(vec![character], event);
                }
                value(office.into())
            }
            "CancelRentOfOffice" => {
                let station = if call.key > 0 {
                    call.key as u64
                } else {
                    call.profile.docked_station()?
                };
                let (target, office) = self.storage.cancel_office(character, station)?;
                self.maintenance_wake.notify_one();
                let recipients = self.members(target)?;
                call.notify(
                    "OnOfficeRentalChanged",
                    vec![target.into(), Out::None, Out::None],
                    recipients,
                );
                for (character, event) in office_row_events(
                    &self.storage,
                    &self.logins,
                    target,
                    office,
                    station as i64,
                    false,
                    call.limits(),
                )? {
                    call.publish(vec![character], event);
                }
                value(Out::None)
            }
            "MoveCorpHQHere" => {
                let station = call.profile.docked_station()?;
                let (target, old) = self.storage.move_corporation_hq(character, station)?;
                self.corporation_changed(
                    call,
                    target,
                    vec![("stationID", old.into(), (station as i64).into())],
                )?;
                for member in self.members(target)? {
                    call.change_context(member, vec![(b"hqID", Some(old), Some(station as i64))]);
                }
                value(Out::None)
            }
            "DoesPlayersCorpHaveJunkAtStation" => {
                let found = self.storage.read_rows(
                    q::IMPOUNDED_AT,
                    sql([corporation, call.profile.docked_station()? as i64]),
                )?;
                value(Out::Bool(!found.is_empty()))
            }
            "GetQuoteForGettingCorpJunkBack" => {
                value(Out::Float(IMPOUND_RELEASE_MINOR as f64 / 100.0))
            }
            "PayForReturnOfCorpJunk" => {
                self.storage.recover_impounded(
                    character,
                    call.profile.docked_station()?,
                    IMPOUND_RELEASE_MINOR,
                    now()?,
                )?;
                value(Out::None)
            }
            "GetAssetInventory" => {
                let target = args.int(0)?;
                self.storage
                    .require_corporation_asset_reader(character, target)?;
                if target != corporation {
                    return crate::rpc::refuse(UserErrorCode::Named("CrpAccessDenied"));
                }
                let found = match args.opt_text(1).unwrap_or("offices") {
                    "offices" => self
                        .storage
                        .read_rows(q::ASSET_OFFICE_LOCATIONS, sql([target]))?,
                    "junk" => self.storage.read_rows(
                        q::ASSET_LOCATIONS_FLAGGED,
                        sql([target, domain::FLAG_IMPOUNDED]),
                    )?,
                    "deliveries" => self.storage.read_rows(
                        q::ASSET_LOCATIONS_FLAGGED,
                        sql([target, domain::FLAG_CORP_MARKET]),
                    )?,
                    _ => Vec::new(),
                };
                value(rows(LOCATION_COLUMNS, sql_cells(found)))
            }
            "GetAssetInventoryForLocation" => {
                let target = args.id(0)?;
                if target != call.corporation() {
                    return crate::rpc::refuse(UserErrorCode::Named("CrpAccessDenied"));
                }
                let which = match args.opt_text(2).unwrap_or("offices") {
                    "offices" => "offices",
                    "junk" => "junk",
                    "deliveries" => "deliveries",
                    _ => "property",
                };
                let items =
                    self.storage
                        .corporate_assets_at(character, target, args.id(1)?, which)?;
                Ok(Answer::Rows(self.index.prepare_items(items)?))
            }
            "SearchAssets" => {
                let flag = match args.opt_text(0).unwrap_or("offices") {
                    "offices" => None,
                    "junk" => Some(domain::FLAG_IMPOUNDED),
                    "deliveries" => Some(domain::FLAG_CORP_MARKET),
                    _ => return value(rows(LOCATION_COLUMNS, Vec::new())),
                };
                let found = self.storage.search_corporate_assets(
                    corporation,
                    flag,
                    args.opt_int(1),
                    args.opt_int(2),
                    args.opt_int(3),
                    args.opt_int(4).unwrap_or(0),
                )?;
                value(rows(
                    LOCATION_COLUMNS,
                    found.into_iter().map(|station| row![station]).collect(),
                ))
            }
            // Client code only ever keeps this as a shell it does not read (00105:1919).
            "GetCorporationWallet" => value(Out::None),
            "GetRecruitmentAdRegistryData" => {
                let ad_types = AD_TYPES
                    .iter()
                    .map(|(mask, name, description, group)| row![*mask, "", *name, "", *description, *group])
                    .collect();
                let groups = AD_GROUPS
                    .iter()
                    .map(|(group, name, description)| row![*group, "", *name, "", *description])
                    .collect();
                value(Out::KeyVal(vec![
                    ("types", rows(AD_TYPE_COLUMNS, ad_types)),
                    ("groups", rows(AD_GROUP_COLUMNS, groups)),
                ]))
            }
            "CreateMedal" => {
                let confirmed = args.truth(3);
                if !confirmed {
                    self.storage
                        .require_medal_funds(character, MEDAL_CREATION_MINOR)?;
                    return Ok(Answer::User(UserError::new(
                        UserErrorCode::Named("ConfirmCreatingMedal"),
                        UserErrorArgs::Cost {
                            minor: MEDAL_CREATION_MINOR,
                        },
                    )?));
                }
                let title = args.text(0)?.to_owned();
                let description = args.text(1)?.to_owned();
                if !(3..=100).contains(&title.chars().count()) {
                    return crate::rpc::refuse(UserErrorCode::Named("MedalNameInvalid"));
                }
                if description.chars().count() < 10 {
                    return crate::rpc::refuse(UserErrorCode::Named("MedalDescriptionInvalid2"));
                }
                let parts = medal_parts(args.get(2));
                let (target, medal) = self.storage.create_medal(
                    character,
                    title,
                    description,
                    parts,
                    MEDAL_CREATION_MINOR,
                    now()?,
                )?;
                let recipients = self.members(target)?;
                call.notify("OnCorporationMedalAdded", vec![medal.into()], recipients);
                value(Out::None)
            }
            "GiveMedalToCharacters" => {
                let confirmed = args.truth(3);
                let medal = args.int(0)?;
                let recipients: Vec<i64> = args.ids(1)?.into_iter().map(|id| id as i64).collect();
                if !confirmed {
                    self.storage.require_medal_funds(
                        character,
                        MEDAL_AWARD_MINOR * recipients.len() as i64,
                    )?;
                    return Ok(Answer::User(UserError::new(
                        UserErrorCode::Named("ConfirmGivingMedal"),
                        UserErrorArgs::Cost {
                            minor: MEDAL_AWARD_MINOR * recipients.len() as i64,
                        },
                    )?));
                }
                let reason = args.opt_text(2).unwrap_or_default().to_owned();
                self.storage.give_medal(
                    character,
                    medal,
                    recipients.clone(),
                    reason,
                    MEDAL_AWARD_MINOR,
                    now()?,
                )?;
                call.notify(
                    "OnMedalIssued",
                    vec![medal.into()],
                    recipients.iter().map(|id| *id as u64),
                );
                value(Out::None)
            }
            "GetAllCorpMedals" => {
                let target = args.int(0)?;
                let medals = self.storage.read_rows(q::MEDALS, sql([target]))?;
                let parts = self.storage.read_rows(q::MEDAL_PARTS, sql([target]))?;
                value(Out::Tuple(vec![
                    rows(MEDAL_COLUMNS, sql_cells(medals)),
                    rows(MEDAL_PART_COLUMNS, sql_cells(parts)),
                ]))
            }
            "GetRecipientsOfMedal" => {
                let found = self
                    .storage
                    .read_rows(q::MEDAL_RECIPIENTS, sql([args.int(0)?]))?;
                value(rows(MEDAL_RECIPIENT_COLUMNS, sql_cells(found)))
            }
            "GetMedalStatuses" => value(rows(
                MEDAL_STATUS_COLUMNS,
                vec![
                    row![1_i64, "Remove"],
                    row![2_i64, "Private"],
                    row![3_i64, "Public"],
                ],
            )),
            "GetMedalDetails" => {
                let medal = args.int(0)?;
                let info = self.storage.read_rows(q::MEDAL_INFO, sql([medal]))?;
                value(Out::KeyVal(vec![(
                    "info",
                    Out::List(
                        sql_cells(info)
                            .into_iter()
                            .map(|cells| Out::Row(MEDAL_INFO_COLUMNS, cells))
                            .collect(),
                    ),
                )]))
            }
            "GetCorporation" => {
                let target = if call.key > 0 { call.key } else { corporation };
                match self.corporation(target)? {
                    Some(row) => value(row),
                    None => unavailable(),
                }
            }
            "CanLeaveCurrentCorporation" => {
                value(match self.storage.can_leave_corporation(character)? {
                    None => Out::Tuple(vec![Out::Bool(true), Out::None, Out::None]),
                    // The details fill both prompts that can follow: 'ConfirmRemoveAllRolesDetailed'
                    // (00771:522, {rolelist}) and 'CrpCantQuitNotInStasis' ({char}, {rolelist}).
                    Some(held) => Out::Tuple(vec![
                        Out::Bool(false),
                        Out::Name("CrpCantQuitNotInStasis"),
                        Out::Dict(vec![
                            (Out::Name("char"), (character as i64).into()),
                            (Out::Name("rolelist"), role_list(held).into()),
                        ]),
                    ]),
                })
            }
            "CanBeKickedOut" => {
                let target = args.id(0)?;
                let can = if target == character {
                    self.storage.can_leave_corporation(character)?.is_none()
                } else {
                    self.storage.can_kick(character, target)?
                };
                value(Out::Bool(can))
            }
            "KickOutMember" => {
                self.kick(call, args.id(0)?)?;
                value(Out::None)
            }
            "GetInfoWindowDataForChar" => {
                let target = args.int(0)?;
                let Some(member) = self.member_row(target)? else {
                    return value(Out::None);
                };
                let int_at = |column: &str| -> i64 {
                    MEMBER_COLUMNS
                        .iter()
                        .position(|(name, _)| *name == column)
                        .and_then(|at| match member.get(at) {
                            Some(Cell::Int(value)) => Some(*value),
                            _ => None,
                        })
                        .unwrap_or(0)
                };
                let owner = int_at("corporationID");
                let mask = int_at("titleMask");
                let title = match member.get(2) {
                    Some(Cell::Text(text)) => text.clone(),
                    _ => String::new(),
                };
                let names = self.storage.read_rows(q::TITLES, sql([owner]))?;
                const TITLES: [&str; 16] = [
                    "title1", "title2", "title3", "title4", "title5", "title6", "title7", "title8",
                    "title9", "title10", "title11", "title12", "title13", "title14", "title15",
                    "title16",
                ];
                let mut fields = vec![
                    ("corpID", owner.into()),
                    (
                        "allianceID",
                        self.storage.corporation_alliance(owner)?.into(),
                    ),
                    ("title", title.into()),
                ];
                for (index, key) in TITLES.into_iter().enumerate() {
                    let bit = 1_i64 << index;
                    let held = mask & bit != 0;
                    let name = names
                        .iter()
                        .find(|row| int_of(&row[0]) == bit)
                        .and_then(|row| match &row[1] {
                            Value::Text(text) => Some(text.clone()),
                            _ => None,
                        });
                    fields.push((
                        key,
                        if held {
                            Out::Text(name.unwrap_or_default())
                        } else {
                            Out::None
                        },
                    ));
                }
                value(Out::KeyVal(fields))
            }
            "UpdateCorporation" => {
                let description = args.opt_text(0).unwrap_or_default().to_owned();
                let url = args.opt_text(1).unwrap_or_default().to_owned();
                let tax = args.float(2).unwrap_or(0.0);
                let recruiting = args.truth(3);
                let names = ["description", "url", "taxRate", "isRecruiting"];
                let mut old = self
                    .previous(call.corporation() as i64, &names)?
                    .into_iter();
                let target = self.storage.update_corporation(
                    character,
                    description.clone(),
                    url.clone(),
                    tax,
                    recruiting,
                )?;
                self.corporation_changed(
                    call,
                    target,
                    vec![
                        ("description", old.next().unwrap_or(Out::None), description.into()),
                        ("url", old.next().unwrap_or(Out::None), url.into()),
                        ("taxRate", old.next().unwrap_or(Out::None), tax.into()),
                        (
                            "isRecruiting",
                            old.next().unwrap_or(Out::None),
                            i64::from(recruiting).into(),
                        ),
                    ],
                )?;
                value(Out::None)
            }
            "UpdateLogo" => {
                let shape = [args.opt_int(0), args.opt_int(1), args.opt_int(2)];
                let color = [args.opt_int(3), args.opt_int(4), args.opt_int(5)];
                let typeface = args.opt_int(6);
                let names = ["shape1", "shape2", "shape3", "color1", "color2", "color3", "typeface"];
                let old = self.previous(call.corporation() as i64, &names)?;
                let target = self.storage.update_corporation_logo(
                    character,
                    shape,
                    color,
                    typeface,
                    now()?,
                )?;
                let new = [shape[0], shape[1], shape[2], color[0], color[1], color[2], typeface];
                let pairs = names
                    .into_iter()
                    .zip(old)
                    .zip(new)
                    .map(|((name, old), new)| (name, old, new.into()))
                    .collect();
                self.corporation_changed(call, target, pairs)?;
                value(Out::None)
            }
            "UpdateDivisionNames" => {
                let name = |index: usize| args.opt_text(index).unwrap_or_default().to_owned();
                let divisions: [String; 7] = std::array::from_fn(name);
                // Position 7 is the localized master wallet label, which is not editable.
                let wallets: [String; 6] = std::array::from_fn(|index| name(index + 8));
                let old = self.previous(
                    call.corporation() as i64,
                    &[
                        "division1",
                        "division2",
                        "division3",
                        "division4",
                        "division5",
                        "division6",
                        "division7",
                        "walletDivision2",
                        "walletDivision3",
                        "walletDivision4",
                        "walletDivision5",
                        "walletDivision6",
                        "walletDivision7",
                    ],
                )?;
                let target = self.storage.update_corporation_divisions(
                    character,
                    divisions.clone(),
                    wallets.clone(),
                )?;
                const DIVISIONS: [&str; 7] = [
                    "division1",
                    "division2",
                    "division3",
                    "division4",
                    "division5",
                    "division6",
                    "division7",
                ];
                const WALLETS: [&str; 6] = [
                    "walletDivision2",
                    "walletDivision3",
                    "walletDivision4",
                    "walletDivision5",
                    "walletDivision6",
                    "walletDivision7",
                ];
                let mut old = old.into_iter();
                let mut pairs = Vec::new();
                for (key, text) in DIVISIONS.into_iter().zip(divisions) {
                    pairs.push((key, old.next().unwrap_or(Out::None), text.into()));
                }
                for (key, text) in WALLETS.into_iter().zip(wallets) {
                    pairs.push((key, old.next().unwrap_or(Out::None), text.into()));
                }
                self.corporation_changed(call, target, pairs)?;
                value(Out::None)
            }
            "UpdateCorporationAbilities" => {
                let mut old = self
                    .previous(
                        call.corporation() as i64,
                        &["memberLimit", "allowedMemberRaceIDs"],
                    )?
                    .into_iter();
                let (target, limit, races) =
                    self.storage.update_corporation_abilities(character)?;
                self.corporation_changed(
                    call,
                    target,
                    vec![
                        ("memberLimit", old.next().unwrap_or(Out::None), limit.into()),
                        (
                            "allowedMemberRaceIDs",
                            old.next().unwrap_or(Out::None),
                            races.into(),
                        ),
                    ],
                )?;
                value(Out::Bool(true))
            }
            "GetSuggestedTickerNames" => {
                let name = args.text(0)?.to_owned();
                let mut suggestions = Vec::new();
                for candidate in ticker_candidates(&name) {
                    let taken = !self
                        .storage
                        .read_rows(
                            q::TICKER_EXISTS,
                            vec![Value::Text(crucysian_domain::text::name_key(&candidate))],
                        )?
                        .is_empty();
                    if !taken {
                        suggestions.push(row![candidate]);
                    }
                }
                value(rows(TICKER_COLUMNS, suggestions))
            }
            "GetSuggestedAllianceShortNames" => {
                let name = args.text(0)?.to_owned();
                value(rows(
                    SHORT_NAME_COLUMNS,
                    ticker_candidates(&name)
                        .into_iter()
                        .map(|c| row![c])
                        .collect(),
                ))
            }
            "GetMember" => match self.member_row(args.int(0)?)? {
                Some(cells) => value(wire::row(MEMBER_COLUMNS, cells)),
                None => value(Out::None),
            },
            "GetMembersPaged" => {
                const PER_PAGE: i64 = 50;
                let page = args.int(0)?.max(1);
                let total = self.members(corporation)?.len() as i64;
                let cells = self.member_rows(
                    q::MEMBERS_PAGE,
                    sql([corporation, PER_PAGE, (page - 1) * PER_PAGE]),
                )?;
                value(Out::Instance(
                    "util.PagedResultSet",
                    vec![
                        ("collection", rows(MEMBER_COLUMNS, cells)),
                        ("totalCount", total.into()),
                        ("page", (page - 1).into()),
                        ("perPage", PER_PAGE.into()),
                    ],
                ))
            }
            "GetMembersByIds" => {
                let mut cells = Vec::new();
                for id in args.ids(0)? {
                    cells.extend(self.member_row(id as i64)?);
                }
                value(Out::List(
                    cells
                        .into_iter()
                        .map(|c| wire::row(MEMBER_COLUMNS, c))
                        .collect(),
                ))
            }
            "UpdateMember" => {
                let edit = MemberEdit {
                    character: args.int(0)?,
                    title: args.opt_text(1).map(str::to_owned),
                    division: args.opt_int(2),
                    squadron: args.opt_int(3),
                    masks: std::array::from_fn(|index| args.opt_int(index + 4)),
                    base: args.opt_int(12),
                    title_mask: args.opt_int(13),
                    block_roles: args.get(14).and_then(In::as_int).map(|v| v != 0),
                };
                let edited = self.storage.update_member(character, edit, now()?)?;
                self.after_member_edit(call, &edited)?;
                value(Out::None)
            }
            "UpdateMembers" => {
                let edits = member_edits_from_rowset(args.get(0))?;
                let edited = self.storage.update_members(character, edits, now()?)?;
                for edit in &edited {
                    self.after_member_edit(call, edit)?;
                }
                value(Out::None)
            }
            "ExecuteActions" => self.execute_actions(call, &args),
            "SetAccountKey" => {
                let key = args.int(0)?;
                let old = self.storage.set_corporation_account_key(character, key)?;
                call.change_context(character, vec![(b"corpAccountKey", Some(old), Some(key))]);
                value(Out::None)
            }
            "MemberCanRunForCEO" => {
                let eligible = self.storage.member_can_run_for_ceo(character)?;
                value(Out::Bool(eligible))
            }
            "GetNumberOfPotentialCEOs" => {
                value(self.storage.potential_ceo_count(character)?.into())
            }
            "ResignFromCEO" => {
                let successor = args.get(0).and_then(In::as_int).map(|id| id as u64);
                match self.storage.resign_ceo(character, successor, now()?)? {
                    ResignOutcome::Candidates(list) => {
                        value(Out::List(list.into_iter().map(Out::Int).collect()))
                    }
                    ResignOutcome::Replaced {
                        corporation: target,
                        successor,
                    } => {
                        self.corporation_changed(
                            call,
                            target,
                            vec![("ceoID", (character as i64).into(), successor.into())],
                        )?;
                        let all = domain::ceo_roles();
                        let none = CorporationRoles::default();
                        call.change_context(character, role_changes(&all, &none));
                        call.change_context(successor as u64, role_changes(&none, &all));
                        value(Out::None)
                    }
                    // Destroying the corporation moves the last member, which is the
                    // registry's membership transition, not this method's.
                    ResignOutcome::LastMember { .. } => unavailable(),
                }
            }
            "GetMemberIDsWithMoreThanAvgShares" => {
                let found = self
                    .storage
                    .read_rows(q::ABOVE_AVERAGE_SHARES, sql([corporation]))?;
                value(Out::List(
                    found
                        .into_iter()
                        .map(|r| int_of(&r[0]))
                        .map(Out::Int)
                        .collect(),
                ))
            }
            "GetMemberIDsByQuery" => {
                let members = self.member_rows(q::MEMBERS, sql([corporation]))?;
                let names = self.storage.read_rows(MEMBER_NAMES, sql([corporation]))?;
                let found = run_member_query(&members, &names, args.get(0));
                value(Out::List(found.into_iter().map(Out::Int).collect()))
            }
            "GetMemberTrackingInfo" | "GetMemberTrackingInfoSimple" => {
                let full = method == "GetMemberTrackingInfo";
                let mut out = Vec::new();
                for row in self
                    .storage
                    .read_rows(q::MEMBER_TRACKING, sql([corporation]))?
                {
                    let Value::Blob(masks) = &row[2] else {
                        continue;
                    };
                    let mask = |index: usize| -> i64 {
                        i64::from_le_bytes(
                            masks[index * 8..index * 8 + 8].try_into().unwrap_or([0; 8]),
                        )
                    };
                    let (ship, location) = (row[6].clone(), row[7].clone());
                    let (logon, logoff) = (row[8].clone(), row[9].clone());
                    // Hours since last online; any negative value reads as online
                    // (00520:52), and no record reads as "More than a month" (00520:50).
                    let online = match &row[0] {
                        Value::Integer(id) => call.is_online(*id as u64),
                        _ => false,
                    };
                    // Last seen: the later of logon and logoff. A logon after the
                    // last logoff means the server stopped while they played; that
                    // logon is when they were last known online (our reading).
                    let seen = [&logon, &logoff]
                        .into_iter()
                        .filter_map(|v| match v {
                            Value::Integer(t) => Some(*t),
                            _ => None,
                        })
                        .max();
                    let last_online = match (online, seen) {
                        (true, _) => Cell::Float(-1.0),
                        (false, Some(seen)) => {
                            let now = i64::try_from(crate::clock::filetime_now()?)?;
                            Cell::Float(now.saturating_sub(seen).max(0) as f64 / crucysian_domain::clock::FILETIME_HOUR as f64)
                        }
                        (false, None) => Cell::Null,
                    };
                    out.push(vec![
                        wire::cell(row[0].clone()),
                        wire::cell(row[1].clone()),
                        mask(0).into(),
                        mask(5).into(),
                        wire::cell(row[3].clone()),
                        wire::cell(row[4].clone()),
                        wire::cell(row[5].clone()),
                        last_online,
                        if full { wire::cell(ship) } else { Cell::Null },
                        if full {
                            wire::cell(location)
                        } else {
                            Cell::Null
                        },
                        if full { wire::cell(logon) } else { Cell::Null },
                        if full { wire::cell(logoff) } else { Cell::Null },
                    ]);
                }
                value(rows(TRACKING_COLUMNS, out))
            }
            "GetRentalDetailsPlayer" | "GetRentalDetailsCorp" => value(Out::List(vec![])),
            "GetRoles" => {
                let list = ROLES
                    .iter()
                    .enumerate()
                    .map(|(index, (name, bit, _))| {
                        row![
                            (index + 1) as i64,
                            *bit,
                            *name,
                            ROLE_SHORT_NAME_MESSAGE + index as i64,
                            ROLE_DESCRIPTION_MESSAGE + index as i64
                        ]
                    })
                    .collect();
                value(rows(ROLE_COLUMNS, list))
            }
            "GetRoleGroups" => {
                let general = ROLES.iter().map(|r| r.1).fold(0, |a, b| a | b)
                    & !(HANGAR_ROLES | CONTAINER_ROLES | ACCOUNT_ROLES);
                let list = vec![
                    row![
                        0_i64,
                        general,
                        "General",
                        60117_i64,
                        0_i64,
                        "roles",
                        "grantableRoles"
                    ],
                    row![
                        1_i64,
                        ACCOUNT_ROLES,
                        "Accounting",
                        60119_i64,
                        1_i64,
                        "roles",
                        "grantableRoles"
                    ],
                    row![
                        2_i64,
                        HANGAR_ROLES,
                        "HangarAccessHQ",
                        60120_i64,
                        1_i64,
                        "rolesAtHQ",
                        "grantableRolesAtHQ"
                    ],
                    row![
                        3_i64,
                        CONTAINER_ROLES,
                        "ContainerAccessHQ",
                        60121_i64,
                        1_i64,
                        "rolesAtHQ",
                        "grantableRolesAtHQ"
                    ],
                    row![
                        4_i64,
                        HANGAR_ROLES,
                        "HangarAccessBase",
                        60122_i64,
                        1_i64,
                        "rolesAtBase",
                        "grantableRolesAtBase"
                    ],
                    row![
                        5_i64,
                        CONTAINER_ROLES,
                        "ContainerAccessBase",
                        60123_i64,
                        1_i64,
                        "rolesAtBase",
                        "grantableRolesAtBase"
                    ],
                    row![
                        6_i64,
                        HANGAR_ROLES,
                        "HangarAccessOther",
                        60124_i64,
                        1_i64,
                        "rolesAtOther",
                        "grantableRolesAtOther"
                    ],
                    row![
                        7_i64,
                        CONTAINER_ROLES,
                        "ContainerAccessOther",
                        60125_i64,
                        1_i64,
                        "rolesAtOther",
                        "grantableRolesAtOther"
                    ],
                ];
                value(rows(ROLE_GROUP_COLUMNS, list))
            }
            "GetLockedItemLocations" => {
                let found = self
                    .storage
                    .read_rows(q::LOCKED_LOCATIONS, sql([corporation]))?;
                value(Out::List(
                    found.into_iter().map(|r| Out::Int(int_of(&r[0]))).collect(),
                ))
            }
            "GetLockedItemsByLocation" => {
                let found = self
                    .storage
                    .read_rows(q::LOCKED_ITEMS, sql([corporation, args.int(0)?]))?;
                value(Out::Indexed(LOCKED_COLUMNS, "itemID", sql_cells(found)))
            }
            // Voice is an external service this server does not provide.
            "AddToVoiceChat" => value(Out::Bool(false)),
            "GetBulletins" => {
                let found = self.storage.read_rows(q::BULLETINS, sql([corporation]))?;
                value(rows(BULLETIN_COLUMNS, sql_cells(found)))
            }
            "AddBulletin" => {
                let (title, body) = (args.text(0)?.to_owned(), args.text(1)?.to_owned());
                let existing = args
                    .keyword("bulletinID")
                    .and_then(In::as_int)
                    .or(args.opt_int(2));
                let seen = args
                    .keyword("editDateTime")
                    .and_then(In::as_int)
                    .or(args.opt_int(3));
                self.storage.add_bulletin(
                    character,
                    corporation,
                    title,
                    body,
                    existing,
                    seen,
                    now()?,
                )?;
                value(Out::None)
            }
            "DeleteBulletin" => {
                self.storage
                    .delete_bulletin(character, corporation, args.int(0)?)?;
                value(Out::None)
            }
            "GetCorporateContacts" => {
                let found = self.storage.read_rows(q::CONTACTS, sql([corporation]))?;
                value(Out::Indexed(CONTACT_COLUMNS, "contactID", sql_cells(found)))
            }
            "AddCorporateContact" | "EditCorporateContact" => {
                self.storage.set_owner_contacts(
                    corporation,
                    vec![args.int(0)?],
                    Some(args.float(1)?),
                )?;
                value(Out::None)
            }
            "RemoveCorporateContacts" => {
                let ids = args.ids(0)?.into_iter().map(|id| id as i64).collect();
                self.storage.set_owner_contacts(corporation, ids, None)?;
                value(Out::None)
            }
            "EditContactsRelationshipID" => {
                let ids = args.ids(0)?.into_iter().map(|id| id as i64).collect();
                self.storage
                    .set_owner_contacts(corporation, ids, Some(args.float(1)?))?;
                value(Out::None)
            }
            "GetLabels" => {
                let found = self.storage.read_rows(q::LABELS, sql([corporation]))?;
                value(Out::Indexed(LABEL_COLUMNS, "labelID", sql_cells(found)))
            }
            "CreateLabel" => {
                let color = args
                    .opt_int(1)
                    .or(args.keyword("color").and_then(In::as_int))
                    .unwrap_or(0);
                value(
                    self.storage
                        .create_owner_label(corporation, args.text(0)?.to_owned(), color)?
                        .into(),
                )
            }
            "DeleteLabel" => {
                self.storage.delete_owner_label(corporation, args.int(0)?)?;
                value(Out::None)
            }
            "EditLabel" => {
                let name = args.opt_text(1).map(str::to_owned).or(args
                    .keyword("name")
                    .and_then(In::as_text)
                    .map(str::to_owned));
                let color = args
                    .opt_int(2)
                    .or(args.keyword("color").and_then(In::as_int));
                self.storage
                    .edit_owner_label(corporation, args.int(0)?, name, color)?;
                value(Out::None)
            }
            "AssignLabels" | "RemoveLabels" => {
                let ids = args.ids(0)?.into_iter().map(|id| id as i64).collect();
                self.storage.assign_owner_labels(
                    corporation,
                    ids,
                    args.int(1)?,
                    method == "AssignLabels",
                )?;
                value(Out::None)
            }
            "GetTitles" => {
                // Every corporation has the same 16 title slots, single-bit IDs 1..2^15;
                // the client names an empty one "Untitled N" (00393:61, 00069:793). Slots
                // nobody has edited yet are blank with no roles.
                let found = sql_cells(self.storage.read_rows(q::TITLES, sql([corporation]))?);
                let titles = (0..16)
                    .map(|bit| {
                        let id = 1_i64 << bit;
                        found
                            .iter()
                            .find(|row| matches!(row.first(), Some(Cell::Int(saved)) if *saved == id))
                            .cloned()
                            .unwrap_or_else(|| {
                                let mut row = vec![Cell::Int(id), Cell::Text(String::new())];
                                row.resize(TITLE_COLUMNS.len(), Cell::Int(0));
                                row
                            })
                    })
                    .collect();
                value(Out::Indexed(TITLE_COLUMNS, "titleID", titles))
            }
            "UpdateTitle" => {
                let title = TitleEdit {
                    title_id: args.int(0)?,
                    name: args.opt_text(1).unwrap_or_default().to_owned(),
                    masks: std::array::from_fn(|index| args.opt_int(index + 2).unwrap_or(0)),
                };
                self.titles_changed(call, vec![title])?;
                value(Out::None)
            }
            "UpdateTitles" => {
                self.titles_changed(call, titles_from_rowset(args.get(0))?)?;
                value(Out::None)
            }
            "DeleteTitle" => {
                let title = args.int(0)?;
                let target = self.storage.delete_title(character, title)?;
                let members = self.members(target)?;
                call.notify(
                    "OnTitleChanged",
                    vec![
                        target.into(),
                        title.into(),
                        change(vec![("titleID", title.into(), Out::None)]),
                    ],
                    members,
                );
                value(Out::None)
            }
            "GetSharesByShareholder" => {
                let holder = if args.truth(0) {
                    corporation
                } else {
                    character as i64
                };
                let found = self.storage.read_rows(q::SHARES_BY_HOLDER, sql([holder]))?;
                value(rows(SHARE_COLUMNS, sql_cells(found)))
            }
            "GetShareholders" => {
                let found = self
                    .storage
                    .read_rows(q::SHAREHOLDERS, sql([args.int(0)?]))?;
                value(Out::Indexed(
                    SHAREHOLDER_COLUMNS,
                    "shareholderID",
                    sql_cells(found),
                ))
            }
            "MoveCompanyShares" | "MovePrivateShares" => {
                let company = method == "MoveCompanyShares";
                let target = args.int(0)?;
                let moved = self.storage.move_shares(
                    character,
                    target,
                    company,
                    args.int(1)?,
                    args.int(2)?,
                )?;
                let recipients = self.members(corporation)?;
                for (holder, before, after) in [
                    (moved.from, moved.from_before, moved.from_after),
                    (moved.to, moved.to_before, moved.to_after),
                ] {
                    call.notify(
                        "OnShareChange",
                        vec![
                            holder.into(),
                            target.into(),
                            change(vec![
                                (
                                    "shareholderID",
                                    (before > 0).then_some(holder).into(),
                                    (after > 0).then_some(holder).into(),
                                ),
                                (
                                    "corporationID",
                                    (before > 0).then_some(target).into(),
                                    (after > 0).then_some(target).into(),
                                ),
                                (
                                    "shares",
                                    (before > 0).then_some(before).into(),
                                    (after > 0).then_some(after).into(),
                                ),
                            ]),
                        ],
                        recipients.iter().copied().chain([holder as u64]),
                    );
                }
                value(Out::None)
            }
            "PayoutDividend" => {
                let minor = (args.float(1)? * 100.0).round() as i64;
                let (target, paid) =
                    self.storage
                        .pay_dividend(character, args.truth(0), minor, now()?)?;
                let balance = self.division_balance(target, MASTER_ACCOUNT_KEY)?;
                let members = self.members(target)?;
                call.notify(
                    "OnAccountChange",
                    vec!["cash".into(), target.into(), balance.into()],
                    members,
                );
                for recipient in paid {
                    call.notify(
                        "OnAccountChange",
                        vec!["cash".into(), recipient.into(), Out::None],
                        [recipient as u64],
                    );
                }
                value(Out::None)
            }
            "GetVoteCasesByCorporation" => {
                let target = args.int(0)?;
                let stamp = now()? as i64;
                let found = match args.opt_int(1).unwrap_or(0) {
                    2 => self
                        .storage
                        .read_rows(q::VOTE_CASES_OPEN, sql([target, stamp]))?,
                    1 => {
                        let limit = args.opt_int(2).filter(|n| *n > 0).unwrap_or(i64::MAX);
                        self.storage
                            .read_rows(q::VOTE_CASES_CLOSED, sql([target, stamp, limit]))?
                    }
                    _ => self.storage.read_rows(q::VOTE_CASES, sql([target]))?,
                };
                value(Out::Indexed(
                    VOTE_CASE_COLUMNS,
                    "voteCaseID",
                    sql_cells(found),
                ))
            }
            "GetVoteCaseOptions" => {
                let found = self
                    .storage
                    .read_rows(q::VOTE_OPTIONS, sql([args.int(1)?]))?;
                value(Out::Indexed(
                    VOTE_OPTION_COLUMNS,
                    "optionID",
                    sql_cells(found),
                ))
            }
            "GetVotes" => {
                let found = self.storage.read_rows(q::VOTES, sql([args.int(1)?]))?;
                // OnCorporationVoteChanged adds rows from this header by name (01015:135).
                value(Out::PythonIndexed(VOTE_COLUMNS, "characterID", sql_cells(found)))
            }
            "InsertVoteCase" => self.insert_vote_case(call, &args),
            "InsertVote" => {
                let (target, case, option) = (args.int(0)?, args.int(1)?, args.int(2)?);
                let (before, votes) =
                    self.storage
                        .insert_vote(character, target, case, option, now()? as i64)?;
                let members = self.members(target)?;
                call.notify(
                    "OnCorporationVoteChanged",
                    vec![
                        target.into(),
                        case.into(),
                        (character as i64).into(),
                        change(vec![
                            ("characterID", Out::None, (character as i64).into()),
                            ("optionID", Out::None, option.into()),
                        ]),
                    ],
                    members.iter().copied(),
                );
                call.notify(
                    "OnCorporationVoteCaseOptionChanged",
                    vec![
                        target.into(),
                        case.into(),
                        option.into(),
                        // An update, not an add: the total before this vote is the old
                        // value, or the client drops the change (00325:43).
                        change(vec![(
                            "votesFor",
                            Out::Float(before as f64),
                            Out::Float(votes as f64),
                        )]),
                    ],
                    members,
                );
                value(Out::None)
            }
            "CanViewVotes" => {
                let target = args.int(0)?;
                let held = self
                    .storage
                    .read_rows(q::SHARES_BY_HOLDER, sql([character as i64]))?;
                value(Out::Bool(
                    target == corporation || held.iter().any(|r| int_of(&r[0]) == target),
                ))
            }
            "GetSanctionedActionsByCorporation" => {
                let target = args.int(0)?;
                let stamp = now()? as i64;
                let state = args.opt_int(1).unwrap_or(0);
                let found = self.storage.read_rows(q::SANCTIONED, sql([target]))?;
                let wanted = found
                    .into_iter()
                    .filter(|row| {
                        let (expires, effect) = (int_of(&row[6]), int_of(&row[8]));
                        match state {
                            1 => effect == 1,
                            2 => effect == 0 && expires > stamp,
                            _ => effect == 0,
                        }
                    })
                    .collect();
                value(rows(SANCTIONED_COLUMNS, sql_cells(wanted)))
            }
            "UpdateSanctionedAction" => {
                let case = args.int(0)?;
                let effect = args.truth(1);
                let stamp = now()? as i64;
                let action = self
                    .storage
                    .implement_sanctioned_action(character, case, effect, stamp)?;
                let members = self.members(action.corporation)?;
                call.notify(
                    "OnSanctionedActionChanged",
                    vec![
                        action.corporation.into(),
                        case.into(),
                        change(vec![
                            ("inEffect", 0_i64.into(), i64::from(effect).into()),
                            ("actedUpon", 0_i64.into(), 1_i64.into()),
                            ("timeActedUpon", Out::None, stamp.into()),
                        ]),
                    ],
                    members,
                );
                if let Some((war, declared_by)) = action.war {
                    crate::alliance_domain::AllianceDomain {
                        storage: self.storage.clone(),
                    }
                    .war_declared(
                        call,
                        war,
                        declared_by,
                        action.parameter,
                        stamp,
                    )?;
                }
                if effect && action.kind == domain::VOTE_KICK && action.parameter > 0 {
                    self.kick(call, action.parameter as u64)?;
                }
                value(Out::None)
            }
            "GetApplications" => {
                let found = self
                    .storage
                    .read_rows(q::APPLICATIONS, sql([corporation]))?;
                value(Out::Indexed(
                    APPLICATION_COLUMNS,
                    "characterID",
                    sql_cells(found),
                ))
            }
            "GetMyApplications" => {
                let found = self
                    .storage
                    .read_rows(q::MY_APPLICATIONS, sql([character as i64]))?;
                value(rows(APPLICATION_COLUMNS, sql_cells(found)))
            }
            "InsertApplication" => {
                let (target, text) = (args.id(0)?, args.opt_text(1).unwrap_or_default().to_owned());
                let stamp = now()?;
                self.storage
                    .insert_application(character, target, text.clone(), stamp)?;
                let managers = self.members(target as i64)?;
                let row = domain::ApplicationRow {
                    corporation: target as i64,
                    character: character as i64,
                    text: Some(text),
                    status: domain::APPLIED_BY_CHARACTER,
                    filetime: stamp as i64,
                };
                call.notify(
                    "OnCorporationApplicationChanged",
                    vec![
                        (character as i64).into(),
                        (target as i64).into(),
                        application_change(None, Some(&row)),
                    ],
                    managers.into_iter().chain([character]),
                );
                value(Out::None)
            }
            "UpdateApplicationOffer" => {
                let (applicant, text, status) = (
                    args.id(0)?,
                    args.opt_text(1).unwrap_or_default().to_owned(),
                    args.int(2)?,
                );
                let stamp = now()?;
                // The applicant's session facts as they are, for real olds if they join.
                let before = self.storage.corporation_session_facts(applicant)?;
                let answered =
                    self.storage
                        .answer_application(character, applicant, text.clone(), status, stamp)?;
                let (target, accepted) = (answered.corporation, answered.accepted);
                let members = self.members(target)?;
                let before_row = domain::ApplicationRow {
                    corporation: target,
                    character: applicant as i64,
                    text: answered.previous_text.clone(),
                    status: answered.previous_status,
                    filetime: answered.previous_filetime,
                };
                let after_row = domain::ApplicationRow {
                    text: Some(text),
                    status,
                    filetime: stamp as i64,
                    ..before_row.clone()
                };
                // An update with real olds, or the client takes it for an add (00820:32).
                call.notify(
                    "OnCorporationApplicationChanged",
                    vec![
                        (applicant as i64).into(),
                        target.into(),
                        application_change(Some(&before_row), Some(&after_row)),
                    ],
                    members.iter().copied().chain([applicant]),
                );
                if accepted {
                    // Joining consumes the application, so both caches drop it: the
                    // applicant's survives a corporation change (00820:16) and would
                    // otherwise open in place of a new application (00069:518).
                    call.notify(
                        "OnCorporationApplicationChanged",
                        vec![
                            (applicant as i64).into(),
                            target.into(),
                            application_change(Some(&after_row), None),
                        ],
                        members.iter().copied().chain([applicant]),
                    );
                    let from = answered.previous_corporation;
                    call.notify(
                        "OnCorporationMemberChanged",
                        vec![
                            (applicant as i64).into(),
                            change(vec![("corporationID", from.into(), target.into())]),
                        ],
                        members,
                    );
                    let after = self.storage.corporation_session_facts(applicant)?;
                    call.change_context(
                        applicant,
                        corporation_move_changes(from, target, &before, &after),
                    );
                }
                value(Out::None)
            }
            "DeleteApplication" => {
                let (target, applicant) = (args.id(0)?, args.id(1)?);
                if let Some(removed) = self.storage.delete_application(character, target, applicant)? {
                    // The withdrawing client fakes its own removal (00820:113); the
                    // corporation's side learns it from here.
                    let managers = self.members(target as i64)?;
                    call.notify(
                        "OnCorporationApplicationChanged",
                        vec![
                            (applicant as i64).into(),
                            (target as i64).into(),
                            application_change(Some(&removed), None),
                        ],
                        managers.into_iter().chain([applicant]),
                    );
                }
                value(Out::None)
            }
            "GetRecruitmentAdsForCorporation" => {
                let found = self
                    .storage
                    .read_rows(q::ADS, sql([corporation, now()? as i64]))?;
                value(rows(AD_COLUMNS, sql_cells(found)))
            }
            "CreateRecruitmentAd" => {
                let days = args.int(0)?;
                if !(3..=28).contains(&days) {
                    return Ok(Answer::Public(PublicError::BadRequest));
                }
                let recruiters = args.ids(5)?.into_iter().map(|id| id as i64).collect();
                let cost = (days * 250_000 + 500_000) * 100;
                let (target, ad) = self.storage.create_recruitment_ad(
                    character,
                    days,
                    args.int(1)?,
                    args.opt_int(2),
                    args.opt_text(3).unwrap_or_default().to_owned(),
                    args.opt_int(4).unwrap_or(0),
                    recruiters,
                    args.opt_text(6).unwrap_or_default().to_owned(),
                    now()? as i64,
                    cost,
                )?;
                let members = self.members(target)?;
                // An add carries every column: the client builds the row from its header
                // (00450:39).
                let row = self.ad_row(target, ad)?;
                call.notify(
                    "OnCorporationRecruitmentAdChanged",
                    vec![target.into(), ad.into(), ad_change(None, row)],
                    members,
                );
                value(Out::None)
            }
            "UpdateRecruitmentAd" => {
                let (ad, days) = (args.int(0)?, args.opt_int(6).unwrap_or(0));
                let recruiters = args.ids(4)?.into_iter().map(|id| id as i64).collect();
                let before = self.ad_row(corporation, ad)?;
                let target = self.storage.update_recruitment_ad(
                    character,
                    ad,
                    args.int(1)?,
                    args.opt_text(2).unwrap_or_default().to_owned(),
                    args.opt_int(3).unwrap_or(0),
                    recruiters,
                    args.opt_text(5).unwrap_or_default().to_owned(),
                    days,
                    now()? as i64,
                    days * 250_000 * 100,
                )?;
                let members = self.members(target)?;
                let after = self.ad_row(target, ad)?;
                call.notify(
                    "OnCorporationRecruitmentAdChanged",
                    vec![target.into(), ad.into(), ad_change(Some(before), after)],
                    members,
                );
                value(Out::None)
            }
            "DeleteRecruitmentAd" => {
                let ad = args.int(0)?;
                let target = self.storage.delete_recruitment_ad(character, ad)?;
                let members = self.members(target)?;
                call.notify(
                    "OnCorporationRecruitmentAdChanged",
                    vec![
                        target.into(),
                        ad.into(),
                        change(vec![("adID", ad.into(), Out::None)]),
                    ],
                    members,
                );
                value(Out::None)
            }
            "GetRecruiters" => {
                let found = self
                    .storage
                    .read_rows(q::RECRUITERS, sql([args.int(0)?, args.int(1)?]))?;
                value(Out::List(
                    found.into_iter().map(|r| Out::Int(int_of(&r[0]))).collect(),
                ))
            }
            "GetRecruitmentAdsByCriteria" => {
                let found = self.storage.read_rows(
                    q::AD_SEARCH,
                    sql([
                        now()? as i64,
                        args.int(0)?,
                        args.opt_int(2).unwrap_or(0),
                        args.opt_int(3).unwrap_or(i64::MAX),
                    ]),
                )?;
                let found = found
                    .into_iter()
                    .filter(|row| !args.truth(1) || !matches!(row[2], Value::Null))
                    .collect();
                value(Out::List(
                    sql_cells(found)
                        .into_iter()
                        .map(|c| wire::row(AD_SEARCH_COLUMNS, c))
                        .collect(),
                ))
            }
            "GetWalletDivisionsInfo" => {
                let found = self.storage.read_rows(q::DIVISIONS, sql([corporation]))?;
                let list = found
                    .into_iter()
                    .map(|row| {
                        vec![
                            wire::cell(row[0].clone()),
                            Cell::Float(int_of(&row[1]) as f64 / 100.0),
                        ]
                    })
                    .collect();
                value(rows(DIVISION_COLUMNS, list))
            }
            // `account` hands the corporate branches of its methods to this domain.
            "GetCashBalance" => {
                let facts = self.storage.corporation_session_facts(character)?;
                if facts.roles.roles as i64 & WALLET_READ_ROLES == 0 {
                    return crate::rpc::refuse(UserErrorCode::Named("CrpAccessDenied"));
                }
                let key = args
                    .opt_int(1)
                    .or(args.keyword("accountKey").and_then(In::as_int))
                    .unwrap_or(facts.account_key);
                value(Out::Float(self.division_balance(corporation, key)?))
            }
            "GetJournal" => {
                let facts = self.storage.corporation_session_facts(character)?;
                if facts.roles.roles as i64 & WALLET_READ_ROLES == 0 {
                    return crate::rpc::refuse(UserErrorCode::Named("CrpAccessDenied"));
                }
                let at = |index: usize, name: &str| {
                    args.opt_int(index)
                        .or(args.keyword(name).and_then(In::as_int))
                };
                let key = at(0, "accountKey").unwrap_or(facts.account_key);
                // A date means everything up to the end of that day, as the personal one does.
                let before = at(1, "fromDate").map(|date| (date / DAY_FILETIME + 1) * DAY_FILETIME);
                let reverse = args.truth(5)
                    || args
                        .keyword("rev")
                        .is_some_and(|v| v.as_int().unwrap_or(0) != 0);
                let query = if reverse {
                    q::DIVISION_JOURNAL_BACK
                } else {
                    q::DIVISION_JOURNAL_FORWARD
                };
                let parameters = vec![
                    Value::Integer(corporation),
                    Value::Integer(key),
                    before.map_or(Value::Null, Value::Integer),
                    at(2, "entryTypeID").map_or(Value::Null, Value::Integer),
                    at(4, "transactionID").map_or(Value::Null, Value::Integer),
                ];
                let mut found = self.storage.read_rows(query, parameters)?;
                if !reverse {
                    found.reverse();
                }
                let lines = found
                    .into_iter()
                    .map(|row| {
                        let mut cells: Vec<Cell> = row.into_iter().map(wire::cell).collect();
                        for at in [6, 7] {
                            if let Cell::Int(minor) = cells[at] {
                                cells[at] = Cell::Float(minor as f64 / 100.0);
                            }
                        }
                        cells
                    })
                    .collect();
                value(rows(JOURNAL_COLUMNS, lines))
            }
            "GiveCash" => {
                let to = args.int(0)?;
                let minor = (args.float(1)? * 100.0).round() as i64;
                let reason = args
                    .opt_text(2)
                    .or(args.keyword("reason").and_then(In::as_text))
                    .unwrap_or_default()
                    .to_owned();
                let key = args
                    .opt_int(3)
                    .or(args.keyword("toAccountKey").and_then(In::as_int))
                    .unwrap_or(domain::FIRST_DIVISION);
                let (own_after, division_after) = self.storage.give_cash_to_corporation(
                    character,
                    to,
                    key,
                    minor,
                    reason,
                    now()?,
                )?;
                call.notify(
                    "OnAccountChange",
                    vec![
                        "cash".into(),
                        (character as i64).into(),
                        (own_after as f64 / 100.0).into(),
                    ],
                    [character],
                );
                let members = self.members(to)?;
                call.notify(
                    "OnAccountChange",
                    vec![
                        Self::balance_key(key)?,
                        to.into(),
                        (division_after as f64 / 100.0).into(),
                    ],
                    members,
                );
                value(Out::None)
            }
            "GiveCashFromCorpAccount" => {
                let minor = (args.float(1)? * 100.0).round() as i64;
                let reason = args
                    .opt_text(4)
                    .or(args.keyword("reason").and_then(In::as_text))
                    .unwrap_or_default()
                    .to_owned();
                let to_key = args
                    .opt_int(3)
                    .or(args.keyword("toAccountKey").and_then(In::as_int));
                let done = self.storage.give_cash_from_corporation(
                    character,
                    args.int(0)?,
                    minor,
                    args.int(2)?,
                    to_key,
                    reason,
                    now()?,
                )?;
                let members = self.members(done.corporation)?;
                call.notify(
                    "OnAccountChange",
                    vec![
                        Self::balance_key(done.from_key)?,
                        done.corporation.into(),
                        (done.from_after as f64 / 100.0).into(),
                    ],
                    members.iter().copied(),
                );
                if let Some(key) = done.to_key {
                    call.notify(
                        "OnAccountChange",
                        vec![
                            Self::balance_key(key)?,
                            done.corporation.into(),
                            (done.to_after as f64 / 100.0).into(),
                        ],
                        members,
                    );
                } else if !crucysian_domain::ids::is_player_organisation(args.int(0)?) {
                    let to = args.int(0)?;
                    call.notify(
                        "OnAccountChange",
                        vec![
                            "cash".into(),
                            to.into(),
                            (done.to_after as f64 / 100.0).into(),
                        ],
                        [to as u64],
                    );
                }
                value(Out::None)
            }
            "AuditMember" => {
                let member = args.int(0)?;
                let (from, to) = (
                    args.opt_int(1).unwrap_or(0),
                    args.opt_int(2).unwrap_or(i64::MAX),
                );
                let limit = args.opt_int(3).unwrap_or(10).clamp(1, 1000);
                let events = self
                    .storage
                    .read_rows(q::AUDIT_EVENTS, sql([member, from, to, limit]))?;
                let history = self
                    .storage
                    .read_rows(q::ROLE_HISTORY, sql([member, from, to, limit]))?;
                value(Out::Tuple(vec![
                    rows(AUDIT_COLUMNS, sql_cells(events)),
                    rows(ROLE_HISTORY_COLUMNS, sql_cells(history)),
                ]))
            }
            _ => unavailable(),
        }
    }
    fn division_balance(&self, corporation: i64, key: i64) -> Result<f64> {
        let found = self
            .storage
            .read_rows(q::DIVISION_BALANCE, sql([corporation, key]))?;
        Ok(found
            .first()
            .map_or(0.0, |row| int_of(&row[0]) as f64 / 100.0))
    }
    fn titles_changed(&self, call: &mut Call<'_>, titles: Vec<TitleEdit>) -> Result<()> {
        let saved = self.storage.update_titles(call.character(), titles)?;
        let target = saved.corporation;
        let members = self.members(target)?;
        for moved in &saved.holders {
            call.change_context(moved.character as u64, role_changes(&moved.old, &moved.new));
        }
        for title in saved.titles {
            // Every slot exists on the client, so a save is an update: the title's own
            // ID as (id, id) and real olds, or it reads as an add (00393:28, 00325:43).
            let mut pairs = vec![
                ("titleID", title.title_id.into(), title.title_id.into()),
                (
                    "titleName",
                    title.old_name.as_str().into(),
                    title.new_name.as_str().into(),
                ),
            ];
            for (index, name) in ROLE_MASK_COLUMNS.into_iter().enumerate() {
                pairs.push((name, title.old[index].into(), title.new[index].into()));
            }
            call.notify(
                "OnTitleChanged",
                vec![target.into(), title.title_id.into(), change(pairs)],
                members.iter().copied(),
            );
        }
        Ok(())
    }
    fn insert_vote_case(&self, call: &mut Call<'_>, args: &Args) -> Result<Answer> {
        let (text, description) = (
            args.opt_text(0).unwrap_or_default().to_owned(),
            args.opt_text(1).unwrap_or_default().to_owned(),
        );
        let (target, kind) = (args.int(2)?, args.int(3)?);
        let options = vote_options_from_rowset(args.get(4))?;
        let (start, end) = (args.int(5)?, args.int(6)?);
        let case = self.storage.insert_vote_case(
            call.character(),
            target,
            kind,
            text.clone(),
            description.clone(),
            options,
            start,
            end,
        )?;
        // The maintenance clock closes the case at its end.
        self.maintenance_wake.notify_one();
        let members = self.members(target)?;
        call.notify(
            "OnCorporationVoteCaseChanged",
            vec![
                target.into(),
                case.id.into(),
                change(vec![
                    ("voteCaseID", Out::None, case.id.into()),
                    ("corporationID", Out::None, target.into()),
                    ("voteType", Out::None, kind.into()),
                    ("voteCaseText", Out::None, text.into()),
                    ("description", Out::None, description.into()),
                    ("startDateTime", Out::None, start.into()),
                    ("endDateTime", Out::None, end.into()),
                ]),
            ],
            members.iter().copied(),
        );
        for (index, option) in case.options.iter().enumerate() {
            call.notify(
                "OnCorporationVoteCaseOptionChanged",
                vec![
                    target.into(),
                    case.id.into(),
                    (index as i64).into(),
                    change(vec![
                        ("optionID", Out::None, (index as i64).into()),
                        ("optionText", Out::None, option.text.as_str().into()),
                        ("parameter", Out::None, option.parameter.into()),
                        ("parameter1", Out::None, option.parameter1.into()),
                        ("parameter2", Out::None, option.parameter2.into()),
                        ("votesFor", Out::None, Out::Float(0.0)),
                    ]),
                ],
                members.iter().copied(),
            );
        }
        Ok(Answer::Value(Out::None))
    }
    /// The Members window's bulk actions: add or remove roles and titles, set a base,
    /// or hand out cash and shares, across every selected member.
    fn execute_actions(&self, call: &mut Call<'_>, args: &Args) -> Result<Answer> {
        const CTV_ADD: i64 = 1;
        const CTV_REMOVE: i64 = 2;
        const CTV_SET: i64 = 3;
        const CTV_GIVE: i64 = 4;
        const CASH: i64 = 6;
        const SHARES: i64 = 7;
        let targets = args.ids(0)?;
        let Some(In::List(actions)) = args.get(1) else {
            return Ok(Answer::Public(PublicError::BadRequest));
        };
        let character = call.character();
        for target in targets {
            let Some(member) = self.member_row(target as i64)? else {
                continue;
            };
            let current = |column: &str| -> i64 {
                MEMBER_COLUMNS
                    .iter()
                    .position(|(name, _)| *name == column)
                    .and_then(|at| match member.get(at) {
                        Some(Cell::Int(value)) => Some(*value),
                        _ => None,
                    })
                    .unwrap_or(0)
            };
            let mut edit = MemberEdit {
                character: target as i64,
                ..Default::default()
            };
            for action in actions {
                let In::List(parts) = action else { continue };
                let (Some(verb), Some(property), Some(amount)) = (
                    parts.first().and_then(In::as_int),
                    parts.get(1),
                    parts.get(2),
                ) else {
                    continue;
                };
                match verb {
                    CTV_ADD | CTV_REMOVE => {
                        let Some(name) = property.as_text() else {
                            continue;
                        };
                        let bits = amount.as_int().unwrap_or(0);
                        let apply = |old: i64| {
                            if verb == CTV_ADD {
                                old | bits
                            } else {
                                old & !bits
                            }
                        };
                        if let Some(at) = ROLE_MASK_COLUMNS.iter().position(|mask| *mask == name) {
                            edit.masks[at] = Some(apply(edit.masks[at].unwrap_or(current(name))));
                        } else if name == "titleMask" {
                            edit.title_mask = Some(apply(edit.title_mask.unwrap_or(current(name))));
                        }
                    }
                    CTV_SET => edit.base = amount.as_int(),
                    CTV_GIVE => match property.as_int() {
                        Some(CASH) => {
                            let minor = (amount.as_float().unwrap_or(0.0) * 100.0).round() as i64;
                            self.storage.give_cash_from_corporation(
                                character,
                                target as i64,
                                minor,
                                MASTER_ACCOUNT_KEY,
                                None,
                                String::new(),
                                now()?,
                            )?;
                        }
                        Some(SHARES) => {
                            self.storage.move_shares(
                                character,
                                call.corporation() as i64,
                                true,
                                target as i64,
                                amount.as_int().unwrap_or(0),
                            )?;
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            if edit.masks.iter().any(Option::is_some)
                || edit.base.is_some()
                || edit.title_mask.is_some()
            {
                let edited = self.storage.update_member(character, edit, now()?)?;
                self.after_member_edit(call, &edited)?;
            }
        }
        Ok(Answer::Value(Out::None))
    }
}
impl DockedService for CorporationDomain {
    fn serve(&self, call: &mut Call<'_>) -> Result<Answer> {
        match self.serve_inner(call) {
            Ok(answer) => Ok(answer),
            Err(error) => refusal(error),
        }
    }
}
/// A rule's refusal or a money shortage is the player's answer, not a server failure.
pub(crate) fn refusal(error: anyhow::Error) -> Result<Answer> {
    match error.downcast_ref::<Error>() {
        Some(Error::Refused("CrpAccessDenied")) => Ok(Answer::User(UserError::new(
            UserErrorCode::Named("CrpAccessDenied"),
            UserErrorArgs::Reason("You do not have the roles required to do this."),
        )?)),
        Some(Error::Refused(key)) => Ok(Answer::User(UserError::new(
            UserErrorCode::Named(key),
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
        Some(Error::NotFound) => Ok(Answer::Public(PublicError::BadRequest)),
        Some(Error::Conflict(_)) => Ok(Answer::Public(PublicError::Busy)),
        _ => Err(error),
    }
}
/// Every application change the client applies (00820:28): an add (no old row), an update
/// (both rows) or a removal (no new row), always over all APPLICATION_COLUMNS.
fn application_change(
    old: Option<&domain::ApplicationRow>,
    new: Option<&domain::ApplicationRow>,
) -> Out {
    let side = |row: Option<&domain::ApplicationRow>| -> [Out; 5] {
        match row {
            Some(a) => [
                a.corporation.into(),
                a.character.into(),
                a.text.clone().map_or(Out::None, Out::Text),
                a.status.into(),
                a.filetime.into(),
            ],
            None => [Out::None, Out::None, Out::None, Out::None, Out::None],
        }
    };
    change(
        APPLICATION_COLUMNS
            .iter()
            .zip(side(old))
            .zip(side(new))
            .map(|(((name, _), old), new)| (*name, old, new))
            .collect(),
    )
}
/// A recruitment ad's change: every column, with no old row for a new ad.
fn ad_change(before: Option<Vec<Cell>>, after: Vec<Cell>) -> Out {
    let before = before.unwrap_or_default();
    change(
        AD_COLUMNS
            .iter()
            .enumerate()
            .map(|(index, (name, _))| {
                let old = before.get(index).cloned().map_or(Out::None, cell_out);
                let new = after.get(index).cloned().map_or(Out::None, cell_out);
                (*name, old, new)
            })
            .collect(),
    )
}
fn cell_out(cell: Cell) -> Out {
    match cell {
        Cell::Int(value) => Out::Int(value),
        Cell::Float(value) => Out::Float(value),
        Cell::Text(value) => Out::Text(value),
        Cell::Null => Out::None,
    }
}
fn int_of(value: &Value) -> i64 {
    match value {
        Value::Integer(value) => *value,
        Value::Real(value) => *value as i64,
        _ => 0,
    }
}
fn role_changes(old: &CorporationRoles, new: &CorporationRoles) -> Vec<AttributeChange> {
    vec![
        (
            b"rolesAtAll",
            Some(old.roles as i64),
            Some(new.roles as i64),
        ),
        (
            b"rolesAtHQ",
            Some(old.roles_at_hq as i64),
            Some(new.roles_at_hq as i64),
        ),
        (
            b"rolesAtBase",
            Some(old.roles_at_base as i64),
            Some(new.roles_at_base as i64),
        ),
        (
            b"rolesAtOther",
            Some(old.roles_at_other as i64),
            Some(new.roles_at_other as i64),
        ),
    ]
}
/// Tickers built from the name: initials first, then longer leading runs.
fn ticker_candidates(name: &str) -> Vec<String> {
    // Upper case in every script ("Жук" suggests "ЖУК"); a letter that upper-cases
    // to several stays one ticker character.
    let upper = |c: char| c.to_uppercase().next().unwrap_or(c);
    let letters: Vec<char> = name
        .chars()
        .filter(|c| c.is_alphanumeric())
        .map(upper)
        .collect();
    let initials: String = name
        .split_whitespace()
        .filter_map(|word| word.chars().next())
        .filter(|c| c.is_alphanumeric())
        .map(upper)
        .take(5)
        .collect();
    let mut out = Vec::new();
    if !initials.is_empty() {
        out.push(initials);
    }
    for length in [5, 4, 3] {
        if letters.len() >= length {
            let candidate: String = letters[..length].iter().collect();
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}
fn medal_parts(argument: Option<&In>) -> Vec<domain::MedalPart> {
    let Some(In::List(layers)) = argument else {
        return Vec::new();
    };
    layers
        .iter()
        .filter_map(|layer| match layer {
            In::List(parts) => Some(domain::MedalPart {
                part: parts.first().and_then(In::as_int)?,
                graphic: parts.get(1).and_then(In::as_text)?.to_owned(),
                color: parts.get(2).and_then(In::as_int).unwrap_or(0),
            }),
            _ => None,
        })
        .collect()
}
const MEMBER_NAMES: &str = "SELECT c.id,c.name FROM characters c JOIN current_corporation_memberships m ON m.character_id=c.id WHERE m.corporation_id=?1";
/// The Find Member window's query: `[property, op, value]` then `[join, property, op, value]`.
fn run_member_query(members: &[Vec<Cell>], names: &[Vec<Value>], query: Option<&In>) -> Vec<i64> {
    let Some(In::List(terms)) = query else {
        return Vec::new();
    };
    let column = |name: &str| MEMBER_COLUMNS.iter().position(|(c, _)| *c == name);
    let matches = |row: &Vec<Cell>, property: &str, op: i64, value: &In| -> bool {
        if property == "characterID" && (9..=13).contains(&op) {
            let id = match row.first() {
                Some(Cell::Int(id)) => *id,
                _ => return false,
            };
            let name = names
                .iter()
                .find(|r| int_of(&r[0]) == id)
                .and_then(|r| match &r[1] {
                    Value::Text(text) => Some(text.to_lowercase()),
                    _ => None,
                })
                .unwrap_or_default();
            let needle = value.as_text().unwrap_or_default().to_lowercase();
            return match op {
                9 | 10 => name.contains(needle.trim_matches('%')),
                11 => name.starts_with(&needle),
                12 => name.ends_with(&needle),
                _ => name == needle,
            };
        }
        let Some(at) = column(property) else {
            return false;
        };
        let have = match row.get(at) {
            Some(Cell::Int(value)) => *value,
            _ => 0,
        };
        let want = value.as_int().unwrap_or(0);
        match op {
            1 => have == want,
            2 => have > want,
            3 => have >= want,
            4 => have < want,
            5 => have <= want,
            6 => have != want,
            7 => have & want == want,
            8 => have & want == 0,
            _ => false,
        }
    };
    let mut out = Vec::new();
    for row in members {
        let mut result = false;
        for (index, term) in terms.iter().enumerate() {
            let In::List(parts) = term else { continue };
            let offset = usize::from(index > 0);
            let join = if index == 0 {
                1
            } else {
                parts.first().and_then(In::as_int).unwrap_or(1)
            };
            let (Some(property), Some(op), Some(value)) = (
                parts.get(offset).and_then(In::as_text),
                parts.get(offset + 1).and_then(In::as_int),
                parts.get(offset + 2),
            ) else {
                continue;
            };
            let hit = matches(row, property, op, value);
            result = if join == 2 {
                result && hit
            } else {
                result || hit
            };
        }
        if result && let Some(Cell::Int(id)) = row.first() {
            out.push(*id);
        }
    }
    out
}
/// A `util.Rowset` argument's rows, as the client built them in a fixed column order.
fn rowset_lines(argument: Option<&In>) -> Vec<&Vec<In>> {
    let Some(rowset) = argument else {
        return Vec::new();
    };
    let Some(In::List(lines)) = rowset.field("lines") else {
        return Vec::new();
    };
    lines
        .iter()
        .filter_map(|line| match line {
            In::List(cells) => Some(cells),
            _ => None,
        })
        .collect()
}
fn member_edits_from_rowset(argument: Option<&In>) -> Result<Vec<MemberEdit>> {
    rowset_lines(argument)
        .into_iter()
        .map(|cells| {
            let int = |index: usize| cells.get(index).and_then(In::as_int);
            Ok(MemberEdit {
                character: int(0).ok_or_else(|| anyhow::anyhow!("member rowset line"))?,
                masks: std::array::from_fn(|index| int(index + 4)),
                base: int(12),
                title_mask: int(13),
                ..Default::default()
            })
        })
        .collect()
}
fn titles_from_rowset(argument: Option<&In>) -> Result<Vec<TitleEdit>> {
    rowset_lines(argument)
        .into_iter()
        .map(|cells| {
            Ok(TitleEdit {
                title_id: cells
                    .first()
                    .and_then(In::as_int)
                    .ok_or_else(|| anyhow::anyhow!("title line"))?,
                name: cells
                    .get(1)
                    .and_then(In::as_text)
                    .unwrap_or_default()
                    .to_owned(),
                masks: std::array::from_fn(|index| {
                    cells.get(index + 2).and_then(In::as_int).unwrap_or(0)
                }),
            })
        })
        .collect()
}
fn vote_options_from_rowset(argument: Option<&In>) -> Result<Vec<VoteOption>> {
    rowset_lines(argument)
        .into_iter()
        .map(|cells| {
            Ok(VoteOption {
                text: cells
                    .first()
                    .and_then(In::as_text)
                    .unwrap_or_default()
                    .to_owned(),
                parameter: cells.get(1).and_then(In::as_int).unwrap_or(0),
                parameter1: cells.get(2).and_then(In::as_int),
                parameter2: cells.get(3).and_then(In::as_int),
            })
        })
        .collect()
}

/// Sparse rowset observers consume both the public count and the exact row delta
/// (00022:284-312,00746:603-610,829-859). Ordinary corp notifications alone cannot
/// update the provider reference's cached realRowCount.
/// What a CEO election that just closed announces: the corporation's new ceoID for its
/// online members, and the session roles of the CEO leaving office and of the new one.
pub(crate) fn election_notices(
    elected: &crucysian_storage::player_corporations::CeoElected,
    limits: crucysian_protocol::Limits,
) -> Result<(Arc<crate::outbound::SelectedEvent>, [(u64, Vec<AttributeChange>); 2])> {
    let event = Arc::new(crate::outbound::SelectedEvent {
        name: "OnCorporationChanged",
        arguments: Arc::new(
            Out::Tuple(vec![
                elected.corporation.into(),
                change(vec![("ceoID", elected.old.into(), elected.new.into())]),
            ])
            .graph(limits)?,
        ),
    });
    let (all, none) = (domain::ceo_roles(), CorporationRoles::default());
    Ok((
        event,
        [
            (elected.old as u64, role_changes(&all, &none)),
            (elected.new as u64, role_changes(&none, &all)),
        ],
    ))
}
pub(crate) fn office_row_events(
    storage: &Storage,
    logins: &crate::login::LoginRegistry,
    corporation: i64,
    office: i64,
    station: i64,
    added: bool,
    limits: crucysian_protocol::Limits,
) -> Result<Vec<(u64, Arc<crate::outbound::SelectedEvent>)>> {
    let count = storage.read_rows(
        "SELECT COUNT(*) FROM station_office_leases WHERE corporation_id=?1",
        sql([corporation]),
    )?;
    let count = int_of(&count[0][0]);
    let delta = |value: i64| {
        if added {
            Out::Tuple(vec![Out::None, value.into()])
        } else {
            Out::Tuple(vec![value.into(), Out::None])
        }
    };
    let change = Out::Dict(vec![
        (Out::Name("officeID"), delta(office)),
        (Out::Name("stationID"), delta(station)),
        (Out::Name("typeID"), delta(OFFICE_TYPE_ID)),
    ]);
    logins
        .office_references(corporation)?
        .into_iter()
        .map(|(character, reference)| {
            let args = Out::Tuple(vec![
                reference.into(),
                Out::Dict(vec![(Out::Name("realRowCount"), count.into())]),
                Out::Tuple(vec![]),
                Out::Dict(vec![
                    (Out::Name("change"), change.clone()),
                    (Out::Name("changePKIndexValue"), office.into()),
                    (Out::Name("notificationParams"), Out::Dict(vec![])),
                    (Out::Name("partial"), Out::List(vec![Out::Name("realRowCount")])),
                ]),
            ]);
            Ok((
                character,
                Arc::new(crate::outbound::SelectedEvent {
                    name: "OnObjectPublicAttributesUpdated",
                    arguments: Arc::new(args.graph(limits)?),
                }),
            ))
        })
        .collect()
}

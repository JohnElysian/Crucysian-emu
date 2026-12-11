//! Canonical docked-character services and explicit new-character policy.
//!
//! Policy 1 establishes empty communication domains, a neutral security record,
//! zero bounty, an unnamed ship, known NPC corporation affiliation and a genuine
//! tutorial opt-out. These are local-server choices, not recovered CCP grants.
mod details;
mod mutations;
mod schema;
#[cfg(test)]
mod tests;

pub use details::CharacterDetailSnapshot;
pub use mutations::{CharacterServiceChange, ServiceMutation, ServiceMutationResult};
pub(crate) use mutations::adjust_aur_in_transaction;
pub(super) use schema::migrate;

use super::{Error, Result};
use rusqlite::{OptionalExtension, Row, Transaction, params};

pub const NEW_CHARACTER_POLICY_VERSION: u64 = 1;
pub const CURRENCY_POLICY_VERSION: u64 = 1;
pub const ISK_MINOR_UNITS_PER_UNIT: u32 = 100;
pub const AUR_MINOR_UNITS_PER_UNIT: u32 = 100;
const MAX_TEXT_UNITS: usize = 4096;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CorporationRoles {
    pub roles: u64,
    pub roles_at_all: u64,
    pub roles_at_hq: u64,
    pub roles_at_base: u64,
    pub roles_at_other: u64,
    pub grantable_roles: u64,
    pub grantable_roles_at_all: u64,
    pub grantable_roles_at_hq: u64,
    pub grantable_roles_at_base: u64,
    pub grantable_roles_at_other: u64,
}
impl CorporationRoles {
    /// Every bit held in any of the ten masks.
    pub fn held(self) -> u64 {
        self.masks().into_iter().fold(0, |all, mask| all | mask)
    }
    fn masks(self) -> [u64; 10] {
        [
            self.roles,
            self.roles_at_all,
            self.roles_at_hq,
            self.roles_at_base,
            self.roles_at_other,
            self.grantable_roles,
            self.grantable_roles_at_all,
            self.grantable_roles_at_hq,
            self.grantable_roles_at_base,
            self.grantable_roles_at_other,
        ]
    }
    pub(crate) fn encode(self) -> [u8; 80] {
        let mut bytes = [0; 80];
        for (index, value) in self.masks().into_iter().enumerate() {
            bytes[index * 8..index * 8 + 8].copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 80 {
            return Err(Error::Integrity("invalid corporation role masks".into()));
        }
        let value = |index: usize| {
            u64::from_le_bytes(
                bytes[index * 8..index * 8 + 8]
                    .try_into()
                    .expect("checked mask length"),
            )
        };
        Ok(Self {
            roles: value(0),
            roles_at_all: value(1),
            roles_at_hq: value(2),
            roles_at_base: value(3),
            roles_at_other: value(4),
            grantable_roles: value(5),
            grantable_roles_at_all: value(6),
            grantable_roles_at_hq: value(7),
            grantable_roles_at_base: value(8),
            grantable_roles_at_other: value(9),
        })
    }
}

/// One corporation-keyed authority shared by every current member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorporationAffiliation {
    pub corporation_id: u64,
    pub alliance_id: Option<u64>,
    pub alliance_short_name: Option<String>,
    pub alliance_member_start_filetime: Option<u64>,
    pub war_faction_id: Option<u64>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentMembership {
    pub corporation_id: u64,
    pub start_filetime: u64,
    pub title: String,
    pub roles: CorporationRoles,
    pub affiliation: CorporationAffiliation,
}

/// Only the new-character creation transaction calls this. No migration uses it.
pub(super) fn initialize_character(
    tx: &Transaction<'_>,
    character: i64,
    ship: i64,
    corporation: i64,
    created: i64,
) -> Result<()> {
    // Selected school NPC corporations have deliberately known no affiliation.
    // An already initialized corporation retains its current canonical state.
    tx.prepare_cached("INSERT INTO corporation_affiliations(corporation_id,alliance_id,alliance_member_start_filetime,war_faction_id,policy_version) SELECT ?1,NULL,NULL,NULL,1 WHERE NOT EXISTS(SELECT 1 FROM corporation_affiliations WHERE corporation_id=?1)")?.execute([corporation])?;
    tx.prepare_cached("INSERT INTO current_corporation_memberships VALUES(?1,?2,?3,'',?4)")?.execute(params![
            character,
            corporation,
            created,
            CorporationRoles::default().encode().as_slice()
        ],
    )?;
    tx.prepare_cached("INSERT INTO character_service_initializations VALUES(?1,1,?2)")?.execute(params![character, created],
    )?;
    tx.prepare_cached("INSERT INTO character_security VALUES(?1,0.0)")?.execute([character])?;
    tx.prepare_cached("INSERT INTO character_bounties VALUES(?1,0)")?.execute([character])?;
    tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([ship])?;
    tx.prepare_cached("INSERT INTO character_interior_placements VALUES(?1,NULL)")?.execute([character],
    )?;
    tx.prepare_cached("INSERT INTO character_tutorial_policy VALUES(?1,1,1,?2)")?.execute(params![character, created],
    )?;
    tx.prepare_cached("INSERT INTO character_tutorial_events(character_id,event_type_id,tutorial_id,page_id,occurred_filetime,policy_version) VALUES(?1,158,NULL,NULL,?2,1)")?.execute(params![character,created])?;
    Ok(())
}

/// Only a genuine new account receives the explicit zero local-currency balance.
pub(super) fn initialize_account(tx: &Transaction<'_>, account: i64) -> Result<()> {
    tx.prepare_cached("INSERT INTO account_aur_balances VALUES(?1,0,1)")?.execute([account])?;
    Ok(())
}

pub(super) fn membership_in_transaction(
    tx: &Transaction<'_>,
    character: i64,
) -> Result<CurrentMembership> {
    let mut statement = tx.prepare_cached("SELECT m.corporation_id,m.start_filetime,m.title,m.role_masks,a.alliance_id,p.short_name,a.alliance_member_start_filetime,a.war_faction_id,a.policy_version FROM current_corporation_memberships m JOIN corporation_affiliations a ON a.corporation_id=m.corporation_id LEFT JOIN alliance_profiles p ON p.alliance_id=a.alliance_id WHERE m.character_id=?1")?;
    let mut rows = statement.query([character])?;
    membership_from_row(rows.next()?.ok_or(Error::IncompleteCharacterProfile)?, 0)
}

/// Decode the same membership projection in a standalone read or a larger
/// owned snapshot. All affiliation, text and role-mask checks live here.
pub(super) fn membership_from_row(row: &Row<'_>, start: usize) -> Result<CurrentMembership> {
    let corporation_id = sql_u64(row, start)?;
    let start_filetime = sql_u64(row, start + 1)?;
    let title: String = row.get(start + 2)?;
    let masks: Vec<u8> = row.get(start + 3)?;
    let alliance_id = sql_optional_u64(row, start + 4)?;
    let alliance_short_name: Option<String> = row.get(start + 5)?;
    let alliance_member_start_filetime = sql_optional_u64(row, start + 6)?;
    let war_faction_id = sql_optional_u64(row, start + 7)?;
    let policy = sql_u64(row, start + 8)?;
    if corporation_id == 0
        || start_filetime == 0
        || policy == 0
        || alliance_id == Some(0)
        || war_faction_id == Some(0)
        || alliance_id.is_some() != alliance_member_start_filetime.is_some()
        || alliance_id.is_some() != alliance_short_name.is_some()
        || alliance_member_start_filetime == Some(0)
    {
        return Err(Error::Integrity(
            "invalid current corporation affiliation".into(),
        ));
    }
    text(&title)?;
    if let Some(value) = &alliance_short_name {
        text(value)?;
    }
    Ok(CurrentMembership {
        corporation_id,
        start_filetime,
        title,
        roles: CorporationRoles::decode(&masks)?,
        affiliation: CorporationAffiliation {
            corporation_id,
            alliance_id,
            alliance_short_name,
            alliance_member_start_filetime,
            war_faction_id,
        },
    })
}

fn text(value: &str) -> Result<()> {
    if value.len() > MAX_TEXT_UNITS * 4
        || value.encode_utf16().count() > MAX_TEXT_UNITS
        || value.contains('\0')
    {
        Err(Error::Invalid(
            "character-service text exceeds budget or contains NUL",
        ))
    } else {
        Ok(())
    }
}

fn sql_u64(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}
fn sql_optional_u64(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    let value: Option<i64> = row.get(index)?;
    value
        .map(|value| {
            u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
        })
        .transpose()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TutorialCatalogState {
    DisabledNoTutorialsOffered { policy_version: u64 },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TutorialEvent {
    pub event_id: u64,
    pub event_type_id: u32,
    pub tutorial_id: Option<u64>,
    pub page_id: Option<u64>,
    pub occurred_filetime: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharacterTutorialState {
    pub policy_version: u64,
    pub disabled: bool,
    pub events: Vec<TutorialEvent>,
}

impl super::Storage {
    pub fn tutorial_catalog_state(&self) -> Result<TutorialCatalogState> {
        self.call(|conn| {
            let row: Option<(i64,u64)> = conn.prepare_cached("SELECT disabled_no_offerings,policy_version FROM tutorial_catalog_state WHERE singleton=1")?.query_row([], |r|Ok((r.get(0)?,sql_u64(r,1)?))).optional()?;
            match row { Some((1,policy_version)) if policy_version>0 => Ok(TutorialCatalogState::DisabledNoTutorialsOffered{policy_version}),
                _ => Err(Error::Integrity("tutorial catalog policy unknown".into())) }
        })
    }
    pub fn character_tutorial_state(
        &self,
        account_id: u64,
        character_id: u64,
    ) -> Result<CharacterTutorialState> {
        let (account, character) = (super::id(account_id)?, super::id(character_id)?);
        // Reads only: a reader, never the writer's queue (once per login).
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let result = tutorial_in_transaction(&tx, account, character)?;
            tx.commit()?;
            Ok(result)
        })
    }

    /// Selected docked context and its actual opt-out history share one view.
    pub fn character_tutorial_state_docked(
        &self,
        account_id: u64,
        character_id: u64,
        expected_context_revision: u64,
    ) -> Result<CharacterTutorialState> {
        let (account, character, revision) = (
            super::id(account_id)?,
            super::id(character_id)?,
            super::id(expected_context_revision)?,
        );
        // Reads only: a reader, never the writer's queue (once per login).
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let profile = super::characters::snapshot_in_transaction(&tx, account, character)?;
            if profile.context_revision != revision as u64
                || profile.delete_prepare_time.is_some_and(|time| time > 0)
            {
                return Err(Error::Conflict("tutorial selection context changed"));
            }
            let result = tutorial_in_transaction(&tx, account, character)?;
            tx.commit()?;
            Ok(result)
        })
    }
}

fn tutorial_in_transaction(
    tx: &Transaction<'_>,
    account: i64,
    character: i64,
) -> Result<CharacterTutorialState> {
    super::characters::owned_character(tx, account, character)?;
    let row: Option<(u64, i64)> = tx
        .prepare_cached("SELECT policy_version,disabled FROM character_tutorial_policy WHERE character_id=?1")?.query_row([character],
            |r| Ok((sql_u64(r, 0)?, r.get(1)?)),
        )
        .optional()?;
    let (policy_version, disabled) = row.ok_or(Error::IncompleteCharacterProfile)?;
    if policy_version == 0 || disabled != 1 {
        return Err(Error::Integrity("unsupported tutorial policy".into()));
    }
    let events = {
        let mut q=tx.prepare_cached("SELECT event_id,event_type_id,tutorial_id,page_id,occurred_filetime FROM character_tutorial_events WHERE character_id=?1 ORDER BY event_id LIMIT 4097")?;
        let rows = q.query_map([character], |r| {
            Ok(TutorialEvent {
                event_id: sql_u64(r, 0)?,
                event_type_id: r.get(1)?,
                tutorial_id: sql_optional_u64(r, 2)?,
                page_id: sql_optional_u64(r, 3)?,
                occurred_filetime: sql_u64(r, 4)?,
            })
        })?;
        let events = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        if events.len() > 4096 || !events.iter().any(|event| event.event_type_id == 158) {
            return Err(Error::IncompleteCharacterProfile);
        }
        events
    };
    Ok(CharacterTutorialState {
        policy_version,
        disabled: true,
        events,
    })
}

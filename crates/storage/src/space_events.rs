//! A system keeps each event until the writer acknowledges it. A worker may
//! disappear after commit, so a delivery ID outlives both the worker and the
//! unpaid bounty or live wreck it created. Two identical kills have distinct IDs.
use super::{
    Error, Result, Storage, character_histories::{self, SecurityLoss}, id,
    item_moves::MoveRejection, npc_bounties::{self, BountyKill}, space_cargo::{self, NpcWreck, SpaceContainer},
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub(super) const SCHEMA: &str = r#"
    CREATE TABLE space_event_receipts(
        operation BLOB PRIMARY KEY CHECK(length(operation)=16),
        digest BLOB NOT NULL CHECK(length(digest)=32),
        rating REAL,
        wreck_id INTEGER REFERENCES space_containers(item_id),
        CHECK(rating IS NULL OR wreck_id IS NULL)
    ) WITHOUT ROWID;
"#;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(SCHEMA)?;
    Ok(())
}

#[derive(Debug, serde::Serialize)]
pub enum SpaceEvent {
    Bounty(BountyKill),
    MissionKill(super::missions::Kill),
    Standing(SecurityLoss),
    Wreck(NpcWreck),
}

impl SpaceEvent {
    pub fn character(&self) -> u64 {
        match self {
            Self::Bounty(kill) => kill.character_id,
            Self::MissionKill(kill) => kill.pilot,
            Self::Standing(loss) => loss.character_id,
            Self::Wreck(wreck) => wreck.owner,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum EventResult {
    Bounty,
    MissionKill,
    Standing(f64),
    /// None on a late redelivery after removal. Never recreate a salvaged wreck.
    Wreck(Option<SpaceContainer>),
}

impl Storage {
    pub fn record_space_event(&self, operation: [u8; 16], event: Arc<SpaceEvent>) -> Result<EventResult> {
        // Hash the immutable input on the worker, away from both the tick and writer.
        let digest: [u8; 32] = Sha256::digest(serde_json::to_vec(event.as_ref())?).into();
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let previous = tx.prepare_cached("SELECT digest,rating,wreck_id FROM space_event_receipts WHERE operation=?1")?
                .query_row([&operation[..]], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Option<f64>>(1)?, r.get::<_, Option<i64>>(2)?)))
                .optional()?;
            if let Some((prior, rating, wreck_id)) = previous {
                if prior != digest {
                    return Err(Error::Conflict("space event ID reused with different input"));
                }
                return match (event.as_ref(), rating, wreck_id) {
                    (SpaceEvent::Bounty(_), None, None) => Ok(EventResult::Bounty),
                    (SpaceEvent::MissionKill(_), None, None) => Ok(EventResult::MissionKill),
                    (SpaceEvent::Standing(_), Some(rating), None) => Ok(EventResult::Standing(rating)),
                    (SpaceEvent::Wreck(wreck), None, Some(item)) => {
                        match space_cargo::live(&tx, id(wreck.system)?, item, wreck.created_sim) {
                            Ok(container) => Ok(EventResult::Wreck(Some(container))),
                            Err(Error::MoveRejected(MoveRejection::ContainerGone { .. })) => Ok(EventResult::Wreck(None)),
                            Err(err) => Err(err),
                        }
                    }
                    _ => Err(Error::Integrity("inconsistent space event receipt".into())),
                };
            }
            let result = match event.as_ref() {
                SpaceEvent::MissionKill(kill) => {
                    super::missions::killed(&tx, *kill)?;
                    EventResult::MissionKill
                }
                SpaceEvent::Bounty(kill) => {
                    npc_bounties::record_kill(&tx, *kill)?;
                    EventResult::Bounty
                }
                SpaceEvent::Standing(loss) => EventResult::Standing(character_histories::apply_loss(&tx, loss)?),
                SpaceEvent::Wreck(wreck) => EventResult::Wreck(Some(space_cargo::record_wreck(&tx, wreck)?)),
            };
            let rating = if let EventResult::Standing(rating) = result { Some(rating) } else { None };
            let wreck_id = if let EventResult::Wreck(Some(row)) = result { Some(id(row.item_id)?) } else { None };
            tx.prepare_cached("INSERT INTO space_event_receipts(operation,digest,rating,wreck_id) VALUES(?1,?2,?3,?4)")?
                .execute(params![&operation[..], &digest[..], rating, wreck_id])?;
            tx.commit()?;
            Ok(result)
        })
    }
}

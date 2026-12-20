//! NPC bounty prizes. Each kill is recorded for the pilot who landed the final
//! blow. `BOUNTY_PAYOUT_DELAY` after a pilot's first unpaid kill, they are paid
//! one Bounty Prizes entry (`refBountyPrizes`, 85) per solar system from CONCORD.
//! Its description is the `{NBL: {typeID: kills}}` the stock wallet lists
//! (00105:1520-1527), and its argument is the system it names (00920:123-124).
//! The pilot's corporation then takes its tax on it
//! (`refCorporationTaxNpcBounties`, 92).
use super::{Error, Result, Storage, id};
use crate::player_corporations::{
    FIRST_DIVISION, LedgerEntry, Party, character_party, division_party, ledger_move, sink_party, treasury_party,
};
use crucysian_domain::ids;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::BTreeMap;

/// Schema 42. Only unpaid kills occupy rows; a payout removes them.
pub const SCHEMA: &str = r#"
    CREATE TABLE npc_bounty_kills(
        character_id INTEGER NOT NULL CHECK(character_id > 0),
        solar_system_id INTEGER NOT NULL CHECK(solar_system_id > 0),
        type_id INTEGER NOT NULL CHECK(type_id > 0),
        kills INTEGER NOT NULL CHECK(kills > 0),
        amount_minor INTEGER NOT NULL CHECK(amount_minor > 0),
        PRIMARY KEY(character_id, solar_system_id, type_id)
    ) WITHOUT ROWID;
    CREATE TABLE npc_bounty_due(
        character_id INTEGER PRIMARY KEY CHECK(character_id > 0),
        due_filetime INTEGER NOT NULL CHECK(due_filetime > 0)
    );
    CREATE INDEX npc_bounty_due_at ON npc_bounty_due(due_filetime);
"#;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(SCHEMA)?;
    Ok(())
}

/// Twenty minutes, in FILETIME units: kills are paid together, not one entry each.
pub const BOUNTY_PAYOUT_DELAY: i64 = 20 * 60 * 10_000_000;
const REF_BOUNTY_PRIZES: i64 = 85;
const REF_CORPORATION_TAX_NPC_BOUNTIES: i64 = 92;
/// CONCORD pays every bounty prize.
const CONCORD: i64 = 1_000_125;
/// Kill types one entry lists before it marks the list as cut short (`NBLT`).
const MAX_LISTED_TYPES: usize = 20;
/// Pilots paid per writer turn; the rest are paid on the next sweep.
const MAX_PAYOUTS_PER_TURN: i64 = 32;
/// The largest bounty a single kill may record (the stock data's largest is far
/// below this).
const MAX_KILL_BOUNTY_MINOR: i64 = 100_000_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct BountyKill {
    pub character_id: u64,
    pub solar_system_id: u64,
    pub type_id: u32,
    pub amount_minor: i64,
    pub now_filetime: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BountyPaid {
    pub character_id: u64,
    pub balance_after_minor: i64,
}

/// The payout is due twenty minutes after the earliest unpaid kill, even if
/// another system's worker reached storage first.
pub(super) fn record_kill(tx: &Transaction<'_>, kill: BountyKill) -> Result<()> {
    if kill.type_id == 0 || !(1..=MAX_KILL_BOUNTY_MINOR).contains(&kill.amount_minor) || kill.now_filetime <= 0 {
        return Err(Error::Invalid("invalid NPC bounty"));
    }
    let character = id(kill.character_id)?;
    let system = id(kill.solar_system_id)?;
    let due = kill.now_filetime.checked_add(BOUNTY_PAYOUT_DELAY).ok_or(Error::Invalid("bounty due time overflow"))?;
    tx.prepare_cached(
        "INSERT INTO npc_bounty_kills VALUES(?1,?2,?3,1,?4)
         ON CONFLICT(character_id,solar_system_id,type_id)
         DO UPDATE SET kills=kills+1, amount_minor=amount_minor+excluded.amount_minor",
    )?
    .execute(params![character, system, i64::from(kill.type_id), kill.amount_minor])?;
    tx.prepare_cached(
        "INSERT INTO npc_bounty_due VALUES(?1,?2) ON CONFLICT(character_id)
         DO UPDATE SET due_filetime=MIN(due_filetime,excluded.due_filetime)",
    )?
    .execute(params![character, due])?;
    Ok(())
}

impl Storage {
    /// Whether any pilot's bounties are due: a read, so an idle sweep never
    /// takes the writer.
    pub fn npc_bounties_due(&self, now_filetime: i64) -> Result<bool> {
        self.read(move |conn| {
            Ok(conn
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM npc_bounty_due WHERE due_filetime<=?1)")?
                .query_row([now_filetime], |r| r.get(0))?)
        })
    }

    /// Pay every pilot whose bounties are due, up to a bounded number per turn.
    pub fn pay_due_npc_bounties(&self, now_filetime: i64) -> Result<Vec<BountyPaid>> {
        if now_filetime <= 0 {
            return Err(Error::Invalid("invalid bounty payout time"));
        }
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let due = tx
                .prepare_cached(
                    "SELECT character_id FROM npc_bounty_due WHERE due_filetime<=?1
                     ORDER BY due_filetime, character_id LIMIT ?2",
                )?
                .query_map(params![now_filetime, MAX_PAYOUTS_PER_TURN], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut paid = Vec::with_capacity(due.len());
            for character in due {
                if let Some(balance) = pay_pilot(&tx, character, now_filetime)? {
                    paid.push(BountyPaid {
                        character_id: character as u64,
                        balance_after_minor: balance,
                    });
                }
            }
            tx.commit()?;
            Ok(paid)
        })
    }
}

/// One pilot's payout: an entry per system, then the corporation's tax on each.
/// Returns the pilot's final balance, or `None` when they had nothing owed.
fn pay_pilot(tx: &Transaction<'_>, character: i64, now: i64) -> Result<Option<i64>> {
    let mut systems = BTreeMap::<i64, Vec<(i64, i64, i64)>>::new();
    {
        let mut query = tx.prepare_cached(
            "SELECT solar_system_id,type_id,kills,amount_minor FROM npc_bounty_kills
             WHERE character_id=?1 ORDER BY solar_system_id, amount_minor DESC, type_id",
        )?;
        let rows = query.query_map([character], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
        })?;
        for row in rows {
            let (system, type_id, kills, amount) = row?;
            systems.entry(system).or_default().push((type_id, kills, amount));
        }
    }
    tx.prepare_cached("DELETE FROM npc_bounty_kills WHERE character_id=?1")?.execute([character])?;
    tx.prepare_cached("DELETE FROM npc_bounty_due WHERE character_id=?1")?.execute([character])?;
    if systems.is_empty() {
        return Ok(None);
    }
    let concord = treasury_party(tx, ids::NPC_BOUNTY_TREASURY, CONCORD)?;
    let pilot = character_party(tx, character)?;
    let corporation = corporation_tax(tx, character)?;
    let mut balance = None;
    for (system, kills) in systems {
        let total = kills
            .iter()
            .try_fold(0_i64, |sum, (_, _, amount)| sum.checked_add(*amount))
            .ok_or(Error::Invalid("bounty total overflow"))?;
        let (_, after) = ledger_move(tx, concord, pilot, LedgerEntry {
            ref_type: REF_BOUNTY_PRIZES,
            amount_minor: total,
            reference: Some(system),
            reason: Some(kill_list(&kills)),
            actor: character,
            now,
        })?;
        balance = Some(after);
        if let Some((party, rate)) = corporation {
            let tax = (total as f64 * rate).round() as i64;
            if tax > 0 {
                let (after, _) = ledger_move(tx, pilot, party, LedgerEntry {
                    ref_type: REF_CORPORATION_TAX_NPC_BOUNTIES,
                    amount_minor: tax,
                    reference: Some(system),
                    reason: None,
                    actor: character,
                    now,
                })?;
                balance = Some(after);
            }
        }
    }
    Ok(balance)
}

/// The pilot's corporation's tax rate and the wallet it is paid into: a player
/// corporation's master division, or the NPC corporation's share of the sink.
pub(crate) fn corporation_tax(tx: &Transaction<'_>, character: i64) -> Result<Option<(Party, f64)>> {
    let Some(corporation) = tx
        .prepare_cached("SELECT corporation_id FROM current_corporation_memberships WHERE character_id=?1")?
        .query_row([character], |r| r.get::<_, i64>(0))
        .optional()?
    else {
        return Ok(None);
    };
    let npc = ids::is_npc_corporation(corporation);
    let rate: Option<f64> = tx
        .prepare_cached(if npc {
            "SELECT taxRate FROM static_cache_2800006 WHERE corporationID=?1"
        } else {
            "SELECT tax_rate FROM player_corporations WHERE corporation_id=?1"
        })?
        .query_row([corporation], |r| r.get(0))
        .optional()?;
    let Some(rate) = rate.filter(|rate| rate.is_finite() && *rate > 0.0 && *rate <= 1.0) else {
        return Ok(None);
    };
    let party = if npc { sink_party(corporation) } else { division_party(tx, corporation, FIRST_DIVISION)? };
    Ok(Some((party, rate)))
}

/// The stock bounty description: `{NBL: {typeID: kills, ...}}`, the largest first,
/// with `NBLT` when more types were killed than it lists.
fn kill_list(kills: &[(i64, i64, i64)]) -> String {
    let listed = kills
        .iter()
        .take(MAX_LISTED_TYPES)
        .map(|(type_id, count, _)| format!("{type_id}: {count}"))
        .collect::<Vec<_>>()
        .join(", ");
    if kills.len() > MAX_LISTED_TYPES {
        format!("{{NBL: {{{listed}}}, NBLT: 1}}")
    } else {
        format!("{{NBL: {{{listed}}}}}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_moves::tests::Pilot;

    #[test]
    fn kills_are_paid_together_per_system_less_the_corporations_tax() -> Result<()> {
        let pilot = Pilot::new()?;
        let character = pilot.character as i64;
        let (corporation, wallet, before) = pilot.db.call(move |conn| {
            Ok(conn.query_row(
                "SELECT m.corporation_id,w.id,w.balance FROM current_corporation_memberships m
                 JOIN character_wallets cw ON cw.character_id=m.character_id JOIN wallets w ON w.id=cw.wallet_id
                 WHERE m.character_id=?1",
                [character],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
            )?)
        })?;
        // The fixture's corporation has no tax row; a starter NPC corporation's is 11%.
        assert!(!ids::is_npc_corporation(corporation));
        let corporation = 1_000_045_i64;
        pilot.db.call(move |conn| {
            conn.execute_batch("CREATE TABLE static_cache_2800006(corporationID INTEGER,taxRate REAL)")?;
            conn.execute("INSERT INTO static_cache_2800006 VALUES(?1,0.11)", [corporation])?;
            conn.execute("INSERT INTO corporation_affiliations(corporation_id,policy_version) VALUES(?1,1)", [corporation])?;
            conn.execute("UPDATE current_corporation_memberships SET corporation_id=?2,start_filetime=start_filetime+1 WHERE character_id=?1", [character, corporation])?;
            Ok(())
        })?;
        let kill = |system, type_id, amount_minor, now_filetime| BountyKill {
            character_id: pilot.character, solar_system_id: system, type_id, amount_minor, now_filetime,
        };
        use crate::space_events::SpaceEvent;
        let first = kill(30_000_135, 21981, 1_100_000, 1_000);
        let record = |seq, kill| pilot.db.record_space_event([seq; 16], SpaceEvent::Bounty(kill).into());
        pilot.db.call(|conn| Ok(conn.execute_batch(
            "CREATE TEMP TRIGGER fail_receipt BEFORE INSERT ON space_event_receipts
             BEGIN SELECT RAISE(ABORT,'simulated receipt failure'); END;"
        )?))?;
        assert!(record(1, first).is_err());
        assert!(!pilot.db.npc_bounties_due(i64::MAX)?);
        pilot.db.call(|conn| Ok(conn.execute_batch("DROP TRIGGER fail_receipt")?))?;
        record(3, kill(30_000_142, 23338, 900_000, 3_000))?;
        record(1, first)?;
        record(1, first)?;
        record(2, first)?; // Even identical kills in one tick earn separate bounties.
        let due = 1_000 + BOUNTY_PAYOUT_DELAY;
        assert!(!pilot.db.npc_bounties_due(due - 1)? && pilot.db.pay_due_npc_bounties(due - 1)?.is_empty());
        assert!(pilot.db.npc_bounties_due(due)?);

        let paid = pilot.db.pay_due_npc_bounties(due)?;
        let tax = 242_000 + 99_000;
        let after = before + 3_100_000 - tax;
        assert_eq!(paid, [BountyPaid { character_id: pilot.character, balance_after_minor: after }]);
        let journal = pilot.db.call(move |conn| {
            let mut query = conn.prepare(
                "SELECT j.ref_type,e.delta,j.owner_id1,j.owner_id2,j.reference_id,j.reason FROM general_wallet_journal j
                 JOIN wallet_entries e ON e.op=j.operation AND e.wallet_id=j.wallet_id
                 WHERE j.wallet_id=?1 AND j.ref_type IN (85,92) ORDER BY j.transaction_id",
            )?;
            let rows = query.query_map([wallet], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?,
                    r.get::<_, Option<i64>>(4)?, r.get::<_, Option<String>>(5)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let prize = |amount: i64, system: i64, list: &str| (85, amount, CONCORD, character, Some(system), Some(list.to_owned()));
        let taxed = |amount: i64, system: i64| (92, -amount, character, corporation, Some(system), None::<String>);
        assert_eq!(journal, [
            prize(2_200_000, 30_000_135, "{NBL: {21981: 2}}"), taxed(242_000, 30_000_135),
            prize(900_000, 30_000_142, "{NBL: {23338: 1}}"), taxed(99_000, 30_000_142),
        ]);
        let pilot = pilot.restarted()?;
        pilot.db.record_space_event([1; 16], SpaceEvent::Bounty(first).into())?;
        assert!(!pilot.db.npc_bounties_due(i64::MAX)?);
        assert!(pilot.db.pay_due_npc_bounties(i64::MAX)?.is_empty());
        Ok(())
    }

    #[test]
    fn the_description_is_the_stock_bounty_list() {
        assert_eq!(kill_list(&[(21981, 2, 22_000), (23338, 1, 9_000)]), "{NBL: {21981: 2, 23338: 1}}");
        let many = (1..=21).map(|t| (t, 1, 1)).collect::<Vec<_>>();
        let text = kill_list(&many);
        assert!(text.ends_with("}, NBLT: 1}") && text.contains("20: 1") && !text.contains("21: 1"));
    }
}

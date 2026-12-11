//! Contraband: what each faction forbids, and what its customs do to a ship that carries
//! it. They fine the pilot and remember it at once, whatever the pilot does next; then
//! they ask for the goods, and the pilot who agrees loses them.
use super::{
    Result, Storage, character_histories::{SecurityLoss, lose_standing}, contact_bookmarks::ContactNotification, id, inventory,
    item_moves::{self, MoveReceipt, RelocatedItem}, notices,
    player_corporations::{LedgerEntry, character_party, ledger_move, sink_party}, space_mining, sqlite_integer,
};
use crucysian_domain::flags;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use std::{collections::BTreeMap, sync::Arc};

/// `const.refContrabandFine` (01750:2406).
const REF_CONTRABAND_FINE: i64 = 51;
/// `eventContrabandTrafficking` (00481:139).
const EVENT_CONTRABAND: u32 = 126;
/// `notificationTypeCustomsMsg` (00812:66).
pub const CUSTOMS_NOTICE: u32 = 33;
/// The client's base prices count ten-thousandths of an ISK.
const PRICE_UNITS_PER_MINOR: f64 = 100.0;
const MINOR_PER_ISK: f64 = 100.0;
/// A fifth of the standing loss the law names is taken (`standingDivision`, 00812:509).
const STANDING_DIVISION: f64 = 5.0;
/// Standings run to ten, and a change is a share of them.
const FULL_STANDING: f64 = 10.0;
/// The holds customs look into. Drones and what is fitted are the ship's own.
const SEARCHED_HOLDS: [u32; 2] = [flags::CARGO, flags::SPECIALIZED_ORE_HOLD];

/// A type a faction forbids (`cfg.invcontrabandTypesByFaction`, 00682:367-377).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Contraband {
    pub type_id: u32,
    /// What its standing loses for it (`standingLoss`).
    pub standing_loss: f64,
    /// Seized in systems of this security and up (`confiscateMinSec`).
    pub seized_from: f64,
    /// The fine for one unit, in hundredths of ISK (`fineByValue` of its price).
    pub fine_minor: f64,
}
/// What a faction forbids, by type.
pub type Forbidden = BTreeMap<u32, Contraband>;

/// A search of one ship.
#[derive(Clone, Debug)]
pub struct CustomsSearch {
    pub character: u64,
    pub ship: u64,
    pub system: u64,
    /// The system's security, as it is shown.
    pub security: f64,
    pub context: u64,
    pub faction: u64,
    /// The customs officer's corporation, which keeps what it takes.
    pub officer: u64,
    /// How likely the officer is to find each stack, and the dice to see.
    pub detection: f64,
    pub seed: u64,
    pub now_filetime: u64,
    pub forbidden: Arc<Forbidden>,
}
/// A stack of contraband aboard a ship.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Smuggled {
    pub item: u64,
    pub type_id: u32,
    pub quantity: u64,
}
/// What a search that found something did to the pilot.
pub struct Sanction {
    /// What was found, by type.
    pub found: BTreeMap<u32, u64>,
    /// Whether the goods are asked for.
    pub seize: bool,
    /// The pilot's balance after the fine, if one was paid.
    pub balance_minor: Option<i64>,
    /// The faction's standing after it.
    pub standing: Option<f64>,
    pub notice: Option<ContactNotification>,
}

impl Storage {
    /// What each faction forbids.
    pub fn contraband(&self) -> Result<BTreeMap<u64, Arc<Forbidden>>> {
        self.read(|conn| {
            let mut query = conn.prepare_cached(
                "SELECT c.factionID,c.typeID,c.standingLoss,c.confiscateMinSec,c.fineByValue*t.basePrice
                 FROM static_cache_600008 c JOIN static_cache_600004 t USING(typeID)",
            )?;
            let mut rows = query.query([])?;
            let mut forbidden = BTreeMap::<u64, Forbidden>::new();
            while let Some(row) = rows.next()? {
                let rule = Contraband {
                    type_id: row.get(1)?,
                    standing_loss: row.get(2)?,
                    seized_from: row.get(3)?,
                    fine_minor: row.get::<_, f64>(4)? / PRICE_UNITS_PER_MINOR,
                };
                forbidden.entry(row.get::<_, i64>(0)? as u64).or_default().insert(rule.type_id, rule);
            }
            Ok(forbidden.into_iter().map(|(faction, rules)| (faction, Arc::new(rules))).collect())
        })
    }
    /// The forbidden stacks in a ship's holds.
    pub fn contraband_aboard(&self, ship: u64, forbidden: &Forbidden) -> Result<Vec<Smuggled>> {
        let ship = id(ship)?;
        self.read(|conn| smuggled(conn, ship, forbidden))
    }
    /// Fine a pilot for what a search found, and lower the faction's standing. None when
    /// the pilot is not there any more.
    pub fn punish_smuggler(&self, search: CustomsSearch, found: Vec<Smuggled>) -> Result<Option<Sanction>> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let sanction = punish(&tx, &search, &found)?;
            tx.commit()?;
            Ok(sanction)
        })
    }
    /// Take from a ship what is still aboard of what a search found.
    pub fn confiscate(&self, search: CustomsSearch, found: Vec<Smuggled>) -> Result<MoveReceipt> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let receipt = seize(&tx, &search, &found)?;
            tx.commit()?;
            Ok(receipt)
        })
    }
}

fn smuggled(conn: &Connection, ship: i64, forbidden: &Forbidden) -> Result<Vec<Smuggled>> {
    let mut query = conn.prepare_cached(
        "SELECT i.id,i.type_id,i.quantity,m.flag_id FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.location_id=?1 ORDER BY i.id",
    )?;
    let mut rows = query.query([ship])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let (item, type_id, quantity): (i64, u32, i64) = (row.get(0)?, row.get(1)?, row.get(2)?);
        if SEARCHED_HOLDS.contains(&row.get(3)?) && forbidden.contains_key(&type_id) {
            found.push(Smuggled { item: item as u64, type_id, quantity: quantity as u64 });
        }
    }
    Ok(found)
}
fn searchable(tx: &Transaction<'_>, search: &CustomsSearch) -> Result<bool> {
    space_mining::flies(tx, id(search.character)?, id(search.ship)?, id(search.system)?, search.context)
}
impl CustomsSearch {
    fn seizes(&self, type_id: u32) -> bool {
        self.forbidden.get(&type_id).is_some_and(|rule| self.security >= rule.seized_from)
    }
}

fn punish(tx: &Transaction<'_>, search: &CustomsSearch, stacks: &[Smuggled]) -> Result<Option<Sanction>> {
    if !searchable(tx, search)? {
        return Ok(None);
    }
    let character = id(search.character)?;
    let mut found = BTreeMap::<u32, u64>::new();
    for stack in stacks {
        *found.entry(stack.type_id).or_default() += stack.quantity;
    }
    let (mut fine, mut standing, mut lost) = (0.0, None, Vec::new());
    for (&type_id, &quantity) in &found {
        let Some(rule) = search.forbidden.get(&type_id) else { continue };
        let due = rule.fine_minor * quantity as f64;
        fine += due;
        lost.push(format!(
            r#"{{"fine": {:?}, "penalty": {:?}, "quantity": {quantity}, "typeID": {type_id}}}"#,
            due / MINOR_PER_ISK, rule.standing_loss
        ));
        if rule.standing_loss > 0.0 {
            standing = Some(lose_standing(tx, &SecurityLoss {
                character_id: search.character,
                faction: Some(search.faction),
                occurred: search.now_filetime,
                event_type: EVENT_CONTRABAND,
                modification: -rule.standing_loss / STANDING_DIVISION / FULL_STANDING,
                victim: search.faction,
                solar_system_id: search.system,
                type_id,
            })?);
        }
    }
    let pilot = character_party(tx, character)?;
    let balance: i64 = tx.prepare_cached("SELECT balance FROM wallets WHERE id=?1")?.query_row([pilot.wallet], |r| r.get(0))?;
    // A pilot who cannot pay it all pays what there is.
    let amount_minor = (fine.round() as i64).min(balance);
    let balance_minor = if amount_minor > 0 {
        let entry = LedgerEntry {
            ref_type: REF_CONTRABAND_FINE, amount_minor, reference: None, reason: None, actor: character, now: id(search.now_filetime)?,
        };
        Some(ledger_move(tx, pilot, sink_party(id(search.officer)?), entry)?.0)
    } else {
        None
    };
    let seize = found.keys().any(|type_id| search.seizes(*type_id));
    // What `ParamCustomsNotification` reads (00812:486-511); the client loads it as YAML.
    let body = format!(
        r#"{{"factionID": {}, "lostList": [{}], "securityLevel": {:?}, "shouldAttack": null, "shouldConfiscate": {}, "solarSystemID": {}, "standingDivision": {STANDING_DIVISION:?}}}"#,
        search.faction, lost.join(", "), search.security, if seize { "1" } else { "null" }, search.system
    );
    let notice = notices::write(tx, search.character, search.officer, CUSTOMS_NOTICE, body, search.now_filetime)?;
    item_moves::bump_revision(tx, character)?;
    Ok(Some(Sanction { found, seize, balance_minor, standing, notice }))
}

fn seize(tx: &Transaction<'_>, search: &CustomsSearch, found: &[Smuggled]) -> Result<MoveReceipt> {
    let mut receipt = MoveReceipt::default();
    if !searchable(tx, search)? {
        return Ok(receipt);
    }
    let officer = id(search.officer)?;
    for stack in found.iter().filter(|stack| search.seizes(stack.type_id)) {
        let row = tx
            .prepare_cached(
                "SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton,i.owner_id FROM items i JOIN item_metadata m ON m.item_id=i.id
                 WHERE i.id=?1 AND i.location_id=?2 AND i.type_id=?3",
            )?
            .query_map(params![id(stack.item)?, id(search.ship)?, stack.type_id], |row| {
                Ok((inventory::decode_item(row, search.officer, search.officer), row.get::<_, i64>(5)?))
            })?
            .next()
            .transpose()?;
        let Some((item, owner)) = row else { continue };
        let mut gone = item?;
        if !SEARCHED_HOLDS.contains(&gone.flag_id) {
            continue;
        }
        // The officer's corporation keeps it.
        tx.prepare_cached("UPDATE items SET owner_id=?2,location_id=?2 WHERE id=?1")?.execute(params![id(stack.item)?, officer])?;
        item_moves::restore_metadata(tx, id(stack.item)?, 0, sqlite_integer(gone.encoded_singleton)?)?;
        let from_flag = std::mem::take(&mut gone.flag_id);
        receipt.retired.push(RelocatedItem { item: gone, from_location: search.ship, from_flag, from_owner: owner as u64 });
    }
    if !receipt.retired.is_empty() {
        item_moves::bump_revision(tx, id(search.character)?)?;
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, contact_bookmarks::{ContactBookmarksRequest, ContactNotificationChange}, item_moves::{MoveTarget, tests::{AMMO, Pilot}}};

    const CALDARI: u64 = 500_001;
    const NAVY: u64 = 1_000_035;

    #[test]
    fn customs_fine_a_smuggler_at_once_and_take_the_goods_they_hand_over() -> Result<()> {
        let p = Pilot::new()?;
        let (goods, clean, stowed) = (p.grant(1, AMMO, 10, false)?, p.grant(2, 3300, 5, false)?, p.grant(3, AMMO, 2, false)?);
        let hold = |flag| MoveTarget::Item { item_id: p.ship, flag, capacity: None };
        p.move_to(hold(None), goods, None)?;
        p.move_to(hold(None), clean, None)?;
        let character = p.character as i64;
        p.db.call(move |c| Ok(c.execute("UPDATE wallets SET balance=100000 WHERE id=(SELECT wallet_id FROM character_wallets WHERE character_id=?1)", [character])?))?;
        crate::space::tests::static_map(&p.db)?;
        let space = p.undock(1)?;
        let rule = Contraband { type_id: AMMO as u32, standing_loss: 0.2, seized_from: 0.5, fine_minor: 150.0 };
        let search = CustomsSearch {
            character: p.character, ship: p.ship, system: 7, security: 0.8, context: space.expected_context_revision, faction: CALDARI,
            officer: NAVY, detection: 1.0, seed: 1, now_filetime: 500, forbidden: Arc::new(BTreeMap::from([(rule.type_id, rule)])),
        };
        assert!(p.db.contraband_aboard(p.ship, &Forbidden::new())?.is_empty(), "nothing here is forbidden");
        let found = p.db.contraband_aboard(p.ship, &search.forbidden)?;
        assert_eq!(found, [Smuggled { item: goods, type_id: AMMO as u32, quantity: 10 }], "what is in the station is no business of theirs");

        assert!(p.db.punish_smuggler(CustomsSearch { context: 1, ..search.clone() }, found.clone())?.is_none(), "the pilot has gone");
        let sanction = p.db.punish_smuggler(search.clone(), found.clone())?.ok_or(Error::NotFound)?;
        assert_eq!((sanction.balance_minor, sanction.seize), (Some(98_500), true));
        let standing = sanction.standing.ok_or(Error::NotFound)?;
        assert!((standing + 0.04).abs() < 1e-9, "a fifth of the law's 0.2: {standing}");
        let notice = sanction.notice.ok_or(Error::NotFound)?;
        assert_eq!((notice.kind, notice.sender, notice.receiver), (CUSTOMS_NOTICE, NAVY, p.character));
        assert_eq!(
            notice.message,
            r#"{"factionID": 500001, "lostList": [{"fine": 15.0, "penalty": 0.2, "quantity": 10, "typeID": 20}], "securityLevel": 0.8, "shouldAttack": null, "shouldConfiscate": 1, "solarSystemID": 7, "standingDivision": 5.0}"#
        );
        assert_eq!(p.row(goods)?.0, p.ship as i64, "nothing is taken yet");
        // It waits among the pilot's miscellaneous notifications, not those about contacts.
        let inbox = || ContactBookmarksRequest { account_id: p.request.account_id, character_id: p.character, expected_context_revision: search.context };
        let kept = |group, unread| Ok::<_, Error>(p.db.contact_notifications(inbox(), group, unread)?.entries.iter().map(|kept| kept.id).collect::<Vec<_>>());
        assert_eq!((kept(None, true)?, kept(Some(4), false)?, kept(Some(9), false)?), (vec![notice.id], vec![notice.id], vec![]));
        p.db.mutate_contact_notifications(inbox(), ContactNotificationChange::MarkGroup(4), 600, Arc::new(|| Ok(Box::new(()))))?;
        assert_eq!((kept(None, true)?, kept(Some(4), false)?), (vec![], vec![notice.id]));
        p.db.mutate_contact_notifications(inbox(), ContactNotificationChange::Delete(vec![notice.id]), 600, Arc::new(|| Ok(Box::new(()))))?;
        assert!(kept(Some(4), false)?.is_empty());

        // Where the law is laxer they only fine.
        let lax = CustomsSearch { security: 0.4, ..search.clone() };
        assert!(!p.db.punish_smuggler(lax.clone(), found.clone())?.ok_or(Error::NotFound)?.seize);
        assert!(p.db.confiscate(lax, found.clone())?.retired.is_empty());

        let taken = p.db.confiscate(search.clone(), found.clone())?;
        assert_eq!(taken.retired.iter().map(|gone| (gone.item.item.id, gone.from_location, gone.from_flag)).collect::<Vec<_>>(), [(goods, p.ship, 5)]);
        assert_eq!((p.owner(goods)?, p.row(goods)?.0, p.row(clean)?.0), (NAVY, NAVY as i64, p.ship as i64));
        assert_ne!(p.owner(stowed)?, NAVY);
        assert!(p.db.confiscate(search, found)?.retired.is_empty(), "only once");
        Ok(())
    }

    #[test]
    #[ignore = "release timing: cargo test --release -p crucysian-storage customs_timing -- --ignored --nocapture"]
    fn customs_timing() -> Result<()> {
        let p = Pilot::new()?;
        let goods = p.grant(1, AMMO, 10, false)?;
        p.move_to(MoveTarget::Item { item_id: p.ship, flag: None, capacity: None }, goods, None)?;
        let character = p.character as i64;
        p.db.call(move |c| Ok(c.execute("UPDATE wallets SET balance=100000000 WHERE id=(SELECT wallet_id FROM character_wallets WHERE character_id=?1)", [character])?))?;
        crate::space::tests::static_map(&p.db)?;
        let space = p.undock(1)?;
        let rule = Contraband { type_id: AMMO as u32, standing_loss: 0.2, seized_from: 0.5, fine_minor: 150.0 };
        let search = CustomsSearch {
            character: p.character, ship: p.ship, system: 7, security: 0.8, context: space.expected_context_revision, faction: CALDARI,
            officer: NAVY, detection: 1.0, seed: 1, now_filetime: 500, forbidden: Arc::new(BTreeMap::from([(rule.type_id, rule)])),
        };
        let mut times: [Vec<std::time::Duration>; 2] = Default::default();
        for round in 0..200 {
            let start = std::time::Instant::now();
            let found = p.db.contraband_aboard(p.ship, &search.forbidden)?;
            times[0].push(start.elapsed());
            let start = std::time::Instant::now();
            p.db.punish_smuggler(CustomsSearch { now_filetime: 500 + round, ..search.clone() }, found)?;
            times[1].push(start.elapsed());
        }
        for (what, times) in ["a search", "a fine"].into_iter().zip(&mut times) {
            times.sort_unstable();
            eprintln!("{what}: median {:.3} ms, worst {:.3} ms", times[100].as_secs_f64() * 1e3, times[199].as_secs_f64() * 1e3);
        }
        Ok(())
    }
}

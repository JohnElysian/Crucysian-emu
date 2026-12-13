//! Direct player trades. Offered goods stand in a trade's own location until both
//! sides accept, so a pilot cannot sell what they have already offered. Nothing here
//! outlives a session: a pilot who logs back in has their offer returned.
use super::{
    Error, Item, Result, Storage, characters,
    inventory::InventoryItem,
    item_moves::{self, MoveReceipt, RelocatedItem},
    player_corporations::{LedgerEntry, character_party, ledger_move},
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

const HANGAR_FLAG: i64 = 4;
const SHIP_CATEGORY: i64 = 6;
const REF_PLAYER_TRADING: i64 = 1;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("
      CREATE TABLE trade_sessions(
        container_id INTEGER PRIMARY KEY,
        trader_a INTEGER NOT NULL, trader_b INTEGER NOT NULL, station_id INTEGER NOT NULL,
        money_a_minor INTEGER NOT NULL DEFAULT 0, money_b_minor INTEGER NOT NULL DEFAULT 0,
        accept_a INTEGER NOT NULL DEFAULT 0, accept_b INTEGER NOT NULL DEFAULT 0);
      CREATE INDEX trade_sessions_a ON trade_sessions(trader_a);
      CREATE INDEX trade_sessions_b ON trade_sessions(trader_b);
      CREATE TABLE trade_items(
        item_id INTEGER PRIMARY KEY,
        container_id INTEGER NOT NULL REFERENCES trade_sessions(container_id));")?;
    tx.execute_batch(&format!("
      CREATE TABLE trade_sequence(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        next_id INTEGER NOT NULL CHECK(next_id BETWEEN {FIRST} AND {LAST}));
      INSERT INTO trade_sequence VALUES(1,{FIRST});"))?;
    Ok(())
}
const FIRST: i64 = crucysian_domain::ids::TRADE_CONTAINERS.start;
const LAST: i64 = crucysian_domain::ids::TRADE_CONTAINERS.end - 1;

/// A trade container's identity, in the client's trading range (00682:1282). IDs are
/// not items and live only as long as their session, so the range may wrap, skipping any
/// session still open.
fn next_trade_container(tx: &Transaction<'_>) -> Result<i64> {
    let mut candidate: i64 = tx.prepare_cached("SELECT next_id FROM trade_sequence WHERE singleton=1")?.query_row([], |r| r.get(0))?;
    for _ in 0..=(LAST - FIRST) {
        let open: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM trade_sessions WHERE container_id=?1)")?.query_row([candidate], |r| r.get(0))?;
        let next = if candidate == LAST { FIRST } else { candidate + 1 };
        if !open {
            tx.prepare_cached("UPDATE trade_sequence SET next_id=?1 WHERE singleton=1")?.execute([next])?;
            return Ok(candidate);
        }
        candidate = next;
    }
    Err(Error::Conflict("trade container range exhausted"))
}

struct Session {
    traders: [i64; 2],
    station: i64,
    money: [i64; 2],
    accept: [bool; 2],
}
impl Session {
    fn side(&self, character: i64) -> Result<usize> {
        self.traders.iter().position(|who| *who == character).ok_or(Error::NotFound)
    }
}
fn read_session(tx: &Transaction<'_>, container: i64) -> Result<Session> {
    tx.prepare_cached("SELECT trader_a,trader_b,station_id,money_a_minor,money_b_minor,accept_a,accept_b FROM trade_sessions WHERE container_id=?1")?.query_row([container],
        |r| {
            Ok(Session {
                traders: [r.get(0)?, r.get(1)?],
                station: r.get(2)?,
                money: [r.get(3)?, r.get(4)?],
                accept: [r.get::<_, i64>(5)? != 0, r.get::<_, i64>(6)? != 0],
            })
        },
    )
    .optional()?
    .ok_or(Error::NotFound)
}
struct Offered {
    type_id: i64,
    owner: i64,
    location: i64,
    quantity: i64,
    flag: i64,
    singleton: i64,
    category: i64,
}
fn read_offered(tx: &Transaction<'_>, item: i64) -> Result<Offered> {
    tx.prepare_cached("SELECT i.type_id,i.owner_id,i.location_id,i.quantity,m.flag_id,m.encoded_singleton,g.categoryID
         FROM items i JOIN item_metadata m ON m.item_id=i.id
         JOIN static_cache_600004 t ON t.typeID=i.type_id JOIN static_cache_600002 g ON g.groupID=t.groupID WHERE i.id=?1")?.query_row([item],
        |r| {
            Ok(Offered {
                type_id: r.get(0)?,
                owner: r.get(1)?,
                location: r.get(2)?,
                quantity: r.get(3)?,
                flag: r.get(4)?,
                singleton: r.get(5)?,
                category: r.get(6)?,
            })
        },
    )
    .optional()?
    .ok_or(Error::NotFound)
}
fn row(item: i64, offered: &Offered, owner: i64, location: i64, flag: i64, quantity: i64) -> InventoryItem {
    InventoryItem {
        item: Item {
            id: item as u64,
            type_id: offered.type_id as u64,
            owner_id: owner as u64,
            location_id: location as u64,
            quantity: quantity as u64,
        },
        flag_id: flag as u32,
        encoded_singleton: offered.singleton as u64,
    }
}
fn clear_accepts(tx: &Transaction<'_>, container: i64) -> Result<()> {
    tx.prepare_cached("UPDATE trade_sessions SET accept_a=0,accept_b=0 WHERE container_id=?1")?.execute([container])?;
    Ok(())
}
/// Send every offer back to whoever offered it and close the session.
fn return_offers(tx: &Transaction<'_>, container: i64, session: &Session) -> Result<MoveReceipt> {
    let mut receipt = MoveReceipt::default();
    let items: Vec<i64> = {
        let mut q = tx.prepare_cached("SELECT item_id FROM trade_items WHERE container_id=?1")?;
        let rows = q.query_map([container], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for item in items {
        let offered = read_offered(tx, item)?;
        item_moves::set_stack(tx, item, session.station, offered.quantity, HANGAR_FLAG, offered.singleton)?;
        receipt.moved.push(RelocatedItem {
            item: row(item, &offered, offered.owner, session.station, HANGAR_FLAG, offered.quantity),
            from_location: container as u64,
            from_flag: offered.flag as u32,
            from_owner: offered.owner as u64,
        });
    }
    tx.prepare_cached("DELETE FROM trade_items WHERE container_id=?1")?.execute([container])?;
    tx.prepare_cached("DELETE FROM trade_sessions WHERE container_id=?1")?.execute([container])?;
    Ok(receipt)
}
/// Withdrawing any quantity invalidates both acceptances. A partial move or
/// merge leaves the original item ID in the window for settlement or return.
pub(crate) fn withdrawn_from(
    tx: &Transaction<'_>,
    location: i64,
    item: i64,
    character: i64,
    owner: i64,
    whole: bool,
) -> Result<Option<(i64, [i64; 2])>> {
    let on_offer: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM trade_items WHERE item_id=?1 AND container_id=?2)")?.query_row(params![item, location], |r| r.get(0))?;
    if !on_offer {
        return Ok(None);
    }
    if owner != character {
        return Err(Error::NotFound);
    }
    let session = read_session(tx, location)?;
    if whole {
        tx.prepare_cached("DELETE FROM trade_items WHERE item_id=?1")?
            .execute([item])?;
    }
    clear_accepts(tx, location)?;
    Ok(Some((location, session.traders)))
}

pub struct TradeView {
    pub container: i64,
    pub traders: [i64; 2],
    pub items: Vec<InventoryItem>,
}
pub struct TradeSettled {
    pub traders: [i64; 2],
    /// `(pilot, balance after)` for each side money moved for.
    pub balances: Vec<(i64, i64)>,
    pub receipt: MoveReceipt,
    /// The acceptance flags after this toggle, as the client indexes them by trader.
    pub accept: [bool; 2],
    pub completed: bool,
}
pub struct OfferChange {
    pub traders: [i64; 2],
    pub receipt: MoveReceipt,
}
impl Storage {
    fn trade_edit<T: Send + 'static>(&self, work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static) -> Result<T> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let out = work(&tx)?;
            tx.commit()?;
            Ok(out)
        })
    }
    pub fn begin_trade(&self, character: i64, other: i64, station: i64) -> Result<i64> {
        self.trade_edit(move |tx| {
            if character == other {
                return Err(Error::Invalid("trade with oneself"));
            }
            let container = next_trade_container(tx)?;
            tx.prepare_cached("INSERT INTO trade_sessions(container_id,trader_a,trader_b,station_id) VALUES(?1,?2,?3,?4)")?.execute(params![container, character, other, station],
            )?;
            Ok(container)
        })
    }
    pub fn trade_view(&self, character: i64, container: i64) -> Result<TradeView> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let session = read_session(&tx, container)?;
            session.side(character)?;
            let mut items = Vec::new();
            for trader in session.traders {
                let (found, _) = super::inventory::read_location(&tx, trader, container, 0, 4096)?;
                items.extend(found);
            }
            // One rowset of both sides, in rising item ID order like every inventory list.
            items.sort_by_key(|item| item.item.id);
            tx.commit()?;
            Ok(TradeView { container, traders: session.traders, items })
        })
    }
    pub fn trade_add(&self, character: i64, container: i64, items: Vec<(i64, Option<i64>)>, source: i64, ship: i64) -> Result<OfferChange> {
        self.trade_edit(move |tx| {
            let session = read_session(tx, container)?;
            session.side(character)?;
            let mut receipt = MoveReceipt::default();
            for (item, quantity) in items {
                let offered = read_offered(tx, item)?;
                if offered.owner != character || offered.location != source || source != session.station {
                    return Err(Error::Refused("ConCannotTradeItemNotInStation"));
                }
                if item == ship {
                    return Err(Error::Refused("ConCannotTradeCurrentShip"));
                }
                let insured: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM insurance_contracts WHERE ship_id=?1 AND status=0)")?.query_row([item], |r| r.get(0))?;
                if insured {
                    return Err(Error::Refused("ConInsuredShip"));
                }
                let quantity = quantity.unwrap_or(offered.quantity);
                if quantity <= 0 || quantity > offered.quantity {
                    return Err(Error::Refused("ConCannotTradeItemSanity"));
                }
                let moved = if quantity == offered.quantity {
                    item_moves::set_stack(tx, item, container, quantity, offered.flag, offered.singleton)?;
                    receipt.moved.push(RelocatedItem {
                        item: row(item, &offered, character, container, offered.flag, quantity),
                        from_location: source as u64,
                        from_flag: offered.flag as u32,
                        from_owner: character as u64,
                    });
                    item
                } else {
                    let remaining = offered.quantity - quantity;
                    item_moves::set_stack(tx, item, source, remaining, offered.flag, 0)?;
                    receipt.resized.push((row(item, &offered, character, source, offered.flag, remaining), offered.quantity as u64));
                    let check = characters::StaticIdCheck::load(tx)?;
                    let split = characters::allocate_skill_item(tx, &check)?;
                    tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?.execute(params![split, offered.type_id, character, container, quantity])?;
                    tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,0)")?.execute(params![split, offered.flag])?;
                    tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([split])?;
                    receipt.created.push(row(split, &offered, character, container, offered.flag, quantity));
                    split
                };
                tx.prepare_cached("INSERT INTO trade_items VALUES(?1,?2)")?.execute(params![moved, container])?;
            }
            clear_accepts(tx, container)?;
            Ok(OfferChange { traders: session.traders, receipt })
        })
    }
    /// Answers each side's offered money, as the client indexes it by trader.
    pub fn trade_money(&self, character: i64, container: i64, amount_minor: i64) -> Result<([i64; 2], [i64; 2])> {
        self.trade_edit(move |tx| {
            let session = read_session(tx, container)?;
            let side = session.side(character)?;
            if amount_minor < 0 {
                return Err(Error::Invalid("trade money"));
            }
            let wallet = character_party(tx, character)?;
            let balance: i64 = tx.prepare_cached("SELECT balance FROM wallets WHERE id=?1")?.query_row([wallet.wallet], |r| r.get(0))?;
            if amount_minor > balance {
                return Err(Error::InsufficientIsk { balance_minor: balance, amount_minor });
            }
            let column = if side == 0 { "money_a_minor" } else { "money_b_minor" };
            tx.execute(&format!("UPDATE trade_sessions SET {column}=?2,accept_a=0,accept_b=0 WHERE container_id=?1"), params![container, amount_minor])?;
            let mut money = session.money;
            money[side] = amount_minor;
            Ok((session.traders, money))
        })
    }
    /// A side's acceptance. Once both accept the goods and money change hands in this
    /// one transaction, so neither can end up with both or neither.
    pub fn trade_toggle(&self, character: i64, container: i64, accept: bool, force: bool, now: i64) -> Result<TradeSettled> {
        self.trade_edit(move |tx| {
            let mut session = read_session(tx, container)?;
            let side = session.side(character)?;
            let items: Vec<i64> = {
                let mut q = tx.prepare_cached("SELECT item_id FROM trade_items WHERE container_id=?1")?;
                let rows = q.query_map([container], |r| r.get(0))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            if accept && !force {
                for item in &items {
                    let offered = read_offered(tx, *item)?;
                    if offered.category == SHIP_CATEGORY && offered.singleton != 0 {
                        return Err(Error::Refused("TradeShipWarning"));
                    }
                }
            }
            session.accept[side] = accept;
            let column = if side == 0 { "accept_a" } else { "accept_b" };
            tx.execute(&format!("UPDATE trade_sessions SET {column}=?2 WHERE container_id=?1"), params![container, i64::from(accept)])?;
            let mut settled = TradeSettled {
                traders: session.traders,
                balances: Vec::new(),
                receipt: MoveReceipt::default(),
                accept: session.accept,
                completed: false,
            };
            if !(session.accept[0] && session.accept[1]) {
                return Ok(settled);
            }
            for (from, to, amount) in [(0, 1, session.money[0]), (1, 0, session.money[1])] {
                if amount <= 0 {
                    continue;
                }
                let (payer, payee) = (session.traders[from], session.traders[to]);
                let (payer_after, payee_after) = ledger_move(tx, character_party(tx, payer)?, character_party(tx, payee)?, LedgerEntry {
                    ref_type: REF_PLAYER_TRADING,
                    amount_minor: amount,
                    reference: Some(container),
                    reason: None,
                    actor: character,
                    now,
                })?;
                settled.balances.push((payer, payer_after));
                settled.balances.push((payee, payee_after));
            }
            for item in items {
                let offered = read_offered(tx, item)?;
                let new_owner = if offered.owner == session.traders[0] { session.traders[1] } else { session.traders[0] };
                item_moves::hand_over(tx, item, new_owner)?;
                item_moves::set_stack(tx, item, session.station, offered.quantity, HANGAR_FLAG, offered.singleton)?;
                settled.receipt.moved.push(RelocatedItem {
                    item: row(item, &offered, new_owner, session.station, HANGAR_FLAG, offered.quantity),
                    from_location: container as u64,
                    from_flag: offered.flag as u32,
                    from_owner: offered.owner as u64,
                });
            }
            tx.prepare_cached("DELETE FROM trade_items WHERE container_id=?1")?.execute([container])?;
            tx.prepare_cached("DELETE FROM trade_sessions WHERE container_id=?1")?.execute([container])?;
            settled.completed = true;
            Ok(settled)
        })
    }
    pub fn trade_abort(&self, character: i64, container: i64) -> Result<OfferChange> {
        self.trade_edit(move |tx| {
            let session = read_session(tx, container)?;
            session.side(character)?;
            let receipt = return_offers(tx, container, &session)?;
            Ok(OfferChange { traders: session.traders, receipt })
        })
    }
    /// Return what a pilot offered in any session they left behind. Called when they
    /// enter the game, and for everyone when the server starts.
    pub fn close_trades_of(&self, character: Option<i64>) -> Result<()> {
        // Every login asks, and almost none has a trade open: a reader finds that out
        // and the writer is asked only when there is a trade to close.
        let open: bool = self.read(move |conn| {
            Ok(conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM trade_sessions WHERE ?1 IS NULL OR trader_a=?1 OR trader_b=?1)")?
                .query_row([character], |r| r.get(0))?)
        })?;
        if !open {
            return Ok(());
        }
        self.trade_edit(move |tx| {
            let sessions: Vec<i64> = {
                let mut q = tx.prepare_cached("SELECT container_id FROM trade_sessions WHERE ?1 IS NULL OR trader_a=?1 OR trader_b=?1")?;
                let rows = q.query_map([character], |r| r.get(0))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            for container in sessions {
                let session = read_session(tx, container)?;
                return_offers(tx, container, &session)?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_moves::{
        ItemMerge, MoveTarget,
        tests::{AMMO, Pilot},
    };

    #[test]
    fn partial_trade_withdrawal_returns_the_remainder_on_abort_or_restart() -> Result<()> {
        for restart in [false, true] {
            let pilot = Pilot::new()?;
            let other = pilot.another("Buyer", 2)?;
            let owner = pilot.character as i64;
            let trade = pilot.db.begin_trade(owner, other.character as i64, 6)?;
            let stack = pilot.grant(1, AMMO, 100, false)?;
            pilot.db.trade_add(
                owner,
                trade,
                vec![(stack as i64, None)],
                6,
                pilot.ship as i64,
            )?;
            let withdrawn = pilot.move_to(MoveTarget::Hangar, stack, Some(25))?;
            assert_eq!(withdrawn.created[0].item.quantity, 25);
            assert_eq!(pilot.row(stack)?, (trade, 75, HANGAR_FLAG));
            drop(other);
            let pilot = if restart {
                let pilot = pilot.restarted()?;
                pilot.db.close_trades_of(None)?;
                pilot
            } else {
                pilot.db.trade_abort(owner, trade)?;
                pilot
            };
            assert_eq!(pilot.row(stack)?, (6, 75, HANGAR_FLAG));
            assert_eq!(
                pilot.row(withdrawn.created[0].item.id)?,
                (6, 25, HANGAR_FLAG)
            );
        }
        Ok(())
    }

    #[test]
    fn merging_part_of_an_offer_requires_fresh_acceptance_and_trades_only_the_rest() -> Result<()> {
        let seller = Pilot::new()?;
        let buyer = seller.another("Buyer", 2)?;
        let (a, b) = (seller.character as i64, buyer.character as i64);
        let trade = seller.db.begin_trade(a, b, 6)?;
        let offered = seller.grant(1, AMMO, 100, false)?;
        let kept = seller.grant(2, AMMO, 10, false)?;
        seller.db.trade_add(
            a,
            trade,
            vec![(offered as i64, None)],
            6,
            seller.ship as i64,
        )?;
        seller.db.trade_toggle(b, trade, true, false, 1)?;
        let merged = seller.db.merge_items(
            seller.request,
            MoveTarget::Hangar,
            trade as u64,
            vec![ItemMerge {
                source_id: offered,
                destination_id: kept,
                quantity: 25,
            }],
            |_| Ok(()),
        )?;
        assert_eq!(merged.receipt.trade_reset, Some((trade, [a, b])));
        let first = seller.db.trade_toggle(a, trade, true, false, 2)?;
        assert!(!first.completed);
        assert_eq!(first.accept, [true, false]);
        assert!(seller.db.trade_toggle(b, trade, true, false, 3)?.completed);
        assert_eq!(seller.row(kept)?, (6, 35, HANGAR_FLAG));
        assert_eq!(seller.owner(kept)?, seller.character);
        assert_eq!(buyer.row(offered)?, (6, 75, HANGAR_FLAG));
        assert_eq!(buyer.owner(offered)?, buyer.character);
        Ok(())
    }
}

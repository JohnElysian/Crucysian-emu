use super::*;
use crate::item_moves::tests::{AMMO, Pilot};

pub(crate) const STATION: u64 = 6;
pub(crate) const OTHER_STATION: u64 = 61;
const SYSTEM: u32 = 7;
const NEXT_SYSTEM: u32 = 71;
const OWNER: i64 = 1_000_035;
const TYPE: u32 = AMMO as u32;
pub(crate) const NOW: u64 = 133_000_000_000_000_000;

pub(crate) fn rich(pilot: &Pilot, isk: i64) -> Result<()> {
    let character = pilot.character as i64;
    // Bring each test trader up to the requested total including the school grant.
    let amount_minor = isk * 100 - pilot.db.wallet_balance(pilot.character)?;
    pilot.db.call(move |db| {
        let tx = db.transaction()?;
        let from = treasury_party(&tx, ids::NPC_MARKET_TREASURY, OWNER)?;
        let to = character_party(&tx, character)?;
        ledger_move(&tx, from, to, LedgerEntry {
            ref_type: 3, amount_minor, reference: None, reason: None, actor: character, now: 1,
        })?;
        tx.commit()?;
        Ok(())
    })
}
/// Two pilots docked in one station with a market, each with money.
pub(crate) fn market() -> Result<(Pilot, Pilot)> {
    let seller = Pilot::new()?;
    let buyer = seller.another("Buyer", 2)?;
    let region = seller.db.character_state_snapshot(1, seller.character)?.region_id;
    seller.db.call(move |db| {
        db.execute_batch(market_common::SCHEMA_SQL)?;
        db.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS market_region_revision(region_id INTEGER PRIMARY KEY, revision INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS market_book_revision(region_id INTEGER, type_id INTEGER, revision INTEGER, PRIMARY KEY(region_id,type_id));
             CREATE TABLE static_npcStations(stationID INTEGER, ownerID INTEGER);
             CREATE TABLE static_cache_2800006(corporationID INTEGER, factionID INTEGER);
             INSERT INTO static_cache_2800006 VALUES({OWNER},500001);
             INSERT INTO static_npcStations VALUES({STATION},{OWNER}),({OTHER_STATION},{OWNER});
             INSERT INTO stations VALUES({STATION},{SYSTEM},8,{region},'Home',0.9),({OTHER_STATION},{NEXT_SYSTEM},8,{region},'Away',0.9);"
        ))?;
        Ok(())
    })?;
    rich(&seller, 1_000_000)?;
    rich(&buyer, 1_000_000)?;
    Ok((seller, buyer))
}
fn trader(pilot: &Pilot) -> Trader {
    Trader {
        account: 1,
        character: pilot.character,
        revision: 1,
        reach: Arc::new(HashMap::from([(SYSTEM, 0), (NEXT_SYSTEM, 1)])),
        auto_replenish: true,
        at: NOW,
    }
}
fn order(side: Side, quantity: u32, price: i64, duration: u32) -> NewOrder {
    NewOrder { station: STATION, type_id: TYPE, quantity, price_minor: price * 100, side, min_volume: 1, duration }
}
fn place(pilot: &Pilot, order: NewOrder) -> Result<Traded> {
    place_at(pilot, order, NOW)
}
fn place_at(pilot: &Pilot, order: NewOrder, at: u64) -> Result<Traded> {
    let receipt = pilot
        .db
        .place_market_order(Trader { at, ..trader(pilot) }, order, |traded| {
            Ok(Traded {
                type_id: traded.type_id,
                quote_changed: traded.quote_changed,
                pilots: traded
                    .pilots
                    .iter()
                    .map(|p| PilotChange {
                        character: p.character,
                        moves: MoveReceipt::default(),
                        balance: p.balance,
                        margin_cancelled: p.margin_cancelled,
                    })
                    .collect(),
            })
        })?;
    if receipt.quote_changed {
        return Err(Error::Conflict("quoted order changed"));
    }
    Ok(receipt)
}
pub(crate) fn balance(pilot: &Pilot) -> Result<f64> {
    let wallet = pilot.character as i64;
    pilot.db.read(move |db| Ok(db.query_row("SELECT balance FROM wallets WHERE id=?1", [wallet], |r| r.get::<_, i64>(0))? as f64 / 100.0))
}
/// The order's price, remaining volume, escrow and state.
fn standing(pilot: &Pilot) -> Result<(i64, f64, i64, f64, String)> {
    pilot.db.read(|db| Ok(db.query_row(
        "SELECT order_id,price,vol_remaining,escrow,state FROM market_orders ORDER BY order_id DESC LIMIT 1", [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?))
}
fn held(pilot: &Pilot) -> Result<i64> {
    let owner = pilot.character as i64;
    pilot.db.read(move |db| Ok(db.query_row(
        "SELECT coalesce(sum(quantity),0) FROM items WHERE owner_id=?1 AND type_id=?2 AND location_id IN (6,61)",
        (owner, TYPE), |r| r.get(0))?))
}
/// The order was placed ten minutes before now.
fn age(pilot: &Pilot) -> Trader {
    Trader { at: NOW + 600 * clock::FILETIME_SECOND, ..trader(pilot) }
}

#[test]
fn a_standing_sale_meets_a_buyer_at_its_own_price() -> Result<()> {
    let (seller, buyer) = market()?;
    let stack = seller.grant(1, AMMO, 100, false)?;
    place(&seller, order(Side::Sell { item: stack }, 60, 50, 7))?;
    // The goods left the hangar, and 1% of 3,000 ISK is under the 100 ISK minimum fee.
    assert_eq!((held(&seller)?, balance(&seller)?), (40, 999_900.0));
    let told = place(&buyer, order(Side::Buy { range: RANGE_STATION }, 20, 55, 0))?;
    assert_eq!(told.pilots.iter().map(|p| p.character).collect::<Vec<_>>(), [buyer.character, seller.character]);
    assert_eq!((held(&buyer)?, balance(&buyer)?), (20, 999_000.0), "at the standing 50, not the bid 55");
    assert_eq!(balance(&seller)?, 999_900.0 + 1_000.0 - 10.0, "less 1% sales tax");
    let (_, price, left, _, state) = standing(&seller)?;
    assert_eq!((price, left, state.as_str()), (50.0, 40, "open"));
    let sold = seller.db.market_transactions(seller.character, TransactionFilter::default())?;
    assert_eq!((sold.len(), sold[0].bought, sold[0].quantity, sold[0].client), (1, false, 20, buyer.character as i64));
    // The last of it ends the order.
    place(&buyer, order(Side::Buy { range: RANGE_STATION }, 100, 50, 0))?;
    assert_eq!((held(&buyer)?, standing(&seller)?.4.as_str()), (60, "fulfilled"));
    Ok(())
}

#[test]
fn a_standing_bid_keeps_escrow_and_takes_goods_within_its_range() -> Result<()> {
    let (seller, buyer) = market()?;
    place(&buyer, order(Side::Buy { range: 0 }, 100, 50, 7))?;
    assert_eq!(balance(&buyer)?, 1_000_000.0 - 5_000.0 - 100.0, "its escrow and the fee");
    assert_eq!(standing(&buyer)?.3, 5_000.0);
    let stack = seller.grant(1, AMMO, 30, false)?;
    place(&seller, order(Side::Sell { item: stack }, 30, 40, 0))?;
    assert_eq!(balance(&seller)?, 1_000_000.0 + 1_500.0 - 15.0, "the bid's 50, not the ask's 40");
    assert_eq!((held(&buyer)?, held(&seller)?), (30, 0));
    let (id, _, left, escrow, _) = standing(&buyer)?;
    assert_eq!((left, escrow), (70, 3_500.0));
    // Cancelling gives back exactly what is still put aside.
    let before = balance(&buyer)?;
    assert!(matches!(
        buyer.db.cancel_market_order(trader(&buyer), id, |_| Ok(())),
        Err(Error::Invalid(_))
    ), "too new");
    buyer.db.cancel_market_order(age(&buyer), id, |_| Ok(()))?;
    assert_eq!((balance(&buyer)?, standing(&buyer)?.4.as_str()), (before + 3_500.0, "cancelled"));
    Ok(())
}

#[test]
fn a_changed_price_settles_the_difference_and_meets_the_book_again() -> Result<()> {
    let (seller, buyer) = market()?;
    let stack = seller.grant(1, AMMO, 10, false)?;
    place(&seller, order(Side::Sell { item: stack }, 10, 60, 7))?;
    place(&buyer, order(Side::Buy { range: RANGE_REGION }, 4, 50, 7))?;
    let (bid, ..) = standing(&buyer)?;
    let before = balance(&buyer)?;
    buyer.db.modify_market_order(age(&buyer), bid, 70_00, |_| Ok(()))?;
    // It bought at the ask's 60: 240 in all, 200 already aside, and the 100 ISK fee.
    assert_eq!((held(&buyer)?, balance(&buyer)?), (4, before - 40.0 - 100.0));
    assert_eq!(standing(&buyer)?.4, "fulfilled");
    // No one else may change an order.
    assert!(matches!(buyer.db.cancel_market_order(age(&buyer), bid - 1, |_| Ok(())), Err(Error::NotFound)));
    Ok(())
}

#[test]
fn orders_obey_distance_and_count() -> Result<()> {
    let (_, buyer) = market()?;
    let away = NewOrder { station: OTHER_STATION, ..order(Side::Buy { range: RANGE_STATION }, 1, 1, 7) };
    assert!(matches!(place(&buyer, away), Err(Error::Invalid(_))), "no Procurement");
    for _ in 0..5 {
        place(&buyer, order(Side::Buy { range: RANGE_STATION }, 1, 1, 7))?;
    }
    assert!(matches!(place(&buyer, order(Side::Buy { range: RANGE_STATION }, 1, 1, 7)), Err(Error::Invalid(_))));
    Ok(())
}

#[test]
fn an_expired_order_returns_its_goods() -> Result<()> {
    let (seller, _) = market()?;
    let stack = seller.grant(1, AMMO, 10, false)?;
    place(&seller, order(Side::Sell { item: stack }, 10, 60, 1))?;
    let due = NOW + clock::FILETIME_DAY;
    let just_before = due - clock::FILETIME_SECOND;
    assert!(seller.db.expired_market_orders_at(just_before)?.is_empty());
    let [expired] = seller.db.expired_market_orders_at(due)?[..] else { panic!("one expired order") };
    assert!(seller.db.expire_market_order(expired, just_before)?.is_none());
    let traded = seller.db.expire_market_order(expired, due)?.expect("still open");
    assert_eq!((traded.pilots[0].moves.created.len(), held(&seller)?), (1, 10));
    assert!(seller.db.expire_market_order(expired, due)?.is_none());
    Ok(())
}

#[test]
fn history_and_order_book_use_the_same_instant_as_the_wallet() -> Result<()> {
    let (seller, buyer) = market()?;
    let stack = seller.grant(1, AMMO, 10, false)?;
    let start = NOW + 1_234_567;
    let end = start + clock::FILETIME_DAY - clock::FILETIME_SECOND;
    place_at(&seller, order(Side::Sell { item: stack }, 10, 60, 1), start)?;
    place_at(&buyer, order(Side::Buy { range: RANGE_STATION }, 10, 60, 0), end)?;
    let (issued, changed, day, at): (String, String, String, u64) = seller.db.read(|db| {
        Ok(db.query_row(
            "SELECT issued_at,last_state_change_at,day,occurred_filetime
             FROM market_orders, price_history, market_transactions LIMIT 1",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?)
    })?;
    assert_eq!(issued, "2022-06-18T04:26:40.1234567Z");
    assert_eq!(changed, "2022-06-19T04:26:39.1234567Z");
    assert_eq!(day, "2022-06-19");
    assert_eq!(at, end);
    Ok(())
}

#[test]
fn the_seeded_book_still_sells_and_buys() -> Result<()> {
    let (seller, _) = market()?;
    let region = seller.db.character_state_snapshot(1, seller.character)?.region_id;
    seller.db.call(move |db| {
        db.execute_batch(&format!(
            "INSERT INTO seed_stock VALUES({STATION},{SYSTEM},8,{region},{TYPE},10.0,5000,5000,1,'');
             INSERT INTO seed_buy_orders VALUES({STATION},{SYSTEM},8,{region},{TYPE},8.0,5000,5000,1,'');
             INSERT INTO seed_stock VALUES({OTHER_STATION},{NEXT_SYSTEM},8,{region},{TYPE},5.0,5000,5000,1,'');
             INSERT INTO seed_buy_orders VALUES({OTHER_STATION},{NEXT_SYSTEM},8,{region},{TYPE},9.0,5000,5000,1,'');"
        ))?;
        Ok(())
    })?;
    place(&seller, order(Side::Buy { range: RANGE_STATION }, 100, 10, 0))?;
    assert_eq!((held(&seller)?, balance(&seller)?), (100, 999_000.0));
    let character = seller.character as i64;
    let stack: i64 = seller.db.read(move |db| {
        Ok(db.query_row("SELECT id FROM items WHERE owner_id=?1 AND type_id=?2", (character, TYPE), |r| r.get(0))?)
    })?;
    place(&seller, order(Side::Sell { item: stack as u64 }, 100, 8, 0))?;
    assert_eq!((held(&seller)?, balance(&seller)?), (0, 999_000.0 + 800.0 - 8.0));
    // Only the other station has the cheaper ask. A regional purchase
    // delivers to that station and the local quote cannot take it.
    assert!(matches!(place(&seller, order(Side::Buy { range: RANGE_STATION }, 1, 9, 0)), Err(Error::Conflict(_))));
    place(&seller, order(Side::Buy { range: RANGE_REGION }, 1, 9, 0))?;
    assert_eq!(balance(&seller)?, 999_000.0 + 800.0 - 8.0 - 5.0);
    let station: u64 = seller.db.read(move |db| {
        Ok(db.query_row("SELECT location_id FROM items WHERE owner_id=?1 AND type_id=?2", (character, TYPE), |r| r.get(0))?)
    })?;
    assert_eq!(station, OTHER_STATION);
    Ok(())
}

#[test]
fn a_remote_player_bid_can_still_collect_a_local_sale() -> Result<()> {
    let (seller, buyer) = market()?;
    let stack = seller.grant(1, AMMO, 4, false)?;
    place(&buyer, order(Side::Buy { range: 1 }, 4, 50, 7))?;
    // Simulate a standing bid one jump away. Its owner collects at the
    // seller's station even though seeded bids only collect locally.
    buyer.db.call(|db| {
        db.execute("UPDATE market_orders SET station_id=?1,solar_system_id=?2", (OTHER_STATION, NEXT_SYSTEM))?;
        Ok(())
    })?;
    place(&seller, order(Side::Sell { item: stack }, 4, 48, 0))?;
    assert_eq!((held(&buyer)?, held(&seller)?), (4, 0));
    assert_eq!(standing(&seller)?.4, "fulfilled");
    assert_eq!(balance(&seller)?, 1_000_198.0);
    Ok(())
}

#[test]
fn expiry_candidates_cannot_fill_and_a_refresh_invalidates_the_sweep() -> Result<()> {
    for resting_bid in [false, true] {
        let (seller, buyer) = market()?;
        let stack = seller.grant(1, AMMO, 10, false)?;
        let bid = Side::Buy {
            range: RANGE_STATION,
        };
        let ask = Side::Sell { item: stack };
        let (owner, side, taker, opposite) = if resting_bid {
            (&buyer, bid, &seller, ask)
        } else {
            (&seller, ask, &buyer, bid)
        };
        place(owner, order(side, 10, 60, 1))?;
        let edge = NOW + clock::FILETIME_DAY;
        let [due] = owner.db.expired_market_orders_at(edge)?[..] else {
            panic!("expected one due order")
        };
        let wallets = (balance(&buyer)?, balance(&seller)?);
        assert!(matches!(
            place_at(taker, order(opposite, 10, 60, 0), edge),
            Err(Error::Conflict(_))
        ));
        assert_eq!((balance(&buyer)?, balance(&seller)?), wallets);
        assert_eq!(held(&buyer)?, 0);
        // An edit queued between the sweep's read and its write restarts the order's term.
        owner
            .db
            .modify_market_order(Trader { at: edge, ..trader(owner) }, due, 70_00, |_| Ok(()))?;
        assert!(owner.db.expire_market_order(due, edge)?.is_none());
        assert!(owner.db.expired_market_orders_at(edge)?.is_empty());
        assert_eq!(standing(owner)?.4, "open");
    }
    Ok(())
}

#[test]
fn an_unfunded_bid_retires_and_refunds_once_even_when_nothing_sells() -> Result<()> {
    let (seller, buyer) = market()?;
    let who = buyer.character;
    buyer.db.call(move |db| {
        db.execute(
            "INSERT INTO static_cache_600004 VALUES(?1,3,0.01,0.0)",
            [MARGIN_TRADING],
        )?;
        db.execute(
            "INSERT INTO items VALUES(998123456,?1,?2,?2,1)",
            (MARGIN_TRADING, who),
        )?;
        db.execute("INSERT INTO item_metadata VALUES(998123456,7,1)", [])?;
        db.execute(
            "INSERT INTO skill_progress VALUES(998123456,?1,?2,0.0,1)",
            (who, MARGIN_TRADING),
        )?;
        Ok(())
    })?;
    place(
        &buyer,
        order(
            Side::Buy {
                range: RANGE_STATION,
            },
            10,
            120_000,
            7,
        ),
    )?;
    assert_eq!(
        (standing(&buyer)?.3, balance(&buyer)?),
        (900_000.0, 88_000.0)
    );

    // A missing stack or a failed publication must roll the whole operation back.
    let offer = |item| order(Side::Sell { item }, 10, 120_000, 0);
    assert!(matches!(place(&seller, offer(1234)), Err(Error::NotFound)));
    let stack = seller.grant(1, AMMO, 10, false)?;
    let failed = seller
        .db
        .place_market_order(trader(&seller), offer(stack), move |receipt| {
            assert!(receipt.quote_changed);
            assert_eq!(receipt.pilots.len(), 1);
            let refund = &receipt.pilots[0];
            assert!(refund.margin_cancelled);
            assert_eq!((refund.character, refund.balance), (who, Some(98_800_000)));
            Err::<(), _>(Error::Conflict("publication failed"))
        });
    assert!(matches!(failed, Err(Error::Conflict("publication failed"))));
    assert_eq!(
        (standing(&buyer)?.3, balance(&buyer)?),
        (900_000.0, 88_000.0)
    );

    for _ in 0..2 {
        assert!(matches!(
            place(&seller, offer(stack)),
            Err(Error::Conflict("quoted order changed"))
        ));
        let (_, _, _, escrow, state) = standing(&buyer)?;
        assert_eq!(
            (escrow, state.as_str(), balance(&buyer)?),
            (0.0, CANCELLED, 988_000.0)
        );
        assert_eq!(
            (held(&seller)?, held(&buyer)?, balance(&seller)?),
            (10, 0, 1_000_000.0)
        );
        assert!(
            seller
                .db
                .market_transactions(seller.character, TransactionFilter::default())?
                .is_empty()
        );
    }
    Ok(())
}

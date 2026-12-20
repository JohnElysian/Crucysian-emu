//! Exercise real custody, wallets and notifications through the contract operations.
use super::*;
use crate::{
    character_services::CorporationRoles,
    item_moves::{
        MoveRejection, MoveTarget,
        tests::{AMMO, Pilot},
    },
    market::tests::{NOW, OTHER_STATION, STATION, balance, market, rich},
};

const START: i64 = NOW as i64;
const LATE: i64 = START + 2 * DAY;

fn pilots() -> Result<(Pilot, Pilot)> {
    let (issuer, other) = market()?;
    issuer.db.call(|db| {
        db.execute_batch(
            "ALTER TABLE static_npcStations ADD COLUMN solarSystemID INTEGER;
             UPDATE static_npcStations SET solarSystemID=7;
             CREATE TABLE static_cache_1400011(solarSystemID INTEGER, constellationID INTEGER);
             CREATE TABLE static_cache_1400010(constellationID INTEGER,regionID INTEGER);
             INSERT INTO static_cache_1400011 VALUES(7,8);
             INSERT INTO static_cache_1400010 VALUES(8,9);
             INSERT INTO static_cache_600002 VALUES (649,2);
             INSERT INTO static_cache_600004 VALUES (3468,649,0.01,0.01);",
        )?;
        Ok(())
    })?;
    Ok((issuer, other))
}

fn manager(pilot: &Pilot) -> Result<()> {
    let who = pilot.character;
    pilot.db.call(move |db| {
        let roles = CorporationRoles {
            roles: ROLE_CONTRACT_MANAGER as u64,
            ..Default::default()
        };
        db.execute(
            "UPDATE current_corporation_memberships SET role_masks=?1 WHERE character_id=?2",
            (roles.encode().as_slice(), who),
        )?;
        Ok(())
    })
}

fn terms(issuer: &Pilot, item: u64, quantity: i64, assignee: u64) -> NewContract {
    NewContract {
        character: issuer.character as i64,
        kind: TYPE_COURIER,
        private: assignee != 0,
        assignee: assignee as i64,
        expire_minutes: 1440,
        duration_days: 1,
        start_station: STATION as i64,
        end_station: OTHER_STATION as i64,
        price_minor: 0,
        reward_minor: 1_000_000,
        collateral_minor: 10_000_000,
        title: "Delivery".into(),
        description: String::new(),
        items: vec![(item as i64, quantity)],
        flag: 4,
        requested: Vec::new(),
        for_corp: false,
        now: START,
    }
}

struct Delivery {
    issuer: Pilot,
    carrier: Pilot,
    goods: u64,
    wrap: u64,
    contract: i64,
}

fn delivery(units: u32) -> Result<Delivery> {
    let (issuer, carrier) = pilots()?;
    let goods = issuer.grant(1, AMMO, units, false)?;
    let contract = issuer
        .db
        .create_contract(terms(&issuer, goods, units.into(), carrier.character))?
        .contract;
    let accepted =
        carrier
            .db
            .accept_contract(carrier.character as i64, contract, false, START + 1)?;
    let wrap = accepted.items[0].1.created[0].item.id;
    Ok(Delivery {
        issuer,
        carrier,
        goods,
        wrap,
        contract,
    })
}

fn cargo(pilot: &Pilot, capacity: Option<f64>) -> MoveTarget {
    MoveTarget::Item {
        item_id: pilot.ship,
        flag: None,
        capacity,
    }
}

fn used(carrier: &Pilot) -> Result<f64> {
    let ship = carrier.ship as i64;
    carrier
        .db
        .call(move |db| item_moves::used_volume_at(&db.transaction()?, ship, 5))
}

#[test]
fn a_contract_expires_insurance_before_taking_custody_without_a_policy_read() -> Result<()> {
    use crate::insurance::InsuranceRequest;
    use crucysian_domain::insurance::{InsurancePrice, InsuranceQuotePublication};
    let (issuer, buyer) = pilots()?;
    issuer.db.call(|db| {
        db.execute_batch(
            "ALTER TABLE static_npcStations ADD COLUMN operationID INTEGER DEFAULT 1;
             CREATE TABLE static_cache_2209999(operationID INTEGER,serviceMask INTEGER);
             INSERT INTO static_cache_2209999 VALUES(1,1048576);
             ALTER TABLE static_cache_2800006 ADD COLUMN corporationName TEXT;
             INSERT INTO static_cache_2800006 VALUES(1000113,500001,'Pend Insurance');"
        )?;
        Ok(())
    })?;
    issuer.db.initialize_new_universe(2)?;
    let prices = std::collections::BTreeMap::from([(10, InsurancePrice::Positive(10_000))]);
    let publication = std::sync::Arc::new(InsuranceQuotePublication::new(1, [0xab; 32], [0xcd; 32], 3, prices).unwrap());
    issuer.db.initialize_new_world_insurance(publication.clone(), 3)?;
    let ship = issuer.grant(4, 10, 1, true)?;
    let request = InsuranceRequest {
        account_id: 1, character_id: issuer.character, expected_context_revision: 1, station_id: STATION, now_filetime: NOW,
    };
    let purchase = issuer.db.purchase_personal_insurance(request, ship, 5.0, false, publication, |_| Ok(()))?;
    let end = purchase.purchase.contract.end_filetime as i64;
    let issue = |now| issuer.db.create_contract(NewContract { now, ..terms(&issuer, ship, 1, buyer.character) });
    assert!(matches!(issue(end - 1), Err(Error::Refused("ConInsuredShip"))));
    issue(end + DAY)?;
    let expiry: (i64, i64) = issuer.db.read(move |db| {
        Ok(db.query_row("SELECT count(*),max(occurred_filetime) FROM insurance_contract_events WHERE ship_id=?1 AND event_kind=4",
            [ship as i64], |r| Ok((r.get(0)?, r.get(1)?)))?)
    })?;
    assert_eq!(expiry, (1, end));
    Ok(())
}

#[test]
fn a_delivery_must_fit_and_occupies_its_declared_volume() -> Result<()> {
    let Delivery { carrier, wrap, .. } = delivery(25_000)?;
    assert!(matches!(
        carrier.move_to(cargo(&carrier, None), wrap, None),
        Err(Error::MoveRejected(MoveRejection::NotEnoughSpace { .. }))
    ));
    assert_eq!(carrier.row(wrap)?.0, STATION as i64);
    carrier.move_to(cargo(&carrier, Some(25_000.0)), wrap, None)?;
    assert_eq!(used(&carrier)?, 25_000.0);
    Ok(())
}

#[test]
fn failed_delivery_releases_the_contents_in_the_same_hold() -> Result<()> {
    let Delivery {
        carrier,
        goods,
        wrap,
        contract,
        ..
    } = delivery(40)?;
    carrier.move_to(cargo(&carrier, None), wrap, None)?;
    assert_eq!(used(&carrier)?, 40.0);
    carrier
        .db
        .complete_contract(carrier.character as i64, contract, STATUS_FAILED, START + 2)?;
    assert_eq!(carrier.row(goods)?, (carrier.ship as i64, 40, 5));
    assert_eq!(used(&carrier)?, 40.0);
    Ok(())
}

#[test]
fn a_personal_delivery_remains_personal_after_the_deadline() -> Result<()> {
    let Delivery {
        issuer, contract, ..
    } = delivery(40)?;
    let bystander = issuer.another("Bystander", 3)?;
    manager(&bystander)?;
    let before = balance(&issuer)?;
    for (actor, when) in [(issuer.character, START + 2), (bystander.character, LATE)] {
        assert!(matches!(
            issuer
                .db
                .complete_contract(actor as i64, contract, STATUS_FAILED, when),
            Err(Error::Refused("ConNotYourContract"))
        ));
    }
    assert_eq!(balance(&issuer)?, before);
    issuer
        .db
        .complete_contract(issuer.character as i64, contract, STATUS_FAILED, LATE)?;
    assert_eq!(balance(&issuer)? - before, 110_000.0);
    Ok(())
}

#[test]
fn a_destroyed_package_settles_once_without_returning_the_goods() -> Result<()> {
    use crate::destruction::{DestructionKind, destroy};
    let Delivery {
        issuer,
        carrier,
        goods,
        wrap,
        contract,
    } = delivery(40)?;
    carrier.move_to(cargo(&carrier, None), wrap, None)?;
    let character = carrier.character;
    carrier.db.call(move |db| {
        let tx = db.transaction()?;
        destroy(
            &tx,
            "lost-delivery",
            DestructionKind::ShipLoss,
            Some(character),
            Some(7),
            10,
            &[wrap],
        )?;
        tx.commit()?;
        Ok(())
    })?;
    let before = balance(&issuer)?;
    let custody = carrier.row(goods)?;
    carrier
        .db
        .complete_contract(character as i64, contract, STATUS_FAILED, START + 2)?;
    assert!(matches!(
        issuer
            .db
            .complete_contract(issuer.character as i64, contract, STATUS_FAILED, LATE),
        Err(Error::Refused("ConContractNotInProgress"))
    ));
    assert_eq!(balance(&issuer)? - before, 110_000.0);
    assert_eq!(carrier.row(goods)?, custody);
    assert_eq!(used(&carrier)?, 0.0);
    Ok(())
}

fn auction(issuer: &Pilot, nonce: u8, private: bool, buyout: i64) -> Result<(i64, u64)> {
    let assignee = if private {
        issuer
            .db
            .character_state_snapshot(1, issuer.character)?
            .corporation_id
    } else {
        0
    };
    let goods = issuer.grant(nonce, AMMO, 2, false)?;
    let contract = issuer
        .db
        .create_contract(NewContract {
            kind: TYPE_AUCTION,
            price_minor: 10_000_000,
            reward_minor: 0,
            collateral_minor: buyout,
            ..terms(issuer, goods, 2, assignee)
        })?
        .contract;
    Ok((contract, goods))
}

#[test]
fn the_bid_step_uses_the_opening_price_and_public_sales_keep_their_tax() -> Result<()> {
    let (issuer, first) = pilots()?;
    let next = issuer.another("Another Bidder", 3)?;
    rich(&next, 1_000_000)?;
    let (contract, _) = auction(&issuer, 1, false, 0)?;
    let bid = |pilot: &Pilot, amount, time| {
        issuer
            .db
            .place_bid(pilot.character as i64, contract, amount, false, time)
    };
    bid(&first, 30_000_000, START + 1)?.unwrap();
    assert_eq!(bid(&next, 30_999_900, START + 2)?.err(), Some(31_000_000));
    bid(&next, 31_000_000, START + 3)?.unwrap();
    assert_eq!(balance(&first)?, 1_000_000.0);
    issuer
        .db
        .finish_auction(issuer.character as i64, contract, true, LATE)?;
    let tax = issuer.db.read(move |db| {
        Ok(db.query_row(
            "SELECT sales_tax_minor FROM player_contracts WHERE contract_id=?1",
            [contract],
            |r| r.get::<_, i64>(0),
        )?)
    })?;
    assert_eq!(tax, 1_000_000);
    Ok(())
}

#[test]
fn an_auction_with_bids_can_only_be_settled_and_private_sales_are_tax_free() -> Result<()> {
    let (issuer, bidder) = pilots()?;
    let (contract, goods) = auction(&issuer, 1, true, 30_000_000)?;
    let before = balance(&issuer)?;
    let actor = bidder.character as i64;
    let reject = || {
        bidder
            .db
            .complete_contract(actor, contract, STATUS_REJECTED, START + 2)
    };
    assert!(matches!(
        reject(),
        Err(Error::Refused("ConNotYourContract"))
    ));
    manager(&bidder)?;
    bidder
        .db
        .place_bid(actor, contract, 10_000_000, false, START + 1)?
        .unwrap();
    assert!(matches!(reject(), Err(Error::Refused("ConAuctionHasBids"))));
    assert!(matches!(
        issuer
            .db
            .delete_contract(issuer.character as i64, contract, START + 3),
        Err(Error::Refused("ConAuctionHasBids"))
    ));
    bidder.db.finish_auction(actor, contract, false, LATE)?;
    issuer
        .db
        .finish_auction(issuer.character as i64, contract, true, LATE)?;
    assert_eq!(bidder.owner(goods)?, bidder.character);
    assert_eq!(balance(&bidder)?, 900_000.0);
    assert_eq!(balance(&issuer)? - before, 100_000.0);

    let (buyout, item) = auction(&issuer, 2, true, 30_000_000)?;
    let before = balance(&issuer)?;
    bidder
        .db
        .place_bid(actor, buyout, 30_000_000, false, START + 1)?
        .unwrap();
    assert_eq!(bidder.owner(item)?, bidder.character);
    assert_eq!(balance(&issuer)? - before, 300_000.0);
    Ok(())
}

#[test]
fn dismissing_one_notice_leaves_other_contracts_and_owners_alone() -> Result<()> {
    let (issuer, other) = pilots()?;
    let (first, _) = auction(&issuer, 1, true, 0)?;
    let (second, _) = auction(&issuer, 2, true, 0)?;
    let owner = issuer.character as i64;
    let notices = || {
        issuer.db.read(move |db| {
            let mut statement = db.prepare(queries::NEEDS_ATTENTION)?;
            let mut ids = statement
                .query_map((owner, LATE), |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ids.sort_unstable();
            Ok(ids)
        })
    };
    issuer.db.dismiss_contract(first, other.character as i64)?;
    assert_eq!(notices()?, [first, second]);
    issuer.db.dismiss_contract(first, owner)?;
    assert_eq!(notices()?, [second]);
    issuer.db.dismiss_contract(second, owner)?;
    assert!(notices()?.is_empty());
    Ok(())
}

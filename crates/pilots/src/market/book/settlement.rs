//! A temporary station with two ordinary characters. The test replaces only
//! the transport with reads of the committed public quotes and a call to the
//! same Storage settlement entry point used by the server.
use super::*;
use crucysian_domain::{
    clock::{filetime_now, unix_seconds},
    skills::{SkillGrant, SkillRuleSpec, SkillRules, StarterSkillManifest, TrainingAttributes},
};
use crucysian_storage::{
    Storage,
    characters::CreateCharacterCommand,
    market::{NewOrder, RANGE_STATION, Side, Trader, TransactionFilter},
};
use rusqlite::{Connection, OpenFlags};

const REGION: i64 = 9;
const STATION: i64 = 6;

fn station(path: &std::path::Path) -> Result<Storage> {
    // Install the miniature catalog and finite NPC parcels before opening
    // the writer for play. Never populate player wallets or items via SQL.
    Storage::open(path, 4)?.shutdown()?;
    let seed = Connection::open(path)?;
    seed.execute_batch(market_common::SCHEMA_SQL)?;
    seed.execute_batch(market_common::crucible::SEED_SCHEMA)?;
    seed.execute_batch(
        "INSERT INTO accounts VALUES(1,'seller','test'),(2,'buyer','test');
         CREATE TABLE static_npcStations(stationID INTEGER, ownerID INTEGER);
         CREATE TABLE static_cache_2800006(corporationID INTEGER, factionID INTEGER);
         CREATE TABLE static_cache_600004(typeID INTEGER,groupID INTEGER,volume REAL,capacity REAL);
         CREATE TABLE static_cache_600002(groupID INTEGER,categoryID INTEGER);
         INSERT INTO static_cache_600002 VALUES(18,4),(54,7),(25,6),(3,16);
         INSERT INTO static_cache_600004 VALUES(34,18,0.01,0),(35,18,0.01,0),(365,54,5,0),
             (10,25,25000,100),(3300,3,0.01,0);
         CREATE TABLE static_cache_800006(typeID INTEGER, attributeID INTEGER, value REAL);
         INSERT INTO static_cache_800006 VALUES(3300,275,1.0);
         INSERT INTO static_npcStations VALUES(6,1000035);
         INSERT INTO static_cache_2800006 VALUES(1000035,500001);
         INSERT INTO static_table_registry VALUES('npcStations','static_npcStations',1),
             ('cache_600004','static_cache_600004',5),('cache_600002','static_cache_600002',4),
             ('cache_2800006','static_cache_2800006',1),('cache_800006','static_cache_800006',1);
         UPDATE static_generation SET generation=1 WHERE singleton=1;
         INSERT INTO stations VALUES(6,7,8,9,'Port',0.9);
         INSERT INTO seed_stock VALUES
           (6,7,8,9,34,1.50,900,900,1,''),
           (6,7,8,9,35,7.00,33,33,1,''),
           (6,7,8,9,365,1.00,1,1,1,'');",
    )?;
    seed.execute(
        "INSERT INTO static_publication VALUES(1,1,?1,?1,'{}')",
        ["ab".repeat(32)],
    )?;
    drop(seed);
    Ok(Storage::open(path, 4)?)
}

fn player(db: &Storage, account: u64, name: &str) -> Result<Trader> {
    let at = filetime_now()?;
    let rules = SkillRules::new(
        1,
        [0xab; 32],
        vec![SkillRuleSpec {
            type_id: 3300,
            rank: 1.,
            primary_attribute: 167,
            secondary_attribute: 168,
            prerequisites: vec![],
        }],
    )?;
    let skills = StarterSkillManifest::new(
        1,
        Arc::new(rules),
        vec![SkillGrant {
            type_id: 3300,
            level: 1,
        }],
        TrainingAttributes::new([20.; 5])?,
    )?;
    let created = db.create_character_transaction(CreateCharacterCommand {
        account_id: account,
        name: name.into(),
        bloodline_id: 1,
        race_id: 2,
        gender_id: 0,
        ancestry_id: 3,
        school_id: 4,
        corporation_id: 1_000_035,
        station_id: STATION as u64,
        solar_system_id: 7,
        constellation_id: 8,
        region_id: REGION as u64,
        ship_type_id: 10,
        appearance_v1: vec![1],
        portrait_v1: vec![1],
        request_sha256: [account as u8; 32],
        created_filetime: at,
        catalog_generation: 1,
        catalog_manifest_sha256: [0xab; 32],
        policy_version: 1,
        starter_skills: Arc::new(skills),
    })?;
    Ok(Trader {
        account,
        character: created.character_id,
        revision: 1,
        reach: Arc::new(HashMap::from([(7, 0)])),
        auto_replenish: false,
        at,
    })
}

fn place(db: &Storage, trader: &Trader, request: Offer) -> Result<Option<u64>> {
    let order = NewOrder {
        station: request.station.try_into()?,
        type_id: request.ty.try_into()?,
        quantity: request.qty.try_into()?,
        price_minor: cents(request.price),
        duration: request.days.try_into()?,
        min_volume: 1,
        side: request.sell.map_or(
            Side::Buy {
                range: RANGE_STATION,
            },
            |item| Side::Sell {
                item: item.id as u64,
            },
        ),
    };
    let mut trader = trader.clone();
    trader.at = filetime_now()?;
    let (changed, item) = db.place_market_order(trader, order, |r| {
        Ok((
            r.quote_changed,
            r.pilots[0].moves.created.first().map(|i| i.item.id),
        ))
    })?;
    assert!(!changed);
    Ok(item)
}

// All NPC stock has already sold. This station has only player sell orders.
// Never expose their private owner column to the companion.
fn read_asks(reader: &Connection, ty: i64) -> Result<Book> {
    let mut q = reader.prepare(
        "SELECT order_id,station_id,solar_system_id,price,vol_remaining,issued_at,duration_days
         FROM market_orders WHERE region_id=?1 AND type_id=?2 AND bid=0 AND state='open'",
    )?;
    let mut rows = q.query((REGION, ty))?;
    let mut book = Book::default();
    while let Some(r) = rows.next()? {
        let issued = market_common::unix_timestamp(&r.get::<_, String>(5)?)?;
        book.asks.push(Order {
            id: r.get(0)?,
            ty,
            station: r.get(1)?,
            system: r.get(2)?,
            cents: cents(r.get(3)?),
            quantity: r.get(4)?,
            min: 1,
            date: (issued + 11_644_473_600) * 10_000_000,
            days: r.get(6)?,
            ..Default::default()
        });
    }
    Ok(book.current(ty, now()))
}

#[test]
fn outside_player_sells_a_fair_lot_while_overpriced_and_civilian_goods_stay_listed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("station.sqlite");
    let db = station(&path)?;
    let seller = player(&db, 1, "Nora Vale").context("create seller")?;
    let buyer = player(&db, 2, "Porter Hale").context("create buyer")?;
    assert_ne!(buyer.account, seller.account);
    assert!(crucysian_domain::ids::is_player_character(
        seller.character as i64
    ));
    assert_eq!(db.wallet_balance(buyer.character)?, 500_000);
    assert_eq!(db.wallet_balance(seller.character)?, 500_000);
    let mut catalog = HashMap::new();
    for (ty, name, base, quantity, cost, ask) in [
        (34, "Tritanium", 2., 900, 1.50, 2.),
        (35, "Pyerite", 8., 33, 7., 30.),
        (365, "Civilian Miner", 100., 1, 1., 1.),
    ] {
        let civilian = ty == 365;
        catalog.insert(
            ty,
            Kind {
                name: name.into(),
                group: if civilian { 54 } else { 18 },
                category: if civilian { 7 } else { 4 },
                fair: base,
                market: true,
                ..Default::default()
            },
        );
        let supply = Offer {
            station: STATION,
            ty,
            qty: quantity,
            price: cost,
            days: 0,
            sell: None,
        };
        let item = place(&db, &seller, supply)
            .context("NPC supply purchase")?
            .context("NPC parcel")?;
        place(
            &db,
            &seller,
            Offer {
                price: ask,
                days: 7,
                sell: Some(Item {
                    id: item as i64,
                    ty,
                    quantity,
                    flag: 4,
                    packaged: true,
                }),
                ..supply
            },
        )
        .context("list the acquired parcel")?;
    }
    // 1,582 ISK to NPC sellers and three 100 ISK listing fees.
    assert_eq!(db.wallet_balance(seller.character)?, 311_800);
    let reader = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    assert_eq!(
        reader.query_row("SELECT sum(quantity) FROM seed_stock", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    let exchange = Exchange::default();
    let prices = reader
        .prepare(
            "SELECT type_id,best_ask_price,total_ask_quantity,best_ask_station_id
         FROM region_summaries WHERE region_id=?1 AND total_ask_quantity>0",
        )?
        .query_map([REGION], |r| {
            Ok((r.get(0)?, (cents(r.get(1)?), r.get(2)?, r.get(3)?)))
        })?
        .collect::<rusqlite::Result<Summary>>()?;
    assert_eq!(prices.len(), 3);
    let mut scan = Scan::default();
    scan.refresh(prices);
    let refresh = |ty| -> Result<Arc<Book>> {
        let key = (REGION, ty);
        let book = Arc::new(read_asks(&reader, ty)?);
        exchange.books.lock().unwrap().pending[stripe(key)] = Some(key);
        exchange.observe_book(key, &book);
        Ok(book)
    };
    for _ in 0..3 {
        refresh(scan.next().context("public regional quote")?)?;
    }
    let offers = exchange.opportunities(REGION);
    assert_eq!(offers.len(), 3);
    let mut purchases = vec![];
    for offer in offers {
        let book = refresh(offer.ty)?;
        let order = book.lowest(offer.station).context("station ask")?;
        assert_eq!(order.id, offer.id);
        let kind = &catalog[&order.ty];
        let ceiling =
            exchange.purchase_limit(&book, order, buyer.character as i64, kind.fair, None);
        let budget = purchase_budget(db.wallet_balance(buyer.character)? as f64 / 100., true);
        let external = !order.stock() && !exchange.known(order.id);
        let (_, direct) = purchase_lot(order, kind, budget, ceiling, external, None, 0);
        if direct == 0 {
            continue;
        }
        let _claim = exchange
            .claim_purchase(REGION, &book, buyer.character as i64, order, None)
            .context("fresh independent listing")?;
        let request = Offer::buy(order, direct);
        place(&db, &buyer, request)?.context("purchase delivered")?;
        exchange.changed(REGION, order.ty);
        purchases.push(request);
    }
    let [purchase] = purchases.as_slice() else {
        panic!("expected one purchase, got {purchases:?}")
    };
    // The trader's real 32% budget buys just 800 units. The seller pays 1% tax.
    assert_eq!(db.wallet_balance(buyer.character)?, 340_000);
    assert_eq!(db.wallet_balance(seller.character)?, 470_200);
    let bought = db.market_transactions(buyer.character, TransactionFilter::default())?;
    assert_eq!(bought.len(), 1);
    let b = &bought[0];
    assert!(b.bought);
    assert_eq!(
        (b.type_id, b.quantity, b.price_minor, b.client, b.station),
        (34, 800, 200, seller.character as i64, STATION)
    );
    let sold = db.market_transactions(
        seller.character,
        TransactionFilter {
            bought: Some(false),
            ..Default::default()
        },
    )?;
    assert_eq!(sold.len(), 1);
    assert_eq!(
        (sold[0].quantity, sold[0].price_minor, sold[0].client),
        (800, 200, buyer.character as i64)
    );
    let receipt = Fill {
        id: b.id,
        time: unix_seconds(b.at as u64) as u64,
        ty: b.type_id,
        qty: b.quantity,
        price: b.price_minor as f64 / 100.,
        buy: b.bought,
        client: b.client,
        station: b.station,
    };
    assert_eq!(purchase.confirmed(&[receipt]), 800);
    for pilot in [&buyer, &seller] {
        let hangar = db.inventory_snapshot(pilot.account, pilot.character, STATION as u64, 32)?;
        let goods: Vec<_> = hangar
            .iter()
            .filter(|i| catalog.contains_key(&(i.item.type_id as i64)))
            .map(|i| (i.item.type_id, i.item.quantity, i.flag_id))
            .collect();
        if pilot.character == buyer.character {
            assert_eq!(goods, [(34, 800, 4)]);
        } else {
            assert!(goods.is_empty());
        }
    }
    for (ty, left) in [(34, 100), (35, 33), (365, 1)] {
        assert_eq!(
            read_asks(&reader, ty)?.lowest(STATION).unwrap().quantity,
            left
        );
    }
    drop(reader);
    db.shutdown()?;
    Ok(())
}

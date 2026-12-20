//! The market's writes: trades, standing orders, price changes, cancellations and
//! expiry. Each settles its money and goods in one game-authority transaction.
//!
//! The rules are the client's own quote (00608, 00894): a trade happens at the price of
//! the order that was already standing, the seller pays the sales tax, an order that
//! stands pays the broker's fee, and a buy order puts its money in escrow. Goods a sell
//! order offers leave the seller's hangar and are the order's remaining volume until
//! they are sold or come back.
use crate::{
    CharacterStateSnapshot, Error, Item, Result, Storage, characters, id,
    inventory::InventoryItem, item_moves::{self, MoveReceipt, RelocatedItem},
    player_corporations::{LedgerEntry, Party, character_party, ledger_move, sink_party, skill_level, treasury_party},
};
use crucysian_domain::{clock, flags, ids};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::{collections::HashMap, sync::Arc};

/// `const.refMarketTransaction`, `refMarketEscrow`, `refBrokerfee` and
/// `refTransactionTax` (01750:2362-2409).
const REF_MARKET_TRANSACTION: i64 = 2;
const REF_MARKET_ESCROW: i64 = 42;
const REF_BROKERS_FEE: i64 = 46;
const REF_TRANSACTION_TAX: i64 = 54;
/// The journal's escrow entry names the payer when its reference is this (00920:174).
const ESCROW_NAMES_PAYER: i64 = -1;
pub const MAX_TRADE_MINOR: i64 = (1 << 53) - 1;
const MAX_QUANTITY: i64 = i32::MAX as i64;
/// `const.rangeStation` and `rangeRegion` (01750:2942-2944); between them, jumps.
pub const RANGE_STATION: i32 = -1;
pub const RANGE_REGION: i32 = 32_767;
const MAX_RANGE_JUMPS: i32 = 40;
/// The longest duration the order form offers (00894:627).
const MAX_DURATION_DAYS: u32 = 90;
/// `const.mktModificationDelay` (01750:2906): how long an order stands before its owner
/// may change it.
const MODIFICATION_DELAY_SECONDS: i64 = 300;

// The server stamps the request once. Its order book, price history, wallet
// and inventory must agree on the instant, including across a UTC day change.
fn market_stamp(at: u64) -> Result<String> {
    let nanos = i128::from(clock::unix_seconds(at)) * 1_000_000_000
        + i128::from(at % clock::FILETIME_SECOND) * 100;
    market_common::rfc3339_at(nanos).ok_or(Error::Invalid("market timestamp"))
}

/// `const.mktMinimumFee`, `marketCommissionPercentage` and `mktTransactionTax`.
const MINIMUM_FEE_MINOR: i64 = 100 * 100;
const COMMISSION: f64 = 0.01;
const TRANSACTION_TAX: f64 = 0.01;
/// The skills the order form counts (00608:200-236).
const TRADE: i64 = 3443;
const RETAIL: i64 = 3444;
const BROKER_RELATIONS: i64 = 3446;
const PROCUREMENT: i64 = 16594;
const DAYTRADING: i64 = 16595;
const WHOLESALE: i64 = 16596;
const MARGIN_TRADING: i64 = 16597;
const MARKETING: i64 = 16598;
const ACCOUNTING: i64 = 16622;
const TYCOON: i64 = 18580;
/// `jumpsPerSkillLevel` (00012:7): how far from a station a remote-trading skill reaches.
const JUMPS_PER_LEVEL: [i32; 6] = [-1, 0, 5, 10, 20, 50];
/// How far any trade can ever reach.
pub const MAX_REMOTE_JUMPS: u32 = 50;
const FULFILLED: &str = "fulfilled";
const CANCELLED: &str = "cancelled";
const EXPIRED: &str = "expired";
/// Expired orders ended per sweep; the rest wait for the next one.
const EXPIRED_PER_SWEEP: i64 = 64;

/// Schema 43: what the wallet's Transactions page lists.
pub const SCHEMA: &str = "
    CREATE TABLE market_transactions(
        transaction_id INTEGER PRIMARY KEY AUTOINCREMENT,
        character_id INTEGER NOT NULL CHECK(character_id>0),
        occurred_filetime INTEGER NOT NULL CHECK(occurred_filetime>0),
        type_id INTEGER NOT NULL CHECK(type_id>0),
        quantity INTEGER NOT NULL CHECK(quantity>0),
        price_minor INTEGER NOT NULL CHECK(price_minor>0),
        bought INTEGER NOT NULL CHECK(bought IN(0,1)),
        client_id INTEGER NOT NULL CHECK(client_id>0),
        station_id INTEGER NOT NULL CHECK(station_id>0));
    CREATE INDEX market_transactions_character ON market_transactions(character_id,transaction_id);
";
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(SCHEMA)?;
    Ok(())
}

/// Jumps from an order's station to every system a trade may reach. Systems beyond reach
/// are absent.
pub type Reach = Arc<HashMap<u32, u32>>;

/// The pilot acting, and how the market settles for them.
#[derive(Clone)]
pub struct Trader {
    pub account: u64,
    pub character: u64,
    pub revision: u64,
    pub reach: Reach,
    pub auto_replenish: bool,
    pub at: u64,
}
#[derive(Clone, Copy)]
pub enum Side {
    /// Buy from sellers within this range of the station.
    Buy { range: i32 },
    /// Sell from this stack in the station's hangar.
    Sell { item: u64 },
}
#[derive(Clone)]
pub struct NewOrder {
    pub station: u64,
    pub type_id: u32,
    pub quantity: u32,
    pub price_minor: i64,
    pub side: Side,
    pub min_volume: u32,
    /// Days the unfilled rest stands; none, and only what fills at once is traded.
    pub duration: u32,
}

/// What one pilot's client must hear about.
#[derive(Default)]
pub struct PilotChange {
    pub character: u64,
    pub moves: MoveReceipt,
    pub balance: Option<i64>,
    pub margin_cancelled: bool,
}
/// Everyone a market operation touched. The actor comes first unless only
/// unfunded bids were cancelled, in which case only their owners changed.
pub struct Traded {
    pub type_id: u32,
    pub pilots: Vec<PilotChange>,
    pub quote_changed: bool,
}
impl Traded {
    fn pilot(&mut self, character: i64) -> &mut PilotChange {
        let character = character as u64;
        let index = match self.pilots.iter().position(|pilot| pilot.character == character) {
            Some(index) => index,
            None => {
                self.pilots.push(PilotChange { character, ..PilotChange::default() });
                self.pilots.len() - 1
            }
        };
        &mut self.pilots[index]
    }
}

/// One side of a trade.
#[derive(Clone, Copy)]
enum Dealer {
    /// The seeded NPC book at the station.
    Seed,
    /// The pilot acting, out of their wallet and hangar.
    Pilot(i64),
    /// An order already standing, out of its escrow.
    Standing { order: i64, pilot: i64 },
}
/// An order on the other side that a trade may meet.
struct Offer {
    dealer: Dealer,
    station: i64,
    price_minor: i64,
    quantity: i64,
    min_volume: i64,
    issued_at: String,
}
struct Place {
    station: i64,
    system: u32,
    constellation: i64,
    region: i64,
    owner: i64,
}
struct Standing {
    order: i64,
    pilot: i64,
    station: i64,
    type_id: u32,
    price_minor: i64,
    remaining: i64,
    escrow_minor: i64,
    bid: bool,
    range: i32,
    min_volume: i64,
    issued_at: String,
}

struct Market<'t, 'c> {
    tx: &'t Transaction<'c>,
    trader: &'t Trader,
    actor: i64,
    type_id: u32,
    region: i64,
    now: String,
    traded: Traded,
}

impl Storage {
    pub fn prepare_market(&self, auto_replenish: bool) -> Result<()> {
        if !auto_replenish {
            return Ok(());
        }
        self.call(|db| market_common::crucible::restore_quantities(db)
            .map_err(|error| Error::Integrity(format!("Market stock: {error}"))))
    }

    /// Every stargate's two systems.
    pub fn jump_links(&self) -> Result<Vec<(u32, u32)>> {
        self.read(|db| {
            // A stargate's map name is the system it leads to.
            let mut query =
                db.prepare("SELECT solarSystemID,celestialNameID FROM static_celestials WHERE groupID=?1")?;
            let rows = query.query_map([crate::space::GROUP_STARGATE], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// The solar system a station stands in.
    pub fn market_station_system(&self, station: u64) -> Result<u32> {
        let station = id(station)?;
        self.read(move |db| {
            db.prepare_cached("SELECT solar_system_id FROM stations WHERE station_id=?1")?
                .query_row([station], |r| r.get(0))
                .optional()?
                .ok_or(Error::NotFound)
        })
    }
    /// The solar system a pilot's own standing order is in.
    pub fn market_order_system(&self, order: i64, character: u64) -> Result<u32> {
        let character = id(character)?;
        self.read(move |db| {
            db.prepare_cached("SELECT solar_system_id FROM market_orders WHERE order_id=?1 AND owner_id=?2 AND state='open'")?
                .query_row([order, character], |r| r.get(0))
                .optional()?
                .ok_or(Error::NotFound)
        })
    }

    fn market<P: Send + 'static>(
        &self,
        trader: Trader,
        work: impl FnOnce(&Transaction<'_>, &Trader, &CharacterStateSnapshot) -> Result<Traded> + Send + 'static,
        prepare: impl FnOnce(&Traded) -> Result<P> + Send + 'static,
    ) -> Result<P> {
        self.call(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let profile = characters::snapshot_in_transaction(&tx, id(trader.account)?, id(trader.character)?)?;
            if profile.context_revision != trader.revision || profile.delete_prepare_time.is_some_and(|at| at > 0) {
                return Err(Error::Conflict("market location changed"));
            }
            crate::wallet_reads::validate_isk_history(&tx, &profile)?;
            let traded = work(&tx, &trader, &profile)?;
            settle(&tx, &traded)?;
            crate::wallet_reads::validate_isk_history(&tx, &profile)?;
            let prepared = prepare(&traded)?;
            tx.commit()?;
            Ok(prepared)
        })
    }

    /// Trade with what stands in the book, and stand the rest if the order lasts.
    pub fn place_market_order<P: Send + 'static>(
        &self,
        trader: Trader,
        order: NewOrder,
        prepare: impl FnOnce(&Traded) -> Result<P> + Send + 'static,
    ) -> Result<P> {
        self.market(trader, move |tx, trader, profile| place(tx, trader, profile, &order), prepare)
    }

    /// Set a standing order's price. It meets the book again at the new one.
    pub fn modify_market_order<P: Send + 'static>(
        &self,
        trader: Trader,
        order: i64,
        price_minor: i64,
        prepare: impl FnOnce(&Traded) -> Result<P> + Send + 'static,
    ) -> Result<P> {
        self.market(trader, move |tx, trader, profile| modify(tx, trader, profile, order, price_minor), prepare)
    }

    /// Take a standing order down, returning its escrow or goods.
    pub fn cancel_market_order<P: Send + 'static>(
        &self,
        trader: Trader,
        order: i64,
        prepare: impl FnOnce(&Traded) -> Result<P> + Send + 'static,
    ) -> Result<P> {
        self.market(
            trader,
            move |tx, trader, _| {
                let standing = own_order(tx, trader, order)?;
                old_enough(&standing, trader.at)?;
                let place = station_place(tx, standing.station)?;
                let mut market = Market::new(tx, trader, standing.type_id, place.region)?;
                market.close(&standing, CANCELLED)?;
                Ok(market.traded)
            },
            prepare,
        )
    }

    /// Standing orders whose days are up.
    pub fn expired_market_orders(&self) -> Result<Vec<i64>> {
        self.expired_market_orders_at(clock::filetime_now().map_err(|_| Error::Invalid("market clock"))?)
    }

    fn expired_market_orders_at(&self, at: u64) -> Result<Vec<i64>> {
        let now = market_stamp(at)?;
        self.read(move |db| {
            let mut query = db.prepare_cached(
                "SELECT order_id FROM market_orders WHERE source='player' AND state='open'
                 AND julianday(issued_at)+duration_days<=julianday(?2) LIMIT ?1",
            )?;
            let rows = query.query_map((EXPIRED_PER_SWEEP, now), |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// End one expired order. `None` if it is no longer open or due.
    pub fn expire_market_order(&self, order: i64, at: u64) -> Result<Option<Traded>> {
        self.call(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let Some(standing) = read_order(&tx, order, Some(&market_stamp(at)?))? else {
                return Ok(None);
            };
            let place = station_place(&tx, standing.station)?;
            let trader = Trader {
                account: 0,
                character: standing.pilot as u64,
                revision: 0,
                reach: Arc::default(),
                auto_replenish: true,
                at,
            };
            let mut market = Market::new(&tx, &trader, standing.type_id, place.region)?;
            market.close(&standing, EXPIRED)?;
            let traded = market.traded;
            settle(&tx, &traded)?;
            tx.commit()?;
            Ok(Some(traded))
        })
    }

    /// A page of a pilot's market transactions, newest first.
    pub fn market_transactions(&self, character: u64, filter: TransactionFilter) -> Result<Vec<TransactionRow>> {
        let character = id(character)?;
        self.read(move |db| {
            let mut query = db.prepare_cached(
                "SELECT transaction_id,occurred_filetime,type_id,quantity,price_minor,bought,client_id,station_id
                 FROM market_transactions WHERE character_id=?1
                   AND (?2 IS NULL OR transaction_id<?2) AND (?3 IS NULL OR bought=?3)
                   AND (?4 IS NULL OR type_id=?4) AND (?5 IS NULL OR client_id=?5)
                   AND (?6 IS NULL OR quantity>=?6) AND (?7 IS NULL OR occurred_filetime>=?7)
                   AND (?8 IS NULL OR price_minor<=?8) AND (?9 IS NULL OR price_minor>=?9)
                 ORDER BY transaction_id DESC LIMIT ?10",
            )?;
            let rows = query.query_map(
                params![
                    character,
                    filter.before,
                    filter.bought,
                    filter.type_id,
                    filter.client,
                    filter.quantity,
                    filter.from,
                    filter.max_price_minor,
                    filter.min_price_minor,
                    crate::wallet_reads::JOURNAL_PAGE_SIZE as i64
                ],
                |r| {
                    Ok(TransactionRow {
                        id: r.get(0)?,
                        at: r.get(1)?,
                        type_id: r.get(2)?,
                        quantity: r.get(3)?,
                        price_minor: r.get(4)?,
                        bought: r.get(5)?,
                        client: r.get(6)?,
                        station: r.get(7)?,
                    })
                },
            )?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }
}
#[derive(Clone, Copy, Default)]
pub struct TransactionFilter {
    /// Continue from an earlier page's last transaction.
    pub before: Option<i64>,
    pub bought: Option<bool>,
    pub type_id: Option<i64>,
    pub client: Option<i64>,
    pub quantity: Option<i64>,
    pub from: Option<i64>,
    pub max_price_minor: Option<i64>,
    pub min_price_minor: Option<i64>,
}
pub struct TransactionRow {
    pub id: i64,
    pub at: i64,
    pub type_id: i64,
    pub quantity: i64,
    pub price_minor: i64,
    pub bought: bool,
    pub client: i64,
    pub station: i64,
}

/// Every touched pilot's caches are stale, and no one's wallet outgrew its precision.
fn settle(tx: &Transaction<'_>, traded: &Traded) -> Result<()> {
    for pilot in &traded.pilots {
        if pilot.balance.is_some_and(|balance| balance > MAX_TRADE_MINOR) {
            return Err(Error::Invalid("That would be more ISK than a wallet can hold."));
        }
        item_moves::bump_revision(tx, id(pilot.character)?)?;
    }
    Ok(())
}
fn station_place(tx: &Transaction<'_>, station: i64) -> Result<Place> {
    let place = tx
        .prepare_cached(
            "SELECT s.solar_system_id,s.constellation_id,s.region_id,n.ownerID
             FROM stations s JOIN static_npcStations n ON n.stationID=s.station_id WHERE station_id=?1",
        )?
        .query_row([station], |r| {
            Ok(Place { station, system: r.get(0)?, constellation: r.get(1)?, region: r.get(2)?, owner: r.get(3)? })
        })
        .optional()?
        .ok_or(Error::NotFound)?;
    if !ids::is_npc_corporation(place.owner) {
        return Err(Error::Invalid("This station has no market."));
    }
    Ok(place)
}
fn read_order(tx: &Transaction<'_>, order: i64, due_at: Option<&str>) -> Result<Option<Standing>> {
    Ok(tx
        .prepare_cached(
            "SELECT owner_id,station_id,type_id,price,vol_remaining,escrow,bid,range_value,min_volume,issued_at
             FROM market_orders WHERE order_id=?1 AND state='open' AND source='player' AND is_corp=0 AND vol_remaining>0
               AND (?2 IS NULL OR julianday(issued_at)+duration_days<=julianday(?2))",
        )?
        .query_row((order, due_at), |r| {
            Ok(Standing {
                order,
                pilot: r.get(0)?,
                station: r.get(1)?,
                type_id: r.get(2)?,
                price_minor: minor(r.get(3)?),
                remaining: r.get(4)?,
                escrow_minor: minor(r.get(5)?),
                bid: r.get(6)?,
                range: r.get(7)?,
                min_volume: r.get(8)?,
                issued_at: r.get(9)?,
            })
        })
        .optional()?)
}
fn own_order(tx: &Transaction<'_>, trader: &Trader, order: i64) -> Result<Standing> {
    read_order(tx, order, None)?
        .filter(|standing| standing.pilot as u64 == trader.character)
        .ok_or(Error::NotFound)
}
fn old_enough(standing: &Standing, at: u64) -> Result<()> {
    let issued = market_common::unix_timestamp(&standing.issued_at)
        .map_err(|error| Error::Integrity(format!("market order date: {error}")))?;
    if crucysian_domain::clock::unix_seconds(at) < issued + MODIFICATION_DELAY_SECONDS {
        return Err(Error::Invalid("You can't change or cancel an order in its first five minutes."));
    }
    Ok(())
}
fn minor(isk: f64) -> i64 {
    (isk * 100.0).round() as i64
}
fn isk(minor: i64) -> f64 {
    minor as f64 / 100.0
}
fn value(price_minor: i64, quantity: i64) -> Result<i64> {
    price_minor
        .checked_mul(quantity)
        .filter(|total| (1..=MAX_TRADE_MINOR).contains(total))
        .ok_or(Error::Invalid("That order is worth more than the market can handle."))
}
/// How much of `minor` belongs to `part` of a `whole`; the last part takes the rest.
fn share(minor: i64, part: i64, whole: i64) -> i64 {
    if part >= whole { minor } else { (i128::from(minor) * i128::from(part) / i128::from(whole)) as i64 }
}
/// Whether a trade `jumps` away is inside an order's range.
fn in_range(range: i32, same_station: bool, jumps: Option<&u32>) -> bool {
    same_station
        || range == RANGE_REGION
        || (range >= 0 && jumps.is_some_and(|jumps| i64::from(*jumps) <= i64::from(range)))
}
/// The pilot may trade at this station: docked there, or near enough for the skill.
fn may_trade_at(
    tx: &Transaction<'_>,
    trader: &Trader,
    profile: &CharacterStateSnapshot,
    place: &Place,
    skill: i64,
) -> Result<()> {
    in_region(profile, place)?;
    if profile.station_id == Some(place.station as u64) {
        return Ok(());
    }
    let level = skill_level(tx, id(trader.character)?, skill)?;
    let limit = JUMPS_PER_LEVEL[level.clamp(0, 5) as usize];
    let jumps = u32::try_from(profile.solar_system_id).ok().and_then(|system| trader.reach.get(&system));
    if limit < 0 || !jumps.is_some_and(|jumps| i64::from(*jumps) <= i64::from(limit)) {
        return Err(Error::Invalid("You are too far from that station to trade there."));
    }
    Ok(())
}
fn in_region(profile: &CharacterStateSnapshot, place: &Place) -> Result<()> {
    if profile.region_id != place.region as u64 {
        return Err(Error::Invalid("That order is outside your market region."));
    }
    Ok(())
}
fn check_price(price_minor: i64) -> Result<()> {
    if !(1..=MAX_TRADE_MINOR).contains(&price_minor) {
        return Err(Error::Invalid("That isn't a price the market can use."));
    }
    Ok(())
}

fn place(
    tx: &Transaction<'_>,
    trader: &Trader,
    profile: &CharacterStateSnapshot,
    order: &NewOrder,
) -> Result<Traded> {
    let quantity = i64::from(order.quantity);
    check_price(order.price_minor)?;
    if !(1..=MAX_QUANTITY).contains(&quantity) || order.duration > MAX_DURATION_DAYS || order.min_volume == 0 {
        return Err(Error::Invalid("That isn't an order the market can use."));
    }
    value(order.price_minor, quantity)?;
    let (station, character) = (id(order.station)?, id(trader.character)?);
    let place = station_place(tx, station)?;
    let stands = order.duration > 0;
    let (bid, range) = match order.side {
        Side::Buy { range } => {
            if !(range == RANGE_REGION || (RANGE_STATION..=MAX_RANGE_JUMPS).contains(&range)) {
                return Err(Error::Invalid("That isn't a range the market can use."));
            }
            // Buying outright is open to the whole region, as the client allows; only an
            // order left standing needs the skill to be placed from afar.
            if stands {
                may_trade_at(tx, trader, profile, &place, PROCUREMENT)?;
            } else {
                in_region(profile, &place)?;
            }
            (true, range)
        }
        Side::Sell { .. } => {
            may_trade_at(tx, trader, profile, &place, MARKETING)?;
            (false, RANGE_REGION)
        }
    };
    if stands {
        let open: i64 = tx
            .prepare_cached("SELECT count(*) FROM market_orders WHERE owner_id=?1 AND is_corp=0 AND state='open'")?
            .query_row([character], |r| r.get(0))?;
        let level = |skill| skill_level(tx, character, skill);
        let most = 5 + level(TRADE)? * 4 + level(RETAIL)? * 8 + level(WHOLESALE)? * 16 + level(TYCOON)? * 32;
        if open >= most {
            return Err(Error::Invalid("You already have as many market orders as your trade skills allow."));
        }
    }
    let mut market = Market::new(tx, trader, order.type_id, place.region)?;
    let own = Dealer::Pilot(character);
    let remaining = market.meet(own, bid, order.price_minor, &place, range, i64::from(order.min_volume), quantity)?;
    let filled = quantity - remaining;
    if filled == 0 && !stands {
        if let Side::Sell { item } = order.side
            && market.traded.pilots.iter().any(|p| p.margin_cancelled)
        {
            // A valid sell attempt retires unfunded bids even when none fill.
            // Refuse the seller only after the refunds and book changes commit.
            market.check_stack(item, quantity, &place)?;
            market.traded.pilots.remove(0);
            market.traded.quote_changed = true;
            return Ok(market.traded);
        }
        return Err(Error::Conflict("quoted order changed"));
    }
    if let Side::Sell { item } = order.side {
        let sold = if stands { quantity } else { filled };
        market.take_stack(item, sold, &place)?;
    }
    if stands && remaining > 0 {
        market.stand(&place, order, bid, range, remaining)?;
    }
    market.rebuild()?;
    Ok(market.traded)
}

fn modify(
    tx: &Transaction<'_>,
    trader: &Trader,
    profile: &CharacterStateSnapshot,
    order: i64,
    price_minor: i64,
) -> Result<Traded> {
    check_price(price_minor)?;
    let standing = own_order(tx, trader, order)?;
    old_enough(&standing, trader.at)?;
    let place = station_place(tx, standing.station)?;
    may_trade_at(tx, trader, profile, &place, DAYTRADING)?;
    let pilot = standing.pilot;
    let mut market = Market::new(tx, trader, standing.type_id, place.region)?;
    let total = value(price_minor, standing.remaining)?;
    // Raising an order's price pays the broker for the difference.
    let raise = (total - value(standing.price_minor, standing.remaining)?).max(0);
    market.brokers_fee(pilot, &place, raise, order)?;
    if standing.bid {
        let escrow = escrow_of(tx, pilot, total)?;
        market.move_escrow(pilot, escrow - standing.escrow_minor)?;
        tx.prepare_cached("UPDATE market_orders SET escrow=?2 WHERE order_id=?1")?.execute((order, isk(escrow)))?;
    }
    tx.prepare_cached("UPDATE market_orders SET price=?2,issued_at=?3,updated_at=?3 WHERE order_id=?1")?
        .execute(params![order, isk(price_minor), market.now])?;
    let own = Dealer::Standing { order, pilot };
    market.meet(own, standing.bid, price_minor, &place, standing.range, standing.min_volume, standing.remaining)?;
    market.rebuild()?;
    Ok(market.traded)
}
/// What a buy order worth `total` puts aside: all of it, or less with Margin Trading.
fn escrow_of(tx: &Transaction<'_>, pilot: i64, total: i64) -> Result<i64> {
    let level = skill_level(tx, pilot, MARGIN_TRADING)?;
    Ok((total as f64 * 0.75_f64.powi(level.clamp(0, 5) as i32)).ceil() as i64)
}
fn escrow_party() -> Party {
    Party { wallet: ids::MARKET_ESCROW, owner: ids::SECURE_COMMERCE_COMMISSION }
}

impl<'t, 'c> Market<'t, 'c> {
    fn new(tx: &'t Transaction<'c>, trader: &'t Trader, type_id: u32, region: i64) -> Result<Self> {
        let actor = id(trader.character)?;
        let mut traded = Traded {
            type_id,
            pilots: Vec::new(),
            quote_changed: false,
        };
        traded.pilot(actor);
        Ok(Self { tx, trader, actor, type_id, region, now: market_stamp(trader.at)?, traded })
    }

    /// Trade with every standing order this one meets, best first. Answers what is left.
    #[allow(clippy::too_many_arguments)]
    fn meet(
        &mut self,
        own: Dealer,
        bid: bool,
        price_minor: i64,
        place: &Place,
        range: i32,
        min_volume: i64,
        quantity: i64,
    ) -> Result<i64> {
        let mut remaining = quantity;
        for offer in self.offers(bid, price_minor, place, range)? {
            if remaining == 0 {
                break;
            }
            let take = offer.quantity.min(remaining);
            // The buyer names the smallest lot they will take, down to what is left.
            let smallest = if bid { min_volume.min(remaining) } else { offer.min_volume.min(offer.quantity) };
            if take < smallest {
                continue;
            }
            let (buyer, seller) = if bid { (own, offer.dealer) } else { (offer.dealer, own) };
            // Goods change hands at the seller's station.
            let at = if bid { offer.station } else { place.station };
            if self.trade(buyer, seller, at, place, offer.price_minor, take)? {
                remaining -= take;
            }
        }
        Ok(remaining)
    }

    /// Orders this one may meet, best price first and then oldest. A pilot never trades
    /// with themselves.
    fn offers(&self, buying: bool, limit_minor: i64, place: &Place, range: i32) -> Result<Vec<Offer>> {
        let mut found = Vec::new();
        // Seeded bids never collect remotely. For those and local purchases
        // use the seed table's (station_id, type_id) primary key directly.
        // Player bids below still have their own individual pickup ranges.
        let seeds = match (buying, range) {
            (false, _) => "SELECT station_id,solar_system_id,price,quantity FROM seed_buy_orders
                WHERE region_id=?1 AND type_id=?2 AND price>=?3 AND quantity>0 AND station_id=?4",
            (true, RANGE_STATION) => "SELECT station_id,solar_system_id,price,quantity FROM seed_stock
                WHERE region_id=?1 AND type_id=?2 AND price<=?3 AND quantity>0 AND station_id=?4",
            (true, _) => "SELECT station_id,solar_system_id,price,quantity FROM seed_stock
                WHERE region_id=?1 AND type_id=?2 AND price<=?3 AND quantity>0",
        };
        let mut query = self.tx.prepare_cached(seeds)?;
        let mut rows = if buying && range != RANGE_STATION {
            query.query((self.region, self.type_id, isk(limit_minor)))?
        } else {
            query.query((self.region, self.type_id, isk(limit_minor), place.station))?
        };
        while let Some(r) = rows.next()? {
            let (station, system): (i64, u32) = (r.get(0)?, r.get(1)?);
            // The seeded buyers collect only at their own station.
            let range = if buying { range } else { RANGE_STATION };
            if in_range(range, station == place.station, self.trader.reach.get(&system)) {
                found.push(Offer {
                    dealer: Dealer::Seed,
                    station,
                    price_minor: minor(r.get(2)?),
                    quantity: r.get(3)?,
                    min_volume: 1,
                    issued_at: String::new(),
                });
            }
        }
        let standing = if buying {
            "SELECT order_id,owner_id,station_id,solar_system_id,price,vol_remaining,min_volume,range_value,issued_at
             FROM market_orders WHERE region_id=?1 AND type_id=?2 AND bid=0 AND state='open' AND price<=?3
               AND is_corp=0 AND vol_remaining>0 AND owner_id<>?4
               AND julianday(issued_at)+duration_days>julianday(?5)"
        } else {
            "SELECT order_id,owner_id,station_id,solar_system_id,price,vol_remaining,min_volume,range_value,issued_at
             FROM market_orders WHERE region_id=?1 AND type_id=?2 AND bid=1 AND state='open' AND price>=?3
               AND is_corp=0 AND vol_remaining>0 AND owner_id<>?4
               AND julianday(issued_at)+duration_days>julianday(?5)"
        };
        let mut query = self.tx.prepare_cached(standing)?;
        let mut rows = query.query((self.region, self.type_id, isk(limit_minor), self.actor, &self.now))?;
        while let Some(r) = rows.next()? {
            let (station, system): (i64, u32) = (r.get(2)?, r.get(3)?);
            let range = if buying { range } else { r.get(7)? };
            if in_range(range, station == place.station, self.trader.reach.get(&system)) {
                found.push(Offer {
                    dealer: Dealer::Standing { order: r.get(0)?, pilot: r.get(1)? },
                    station,
                    price_minor: minor(r.get(4)?),
                    quantity: r.get(5)?,
                    min_volume: r.get(6)?,
                    issued_at: r.get(8)?,
                });
            }
        }
        found.sort_by(|a, b| {
            let price =
                if buying { a.price_minor.cmp(&b.price_minor) } else { b.price_minor.cmp(&a.price_minor) };
            price.then_with(|| a.issued_at.cmp(&b.issued_at)).then_with(|| a.station.cmp(&b.station))
        });
        Ok(found)
    }

    fn pay(&mut self, from: Party, to: Party, ref_type: i64, amount_minor: i64, reference: i64) -> Result<()> {
        if amount_minor == 0 {
            return Ok(());
        }
        let after = ledger_move(
            self.tx,
            from,
            to,
            LedgerEntry {
                ref_type,
                amount_minor,
                reference: Some(reference),
                reason: None,
                actor: self.actor,
                now: id(self.trader.at)?,
            },
        )?;
        for (party, balance) in [(from, after.0), (to, after.1)] {
            // A pilot's wallet has their own ID.
            if party.wallet == party.owner {
                self.traded.pilot(party.owner).balance = Some(balance);
            }
        }
        Ok(())
    }

    /// Put money into escrow from the pilot's wallet, or give it back when negative.
    fn move_escrow(&mut self, pilot: i64, amount_minor: i64) -> Result<()> {
        let wallet = character_party(self.tx, pilot)?;
        let (from, to) = if amount_minor >= 0 { (wallet, escrow_party()) } else { (escrow_party(), wallet) };
        self.pay(from, to, REF_MARKET_ESCROW, amount_minor.abs(), ESCROW_NAMES_PAYER)
    }

    /// Settle `quantity` at a price between two dealers at a station: money, tax, goods
    /// and what the standing orders have left. False when a standing buyer can't pay:
    /// that order ends.
    fn trade(
        &mut self,
        buyer: Dealer,
        seller: Dealer,
        station: i64,
        place: &Place,
        price_minor: i64,
        quantity: i64,
    ) -> Result<bool> {
        let total = value(price_minor, quantity)?;
        let seeded = matches!(buyer, Dealer::Seed) || matches!(seller, Dealer::Seed);
        let owner =
            if seeded && station != place.station { station_place(self.tx, station)?.owner } else { place.owner };
        let npc = treasury_party(self.tx, ids::NPC_MARKET_TREASURY, owner)?;
        let payer = match buyer {
            Dealer::Seed => npc,
            Dealer::Pilot(pilot) => character_party(self.tx, pilot)?,
            Dealer::Standing { order, pilot } => {
                let Some(standing) = read_order(self.tx, order, None)? else {
                    return Ok(false);
                };
                let put_aside = share(standing.escrow_minor, quantity, standing.remaining);
                // With Margin Trading the rest comes from the wallet now. A buyer without
                // it loses the order and keeps the escrow.
                match self.move_escrow(pilot, total - put_aside) {
                    Ok(()) => {}
                    Err(Error::InsufficientIsk { .. }) if pilot != self.actor => {
                        self.close(&standing, CANCELLED)?;
                        self.traded.pilot(pilot).margin_cancelled = true;
                        return Ok(false);
                    }
                    Err(error) => return Err(error),
                }
                self.tx
                    .prepare_cached("UPDATE market_orders SET escrow=?2 WHERE order_id=?1")?
                    .execute((order, isk(standing.escrow_minor - put_aside)))?;
                Party { wallet: ids::MARKET_ESCROW, owner: pilot }
            }
        };
        let payee = match seller {
            Dealer::Seed => npc,
            Dealer::Pilot(pilot) | Dealer::Standing { pilot, .. } => character_party(self.tx, pilot)?,
        };
        let reference = match (buyer, seller) {
            (_, Dealer::Standing { order, .. }) | (Dealer::Standing { order, .. }, _) => order,
            (Dealer::Seed, _) => market_common::seed_buy_order_id(station as u64, self.type_id),
            _ => market_common::seed_sell_order_id(station as u64, self.type_id),
        };
        self.pay(payer, payee, REF_MARKET_TRANSACTION, total, reference)?;
        for (dealer, bought, client) in [(buyer, true, payee.owner), (seller, false, payer.owner)] {
            match dealer {
                Dealer::Seed => self.deplete_seed(station, bought, quantity)?,
                Dealer::Pilot(pilot) => self.record(pilot, bought, client, station, price_minor, quantity)?,
                Dealer::Standing { order, pilot } => {
                    self.record(pilot, bought, client, station, price_minor, quantity)?;
                    self.tx
                        .prepare_cached(
                            "UPDATE market_orders SET vol_remaining=vol_remaining-?2,updated_at=?3,
                                state=CASE WHEN vol_remaining=?2 THEN ?4 ELSE state END,
                                last_state_change_at=CASE WHEN vol_remaining=?2 THEN ?3 ELSE last_state_change_at END
                             WHERE order_id=?1",
                        )?
                        .execute(params![order, quantity, self.now, FULFILLED])?;
                    self.traded.pilot(pilot);
                }
            }
        }
        if let Dealer::Pilot(pilot) | Dealer::Standing { pilot, .. } = seller {
            let accounting = skill_level(self.tx, pilot, ACCOUNTING)?;
            let tax = (total as f64 * TRANSACTION_TAX * (1.0 - accounting as f64 * 0.1)).round() as i64;
            self.pay(payee, sink_party(ids::SECURE_COMMERCE_COMMISSION), REF_TRANSACTION_TAX, tax, reference)?;
        }
        if let Dealer::Pilot(pilot) | Dealer::Standing { pilot, .. } = buyer {
            let stack = self.add_stack(pilot, station, quantity)?;
            self.traded.pilot(pilot).moves.created.push(stack);
        }
        self.tx
            .prepare_cached(
                "INSERT INTO price_history(type_id,day,low_price,high_price,avg_price,volume,order_count)
                 VALUES(?1,substr(?2,1,10),?3,?3,?3,?4,1)
                 ON CONFLICT(type_id,day) DO UPDATE SET low_price=min(low_price,excluded.low_price),
                    high_price=max(high_price,excluded.high_price),
                    avg_price=(avg_price*volume+excluded.avg_price*excluded.volume)/(volume+excluded.volume),
                    volume=volume+excluded.volume,order_count=order_count+1",
            )?
            .execute((self.type_id, &self.now, isk(price_minor), quantity))?;
        Ok(true)
    }

    fn deplete_seed(&self, station: i64, buying: bool, quantity: i64) -> Result<()> {
        if self.trader.auto_replenish {
            return Ok(());
        }
        let sql = if buying {
            "UPDATE seed_buy_orders SET quantity=quantity-?3 WHERE station_id=?1 AND type_id=?2 RETURNING quantity"
        } else {
            "UPDATE seed_stock SET quantity=quantity-?3 WHERE station_id=?1 AND type_id=?2 RETURNING quantity"
        };
        let left: i64 =
            self.tx.prepare_cached(sql)?.query_row((station, self.type_id, quantity), |r| r.get(0))?;
        if buying && left == 0 {
            self.tx
                .prepare_cached("UPDATE market_runtime_stats SET value=value-1 WHERE key=?1 AND value>0")?
                .execute([market_common::STAT_SEED_BUY_ORDERS_OPEN])?;
        }
        Ok(())
    }

    fn record(
        &self,
        pilot: i64,
        bought: bool,
        client: i64,
        station: i64,
        price_minor: i64,
        quantity: i64,
    ) -> Result<()> {
        self.tx
            .prepare_cached(
                "INSERT INTO market_transactions(character_id,occurred_filetime,type_id,quantity,price_minor,bought,client_id,station_id)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            )?
            .execute(params![pilot, id(self.trader.at)?, self.type_id, quantity, price_minor, bought, client, station])?;
        Ok(())
    }

    /// Leave the unfilled rest of an order standing: its row, its fee, its escrow.
    fn stand(&mut self, place: &Place, order: &NewOrder, bid: bool, range: i32, remaining: i64) -> Result<()> {
        let total = value(order.price_minor, remaining)?;
        let escrow = if bid { escrow_of(self.tx, self.actor, total)? } else { 0 };
        self.tx
            .prepare_cached(
                "INSERT INTO market_orders(owner_id,is_corp,station_id,solar_system_id,constellation_id,region_id,type_id,
                    price,vol_entered,vol_remaining,min_volume,bid,range_value,duration_days,escrow,state,source,issued_at,updated_at)
                 VALUES(?1,0,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,'open','player',?15,?15)",
            )?
            .execute(params![
                self.actor,
                place.station,
                place.system,
                place.constellation,
                place.region,
                self.type_id,
                isk(order.price_minor),
                order.quantity,
                remaining,
                order.min_volume.min(order.quantity),
                bid,
                range,
                order.duration,
                isk(escrow),
                self.now
            ])?;
        let row = self.tx.last_insert_rowid();
        self.brokers_fee(self.actor, place, total, row)?;
        self.move_escrow(self.actor, escrow)
    }

    /// `BrokersFee` (00608:162-185): a share of the order's worth, less for skill and for
    /// standing with the station's owner and its faction, and never under 100 ISK.
    fn brokers_fee(&mut self, pilot: i64, place: &Place, total: i64, order: i64) -> Result<()> {
        let standing = |from: i64| -> Result<f64> {
            Ok(self
                .tx
                .prepare_cached("SELECT standing FROM character_npc_standings WHERE character_id=?1 AND from_id=?2")?
                .query_row((pilot, from), |r| r.get(0))
                .optional()?
                .unwrap_or(0.0))
        };
        let faction: Option<i64> = self
            .tx
            .prepare_cached("SELECT factionID FROM static_cache_2800006 WHERE corporationID=?1")?
            .query_row([place.owner], |r| r.get(0))
            .optional()?
            .flatten();
        let faction = faction.map_or(Ok(0.0), standing)?;
        let weighted = (0.7 * faction + 0.3 * standing(place.owner)?) / 10.0;
        let broker = skill_level(self.tx, pilot, BROKER_RELATIONS)?;
        let rate = COMMISSION * (1.0 - broker as f64 * 0.05) * 2.0_f64.powf(-2.0 * weighted);
        let fee = ((total as f64 * rate).round() as i64).max(MINIMUM_FEE_MINOR);
        let wallet = character_party(self.tx, pilot)?;
        self.pay(wallet, sink_party(ids::SECURE_COMMERCE_COMMISSION), REF_BROKERS_FEE, fee, order)
    }

    /// End a standing order: what it still holds goes back to its owner.
    fn close(&mut self, standing: &Standing, state: &str) -> Result<()> {
        self.tx
            .prepare_cached(
                "UPDATE market_orders SET state=?2,last_state_change_at=?3,updated_at=?3,escrow=0 WHERE order_id=?1",
            )?
            .execute((standing.order, state, &self.now))?;
        self.traded.pilot(standing.pilot);
        if standing.bid {
            self.move_escrow(standing.pilot, -standing.escrow_minor)?;
        } else {
            let stack = self.add_stack(standing.pilot, standing.station, standing.remaining)?;
            self.traded.pilot(standing.pilot).moves.created.push(stack);
        }
        self.rebuild()
    }

    /// The region's quotes for this type changed.
    fn rebuild(&self) -> Result<()> {
        let region = u32::try_from(self.region).map_err(|_| Error::NotFound)?;
        market_common::rebuild_crucible_book(self.tx, region, self.type_id, &self.now)?;
        Ok(())
    }

    fn add_stack(&self, owner: i64, station: i64, quantity: i64) -> Result<InventoryItem> {
        let ranges = characters::StaticIdCheck::load(self.tx)?;
        let item = characters::allocate_skill_item(self.tx, &ranges)?;
        self.tx
            .prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?
            .execute(params![item, self.type_id, owner, station, quantity])?;
        item_moves::restore_metadata(self.tx, item, i64::from(flags::HANGAR), 0)?;
        Ok(InventoryItem {
            item: Item {
                id: item as u64,
                type_id: u64::from(self.type_id),
                owner_id: owner as u64,
                location_id: station as u64,
                quantity: quantity as u64,
            },
            flag_id: flags::HANGAR,
            encoded_singleton: 0,
        })
    }

    fn check_stack(&self, item: u64, quantity: i64, place: &Place) -> Result<i64> {
        let (item_id, seller) = (id(item)?, self.actor);
        let old: i64 = self
            .tx
            .prepare_cached(
                "SELECT i.quantity FROM items i JOIN item_metadata m ON m.item_id=i.id
                 WHERE i.id=?1 AND i.owner_id=?2 AND i.type_id=?3 AND i.location_id=?4
                   AND m.flag_id=?5 AND m.encoded_singleton=0
                   AND NOT EXISTS(SELECT 1 FROM character_runtime r WHERE r.active_ship_id=i.id)
                   AND NOT EXISTS(SELECT 1 FROM items child WHERE child.location_id=i.id)",
            )?
            .query_row((item_id, seller, self.type_id, place.station, flags::HANGAR), |row| row.get(0))
            .optional()?
            .ok_or(Error::NotFound)?;
        if old < quantity {
            return Err(Error::Conflict("item quantity changed"));
        }
        Ok(old)
    }

    /// Take goods out of the seller's hangar: the whole stack goes to the station's
    /// owner, or the stack keeps what was not sold.
    fn take_stack(&mut self, item: u64, quantity: i64, place: &Place) -> Result<()> {
        let old = self.check_stack(item, quantity, place)?;
        let (item_id, seller) = (id(item)?, self.actor);
        let (station, whole) = (place.station as u64, old == quantity);
        let left = if whole { quantity } else { old - quantity };
        let row = InventoryItem {
            item: Item {
                id: item,
                type_id: u64::from(self.type_id),
                owner_id: if whole { place.owner as u64 } else { seller as u64 },
                location_id: station,
                quantity: left as u64,
            },
            flag_id: flags::HANGAR,
            encoded_singleton: 0,
        };
        if whole {
            item_moves::hand_over(self.tx, item_id, place.owner)?;
            self.traded.pilot(seller).moves.moved.push(RelocatedItem {
                item: row,
                from_location: station,
                from_flag: flags::HANGAR,
                from_owner: seller as u64,
            });
        } else {
            item_moves::set_stack(self.tx, item_id, place.station, left, i64::from(flags::HANGAR), 0)?;
            self.traded.pilot(seller).moves.resized.push((row, old as u64));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "market_tests.rs"]
pub(crate) mod tests;

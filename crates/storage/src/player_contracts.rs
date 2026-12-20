//! Contracts between players: item exchanges, auctions and courier runs, with every
//! item in custody and every ISK in escrow until the contract settles.
//! Shapes and rules are the client's own.
use super::{
    Error, Item, Result, Storage, characters, id,
    inventory::InventoryItem,
    item_moves::{self, MoveReceipt, RelocatedItem},
    player_corporations::{
        self as corp, LedgerEntry, Party, character_party, division_party, ledger_move, sink_party,
    },
};
use rusqlite::{
    OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter, types::Value,
};

pub const TYPE_ITEM_EXCHANGE: i64 = 1;
pub const TYPE_AUCTION: i64 = 2;
pub const TYPE_COURIER: i64 = 3;
pub const STATUS_OUTSTANDING: i64 = 0;
pub const STATUS_IN_PROGRESS: i64 = 1;
pub const STATUS_FINISHED_ISSUER: i64 = 2;
pub const STATUS_FINISHED_CONTRACTOR: i64 = 3;
pub const STATUS_FINISHED: i64 = 4;
pub const STATUS_REJECTED: i64 = 6;
pub const STATUS_FAILED: i64 = 7;
pub const STATUS_DELETED: i64 = 8;
const DAY: i64 = crucysian_domain::clock::FILETIME_DAY as i64;
const ROLE_CONTRACT_MANAGER: i64 = 72_057_594_037_927_936;
/// Target const.locationBank: where contract items wait, owned by no player, so no
/// owner's asset list shows them.
const CUSTODY_LOCATION: i64 = 2;
const CONCORD: i64 = 1_000_125;
/// Where reward, deposit and bid money waits: target const.ownerSCC, the Secure Commerce
/// Commission. Nothing but contracts touches this wallet.
const ESCROW_WALLET: i64 = crucysian_domain::ids::SECURE_COMMERCE_COMMISSION;
const HANGAR_FLAG: i64 = 4;
const CORP_DELIVERY_FLAG: i64 = 62;
const CRATE_TYPE: i64 = 3468;
const RETIRED_LOCATION: i64 = 10;
const SKILL_ACCOUNTING: i64 = 16622;
const SKILL_BROKER_RELATIONS: i64 = 3446;
const MAX_ITEMS: usize = 200;
// Target wallet reference types.
const REF_CONTRACT_BID: i64 = 63;
const REF_BID_REFUND: i64 = 64;
const REF_COLLATERAL: i64 = 65;
const REF_REWARD_REFUND: i64 = 66;
const REF_AUCTION_SOLD: i64 = 67;
const REF_REWARD: i64 = 68;
const REF_COLLATERAL_REFUND: i64 = 69;
const REF_COLLATERAL_PAYOUT: i64 = 70;
const REF_PRICE: i64 = 71;
/// Target const_conBrokersFeeMinimum, whole ISK.
const PRIVATE_BROKERS_FEE: i64 = 10_000;
const REF_BROKERS_FEE: i64 = 72;
const REF_SALES_TAX: i64 = 73;
const REF_DEPOSIT: i64 = 74;
const REF_AUCTION_BID_CORP: i64 = 77;
const REF_DEPOSIT_REFUND: i64 = 82;
const REF_REWARD_ADDED: i64 = 83;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("
      CREATE TABLE player_contracts(
        contract_id INTEGER PRIMARY KEY AUTOINCREMENT,
        type INTEGER NOT NULL,
        issuer_id INTEGER NOT NULL, issuer_corp_id INTEGER NOT NULL, for_corp INTEGER NOT NULL,
        availability INTEGER NOT NULL, assignee_id INTEGER NOT NULL DEFAULT 0,
        acceptor_id INTEGER NOT NULL DEFAULT 0,
        issuer_wallet_key INTEGER NOT NULL, acceptor_wallet_key INTEGER,
        date_issued INTEGER NOT NULL, date_expired INTEGER NOT NULL,
        date_accepted INTEGER NOT NULL DEFAULT 0, date_completed INTEGER NOT NULL DEFAULT 0,
        num_days INTEGER NOT NULL,
        start_station INTEGER NOT NULL, start_system INTEGER NOT NULL, start_constellation INTEGER NOT NULL, start_region INTEGER NOT NULL,
        end_station INTEGER NOT NULL DEFAULT 0, end_system INTEGER NOT NULL DEFAULT 0, end_region INTEGER NOT NULL DEFAULT 0,
        price_minor INTEGER NOT NULL, reward_minor INTEGER NOT NULL, collateral_minor INTEGER NOT NULL,
        title TEXT NOT NULL, description TEXT NOT NULL,
        status INTEGER NOT NULL, volume REAL NOT NULL,
        deposit_minor INTEGER NOT NULL, sales_tax_minor INTEGER NOT NULL,
        crate_id INTEGER);
      CREATE INDEX player_contracts_issuer ON player_contracts(issuer_id,status);
      CREATE INDEX player_contracts_issuer_corp ON player_contracts(issuer_corp_id,status);
      CREATE INDEX player_contracts_assignee ON player_contracts(assignee_id,status);
      CREATE INDEX player_contracts_acceptor ON player_contracts(acceptor_id,status);
      CREATE INDEX player_contracts_search ON player_contracts(status,start_region,type);
      CREATE TABLE player_contract_items(
        contract_id INTEGER NOT NULL REFERENCES player_contracts(contract_id),
        line INTEGER NOT NULL,
        item_id INTEGER, type_id INTEGER NOT NULL, quantity INTEGER NOT NULL,
        in_crate INTEGER NOT NULL, parent_id INTEGER, flag_id INTEGER, singleton INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(contract_id,line));
      CREATE INDEX player_contract_items_type ON player_contract_items(type_id);
      CREATE TABLE player_contract_bids(
        bid_id INTEGER PRIMARY KEY AUTOINCREMENT,
        contract_id INTEGER NOT NULL REFERENCES player_contracts(contract_id),
        bidder_id INTEGER NOT NULL, bidder_character INTEGER NOT NULL, wallet_key INTEGER,
        amount_minor INTEGER NOT NULL, placed_filetime INTEGER NOT NULL);
      CREATE INDEX player_contract_bids_contract ON player_contract_bids(contract_id,amount_minor);
      CREATE INDEX player_contract_bids_bidder ON player_contract_bids(bidder_id);
      CREATE TABLE player_contract_dismissed(
        contract_id INTEGER NOT NULL, owner_id INTEGER NOT NULL,
        PRIMARY KEY(contract_id,owner_id));")?;
    Ok(())
}

pub struct NewContract {
    pub character: i64,
    pub kind: i64,
    pub private: bool,
    pub assignee: i64,
    pub expire_minutes: i64,
    pub duration_days: i64,
    pub start_station: i64,
    pub end_station: i64,
    pub price_minor: i64,
    pub reward_minor: i64,
    pub collateral_minor: i64,
    pub title: String,
    pub description: String,
    pub items: Vec<(i64, i64)>,
    pub flag: i64,
    pub requested: Vec<(i64, i64)>,
    pub for_corp: bool,
    pub now: i64,
}
/// What a settled step changed, for the caller to tell whoever it concerns.
#[derive(Default)]
pub struct ContractOutcome {
    pub contract: i64,
    /// `(owner, account key or 0 for a pilot, balance after)`.
    pub balances: Vec<(i64, i64, i64)>,
    /// Item changes, per owner they belong to.
    pub items: Vec<(i64, MoveReceipt)>,
    /// `(event, whoever hears of it)`.
    pub notices: Vec<(&'static str, i64)>,
    pub issuer: i64,
    pub acceptor: i64,
}
/// One side of a contract's money: a pilot, or a division of their corporation.
#[derive(Clone, Copy)]
enum Payer {
    Pilot(i64),
    Division(i64, i64),
    Escrow,
    Concord,
}
impl Payer {
    fn party(self, tx: &Transaction<'_>) -> Result<Party> {
        Ok(match self {
            Self::Pilot(character) => character_party(tx, character)?,
            Self::Division(corporation, key) => division_party(tx, corporation, key)?,
            Self::Escrow => Party {
                wallet: ESCROW_WALLET,
                owner: CONCORD,
            },
            Self::Concord => sink_party(CONCORD),
        })
    }
}
#[allow(clippy::too_many_arguments)]
fn pay(
    tx: &Transaction<'_>,
    from: Payer,
    to: Payer,
    ref_type: i64,
    amount_minor: i64,
    reference: i64,
    actor: i64,
    now: i64,
    outcome: &mut ContractOutcome,
) -> Result<()> {
    if amount_minor <= 0 {
        return Ok(());
    }
    let (from_after, to_after) = ledger_move(
        tx,
        from.party(tx)?,
        to.party(tx)?,
        LedgerEntry {
            ref_type,
            amount_minor,
            reference: Some(reference),
            reason: None,
            actor,
            now,
        },
    )?;
    for (side, after) in [(from, from_after), (to, to_after)] {
        match side {
            Payer::Pilot(character) => outcome.balances.push((character, 0, after)),
            Payer::Division(corporation, key) => outcome.balances.push((corporation, key, after)),
            _ => {}
        }
    }
    Ok(())
}
/// A pilot acting for themselves, or for their corporation with the contract role.
struct Actor {
    character: i64,
    corporation: i64,
    key: i64,
    for_corp: bool,
    manages_contracts: bool,
}
impl Actor {
    /// The completion dialog allows a pilot to act for a corporate party
    /// only with the contract role (00178:2542-2547).
    fn represents(&self, party: i64) -> bool {
        self.character == party || (self.corporation == party && self.manages_contracts)
    }
    fn owner(&self) -> i64 {
        if self.for_corp {
            self.corporation
        } else {
            self.character
        }
    }
    fn payer(&self) -> Payer {
        if self.for_corp {
            Payer::Division(self.corporation, self.key)
        } else {
            Payer::Pilot(self.character)
        }
    }
}
fn actor(tx: &Transaction<'_>, character: i64, for_corp: bool) -> Result<Actor> {
    let membership = super::character_services::membership_in_transaction(tx, character)?;
    let corporation = id(membership.corporation_id)?;
    let key: i64 = tx
        .prepare_cached("SELECT account_key FROM corporation_member_metadata WHERE character_id=?1")?.query_row([character],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(corp::FIRST_DIVISION);
    let manages_contracts =
        membership.roles.roles as i64 & (ROLE_CONTRACT_MANAGER | corp::ROLE_DIRECTOR) != 0;
    if for_corp && !manages_contracts {
        return Err(Error::Refused("ConNotContractManager"));
    }
    Ok(Actor {
        character,
        corporation,
        key,
        for_corp,
        manages_contracts,
    })
}
fn station_place(tx: &Transaction<'_>, station: i64) -> Result<(i64, i64, i64)> {
    tx.prepare_cached("SELECT n.solarSystemID,s.constellationID,c.regionID FROM static_npcStations n
         JOIN static_cache_1400011 s ON s.solarSystemID=n.solarSystemID
         JOIN static_cache_1400010 c ON c.constellationID=s.constellationID WHERE n.stationID=?1")?.query_row([station],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()?
    .ok_or(Error::Refused("ConNotInStation"))
}
impl Storage {
    /// An NPC station's solar system, constellation and region.
    pub fn npc_station_place(&self, station_id: u64) -> Result<(u64, u64, u64)> {
        let station = super::id(station_id)?;
        let (system, constellation, region) = self.read(move |conn| {
            let tx = conn.transaction()?;
            let place = station_place(&tx, station)?;
            tx.commit()?;
            Ok(place)
        })?;
        Ok((system as u64, constellation as u64, region as u64))
    }
}
/// Where the owner's items at this station stand: a pilot's in the station, a
/// corporation's in its office.
fn holding_location(tx: &Transaction<'_>, owner: i64, station: i64, for_corp: bool) -> Result<i64> {
    if !for_corp {
        return Ok(station);
    }
    tx.prepare_cached("SELECT office_id FROM station_office_leases WHERE corporation_id=?1 AND station_id=?2")?.query_row(params![owner, station],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(Error::Refused("ConNoAccessToCorpHangar"))
}
struct Held {
    type_id: i64,
    owner: i64,
    location: i64,
    quantity: i64,
    flag: i64,
    singleton: i64,
    volume: f64,
}
fn read_held(tx: &Transaction<'_>, item: i64) -> Result<Held> {
    find_held(tx, item)?.ok_or(Error::Refused("ConCannotTradeItemNotInStation"))
}
fn find_held(tx: &Transaction<'_>, item: i64) -> Result<Option<Held>> {
    Ok(tx
        .prepare_cached("SELECT i.type_id,i.owner_id,i.location_id,i.quantity,m.flag_id,m.encoded_singleton,t.volume,t.groupID,g.categoryID
             FROM items i JOIN item_metadata m ON m.item_id=i.id
             JOIN static_cache_600004 t ON t.typeID=i.type_id JOIN static_cache_600002 g ON g.groupID=t.groupID
             WHERE i.id=?1 AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones x WHERE x.item_id=i.id)
               AND NOT EXISTS(SELECT 1 FROM item_destructions d WHERE d.item_id=i.id)")?.query_row([item],
            |r| {
                let (type_id, singleton, volume, group, category): (i64, i64, f64, i64, i64) =
                    (r.get(0)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?);
                Ok(Held {
                    type_id,
                    owner: r.get(1)?,
                    location: r.get(2)?,
                    quantity: r.get(3)?,
                    flag: r.get(4)?,
                    singleton,
                    volume: item_moves::item_unit_volume(tx, item, type_id, group, category, singleton, volume)?,
                })
            },
        )
        .optional()?)
}
fn row_of(
    item: i64,
    held: &Held,
    owner: i64,
    location: i64,
    flag: i64,
    quantity: i64,
) -> InventoryItem {
    InventoryItem {
        item: Item {
            id: item as u64,
            type_id: held.type_id as u64,
            owner_id: owner as u64,
            location_id: location as u64,
            quantity: quantity as u64,
        },
        flag_id: flag as u32,
        encoded_singleton: held.singleton as u64,
    }
}
fn new_item(
    tx: &Transaction<'_>,
    type_id: i64,
    owner: i64,
    location: i64,
    flag: i64,
    quantity: i64,
    singleton: i64,
) -> Result<i64> {
    let check = characters::StaticIdCheck::load(tx)?;
    let item = characters::allocate_skill_item(tx, &check)?;
    tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?.execute(params![item, type_id, owner, location, quantity],
    )?;
    tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,?3)")?.execute(params![item, flag, singleton],
    )?;
    tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?.execute([item])?;
    Ok(item)
}
/// Take `quantity` of a stack out of the owner's place into a contract's custody,
/// answering the item that went and the row the contract lists.
#[allow(clippy::too_many_arguments)]
fn into_custody(
    tx: &Transaction<'_>,
    contract: i64,
    line: &mut i64,
    item: i64,
    quantity: i64,
    owner: i64,
    place: i64,
    flag: i64,
    ship: i64,
    now: u64,
    receipt: &mut MoveReceipt,
) -> Result<f64> {
    let held = read_held(tx, item)?;
    if held.owner != owner || held.location != place || held.flag != flag {
        return Err(Error::Refused("ConCannotTradeItemNotInStation"));
    }
    if item == ship {
        return Err(Error::Refused("ConCannotTradeCurrentShip"));
    }
    if quantity <= 0 || quantity > held.quantity {
        return Err(Error::Refused("ConCannotTradeItemSanity"));
    }
    if held.singleton != 0 && super::insurance::expire_ship(tx, item as u64, now)?.is_some() {
        return Err(Error::Refused("ConInsuredShip"));
    }
    let taken = if quantity == held.quantity {
        item_moves::hand_over(tx, item, CONCORD)?;
        item_moves::set_stack(
            tx,
            item,
            CUSTODY_LOCATION,
            quantity,
            held.flag,
            held.singleton,
        )?;
        receipt.moved.push(RelocatedItem {
            item: row_of(item, &held, CONCORD, CUSTODY_LOCATION, held.flag, quantity),
            from_location: place as u64,
            from_flag: held.flag as u32,
            from_owner: owner as u64,
        });
        item
    } else {
        let remaining = held.quantity - quantity;
        item_moves::set_stack(tx, item, place, remaining, held.flag, 0)?;
        receipt.resized.push((
            row_of(item, &held, owner, place, held.flag, remaining),
            held.quantity as u64,
        ));
        new_item(
            tx,
            held.type_id,
            CONCORD,
            CUSTODY_LOCATION,
            held.flag,
            quantity,
            0,
        )?
    };
    tx.prepare_cached("INSERT INTO player_contract_items(contract_id,line,item_id,type_id,quantity,in_crate,flag_id,singleton) VALUES(?1,?2,?3,?4,?5,1,?6,?7)")?.execute(params![contract, *line, taken, held.type_id, quantity, held.flag, held.singleton],
    )?;
    *line += 1;
    // What a container holds is sold with it, and buyers see it listed.
    let mut children = tx.prepare_cached("SELECT i.id,i.type_id,i.quantity,m.flag_id,m.encoded_singleton FROM items i JOIN item_metadata m ON m.item_id=i.id WHERE i.location_id=?1")?;
    let inside: Vec<(i64, i64, i64, i64, i64)> = children
        .query_map([taken], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (child, type_id, count, child_flag, singleton) in inside {
        tx.prepare_cached("INSERT INTO player_contract_items(contract_id,line,item_id,type_id,quantity,in_crate,parent_id,flag_id,singleton) VALUES(?1,?2,?3,?4,?5,1,?6,?7,?8)")?.execute(params![contract, *line, child, type_id, count, taken, child_flag, singleton],
        )?;
        *line += 1;
    }
    Ok(held.volume * quantity as f64)
}
/// Hand everything a contract holds to a new owner at this place, returning rows for
/// them to see it arrive.
fn release_items(
    tx: &Transaction<'_>,
    contract: i64,
    owner: i64,
    station: i64,
    corporate: bool,
    outcome: &mut ContractOutcome,
) -> Result<()> {
    let flag = if corporate {
        CORP_DELIVERY_FLAG
    } else {
        HANGAR_FLAG
    };
    release_items_at(tx, contract, owner, station, flag, outcome)
}
fn release_items_at(
    tx: &Transaction<'_>,
    contract: i64,
    owner: i64,
    location: i64,
    flag: i64,
    outcome: &mut ContractOutcome,
) -> Result<()> {
    let items: Vec<(i64, i64)> = {
        let mut q = tx.prepare_cached("SELECT item_id,singleton FROM player_contract_items WHERE contract_id=?1 AND in_crate=1 AND parent_id IS NULL AND item_id IS NOT NULL")?;
        let rows = q.query_map([contract], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut receipt = MoveReceipt::default();
    for (item, singleton) in items {
        let held = read_held(tx, item)?;
        item_moves::hand_over(tx, item, owner)?;
        item_moves::set_stack(tx, item, location, held.quantity, flag, singleton)?;
        receipt
            .created
            .push(row_of(item, &held, owner, location, flag, held.quantity));
    }
    if !receipt.created.is_empty() {
        outcome.items.push((owner, receipt));
    }
    Ok(())
}
/// Requested goods go the other way: the accepting side gives them up from its hangar.
fn give_requested(
    tx: &Transaction<'_>,
    contract: i64,
    from: &Actor,
    to: i64,
    to_corporate: bool,
    station: i64,
    ship: i64,
    outcome: &mut ContractOutcome,
) -> Result<()> {
    let wanted: Vec<(i64, i64)> = {
        let mut q = tx.prepare_cached("SELECT type_id,quantity FROM player_contract_items WHERE contract_id=?1 AND in_crate=0")?;
        let rows = q.query_map([contract], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if wanted.is_empty() {
        return Ok(());
    }
    let owner = from.owner();
    let place = holding_location(tx, owner, station, from.for_corp)?;
    let to_flag = if to_corporate {
        CORP_DELIVERY_FLAG
    } else {
        HANGAR_FLAG
    };
    let (mut gone, mut arrived) = (MoveReceipt::default(), MoveReceipt::default());
    for (type_id, mut needed) in wanted {
        let stacks: Vec<(i64, i64)> = {
            let mut q = tx.prepare_cached("SELECT i.id,i.quantity FROM items i JOIN item_metadata m ON m.item_id=i.id
                 WHERE i.owner_id=?1 AND i.location_id=?2 AND i.type_id=?3 AND m.encoded_singleton=0 AND i.id<>?4 ORDER BY i.id")?;
            let rows = q.query_map(params![owner, place, type_id, ship], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (item, count) in stacks {
            if needed == 0 {
                break;
            }
            let held = read_held(tx, item)?;
            let taking = needed.min(count);
            if taking == count {
                item_moves::hand_over(tx, item, to)?;
                item_moves::set_stack(tx, item, station, count, to_flag, 0)?;
                gone.moved.push(RelocatedItem {
                    item: row_of(item, &held, to, station, to_flag, count),
                    from_location: place as u64,
                    from_flag: held.flag as u32,
                    from_owner: owner as u64,
                });
                arrived
                    .created
                    .push(row_of(item, &held, to, station, to_flag, count));
            } else {
                item_moves::set_stack(tx, item, place, count - taking, held.flag, 0)?;
                gone.resized.push((
                    row_of(item, &held, owner, place, held.flag, count - taking),
                    count as u64,
                ));
                let split = new_item(tx, type_id, to, station, to_flag, taking, 0)?;
                arrived
                    .created
                    .push(row_of(split, &held, to, station, to_flag, taking));
            }
            needed -= taking;
        }
        if needed > 0 {
            return Err(Error::Refused("ConReturnItemsMissingNonSingleton"));
        }
    }
    outcome.items.push((owner, gone));
    outcome.items.push((to, arrived));
    Ok(())
}
struct Contract {
    kind: i64,
    issuer: i64,
    issuer_corp: i64,
    for_corp: bool,
    private: bool,
    assignee: i64,
    acceptor: i64,
    issuer_key: i64,
    acceptor_key: Option<i64>,
    expired: i64,
    accepted: i64,
    days: i64,
    start_station: i64,
    end_station: i64,
    price: i64,
    reward: i64,
    collateral: i64,
    status: i64,
    deposit: i64,
    tax: i64,
    crate_id: Option<i64>,
}
impl Contract {
    fn issued_by(&self, who: &Actor) -> bool {
        self.issuer == who.character || (self.for_corp && who.represents(self.issuer_corp))
    }
    fn issuer_owner(&self) -> i64 {
        if self.for_corp {
            self.issuer_corp
        } else {
            self.issuer
        }
    }
    fn issuer_payer(&self) -> Payer {
        if self.for_corp {
            Payer::Division(self.issuer_corp, self.issuer_key)
        } else {
            Payer::Pilot(self.issuer)
        }
    }
    fn acceptor_payer(&self) -> Payer {
        match self.acceptor_key {
            Some(key) if crucysian_domain::ids::is_player_organisation(self.acceptor) => Payer::Division(self.acceptor, key),
            _ => Payer::Pilot(self.acceptor),
        }
    }
}
fn read_contract(tx: &Transaction<'_>, contract: i64) -> Result<Contract> {
    tx.prepare_cached("SELECT type,issuer_id,issuer_corp_id,for_corp,assignee_id,acceptor_id,issuer_wallet_key,acceptor_wallet_key,date_expired,date_accepted,num_days,start_station,end_station,price_minor,reward_minor,collateral_minor,status,deposit_minor,sales_tax_minor,crate_id,availability FROM player_contracts WHERE contract_id=?1")?.query_row([contract],
        |r| {
            Ok(Contract {
                kind: r.get(0)?,
                issuer: r.get(1)?,
                issuer_corp: r.get(2)?,
                for_corp: r.get::<_, i64>(3)? != 0,
                assignee: r.get(4)?,
                acceptor: r.get(5)?,
                issuer_key: r.get(6)?,
                acceptor_key: r.get(7)?,
                expired: r.get(8)?,
                accepted: r.get(9)?,
                days: r.get(10)?,
                start_station: r.get(11)?,
                end_station: r.get(12)?,
                price: r.get(13)?,
                reward: r.get(14)?,
                collateral: r.get(15)?,
                status: r.get(16)?,
                deposit: r.get(17)?,
                tax: r.get(18)?,
                crate_id: r.get(19)?,
                private: r.get::<_, i64>(20)? != 0,
            })
        },
    )
    .optional()?
    .ok_or(Error::Refused("ConContractNotFound"))
}
/// Once a bid is in escrow, neither side can withdraw the auction
/// (00178:2744-2751). Check in the same transaction as the status change.
fn require_no_bids(tx: &Transaction<'_>, contract: i64) -> Result<()> {
    let has_bid: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM player_contract_bids WHERE contract_id=?1)")?
        .query_row([contract], |r| r.get(0))?;
    if has_bid {
        return Err(Error::Refused("ConAuctionHasBids"));
    }
    Ok(())
}
fn set_status(tx: &Transaction<'_>, contract: i64, status: i64, now: i64) -> Result<()> {
    tx.prepare_cached("UPDATE player_contracts SET status=?2,date_completed=?3 WHERE contract_id=?1")?.execute(params![contract, status, now],
    )?;
    Ok(())
}
/// The deposit comes back less the sales tax once a contract has done its job. An item
/// exchange's tax was fixed with its price; an auction's is due on what it sold for.
fn settle_deposit(
    tx: &Transaction<'_>,
    id: i64,
    contract: &Contract,
    actor: i64,
    now: i64,
    outcome: &mut ContractOutcome,
) -> Result<()> {
    settle_deposit_taxed(tx, id, contract, contract.tax, actor, now, outcome)
}
/// An auction's sales tax is a share of its sale price, capped at what the buyout would
/// pay (the confirm page, 00178:1697-1704), so it is reckoned when it sells, with the
/// issuer's Accounting then.
fn settle_sold_auction(
    tx: &Transaction<'_>,
    id: i64,
    contract: &Contract,
    sold_minor: i64,
    actor: i64,
    now: i64,
    outcome: &mut ContractOutcome,
) -> Result<()> {
    // A private auction keeps the tax exemption shown at creation (00178:1676-1679).
    let tax = if contract.private {
        0
    } else {
        let accounting = corp::skill_level(tx, contract.issuer, SKILL_ACCOUNTING)?;
        sales_tax(TYPE_AUCTION, sold_minor / 100, accounting) * 100
    };
    // The row records the tax actually due, not the estimate made at creation.
    tx.prepare_cached("UPDATE player_contracts SET sales_tax_minor=?2 WHERE contract_id=?1")?.execute(params![id, tax],
    )?;
    settle_deposit_taxed(tx, id, contract, tax, actor, now, outcome)
}
fn settle_deposit_taxed(
    tx: &Transaction<'_>,
    id: i64,
    contract: &Contract,
    tax_minor: i64,
    actor: i64,
    now: i64,
    outcome: &mut ContractOutcome,
) -> Result<()> {
    pay(
        tx,
        Payer::Escrow,
        contract.issuer_payer(),
        REF_DEPOSIT_REFUND,
        contract.deposit,
        id,
        actor,
        now,
        outcome,
    )?;
    let balance: i64 = {
        let party = contract.issuer_payer().party(tx)?;
        tx.prepare_cached("SELECT balance FROM wallets WHERE id=?1")?.query_row([party.wallet],
            |r| r.get(0),
        )?
    };
    pay(
        tx,
        contract.issuer_payer(),
        Payer::Concord,
        REF_SALES_TAX,
        tax_minor.min(balance),
        id,
        actor,
        now,
        outcome,
    )
}
fn ship_of(tx: &Transaction<'_>, character: i64) -> Result<i64> {
    Ok(tx
        .prepare_cached("SELECT active_ship_id FROM character_runtime WHERE character_id=?1")?.query_row([character],
            |r| r.get(0),
        )
        .optional()?
        .flatten()
        .unwrap_or(0))
}
/// `CalcContractFees` (00355:56), in whole ISK as the client computes it.
fn fees(
    kind: i64,
    price: i64,
    reward: i64,
    minutes: i64,
    accounting: i64,
    broker: i64,
) -> (i64, i64, i64) {
    let base = price.max(reward) as f64;
    let days = (minutes as f64 / 1440.0) as i64 - 1;
    let multiplier = if kind == TYPE_COURIER { 0.1 } else { 1.0 };
    let tax = sales_tax(kind, price.max(reward), accounting);
    let broker_rate = (0.004 - broker as f64 * 0.0002) * multiplier;
    let broker_fee = (base * broker_rate)
        .max(10_000.0)
        .min(10_000_000.0 * (1.0 - broker as f64 * 0.05)) as i64;
    let broker_fee = (broker_fee as f64 * (1.0 + days as f64 * 0.05)) as i64;
    let minimum = if kind == TYPE_COURIER {
        10_000.0
    } else {
        100_000.0
    };
    let deposit = (base * 0.01 * multiplier).max(minimum).min(10_000_000.0) as i64;
    (tax, broker_fee, deposit)
}
/// `CalcContractFees`' sales tax (00355:65-70) in whole ISK. A courier pays none: its
/// confirm page reads '(None)' (00178:1705).
fn sales_tax(kind: i64, base: i64, accounting: i64) -> i64 {
    if kind == TYPE_COURIER {
        return 0;
    }
    let rate = 0.01 - accounting as f64 * 0.001;
    (base as f64 * rate)
        .max(10_000.0)
        .min(100_000_000.0 * (1.0 - accounting as f64 * 0.1)) as i64
}

impl Storage {
    fn contract_edit<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let out = work(&tx)?;
            tx.commit()?;
            Ok(out)
        })
    }
    pub fn create_contract(&self, new: NewContract) -> Result<ContractOutcome> {
        self.contract_edit(move |tx| {
            let who = actor(tx, new.character, new.for_corp)?;
            if new.price_minor<0 || new.reward_minor<0 || new.collateral_minor<0
                || ![1440,4320,10080,20160].contains(&new.expire_minutes)
                || (new.kind==TYPE_COURIER && !(1..=365).contains(&new.duration_days))
                || new.title.encode_utf16().count()>50 || new.description.encode_utf16().count()>4000 {
                return Err(Error::Invalid("contract terms outside target bounds"));
            }
            // The client's own open-contract limits by skill level.
            const PERSONAL: [i64;6]=[1,5,9,13,17,21];
            const CORPORATE: [i64;6]=[10,20,30,40,50,60];
            let level=corp::skill_level(tx,new.character,if new.for_corp {25233} else {25235})?.clamp(0,5) as usize;
            let (total, external):(i64,i64)=if new.for_corp {
                tx.query_row(queries::COUNT_ISSUED_CORP,params![who.corporation,who.corporation],|r|Ok((r.get(0)?,r.get(1)?)))?
            } else {
                tx.query_row(queries::COUNT_ISSUED,params![new.character,who.corporation],|r|Ok((r.get(0)?,r.get(1)?)))?
            };
            let inside=new.private && (new.assignee==who.corporation || tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM current_corporation_memberships m JOIN player_corporations p ON p.corporation_id=m.corporation_id AND p.deleted=0 WHERE m.character_id=?1 AND m.corporation_id=?2)")?.query_row(params![new.assignee,who.corporation],|r|r.get::<_,bool>(0))?);
            let maximum=if inside {500} else if new.for_corp {CORPORATE[level]} else {PERSONAL[level]};
            if (if inside {total} else {external})>=maximum {
                return Err(Error::ContractLimit {maximum,internal:inside});
            }

            let (system, constellation, region) = station_place(tx, new.start_station)?;
            if !matches!(new.kind, TYPE_ITEM_EXCHANGE | TYPE_AUCTION | TYPE_COURIER) {
                return Err(Error::Refused("ConIllegalType"));
            }
            // Only a courier names a drop-off. Every other contract ends where it starts:
            // the search list reads the end system's name for every contract (00896:1370),
            // and a location the client cannot prime is a KeyError (00808:852). Which
            // location TQ stored is our reading; the start is the only one there is.
            let (end_station, end_system, end_region) = if new.kind == TYPE_COURIER {
                if new.end_station <= 0 {
                    return Err(Error::Refused("ConDropOffNotFound"));
                }
                let (system, _, region) = station_place(tx, new.end_station).map_err(|_| Error::Refused("ConDropOffNotFound"))?;
                (new.end_station, system, region)
            } else {
                (new.start_station, system, region)
            };
            if new.kind == TYPE_COURIER && new.end_station == new.start_station {
                return Err(Error::Refused("ConDestinationSame"));
            }
            if new.kind != TYPE_ITEM_EXCHANGE && new.items.is_empty() {
                return Err(Error::Refused("ConNoItems"));
            }
            if new.items.len() + new.requested.len() > MAX_ITEMS {
                return Err(Error::Refused("ConTooManyItems"));
            }
            if new.private && new.assignee == new.character {
                return Err(Error::Refused("ConContractSameIssuerAndAcceptor"));
            }
            let accounting = corp::skill_level(tx, new.character, SKILL_ACCOUNTING)?;
            let broker = corp::skill_level(tx, new.character, SKILL_BROKER_RELATIONS)?;
            // A private contract pays the minimum broker's fee, no sales tax and no deposit,
            // whatever its value (00178:1676).
            let (tax, broker_fee, deposit) = if new.private {
                (0, PRIVATE_BROKERS_FEE, 0)
            } else {
                fees(new.kind, new.price_minor / 100, new.reward_minor / 100, new.expire_minutes, accounting, broker)
            };
            let (tax, broker_fee, deposit) = (tax * 100, broker_fee * 100, deposit * 100);
            tx.prepare_cached("INSERT INTO player_contracts(type,issuer_id,issuer_corp_id,for_corp,availability,assignee_id,issuer_wallet_key,date_issued,date_expired,num_days,start_station,start_system,start_constellation,start_region,end_station,end_system,end_region,price_minor,reward_minor,collateral_minor,title,description,status,volume,deposit_minor,sales_tax_minor)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,0,0,?23,?24)")?.execute(params![new.kind, new.character, who.corporation, i64::from(new.for_corp), i64::from(new.private), new.assignee, who.key, new.now, new.now + new.expire_minutes * 600_000_000, new.duration_days, new.start_station, system, constellation, region, end_station, end_system, end_region, new.price_minor, new.reward_minor, new.collateral_minor, new.title, new.description, deposit, tax],
            )?;
            let contract = tx.last_insert_rowid();
            let mut outcome = ContractOutcome { contract, issuer: who.owner(), ..Default::default() };
            let owner = who.owner();
            let place = holding_location(tx, owner, new.start_station, new.for_corp)?;
            let ship = ship_of(tx, new.character)?;
            let mut line = 0;
            let mut volume = 0.0;
            let mut receipt = MoveReceipt::default();
            let now = u64::try_from(new.now).map_err(|_| Error::Invalid("invalid contract time"))?;
            for (item, quantity) in &new.items {
                volume += into_custody(tx, contract, &mut line, *item, *quantity, owner, place, new.flag, ship, now, &mut receipt)?;
            }
            if !receipt.moved.is_empty() || !receipt.resized.is_empty() {
                outcome.items.push((owner, receipt));
            }
            for (type_id, quantity) in &new.requested {
                if *quantity<=0 || !tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM static_cache_600004 WHERE typeID=?1)")?.query_row([type_id],|r|r.get::<_,bool>(0))? {
                    return Err(Error::Invalid("invalid requested contract item"));
                }
                tx.prepare_cached("INSERT INTO player_contract_items(contract_id,line,type_id,quantity,in_crate) VALUES(?1,?2,?3,?4,0)")?.execute(params![contract, line, type_id, quantity],
                )?;
                line += 1;
            }
            tx.prepare_cached("UPDATE player_contracts SET volume=?2 WHERE contract_id=?1")?.execute(params![contract, volume])?;
            let me = who.payer();
            pay(tx, me, Payer::Concord, REF_BROKERS_FEE, broker_fee, contract, new.character, new.now, &mut outcome)?;
            pay(tx, me, Payer::Escrow, REF_DEPOSIT, deposit, contract, new.character, new.now, &mut outcome)?;
            pay(tx, me, Payer::Escrow, REF_REWARD_ADDED, new.reward_minor, contract, new.character, new.now, &mut outcome)?;
            if new.private && new.assignee > 0 {
                outcome.notices.push(("OnContractAssigned", new.assignee));
            }
            Ok(outcome)
        })
    }
    pub fn accept_contract(
        &self,
        character: i64,
        contract: i64,
        for_corp: bool,
        now: i64,
    ) -> Result<ContractOutcome> {
        self.contract_edit(move |tx| {
            let found = read_contract(tx, contract)?;
            let who = actor(tx, character, for_corp)?;
            if found.status != STATUS_OUTSTANDING {
                return Err(Error::Refused("ConContractNotOutstanding"));
            }
            if now >= found.expired {
                return Err(Error::Refused("ConContractExpired"));
            }
            if found.issuer == character && !for_corp {
                return Err(Error::Refused("ConContractSameIssuerAndAcceptor"));
            }
            if found.assignee > 0 && ![character, who.corporation].contains(&found.assignee) {
                let alliance: Option<i64> = tx.prepare_cached("SELECT alliance_id FROM corporation_affiliations WHERE corporation_id=?1")?.query_row([who.corporation], |r| r.get(0)).optional()?.flatten();
                if alliance != Some(found.assignee) {
                    return Err(Error::Refused("ConNotYourContract"));
                }
            }
            let mut outcome = ContractOutcome { contract, issuer: found.issuer, acceptor: who.owner(), ..Default::default() };
            let owner = who.owner();
            tx.prepare_cached("UPDATE player_contracts SET acceptor_id=?2,acceptor_wallet_key=?3,date_accepted=?4 WHERE contract_id=?1")?.execute(params![contract, owner, for_corp.then_some(who.key), now],
            )?;
            let acceptor = who.payer();
            match found.kind {
                TYPE_ITEM_EXCHANGE => {
                    pay(tx, acceptor, found.issuer_payer(), REF_PRICE, found.price, contract, character, now, &mut outcome)?;
                    pay(tx, Payer::Escrow, acceptor, REF_REWARD, found.reward, contract, character, now, &mut outcome)?;
                    let ship = ship_of(tx, character)?;
                    give_requested(tx, contract, &who, found.issuer_owner(), found.for_corp, found.start_station, ship, &mut outcome)?;
                    release_items(tx, contract, owner, found.start_station, for_corp, &mut outcome)?;
                    settle_deposit(tx, contract, &found, character, now, &mut outcome)?;
                    set_status(tx, contract, STATUS_FINISHED, now)?;
                }
                TYPE_COURIER => {
                    pay(tx, acceptor, Payer::Escrow, REF_COLLATERAL, found.collateral, contract, character, now, &mut outcome)?;
                    // The acceptor carries one sealed crate that stands for the shipment.
                    let flag = if for_corp { CORP_DELIVERY_FLAG } else { HANGAR_FLAG };
                    let crate_id = new_item(tx, CRATE_TYPE, owner, found.start_station, flag, 1, 1)?;
                    tx.prepare_cached("UPDATE player_contracts SET status=?2,crate_id=?3 WHERE contract_id=?1")?.execute(params![contract, STATUS_IN_PROGRESS, crate_id])?;
                    let held = read_held(tx, crate_id)?;
                    let mut receipt = MoveReceipt::default();
                    receipt.created.push(row_of(crate_id, &held, owner, found.start_station, flag, 1));
                    outcome.items.push((owner, receipt));
                }
                _ => return Err(Error::Refused("ConIllegalType")),
            }
            outcome.notices.push(("OnContractAccepted", found.issuer));
            Ok(outcome)
        })
    }
    /// Answers the contract row's data through a following read.
    pub fn delete_contract(
        &self,
        character: i64,
        contract: i64,
        now: i64,
    ) -> Result<ContractOutcome> {
        self.contract_edit(move |tx| {
            let found = read_contract(tx, contract)?;
            let who = actor(tx, character, found.for_corp)?;
            if found.issuer_owner() != who.owner() {
                return Err(Error::Refused("ConNotYourContract"));
            }
            if !matches!(found.status, STATUS_OUTSTANDING | STATUS_REJECTED) {
                return Err(Error::Refused("ConContractNotOutstanding"));
            }
            require_no_bids(tx, contract)?;
            let mut outcome = ContractOutcome {
                contract,
                issuer: found.issuer,
                ..Default::default()
            };
            release_items(
                tx,
                contract,
                found.issuer_owner(),
                found.start_station,
                found.for_corp,
                &mut outcome,
            )?;
            pay(
                tx,
                Payer::Escrow,
                found.issuer_payer(),
                REF_REWARD_REFUND,
                found.reward,
                contract,
                character,
                now,
                &mut outcome,
            )?;
            pay(
                tx,
                Payer::Escrow,
                found.issuer_payer(),
                REF_DEPOSIT_REFUND,
                found.deposit,
                contract,
                character,
                now,
                &mut outcome,
            )?;
            set_status(tx, contract, STATUS_DELETED, now)?;
            Ok(outcome)
        })
    }
    pub fn complete_contract(
        &self,
        character: i64,
        contract: i64,
        status: i64,
        now: i64,
    ) -> Result<ContractOutcome> {
        self.contract_edit(move |tx| {
            let found = read_contract(tx, contract)?;
            let who = actor(tx, character, false)?;
            let mut outcome = ContractOutcome { contract, issuer: found.issuer, acceptor: found.acceptor, ..Default::default() };
            match status {
                STATUS_REJECTED => {
                    if found.status != STATUS_OUTSTANDING || !who.represents(found.assignee) {
                        return Err(Error::Refused("ConNotYourContract"));
                    }
                    if found.kind == TYPE_AUCTION {
                        require_no_bids(tx, contract)?;
                    }
                    set_status(tx, contract, STATUS_REJECTED, now)?;
                    outcome.notices.push(("OnContractRejected", found.issuer));
                }
                STATUS_FINISHED => {
                    if found.status != STATUS_IN_PROGRESS || found.kind != TYPE_COURIER {
                        return Err(Error::Refused("ConContractNotInProgress"));
                    }
                    if !who.represents(found.acceptor) {
                        return Err(Error::Refused("ConNotYourContract"));
                    }
                    let crate_id = found.crate_id.ok_or(Error::Refused("ConCrateNotFound"))?;
                    let held = read_held(tx, crate_id).map_err(|_| Error::Refused("ConCrateNotFound"))?;
                    let in_office: bool = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM station_office_leases WHERE office_id=?1 AND station_id=?2)")?.query_row(params![held.location, found.end_station],
                        |r| r.get(0),
                    )?;
                    if held.location != found.end_station && !in_office {
                        return Err(Error::Refused("ConCrateNotFound"));
                    }
                    let mut gone = MoveReceipt::default();
                    item_moves::set_stack(tx, crate_id, RETIRED_LOCATION, 1, 0, 1)?;
                    gone.moved.push(RelocatedItem {
                        item: row_of(crate_id, &held, held.owner, RETIRED_LOCATION, 0, 1),
                        from_location: held.location as u64,
                        from_flag: held.flag as u32,
                        from_owner: held.owner as u64,
                    });
                    outcome.items.push((held.owner, gone));
                    release_items(tx, contract, found.issuer_owner(), found.end_station, found.for_corp, &mut outcome)?;
                    let acceptor = found.acceptor_payer();
                    pay(tx, Payer::Escrow, acceptor, REF_REWARD, found.reward, contract, character, now, &mut outcome)?;
                    pay(tx, Payer::Escrow, acceptor, REF_COLLATERAL_REFUND, found.collateral, contract, character, now, &mut outcome)?;
                    settle_deposit(tx, contract, &found, character, now, &mut outcome)?;
                    set_status(tx, contract, STATUS_FINISHED, now)?;
                    outcome.notices.push(("OnContractCompleted", found.issuer));
                }
                STATUS_FAILED => {
                    if found.status != STATUS_IN_PROGRESS || found.kind != TYPE_COURIER {
                        return Err(Error::Refused("ConContractNotInProgress"));
                    }
                    let overdue = now > found.accepted + DAY * found.days;
                    let acceptor_side = who.represents(found.acceptor);
                    if !(acceptor_side || (overdue && found.issued_by(&who))) {
                        return Err(Error::Refused("ConNotYourContract"));
                    }
                    // The courier forfeits the collateral and keeps the goods.
                    pay(tx, Payer::Escrow, found.issuer_payer(), REF_COLLATERAL_PAYOUT, found.collateral, contract, character, now, &mut outcome)?;
                    pay(tx, Payer::Escrow, found.issuer_payer(), REF_REWARD_REFUND, found.reward, contract, character, now, &mut outcome)?;
                    pay(tx, Payer::Escrow, found.issuer_payer(), REF_DEPOSIT_REFUND, found.deposit, contract, character, now, &mut outcome)?;
                    if let Some(crate_id) = found.crate_id
                        && let Some(held) = find_held(tx, crate_id)?
                    {
                        let mut gone = MoveReceipt::default();
                        item_moves::set_stack(tx, crate_id, RETIRED_LOCATION, 1, 0, 1)?;
                        gone.moved.push(RelocatedItem {
                            item: row_of(crate_id, &held, held.owner, RETIRED_LOCATION, 0, 1),
                            from_location: held.location as u64,
                            from_flag: held.flag as u32,
                            from_owner: held.owner as u64,
                        });
                        outcome.items.push((held.owner, gone));
                        release_items_at(tx, contract, found.acceptor, held.location, held.flag, &mut outcome)?;
                    }
                    set_status(tx, contract, STATUS_FAILED, now)?;
                    outcome.notices.push(("OnContractFailed", if acceptor_side { found.issuer } else { found.acceptor }));
                }
                _ => return Err(Error::Invalid("contract completion status")),
            }
            Ok(outcome)
        })
    }
    /// A bid, or a buyout when it meets the contract's buyout price. Answers `Err` with
    /// the minimum it would take when it is too low.
    pub fn place_bid(
        &self,
        character: i64,
        contract: i64,
        bid_minor: i64,
        for_corp: bool,
        now: i64,
    ) -> Result<std::result::Result<ContractOutcome, i64>> {
        self.contract_edit(move |tx| {
            let found = read_contract(tx, contract)?;
            let who = actor(tx, character, for_corp)?;
            if found.kind != TYPE_AUCTION || found.status != STATUS_OUTSTANDING {
                return Err(Error::Refused("ConContractNotOutstanding"));
            }
            if now >= found.expired {
                return Err(Error::Refused("ConContractExpired"));
            }
            if found.issuer == character {
                return Err(Error::Refused("ConContractSameIssuerAndAcceptor"));
            }
            let high: Option<(i64, i64, Option<i64>)> = tx
                .prepare_cached("SELECT bidder_id,amount_minor,wallet_key FROM player_contract_bids WHERE contract_id=?1 ORDER BY amount_minor DESC LIMIT 1")?.query_row([contract],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            // The 360229 bid form uses 10% of the opening price in whole ISK,
            // with a minimum increment of 1,000 ISK (00178:479-489).
            let increment = (found.price / 1_000 * 100).max(100_000);
            let mut next_bid = high.map_or(0, |(_, amount, _)| amount).saturating_add(increment);
            if found.collateral > 0 {
                next_bid = next_bid.min(found.collateral);
            }
            let floor = found.price.max(next_bid);
            let buyout = found.collateral > 0 && bid_minor >= found.collateral;
            let bid_minor = if buyout { found.collateral } else { bid_minor };
            if bid_minor < floor {
                return Ok(Err(floor));
            }
            let mut outcome = ContractOutcome { contract, issuer: found.issuer, acceptor: who.owner(), ..Default::default() };
            let reference = if for_corp { REF_AUCTION_BID_CORP } else { REF_CONTRACT_BID };
            pay(tx, who.payer(), Payer::Escrow, reference, bid_minor, contract, character, now, &mut outcome)?;
            if let Some((bidder, amount, key)) = high {
                let refund = match key {
                    Some(key) if crucysian_domain::ids::is_player_organisation(bidder) => Payer::Division(bidder, key),
                    _ => Payer::Pilot(bidder),
                };
                pay(tx, Payer::Escrow, refund, REF_BID_REFUND, amount, contract, character, now, &mut outcome)?;
                // Raising your own bid outbids nobody.
                if bidder != who.owner() {
                    outcome.notices.push(("OnContractOutbid", bidder));
                }
            }
            tx.prepare_cached("INSERT INTO player_contract_bids(contract_id,bidder_id,bidder_character,wallet_key,amount_minor,placed_filetime) VALUES(?1,?2,?3,?4,?5,?6)")?.execute(params![contract, who.owner(), character, for_corp.then_some(who.key), bid_minor, now],
            )?;
            if buyout {
                tx.prepare_cached("UPDATE player_contracts SET acceptor_id=?2,date_accepted=?3 WHERE contract_id=?1")?.execute(params![contract, who.owner(), now])?;
                pay(tx, Payer::Escrow, found.issuer_payer(), REF_AUCTION_SOLD, bid_minor, contract, character, now, &mut outcome)?;
                release_items(tx, contract, who.owner(), found.start_station, for_corp, &mut outcome)?;
                settle_sold_auction(tx, contract, &found, bid_minor, character, now, &mut outcome)?;
                set_status(tx, contract, STATUS_FINISHED, now)?;
                outcome.notices.push(("OnContractBuyout", found.issuer));
            }
            Ok(Ok(outcome))
        })
    }
    /// Each side of a finished auction collects in its own time.
    pub fn finish_auction(
        &self,
        character: i64,
        contract: i64,
        is_issuer: bool,
        now: i64,
    ) -> Result<ContractOutcome> {
        self.contract_edit(move |tx| {
            let found = read_contract(tx, contract)?;
            let who = actor(tx, character, false)?;
            if found.kind != TYPE_AUCTION || now < found.expired {
                return Err(Error::Refused("ConContractNotOutstanding"));
            }
            let high: Option<(i64, i64)> = tx
                .prepare_cached("SELECT bidder_id,amount_minor FROM player_contract_bids WHERE contract_id=?1 ORDER BY amount_minor DESC LIMIT 1")?.query_row([contract],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((winner, amount)) = high else {
                return Err(Error::Refused("ConNoItems"));
            };
            let mut outcome = ContractOutcome { contract, issuer: found.issuer, acceptor: winner, ..Default::default() };
            let next = if is_issuer {
                if !found.issued_by(&who) {
                    return Err(Error::Refused("ConNotYourContract"));
                }
                match found.status {
                    STATUS_OUTSTANDING => STATUS_FINISHED_ISSUER,
                    STATUS_FINISHED_CONTRACTOR => STATUS_FINISHED,
                    _ => return Err(Error::Refused("ConAuctionAlreadyClaimed")),
                }
            } else {
                if !who.represents(winner) {
                    return Err(Error::Refused("ConNotYourContract"));
                }
                match found.status {
                    STATUS_OUTSTANDING => STATUS_FINISHED_CONTRACTOR,
                    STATUS_FINISHED_ISSUER => STATUS_FINISHED,
                    _ => return Err(Error::Refused("ConAuctionAlreadyClaimed")),
                }
            };
            if is_issuer {
                pay(tx, Payer::Escrow, found.issuer_payer(), REF_AUCTION_SOLD, amount, contract, character, now, &mut outcome)?;
                settle_sold_auction(tx, contract, &found, amount, character, now, &mut outcome)?;
            } else {
                tx.prepare_cached("UPDATE player_contracts SET acceptor_id=?2 WHERE contract_id=?1")?.execute(params![contract, winner])?;
                release_items(tx, contract, winner, found.start_station, crucysian_domain::ids::is_player_organisation(winner), &mut outcome)?;
            }
            set_status(tx, contract, next, now)?;
            Ok(outcome)
        })
    }
    pub fn dismiss_contract(&self, contract: i64, owner: i64) -> Result<()> {
        self.contract_edit(move |tx| {
            tx.prepare_cached("INSERT OR IGNORE INTO player_contract_dismissed VALUES(?1,?2)")?.execute(params![contract, owner],
            )?;
            Ok(())
        })
    }
    /// Split part of a stack the contract wizard shows into a stack of its own.
    pub fn split_for_contract(
        &self,
        character: i64,
        station: i64,
        item: i64,
        quantity: i64,
        for_corp: bool,
        flag: i64,
    ) -> Result<(i64, MoveReceipt)> {
        self.contract_edit(move |tx| {
            let who = actor(tx, character, for_corp)?;
            let owner = who.owner();
            let place = holding_location(tx, owner, station, for_corp)?;
            let held = read_held(tx, item)?;
            if held.owner != owner
                || held.location != place
                || held.flag != flag
                || held.singleton != 0
            {
                return Err(Error::Refused("ConSplitStackIllegalQty"));
            }
            if quantity <= 0 || quantity >= held.quantity {
                return Err(Error::Refused("ConSplitStackIllegalQty"));
            }
            let remaining = held.quantity - quantity;
            item_moves::set_stack(tx, item, place, remaining, flag, 0)?;
            let split = new_item(tx, held.type_id, owner, place, flag, quantity, 0)?;
            let mut receipt = MoveReceipt::default();
            receipt.resized.push((
                row_of(item, &held, owner, place, flag, remaining),
                held.quantity as u64,
            ));
            receipt
                .created
                .push(row_of(split, &held, owner, place, flag, quantity));
            Ok((owner, receipt))
        })
    }
    /// A statement built from the request's own filters, on the reader pool.
    pub fn contract_page(
        &self,
        statement: String,
        values: Vec<Value>,
    ) -> Result<(corp::Rows, corp::Rows, corp::Rows)> {
        self.read(move |conn| {
            let tx=conn.transaction()?;
            let read=|sql:&str, params:Vec<Value>| -> Result<corp::Rows> {
                let mut q=tx.prepare(sql)?; let width=q.column_count();
                let mut rows=q.query(params_from_iter(params))?; let mut out=Vec::new();
                while let Some(r)=rows.next()? { out.push((0..width).map(|i|r.get(i)).collect::<rusqlite::Result<_>>()?); }
                Ok(out)
            };
            let found=read(&statement,values)?;
            if found.len()>100 { return Err(Error::Invalid("contract page bounds")); }
            let ids:Vec<i64>=found.iter().map(|r|match r[0] {Value::Integer(id)=>Ok(id),_=>Err(Error::Integrity("contract identity".into()))}).collect::<Result<_>>()?;
            let (items,bids)=if ids.is_empty() {(Vec::new(),Vec::new())} else {
                let placeholders=std::iter::repeat_n("?",ids.len()).collect::<Vec<_>>().join(",");
                let values=ids.iter().copied().map(Value::Integer).collect::<Vec<_>>();
                (read(&format!("SELECT contract_id,item_id,type_id,quantity,in_crate,parent_id,flag_id,CASE WHEN singleton=2 THEN 1 ELSE 0 END,NULL,NULL,NULL,NULL FROM player_contract_items WHERE contract_id IN({placeholders}) ORDER BY contract_id,line"),values.clone())?,
                 read(&format!("SELECT contract_id,amount_minor/100.0,bidder_id FROM player_contract_bids WHERE contract_id IN({placeholders}) ORDER BY contract_id,amount_minor DESC"),values)?)
            };
            tx.commit()?; Ok((found,items,bids))
        })
    }
    pub fn read_built(&self, sql: String, values: Vec<Value>) -> Result<Vec<Vec<Value>>> {
        self.read(move |conn| {
            let mut statement = conn.prepare(&sql)?;
            let width = statement.column_count();
            let mut rows = statement.query(params_from_iter(values))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(
                    (0..width)
                        .map(|i| row.get::<_, Value>(i))
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                );
            }
            Ok(out)
        })
    }
    /// What a member may list for a contract: stacks at this station, in the place the
    /// flag names.
    pub fn contract_candidates(
        &self,
        character: i64,
        location: i64,
        for_corp: bool,
    ) -> Result<Vec<InventoryItem>> {
        self.read(move |conn| {
            let tx = conn.transaction()?;
            let who = actor(&tx, character, for_corp)?;
            let place = if crucysian_domain::ids::is_station(location) {
                holding_location(&tx, who.owner(), location, for_corp)?
            } else {
                location
            };
            let (items, _) = super::inventory::read_location(&tx, who.owner(), place, 0, 200_000)?;
            tx.commit()?;
            Ok(items)
        })
    }
}

/// One statement per read. Column order matches the server's wire column lists.
pub mod queries {
    /// Every contract list selects these, in the order of the wire's ContractRow.
    pub const CONTRACT_FIELDS: &str = "contract_id,type,issuer_id,issuer_corp_id,for_corp,availability,assignee_id,acceptor_id,issuer_wallet_key,acceptor_wallet_key,date_issued,date_expired,date_accepted,date_completed,num_days,start_station,start_system,start_region,end_station,end_system,end_region,price_minor/100.0,reward_minor/100.0,collateral_minor/100.0,title,status,volume";
    pub const CONTRACT_ONE: &str = "SELECT contract_id,type,issuer_id,issuer_corp_id,for_corp,availability,assignee_id,acceptor_id,issuer_wallet_key,acceptor_wallet_key,date_issued,date_expired,date_accepted,date_completed,num_days,start_station,start_system,start_region,end_station,end_system,end_region,price_minor/100.0,reward_minor/100.0,collateral_minor/100.0,title,status,volume FROM player_contracts WHERE contract_id=?1";
    pub const CONTRACT_ITEMS: &str = "SELECT item_id,type_id,quantity,in_crate,parent_id,flag_id,CASE WHEN singleton=2 THEN 1 ELSE 0 END,NULL,NULL,NULL,NULL FROM player_contract_items WHERE contract_id=?1 ORDER BY line";
    pub const CONTRACT_BIDS: &str = "SELECT amount_minor/100.0,bidder_id FROM player_contract_bids WHERE contract_id=?1 ORDER BY amount_minor DESC";
    pub const ASSIGNED_TO: &str = "SELECT contract_id,issuer_id FROM player_contracts WHERE status=0 AND assignee_id IN (?1,?2) AND date_expired>?3";
    pub const NEEDS_ATTENTION: &str = "SELECT c.contract_id,c.for_corp FROM player_contracts c
        WHERE c.issuer_id=?1 AND ((c.status=0 AND c.date_expired<=?2) OR c.status=6
            OR (c.status=1 AND ?2>c.date_accepted+c.num_days*864000000000))
        AND NOT EXISTS(SELECT 1 FROM player_contract_dismissed d WHERE d.contract_id=c.contract_id
            AND d.owner_id=CASE WHEN c.for_corp THEN c.issuer_corp_id ELSE c.issuer_id END)";
    pub const IN_PROGRESS: &str = "SELECT contract_id,start_station,end_station,date_accepted+num_days*864000000000 FROM player_contracts WHERE status=1 AND type=3 AND acceptor_id=?1";
    pub const OUTSTANDING_FOR: &str = "SELECT issuer_id,issuer_corp_id,assignee_id,type FROM player_contracts WHERE status=0 AND assignee_id IN (?1,?2) AND date_expired>?3";
    // Both UI counts and creation use the same outstanding/internal classification.
    // ?1 is issuer; ?2 is its current corporation in both queries.
    macro_rules! issued_counts {
        ($issuer:literal) => { concat!(
            "SELECT COUNT(*),COALESCE(SUM(CASE WHEN c.availability<>0 AND (c.assignee_id=?2 OR EXISTS(SELECT 1 FROM current_corporation_memberships m JOIN player_corporations p ON p.corporation_id=m.corporation_id AND p.deleted=0 WHERE m.character_id=c.assignee_id AND m.corporation_id=?2)) THEN 0 ELSE 1 END),0) FROM player_contracts c WHERE c.status=0 AND ",
            $issuer
        ) };
    }
    pub const COUNT_ISSUED: &str = issued_counts!("c.issuer_id=?1 AND c.for_corp=0");
    pub const COUNT_ISSUED_CORP: &str = issued_counts!("c.issuer_corp_id=?1 AND c.for_corp=1");
    pub const COUNT_BIDDING: &str = "SELECT COUNT(DISTINCT b.contract_id) FROM player_contract_bids b JOIN player_contracts c ON c.contract_id=b.contract_id WHERE b.bidder_id=?1 AND c.status=0";
    pub const COUNT_IN_PROGRESS: &str =
        "SELECT COUNT(*) FROM player_contracts WHERE status=1 AND acceptor_id=?1";
    pub const COURIER_FOR_CRATE: &str =
        "SELECT contract_id FROM player_contracts WHERE crate_id=?1";
}

#[cfg(test)]
#[path = "contract_settlement_tests.rs"]
mod settlement_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fees_follow_the_clients_own_arithmetic() {
        // No skills, a day's life, a ten million ISK exchange: every floor and rate shows.
        assert_eq!(
            fees(TYPE_ITEM_EXCHANGE, 10_000_000, 0, 1440, 0, 0),
            (100_000, 40_000, 100_000)
        );
        // A courier's base rates are a tenth, and the deposit floor drops with them; it pays
        // no sales tax (its confirm page reads '(None)', 00178:1705).
        assert_eq!(
            fees(TYPE_COURIER, 0, 100_000, 1440, 0, 0),
            (0, 10_000, 10_000)
        );
        // An auction sold for 3,000,000 by a pilot with Accounting V pays 0.5%, above the
        // 10,000 floor (the B8952456 retest's buyout).
        assert_eq!(sales_tax(TYPE_AUCTION, 3_000_000, 5), 15_000);
        assert_eq!(sales_tax(TYPE_ITEM_EXCHANGE, 1_000_000, 5), 10_000);
        // Longer lives cost a twentieth more in broker's fee per extra day.
        assert_eq!(
            fees(TYPE_ITEM_EXCHANGE, 10_000_000, 0, 4320, 0, 0).1,
            44_000
        );
    }
}

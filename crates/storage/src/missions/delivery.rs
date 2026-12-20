//! Distribution cargo is ordinary inventory. The parcel table only records
//! which assignment issued a particular stack, including split descendants.
//! No reward depends on a client-supplied item ID, volume or location.
use super::{
    Agent, CharacterStateSnapshot, Error, Mission, Result, Transaction, characters, id, params,
};
use crate::{Item, inventory::InventoryItem, inventory_trash::retire_consumed_item};
use crucysian_domain::flags::{CARGO, HANGAR};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub station: u32,
    pub system: u32,
    pub type_id: u32,
    pub quantity: u32,
    pub singleton: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cargo {
    pub aboard: u32,
    pub unloaded: u32,
    pub docked_at_destination: bool,
}
impl Cargo {
    pub fn at_destination(self) -> u32 {
        self.unloaded
            + if self.docked_at_destination {
                self.aboard
            } else {
                0
            }
    }
}

#[derive(Debug)]
pub struct FreightChange {
    pub item: InventoryItem,
    pub previous: Option<(i64, i64)>,
}

pub(super) fn validate(tx: &Transaction<'_>, agent: Agent, d: Delivery) -> Result<()> {
    if d.station == agent.station
        || !(1..=64).contains(&d.quantity)
        || (d.singleton && d.quantity != 1)
    {
        return Err(Error::Invalid("invalid courier shipment"));
    }
    // Mission goods only. Trade requests and freely marketable commodities
    // need a separate sourcing/collateral contract before they can be issued.
    let ok=tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM static_cache_600004 t
        JOIN static_cache_600002 g USING(groupID) WHERE t.typeID=?1 AND g.categoryID=17
        AND t.marketGroupID IS NULL AND t.volume>0 AND t.volume*?2<=8000)
        AND EXISTS(SELECT 1 FROM static_npcStations WHERE stationID=?3 AND solarSystemID=?4 AND isConquerable=0)")?
        .query_row(params![d.type_id,d.quantity,d.station,d.system],|r|r.get::<_,bool>(0))?;
    if !ok {
        return Err(Error::Invalid("unavailable courier goods or station"));
    }
    Ok(())
}

pub(super) fn issue(tx: &Transaction<'_>, m: Mission, d: Delivery) -> Result<FreightChange> {
    let item = characters::allocate_skill_item(tx, &characters::StaticIdCheck::load(tx)?)?;
    tx.prepare_cached("INSERT INTO items VALUES(?1,?2,?3,?4,?5)")?
        .execute(params![
            item,
            d.type_id,
            id(m.pilot)?,
            m.agent.station,
            d.quantity
        ])?;
    tx.prepare_cached("INSERT INTO item_metadata VALUES(?1,?2,?3)")?
        .execute(params![item, HANGAR, d.singleton])?;
    tx.prepare_cached("INSERT INTO item_custom_names VALUES(?1,NULL)")?
        .execute([item])?;
    tx.prepare_cached("INSERT INTO courier_parcels VALUES(?1,?2)")?
        .execute([item, m.id])?;
    Ok(FreightChange {
        item: InventoryItem {
            item: Item {
                id: item as u64,
                type_id: d.type_id.into(),
                owner_id: m.pilot,
                location_id: m.agent.station.into(),
                quantity: d.quantity.into(),
            },
            flag_id: HANGAR,
            encoded_singleton: u64::from(d.singleton),
        },
        previous: None,
    })
}

struct Part {
    item: u64,
    location: i64,
    flag: i64,
    quantity: u32,
}

fn inspect(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    m: Mission,
    d: Delivery,
) -> Result<(Cargo, Vec<Part>)> {
    let mut cargo = Cargo {
        docked_at_destination: profile.station_id == Some(d.station.into())
            && profile.solar_system_id == u64::from(d.system),
        ..Default::default()
    };
    // Drive the read by the assignment (at most 64 issued units). SQLite
    // otherwise prefers the pilot's entire inventory, including old items.
    let mut query = tx.prepare_cached(
        "SELECT i.id,i.location_id,meta.flag_id,i.quantity
        FROM courier_parcels p INDEXED BY parcels_by_assignment
        CROSS JOIN items i ON i.id=p.item_id
        CROSS JOIN item_metadata meta ON meta.item_id=p.item_id
        WHERE p.assignment=?1 AND i.owner_id=?2 AND i.type_id=?3 AND meta.encoded_singleton=?4
        AND ((i.location_id=?5 AND meta.flag_id=?6) OR (i.location_id=?7 AND meta.flag_id=?8))
        AND NOT EXISTS(SELECT 1 FROM inventory_item_tombstones t WHERE t.item_id=i.id)
        AND NOT EXISTS(SELECT 1 FROM item_destructions t WHERE t.item_id=i.id)
        AND NOT EXISTS(SELECT 1 FROM items child WHERE child.location_id=i.id)
        ORDER BY p.item_id LIMIT 65",
    )?;
    let rows = query.query_map(
        params![
            m.id,
            id(profile.character_id)?,
            d.type_id,
            d.singleton,
            id(profile.ship_item_id)?,
            CARGO,
            d.station,
            HANGAR
        ],
        |r| {
            Ok(Part {
                item: r.get::<_, i64>(0)? as u64,
                location: r.get(1)?,
                flag: r.get(2)?,
                quantity: r.get(3)?,
            })
        },
    )?;
    let mut accessible = Vec::new();
    let mut total = 0u32;
    for row in rows {
        let p = row?;
        total = total
            .checked_add(p.quantity)
            .filter(|n| *n <= d.quantity && p.quantity > 0)
            .ok_or(Error::Invalid("inconsistent delivery quantity"))?;
        if p.flag == i64::from(CARGO) {
            cargo.aboard += p.quantity;
            if !cargo.docked_at_destination {
                continue;
            }
        } else {
            cargo.unloaded += p.quantity;
        }
        accessible.push(p);
    }
    Ok((cargo, accessible))
}

pub(super) fn refresh(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    m: &mut Option<Mission>,
) -> Result<()> {
    if let Some(m) = m
        && m.accepted
        && let Some(d) = m.terms.delivery
    {
        m.cargo = inspect(tx, profile, *m, d)?.0;
    }
    Ok(())
}

pub(super) fn take(
    tx: &Transaction<'_>,
    profile: &CharacterStateSnapshot,
    m: Mission,
    d: Delivery,
    now: i64,
) -> Result<Vec<FreightChange>> {
    let (cargo, parts) = inspect(tx, profile, m, d)?;
    if cargo.at_destination() != d.quantity {
        return Err(Error::Conflict("courier shipment moved"));
    }
    let mut changes = Vec::with_capacity(parts.len());
    for p in parts {
        let item = retire_consumed_item(tx, profile, p.item, now as u64, d.singleton)?;
        changes.push(FreightChange {
            item,
            previous: Some((p.location, p.flag)),
        });
    }
    Ok(changes)
}

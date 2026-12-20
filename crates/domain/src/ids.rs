//! Every ID range the server allocates or classifies, in one place. Owner ranges are the
//! client's own `util` rules (00682:1129-1230); location ranges are its `IsStation`,
//! trade and office rules (00682:1282-1290). Storage allocates inside these ranges and
//! its CHECK constraints are built from them, so a range changes here and nowhere else.
use std::ops::{Range, RangeInclusive};

// Owners.
/// NPC owners: `util.IsNPC`, above 10,000 and below the player character range.
pub const NPC_OWNERS: Range<i64> = 10_001..90_000_000;
/// NPC corporations: `util.IsNPCCorporation`.
pub const NPC_CORPORATIONS: Range<i64> = 1_000_000..2_000_000;
/// Player characters: `util.IsCharacter` beyond the NPC range.
pub const PLAYER_CHARACTERS: Range<i64> = 90_000_000..98_000_000;
/// Player corporations: `util.IsCorporation` beyond the NPC range.
pub const PLAYER_CORPORATIONS: Range<i64> = 98_000_000..99_000_000;
/// Alliances: `util.IsAlliance`.
pub const ALLIANCES: Range<i64> = 99_000_000..100_000_000;
/// The first player corporation and alliance; each later one is the highest plus one.
pub const FIRST_PLAYER_CORPORATION: i64 = PLAYER_CORPORATIONS.start + 1;
pub const FIRST_ALLIANCE: i64 = ALLIANCES.start + 1;
/// Owner rows' type IDs: the client's `const.typeCorporation` and `const.typeAlliance`.
pub const CORPORATION_TYPE_ID: i64 = 2;
pub const ALLIANCE_TYPE_ID: i64 = 16159;

/// The factions (`const.faction*`, 01750:2332-2352), among the NPC owners.
pub const FACTIONS: Range<i64> = 500_000..600_000;
/// The types of the salvage in Tech I ships' wrecks, the damaged ones.
pub const DAMAGED_SALVAGE: Range<i64> = 25_588..25_606;

// Locations.
/// Stations: NPC stations, then outposts (`util.IsStation`).
pub const STATIONS: Range<i64> = 60_000_000..64_000_000;
pub const NPC_STATIONS: Range<i64> = 60_000_000..61_000_000;
pub const OUTPOSTS: Range<i64> = 61_000_000..64_000_000;
/// Trade session containers (`util.IsTrading`, 00682:1282).
pub const TRADE_CONTAINERS: Range<i64> = 64_000_000..66_000_000;
/// Corporate office folders, one per station (00682:1286).
pub const OFFICE_FOLDERS: Range<i64> = 66_000_000..68_000_000;
/// An office and its station's folder as items: `const.typeOffice` and
/// `const.typeOfficeFolder` (01750:793).
pub const OFFICE_TYPE_ID: i64 = 27;
pub const OFFICE_FOLDER_TYPE_ID: i64 = 26;

// Wallet divisions.
/// Cash account keys, `const.accountingKeyCash` to `accountingKeyCash7` (01750:882): a
/// pilot's wallet and a corporation's master division are the first.
pub const CASH_ACCOUNT_KEYS: RangeInclusive<i64> = 1000..=1006;
pub const MASTER_ACCOUNT_KEY: i64 = *CASH_ACCOUNT_KEYS.start();
/// Aurum, `const.accountingKeyAUR` (01750:890).
pub const AUR_ACCOUNT_KEY: i64 = 1200;
/// NPC market settlement uses a private wallet shared by the seeded counterparties.
pub const NPC_MARKET_TREASURY: i64 = 100_000_002;
/// What pilots' buy orders have put aside waits in a private wallet.
pub const MARKET_ESCROW: i64 = 100_000_004;
/// The Secure Commerce Commission, which runs the market and the contract system.
pub const SECURE_COMMERCE_COMMISSION: i64 = 1_000_132;
/// Pend Insurance pays for lost ships from a private treasury wallet.
pub const INSURANCE_TREASURY: i64 = 100_000_005;
/// CONCORD pays NPC bounty prizes from a private treasury wallet.
pub const NPC_BOUNTY_TREASURY: i64 = 100_000_003;
/// Schools fund each new character once from a private treasury wallet.
pub const STARTING_FUNDS_TREASURY: i64 = 100_000_006;
/// Private settlement wallet. The visible payer is the assigning agent.
pub const MISSION_TREASURY: i64 = 100_000_007;
/// The balance an `OnAccountChange` names for a cash key (00105:250, 262): 'cash' for the
/// first, then 'cash2' to 'cash7'. `None` for any other key.
pub fn cash_balance_name(key: i64) -> Option<String> {
    match key {
        MASTER_ACCOUNT_KEY => Some("cash".to_owned()),
        key if CASH_ACCOUNT_KEYS.contains(&key) => {
            Some(format!("cash{}", key - MASTER_ACCOUNT_KEY + 1))
        }
        _ => None,
    }
}

// Chat and mail. The client has no rule against these local ranges.
pub const MAILING_LISTS: Range<i64> = 2_000_000_000..2_100_000_000;
pub const NAMED_CHANNELS: RangeInclusive<i64> = 2_100_000_000..=i32::MAX as i64;

// Items.
/// Player items sit above every 32-bit owner ID, as on Tranquility since the 64-bit item
/// move: the client treats 100,000,000..=2,147,483,647 as a possible owner and looks it up
/// (00682:1173), and only short-circuits above that range.
pub const ITEMS: Range<i64> = 1_000_000_000_000..SPACE_SCENERY.start;
/// Fixed scenery the server places in space (stargate billboards and sentry guns): never
/// inventory, so above every allocated item and below the client's `minFakeItem`
/// (9e18, 01209:231), which michelle names differently (00318:782-785). Not a local
/// identity, so the client takes these balls' names from their slims (00682:258-261).
pub const SPACE_SCENERY: Range<i64> = 8_000_000_000_000_000_000..SPACE_TRANSIENT.start;
/// Transient balls the server makes and forgets (GM dummy targets, their wrecks, missiles
/// in flight): never inventory and never persisted, so they share scenery's reasons for
/// sitting above every item and below the client's `minFakeItem` (9e18, 01209:231).
/// Players' wrecks, capsules and corpses are real items (`ITEMS`).
pub const SPACE_TRANSIENT: Range<i64> = 8_500_000_000_000_000_000..9_000_000_000_000_000_000;
/// Scenery slots per stargate: its billboard, sentry guns and patrol ships (CONCORD's,
/// then the customs').
pub const SCENERY_PER_GATE: i64 = 16;
const BILLBOARD_SLOT: i64 = 0;
const FIRST_SENTRY_SLOT: i64 = 1;
/// The most sentry guns a stargate can have.
pub const MAX_GATE_SENTRIES: usize = 8;
const FIRST_GATE_PATROL_SLOT: i64 = FIRST_SENTRY_SLOT + MAX_GATE_SENTRIES as i64;
pub const MAX_GATE_PATROLS: usize = 5;
/// A celestial (stargate) ID: `util.IsCelestial`/`IsStargate` together (00682:1246-1267).
pub const CELESTIALS: Range<i64> = 40_000_000..60_000_000;
fn scenery_id(gate: i64, slot: i64) -> Option<i64> {
    if !CELESTIALS.contains(&gate) {
        return None;
    }
    let id = SPACE_SCENERY.start + gate * SCENERY_PER_GATE + slot;
    SPACE_SCENERY.contains(&id).then_some(id)
}
/// The billboard at a stargate.
pub fn gate_billboard_id(gate: i64) -> Option<i64> {
    scenery_id(gate, BILLBOARD_SLOT)
}
/// The `index`th sentry gun at a stargate.
pub fn gate_sentry_id(gate: i64, index: usize) -> Option<i64> {
    (index < MAX_GATE_SENTRIES).then_some(())?;
    scenery_id(gate, FIRST_SENTRY_SLOT + index as i64)
}
/// The `index`th patrol ship at a stargate.
pub fn gate_patrol_id(gate: i64, index: usize) -> Option<i64> {
    (index < MAX_GATE_PATROLS).then_some(())?;
    scenery_id(gate, FIRST_GATE_PATROL_SLOT + index as i64)
}

/// Belt rocks are scenery too, in their own block above every gate's scenery.
const BELT_ASTEROID_BASE: i64 = SPACE_SCENERY.start + 1_000_000_000_000_000;
pub const ASTEROID_SLOTS_PER_BELT: usize = 64;

/// The persistent scene ID of a rock at a stock belt marker.
pub fn belt_asteroid_id(belt: i64, index: usize) -> Option<i64> {
    if !CELESTIALS.contains(&belt) || index >= ASTEROID_SLOTS_PER_BELT {
        return None;
    }
    Some(BELT_ASTEROID_BASE + belt * ASTEROID_SLOTS_PER_BELT as i64 + index as i64)
}

/// Stations' sentry guns have their own block above every belt's rocks.
const STATION_SENTRY_BASE: i64 = SPACE_SCENERY.start + 2_000_000_000_000_000;

/// The `index`th sentry gun at a station.
pub fn station_sentry_id(station: i64, index: usize) -> Option<i64> {
    (STATIONS.contains(&station) && index < MAX_GATE_SENTRIES)
        .then(|| STATION_SENTRY_BASE + station * MAX_GATE_SENTRIES as i64 + index as i64)
}

pub fn is_belt_asteroid(ball: i64) -> bool {
    belt_asteroid_slot(ball).is_some()
}

/// The belt and slot a belt rock's scene ID names: the inverse of `belt_asteroid_id`.
pub fn belt_asteroid_slot(ball: i64) -> Option<(i64, usize)> {
    let offset = ball.checked_sub(BELT_ASTEROID_BASE)?;
    let slots = ASTEROID_SLOTS_PER_BELT as i64;
    let belt = offset.div_euclid(slots);
    CELESTIALS.contains(&belt).then_some((belt, offset.rem_euclid(slots) as usize))
}

/// The next transient ball ID, from one process-wide counter. `None` once the range is
/// spent (about 5e17 IDs: never in a process lifetime, but refused rather than wrapped).
pub fn next_transient_id() -> Option<i64> {
    use std::sync::atomic::{AtomicI64, Ordering};
    static NEXT: AtomicI64 = AtomicI64::new(SPACE_TRANSIENT.start);
    let id = NEXT
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
            (id < SPACE_TRANSIENT.end).then_some(id + 1)
        })
        .ok()?;
    SPACE_TRANSIENT.contains(&id).then_some(id)
}

fn within(id: impl TryInto<i64>, range: Range<i64>) -> bool {
    id.try_into().is_ok_and(|id| range.contains(&id))
}
pub fn is_npc(id: impl TryInto<i64>) -> bool {
    within(id, NPC_OWNERS)
}
pub fn is_npc_corporation(id: impl TryInto<i64>) -> bool {
    within(id, NPC_CORPORATIONS)
}
pub fn is_player_character(id: impl TryInto<i64>) -> bool {
    within(id, PLAYER_CHARACTERS)
}
pub fn is_player_corporation(id: impl TryInto<i64>) -> bool {
    within(id, PLAYER_CORPORATIONS)
}
pub fn is_alliance(id: impl TryInto<i64>) -> bool {
    within(id, ALLIANCES)
}
/// A player corporation or an alliance: an owner that pays from a corporate wallet
/// rather than a pilot's own.
pub fn is_player_organisation(id: impl TryInto<i64>) -> bool {
    within(id, PLAYER_CORPORATIONS.start..ALLIANCES.end)
}
pub fn is_station(id: impl TryInto<i64>) -> bool {
    within(id, STATIONS)
}
/// The office folder every office at a station shares. Tranquility's rule, not in the
/// client: an NPC station's folder is the station + 6,000,001, an outpost's + 6,000,000.
/// A result outside the client's folder range (an outpost above 61,999,999, which
/// Tranquility never reached) is refused rather than invented.
pub fn office_folder_of(station: i64) -> Option<i64> {
    let folder = if NPC_STATIONS.contains(&station) {
        station + 6_000_001
    } else if OUTPOSTS.contains(&station) {
        station + 6_000_000
    } else {
        return None;
    };
    OFFICE_FOLDERS.contains(&folder).then_some(folder)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn office_folders_stay_in_their_range() {
        assert_eq!(office_folder_of(60_003_760), Some(66_003_761));
        assert_eq!(office_folder_of(NPC_STATIONS.end - 1), Some(67_000_000));
        assert_eq!(office_folder_of(OUTPOSTS.start), Some(67_000_000));
        assert_eq!(office_folder_of(61_999_999), Some(67_999_999));
        assert_eq!(office_folder_of(62_000_000), None);
        assert_eq!(office_folder_of(STATIONS.end), None);
    }
    #[test]
    fn id_ranges_do_not_overlap() {
        let ranges = [
            ("NPC owners", NPC_OWNERS),
            ("player characters", PLAYER_CHARACTERS),
            ("player corporations", PLAYER_CORPORATIONS),
            ("alliances", ALLIANCES),
            ("mailing lists", MAILING_LISTS),
            ("named channels", *NAMED_CHANNELS.start()..*NAMED_CHANNELS.end() + 1),
            ("items", ITEMS),
            ("space scenery", SPACE_SCENERY),
            ("space transients", SPACE_TRANSIENT),
        ];
        for (i, (a, ra)) in ranges.iter().enumerate() {
            assert!(ra.start < ra.end, "{a} is empty");
            for (b, rb) in &ranges[i + 1..] {
                assert!(ra.end <= rb.start || rb.end <= ra.start, "{a} overlaps {b}");
            }
        }
        // Locations sit inside the NPC owner range by the client's own rules; they
        // must not reach items or scenery.
        for location in [STATIONS, TRADE_CONTAINERS, OFFICE_FOLDERS, CELESTIALS] {
            assert!(location.end <= ITEMS.start);
        }
    }
    #[test]
    fn gate_scenery_ids_are_unique_and_in_range() {
        let mut seen = std::collections::BTreeSet::new();
        for gate in [50_000_001, 50_001_248, 50_001_249, CELESTIALS.end - 1] {
            let billboard = gate_billboard_id(gate).unwrap();
            assert!(SPACE_SCENERY.contains(&billboard) && seen.insert(billboard));
            for index in 0..MAX_GATE_SENTRIES {
                let sentry = gate_sentry_id(gate, index).unwrap();
                assert!(SPACE_SCENERY.contains(&sentry) && seen.insert(sentry));
            }
            for index in 0..MAX_GATE_PATROLS {
                let patrol = gate_patrol_id(gate, index).unwrap();
                assert!(SPACE_SCENERY.contains(&patrol) && seen.insert(patrol));
            }
        }
        assert_eq!(gate_sentry_id(50_001_248, MAX_GATE_SENTRIES), None);
        assert_eq!(gate_patrol_id(50_001_248, MAX_GATE_PATROLS), None);
        assert_eq!(gate_billboard_id(60_003_760), None);
        // Belt rocks start above the last gate's scenery and end inside the range.
        let first = belt_asteroid_id(CELESTIALS.start, 0).unwrap();
        let last = belt_asteroid_id(CELESTIALS.end - 1, ASTEROID_SLOTS_PER_BELT - 1).unwrap();
        assert!(gate_patrol_id(CELESTIALS.end - 1, MAX_GATE_PATROLS - 1).unwrap() < first);
        assert!(SPACE_SCENERY.contains(&last) && is_belt_asteroid(first) && is_belt_asteroid(last));
        assert!(!is_belt_asteroid(gate_billboard_id(50_001_248).unwrap()));
        // Station guns stand above the last rock, inside the range.
        let (gun, top) = (station_sentry_id(STATIONS.start, 0).unwrap(), station_sentry_id(STATIONS.end - 1, MAX_GATE_SENTRIES - 1).unwrap());
        assert!(last < gun && SPACE_SCENERY.contains(&top) && !is_belt_asteroid(gun) && !is_belt_asteroid(top));
        assert_eq!((station_sentry_id(50_001_248, 0), station_sentry_id(STATIONS.start, MAX_GATE_SENTRIES)), (None, None));
        assert_eq!(belt_asteroid_id(40_009_256, ASTEROID_SLOTS_PER_BELT), None);
        // The live Outuni rock the client primed decodes back to its belt and slot.
        let rock = belt_asteroid_id(40_008_607, 0).unwrap();
        assert_eq!(rock, 8_001_000_002_560_550_848);
        assert_eq!(belt_asteroid_slot(rock), Some((40_008_607, 0)));
        assert_eq!(belt_asteroid_slot(last), Some((CELESTIALS.end - 1, ASTEROID_SLOTS_PER_BELT - 1)));
        assert_eq!(belt_asteroid_slot(gate_billboard_id(50_001_248).unwrap()), None);
    }
    #[test]
    fn transient_ids_are_distinct_and_in_range() {
        let (a, b) = (next_transient_id().unwrap(), next_transient_id().unwrap());
        assert!(a != b && SPACE_TRANSIENT.contains(&a) && SPACE_TRANSIENT.contains(&b));
        // The highest scenery ID a gate can take stays below the transient range.
        assert!(gate_patrol_id(CELESTIALS.end - 1, MAX_GATE_PATROLS - 1).unwrap() < SPACE_TRANSIENT.start);
    }
    #[test]
    fn cash_balances_take_the_client_names() {
        assert_eq!(cash_balance_name(1000).as_deref(), Some("cash"));
        assert_eq!(cash_balance_name(1001).as_deref(), Some("cash2"));
        assert_eq!(cash_balance_name(1006).as_deref(), Some("cash7"));
        assert_eq!(cash_balance_name(1007), None);
        assert_eq!(cash_balance_name(AUR_ACCOUNT_KEY), None);
    }
}

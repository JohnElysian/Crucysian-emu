//! What an NPC's wreck holds. The client's data says how many things each NPC type may
//! drop (`entityEquipmentMin` and `Max`, 456 and 457; a rogue drone's stacks,
//! `entityLootCountMin` and `Max`, 250 and 251), but never which: those tables were the
//! server's own. Which types, and the chances here, are a reconstruction of the game of
//! the time: named modules and ammunition of the pirates' own weapons by hull size,
//! faction gear and tags from their commanders, officers' own modules, drone alloys from
//! rogue drones, and Sleepers' components.
use crate::dogma_service::CatalogBundle;
use anyhow::Result;
use crucysian_domain::ids;
use crucysian_simulation::combat::CombatRng;
use crucysian_storage::{Storage, space::LootTypeRow};
use std::{collections::{BTreeMap, BTreeSet, HashMap}, sync::Arc};

/// `categoryModule` and `categoryCharge`.
const MODULE: u32 = 7;
const CHARGE: u32 = 8;
const DRONE_ALLOYS: u32 = 355;
const PIRATE_TAGS: u32 = 370;
const NAVY_TAGS: u32 = 409;
const SLEEPER_COMPONENTS: u32 = 880;
const DRONE_COMPONENTS: u32 = 886;
/// The groups besides modules and charges that NPCs drop from.
pub(super) const GOODS: [u32; 7] =
    [DRONE_ALLOYS, PIRATE_TAGS, NAVY_TAGS, SLEEPER_COMPONENTS, DRONE_COMPONENTS, SALVAGED_MATERIALS, ANCIENT_SALVAGE];
/// What wrecks are salvaged for: Tech I and Tech II ships', and Sleepers'.
const SALVAGED_MATERIALS: u32 = 754;
const ANCIENT_SALVAGE: u32 = 966;
const META_LEVEL: u32 = 633;
const TECH_LEVEL: u32 = 422;
/// `metaGroupID`, and its `Faction`.
const META_GROUP: u32 = 1692;
const FACTION: u32 = 4;
const CHARGE_SIZE: u32 = 128;
/// Module and charge groups (cache 600002).
const ENERGY_TURRET: u32 = 53;
const PROJECTILE_TURRET: u32 = 55;
const HYBRID_TURRET: u32 = 74;
const PROJECTILE_AMMO: u32 = 83;
const HYBRID_AMMO: u32 = 85;
const CRYSTAL: u32 = 86;
const TURRETS: [u32; 3] = [ENERGY_TURRET, PROJECTILE_TURRET, HYBRID_TURRET];
const SIZED_CHARGES: [u32; 3] = [PROJECTILE_AMMO, HYBRID_AMMO, CRYSTAL];
/// Launchers, their missiles and faction missiles (F.O.F.) by hull size.
const LAUNCHERS: [&[u32]; 3] = [&[507, 509], &[510, 511, 771], &[506, 508]];
const MISSILES: [&[u32]; 3] = [&[384, 387, 394], &[385, 772, 395], &[386, 89, 396]];
/// Weapon upgrades and electronic warfare only some pirates carry: gyrostabilizers,
/// heat sinks, magnetic stabilizers, ballistic controls, ECM and its amplifiers, sensor
/// dampeners, tracking disruptors, target painters, energy vampires and destabilizers.
const SPECIAL: [u32; 11] = [59, 205, 302, 367, 201, 514, 208, 291, 379, 68, 71];
/// Never dropped by ships: mining gear, probe launchers, codebreakers, citadel launchers.
const NEVER: [u32; 6] = [54, 546, 737, 481, 538, 524];
/// The largest module a frigate, a cruiser and a battleship drop, in cubic metres.
const LARGEST: [f64; 3] = [5.0, 10.0, 50.0];
/// How often a better-named module drops, by meta level.
const META_WEIGHTS: [f64; 5] = [12.0, 6.0, 4.0, 2.0, 1.0];
const METALS: [&[&str]; 3] = [&["Copper", "Brass", "Bronze"], &["Silver", "Gold", "Electrum"], &["Palladium", "Platinum", "Diamond", "Crystal"]];

/// Whose ship it is: what it carries that others do not, and its tags.
struct Family {
    key: &'static str,
    special: &'static [u32],
    missiles: bool,
    tag: &'static str,
    commander: &'static str,
}
const GURISTAS_GEAR: &[u32] = &[HYBRID_TURRET, HYBRID_AMMO, 302, 367, 201, 514];
const FAMILIES: [Family; 9] = [
    Family { key: "angel", special: &[PROJECTILE_TURRET, PROJECTILE_AMMO, 59, 379], missiles: false, tag: "Angel", commander: "Domination" },
    Family { key: "blood", special: &[ENERGY_TURRET, CRYSTAL, 205, 291, 68, 71], missiles: false, tag: "Blood", commander: "Dark Blood" },
    Family { key: "guristas", special: GURISTAS_GEAR, missiles: true, tag: "Guristas", commander: "Dread Guristas" },
    Family { key: "sansha", special: &[ENERGY_TURRET, CRYSTAL, 205, 291], missiles: false, tag: "Sansha", commander: "True Sansha" },
    Family { key: "serpentis", special: &[HYBRID_TURRET, HYBRID_AMMO, 302, 208], missiles: false, tag: "Serpentis", commander: "Shadow Serpentis" },
    Family { key: "amarr", special: &[ENERGY_TURRET, CRYSTAL, 205, 291, 71], missiles: false, tag: "Imperial Navy", commander: "" },
    Family { key: "caldari", special: GURISTAS_GEAR, missiles: true, tag: "Caldari Navy", commander: "" },
    Family { key: "gallente", special: &[HYBRID_TURRET, HYBRID_AMMO, 302, 208], missiles: false, tag: "Federation Navy", commander: "" },
    Family { key: "minmatar", special: &[PROJECTILE_TURRET, PROJECTILE_AMMO, 59, 379], missiles: false, tag: "Republic Fleet", commander: "" },
];

/// The NPC type loot is made for.
pub(super) struct Subject<'a> {
    pub name: &'a str,
    /// Its group's name, as `name_key` writes it.
    pub group: &'a str,
    /// 0 frigate, 1 destroyer, 2 cruiser, 3 battlecruiser, 4 battleship.
    pub tier: usize,
    pub equipment: [f64; 2],
    pub stacks: [f64; 2],
}

/// One thing a wreck may hold, how many, and how often against the rest.
#[derive(Clone, Copy, Debug)]
struct Entry {
    type_id: u32,
    least: u32,
    most: u32,
    weight: f64,
}
type Pool = Arc<[Entry]>;

/// Between `times` draws from a pool, each coming up with this chance.
#[derive(Debug)]
struct Draw {
    times: [i64; 2],
    chance: f64,
    pool: Pool,
}

/// What an NPC type's wrecks hold.
#[derive(Debug, Default)]
pub(super) struct Loot(Vec<Draw>);

impl Loot {
    #[cfg(test)]
    pub(super) fn certain(type_id: u32, quantity: u32) -> Self {
        let entry = Entry { type_id, least: quantity, most: quantity, weight: 1.0 };
        Self(vec![Draw { times: [1, 1], chance: 1.0, pool: Arc::new([entry]) }])
    }
    /// One wreck's contents: each type and how many.
    pub(super) fn roll(&self, rng: &mut CombatRng) -> Vec<(u32, u32)> {
        let mut found = BTreeMap::<u32, u32>::new();
        for Draw { times: [least, most], chance, pool } in &self.0 {
            for _ in 0..rng.next_below(*least, most + 1).max(0) {
                if rng.next_f64() >= *chance { continue; }
                let mut at = rng.next_f64() * pool.iter().map(|entry| entry.weight).sum::<f64>();
                let Some(entry) = pool.iter().find(|entry| { at -= entry.weight; at < 0.0 }).or(pool.last()) else { continue };
                let quantity = rng.next_below(i64::from(entry.least), i64::from(entry.most) + 1);
                *found.entry(entry.type_id).or_default() += u32::try_from(quantity).unwrap_or(0);
            }
        }
        found.into_iter().filter(|(_, quantity)| *quantity > 0).collect()
    }
}

/// What salvaging a wreck type is like: the percentage it adds to a salvager's chance
/// (`accessDifficulty`), and the materials in it.
#[derive(Debug, Default)]
pub(super) struct Salvage {
    pub difficulty: f64,
    pub loot: Loot,
}

struct Gear {
    row: LootTypeRow,
    volume: f64,
    meta: usize,
    tech: u32,
    faction: bool,
    size: u32,
}

/// The types NPCs drop, and the pools made of them.
pub(super) struct LootCatalog {
    gear: Vec<Gear>,
    /// The module groups with named variants: only NPCs ever dropped those.
    named: BTreeSet<u32>,
    pools: HashMap<String, Pool>,
}

impl LootCatalog {
    pub(super) fn load(storage: &Storage, catalogs: &CatalogBundle) -> Result<Self> {
        let mut gear = Vec::new();
        for row in storage.loot_type_rows(&GOODS)? {
            let read = |attribute| Ok::<_, anyhow::Error>(catalogs.dogma.type_base_or_default(row.id, attribute)?.unwrap_or(0.0));
            let (meta, tech, size) = (read(META_LEVEL)? as usize, read(TECH_LEVEL)? as u32, read(CHARGE_SIZE)? as u32);
            let faction = read(META_GROUP)? as u32 == FACTION;
            let volume = catalogs.types.columns(u64::from(row.id))?.volume;
            gear.push(Gear { row, volume, meta, tech, faction, size });
        }
        let named = gear.iter().filter(|gear| gear.row.category == MODULE && gear.tech <= 1 && (1..META_WEIGHTS.len()).contains(&gear.meta))
            .map(|gear| gear.row.group).filter(|group| !NEVER.contains(group)).collect();
        Ok(Self { gear, named, pools: HashMap::new() })
    }

    pub(super) fn of(&mut self, subject: &Subject<'_>) -> Loot {
        let span = |[least, most]: [f64; 2]| [least as i64, (most as i64).max(least as i64)];
        let (equipment, stacks) = (span(subject.equipment), span(subject.stacks));
        if equipment[1] <= 0 { return Loot::default(); }
        let mut draws = Vec::new();
        let mut draw = |times: [i64; 2], chance: f64, pool: Pool| {
            if !pool.is_empty() { draws.push(Draw { times, chance, pool }); }
        };
        let group = |catalog: &mut Self, group: u32| catalog.pool(&format!("group {group}"), |gear| {
            (gear.row.group == group).then(|| (1, 1, 1.0 / gear.row.price.max(1.0)))
        });
        if subject.group.contains("rogue drone") {
            // The equipment is the alloys' whole quantity, over the type's stacks.
            let share = |units: i64| (units / stacks[1].max(1)).max(1) as u32;
            let (least, most) = (share(equipment[0]), share(equipment[1]));
            draw(stacks, 1.0, self.pool(&format!("alloys {least} {most}"), |gear| (gear.row.group == DRONE_ALLOYS).then_some((least, most, 1.0))));
            draw([1, 1], 0.05, group(self, DRONE_COMPONENTS));
        } else if subject.group.contains("sleeper") {
            draw(equipment, 1.0, group(self, SLEEPER_COMPONENTS));
        } else {
            let size = match subject.tier { 0 | 1 => 0, 2 | 3 => 1, _ => 2 };
            let family = FAMILIES.iter().find(|family| subject.group.contains(family.key));
            let key = family.map_or("none", |family| family.key);
            draw(equipment, 0.35, self.modules(key, family, size));
            draw(equipment, 0.35, self.charges(key, family, size));
            if let Some(family) = family {
                let commander = subject.group.contains("commander");
                let officer = subject.group.contains("officer");
                let prefix = if commander || officer { family.commander } else { "" };
                if !prefix.is_empty() {
                    draw([1, 1], if officer { 1.0 } else { 0.3 }, self.faction(prefix, MODULE, size));
                    draw([1, 2], 0.6, self.faction(prefix, CHARGE, size));
                }
                if commander { draw([1, 1], 1.0, self.tags(PIRATE_TAGS, prefix, METALS[size])); }
                if officer {
                    let first = subject.name.split(' ').next().unwrap_or(subject.name);
                    let own = format!("{first}'");
                    draw([1, 3], 1.0, self.pool(&own, |gear| (gear.row.category == MODULE && gear.row.name.starts_with(&own)).then_some((1, 1, 1.0))));
                    draw([1, 1], 1.0, self.tags(PIRATE_TAGS, &format!("{}'s", subject.name), &["Tag"]));
                }
                if family.commander.is_empty() { draw([1, 1], 0.5, self.tags(NAVY_TAGS, family.tag, &[])); }
            }
        }
        Loot(draws)
    }

    /// A wreck type's salvage. Which materials, and how many, is a reconstruction: Tech
    /// I ships' are damaged, Tech II ships' ("Elite") intact, Sleepers' their own; a
    /// bigger ship has more, and one in five has none.
    pub(super) fn salvage(&mut self, wreck: &str, difficulty: f64) -> Salvage {
        let named = |names: &[&str]| names.iter().any(|name| wreck.contains(name));
        let most = if named(&["Small", "Frigate", "Destroyer", "Rookie", "Shuttle"]) {
            2
        } else if named(&["Medium", "Cruiser", "Battlecruiser", "Industrial", "Mining Barge"]) {
            4
        } else {
            6
        };
        let kind = if named(&["Sleeper"]) { "ancient" } else if named(&["Elite"]) { "intact" } else { "damaged" };
        let pool = self.pool(&format!("{kind} salvage {most}"), |gear| match kind {
            "ancient" => gear.row.group == ANCIENT_SALVAGE,
            _ => gear.row.group == SALVAGED_MATERIALS && ids::DAMAGED_SALVAGE.contains(&i64::from(gear.row.id)) == (kind == "damaged"),
        }.then_some((1, most, 1.0)));
        let draws = if pool.is_empty() { Vec::new() } else { vec![Draw { times: [1, 3], chance: 0.6, pool }] };
        Salvage { difficulty, loot: Loot(draws) }
    }

    fn pool(&mut self, key: &str, entry: impl Fn(&Gear) -> Option<(u32, u32, f64)>) -> Pool {
        if let Some(pool) = self.pools.get(key) { return Arc::clone(pool); }
        let pool: Pool = self.gear.iter().filter_map(|gear| {
            entry(gear).map(|(least, most, weight)| Entry { type_id: gear.row.id, least, most, weight })
        }).collect();
        self.pools.insert(key.to_owned(), Arc::clone(&pool));
        pool
    }

    /// Tech I and named modules of a ship this size.
    fn modules(&mut self, key: &str, family: Option<&Family>, size: usize) -> Pool {
        let named = std::mem::take(&mut self.named);
        let pool = self.pool(&format!("{key} modules {size}"), |gear| {
            let group = gear.row.group;
            let fits = gear.row.category == MODULE && !gear.row.name.starts_with("Civilian ") && named.contains(&group) && gear.tech <= 1 && gear.meta < META_WEIGHTS.len()
                && carries(family, group) && sized(gear, size);
            fits.then(|| (1, 1, META_WEIGHTS[gear.meta]))
        });
        self.named = named;
        pool
    }

    /// Its weapons' ammunition.
    fn charges(&mut self, key: &str, family: Option<&Family>, size: usize) -> Pool {
        self.pool(&format!("{key} charges {size}"), |gear| {
            let group = gear.row.group;
            let weapon = SIZED_CHARGES.contains(&group) || MISSILES.iter().any(|groups| groups.contains(&group));
            let fits = weapon && gear.tech <= 1 && !gear.faction && carries(family, group) && sized(gear, size);
            fits.then_some(match group {
                CRYSTAL => (1, 1, 1.0),
                PROJECTILE_AMMO | HYBRID_AMMO => (20, 100, 1.0),
                _ => (5, 30, 1.0),
            })
        })
    }

    /// Faction modules or charges by the names they start with.
    fn faction(&mut self, prefix: &str, category: u32, size: usize) -> Pool {
        let start = format!("{prefix} ");
        self.pool(&format!("{prefix} {category} {size}"), |gear| {
            let fits = gear.row.category == category && gear.row.name.starts_with(&start) && sized(gear, size);
            fits.then_some(if category == CHARGE && gear.row.group != CRYSTAL { (50, 200, 1.0) } else { (1, 1, 1.0) })
        })
    }

    /// Tags whose names start with `prefix`, of one of these metals if any are named.
    fn tags(&mut self, group: u32, prefix: &str, metals: &[&str]) -> Pool {
        let start = format!("{prefix} ");
        self.pool(&format!("{prefix} tags {metals:?}"), |gear| {
            let rest = (gear.row.group == group).then(|| gear.row.name.strip_prefix(&start)).flatten()?;
            (metals.is_empty() || metals.iter().any(|metal| rest.starts_with(metal))).then_some((1, 1, 1.0))
        })
    }
}

/// Whether ships of this family carry a module or charge of this group.
fn carries(family: Option<&Family>, group: u32) -> bool {
    let own = family.is_some_and(|family| family.special.contains(&group));
    if LAUNCHERS.iter().chain(&MISSILES).any(|groups| groups.contains(&group)) {
        return family.is_some_and(|family| family.missiles);
    }
    own || !(TURRETS.contains(&group) || SIZED_CHARGES.contains(&group) || SPECIAL.contains(&group))
}

/// Whether a ship of this size (0 frigate, 1 cruiser, 2 battleship) uses it.
fn sized(gear: &Gear, size: usize) -> bool {
    let group = gear.row.group;
    if TURRETS.contains(&group) || SIZED_CHARGES.contains(&group) { return gear.size as usize == size + 1; }
    for groups in [LAUNCHERS, MISSILES] {
        if groups.iter().any(|groups| groups.contains(&group)) { return groups[size].contains(&group); }
    }
    gear.row.category == CHARGE || gear.volume <= LARGEST[size]
}

//! Immutable development issuance plans from the verified Crucible type table.
use crate::{bulk_service::BulkBaseline, static_catalog::InventoryTypeCatalog};
use anyhow::{Context, Result, ensure};
use crucysian_cache::native_bulk::NormalizedCell;
use crucysian_storage::development_commands::ItemGrant;
use crucysian_domain::text::name_key;
use std::{collections::BTreeMap, sync::Arc};

const MIN_TYPO_LENGTH: usize = 4;
const TWO_EDIT_LENGTH: usize = 8;

pub struct DevelopmentCatalog {
    pub ships: Arc<[ItemGrant]>,
    pub equipment: Arc<[ItemGrant]>,
    pub unpublished_equipment: Arc<[ItemGrant]>,
    ship_names: BTreeMap<String, u32>,
    ship_ids: Box<[u32]>,
    /// Published ships as `(typeID, name, name key)`, by type ID: `/dummy` targets.
    published_ships: Box<[(u32, String, String)]>,
}
impl DevelopmentCatalog {
    pub fn prepare(baseline: &Arc<BulkBaseline>, types: &InventoryTypeCatalog) -> Result<Self> {
        ensure!(
            types.matches_baseline(baseline),
            "development catalog publication mismatch"
        );
        let rows = baseline
            .proof()?
            .load_verified_source(600_004, 128 * 1024 * 1024)?;
        let column = |name| {
            rows.columns()
                .iter()
                .position(|c| c.name == name)
                .context("development type column missing")
        };
        let (id, name, published) = (column("typeID")?, column("typeName")?, column("published")?);
        let mut ships = Vec::new();
        let mut equipment = Vec::new();
        let mut unpublished_equipment = Vec::new();
        let mut ship_names = BTreeMap::new();
        let mut ship_ids = Vec::new();
        let mut published_ships = Vec::new();
        for row in rows.normalized_rows()? {
            let row = row?;
            let NormalizedCell::Integer(type_id) = row.cells[id] else {
                anyhow::bail!("invalid development type ID")
            };
            if type_id == 0 {
                continue;
            }
            let type_id = u32::try_from(type_id)?;
            let facts = types.classify(u64::from(type_id))?;
            let NormalizedCell::Integer(published) = row.cells[published] else {
                anyhow::bail!("unknown development publication flag")
            };
            ensure!(
                matches!(published, 0 | 1),
                "invalid development publication flag"
            );
            if facts.category_id == 6 {
                let NormalizedCell::Text(name) = row.cells[name] else {
                    anyhow::bail!("unknown ship name")
                };
                let display = std::str::from_utf8(name)?;
                let name = name_key(display);
                ship_ids.push(type_id);
                if published == 1 {
                    published_ships.push((type_id, display.to_owned(), name.clone()));
                }
                ensure!(
                    !name.is_empty() && ship_names.insert(name, type_id).is_none(),
                    "ambiguous ship name"
                );
                if published == 0 {
                    ships.push(ItemGrant {
                        type_id,
                        quantity: 1,
                        assembled: true,
                    });
                }
            }
            // A stress package of actual fitting equipment, including ordinary
            // and unpublished types. World entities and celestial objects are
            // not inventory equipment and are never manufactured by this plan.
            if matches!(facts.category_id, 7 | 8 | 18 | 20) {
                let grant = ItemGrant {
                    type_id,
                    quantity: if facts.category_id == 8 { 50_000 } else { 111 },
                    assembled: false,
                };
                equipment.push(grant);
                if published == 0 {
                    unpublished_equipment.push(grant);
                }
            }
        }
        ships.sort_unstable_by_key(|item| item.type_id);
        ship_ids.sort_unstable();
        published_ships.sort_unstable_by_key(|(type_id, _, _)| *type_id);
        equipment.sort_unstable_by_key(|item| item.type_id);
        unpublished_equipment.sort_unstable_by_key(|item| item.type_id);
        ensure!(
            !ships.is_empty() && !equipment.is_empty() && !unpublished_equipment.is_empty(),
            "development issuance catalog unavailable"
        );
        Ok(Self {
            ships: ships.into(),
            equipment: equipment.into(),
            unpublished_equipment: unpublished_equipment.into(),
            ship_names,
            ship_ids: ship_ids.into_boxed_slice(),
            published_ships: published_ships.into(),
        })
    }
    /// Published ships, as `(typeID, name)`, by type ID.
    pub fn published_ships(&self) -> impl ExactSizeIterator<Item = (u32, &str)> {
        self.published_ships.iter().map(|(type_id, name, _)| (*type_id, name.as_str()))
    }
    /// A published ship for `/dummy`: a type ID, else the best name
    /// match by name key: exact, then prefix, then substring; ties go to the shorter
    /// name, then the lower type ID. `raven` finds Raven before Raven Navy Issue.
    pub fn dummy_ship(&self, input: &str) -> Option<(u32, &str)> {
        best_ship(&self.published_ships, input)
    }
    pub fn ship_type(&self, input: &str) -> Option<u32> {
        let input = input.trim();
        if let Ok(id) = input.parse::<u32>() {
            return self.ship_ids.binary_search(&id).ok().map(|_| id);
        }
        let key = name_key(input);
        self.ship_names.get(&key).copied()
            .or_else(|| best_ship(&self.published_ships, input).map(|(id, _)| id))
            .or_else(|| ship_typo(&self.published_ships, &key))
    }
}

/// Correct a short typo only when one published hull is the closest match.
fn ship_typo(ships: &[(u32, String, String)], key: &str) -> Option<u32> {
    let query: Vec<_> = key.chars().collect();
    let limit = match query.len() {
        0..MIN_TYPO_LENGTH => return None,
        MIN_TYPO_LENGTH..TWO_EDIT_LENGTH => 1,
        _ => 2,
    };
    let mut best = limit + 1;
    let mut result = None;
    let mut previous = vec![0; query.len() + 1];
    let mut current = previous.clone();
    for (id, _, key) in ships {
        if key.chars().count().abs_diff(query.len()) > limit {
            continue;
        }
        for (index, value) in previous.iter_mut().enumerate() {
            *value = index;
        }
        for (row, letter) in key.chars().enumerate() {
            current[0] = row + 1;
            for (column, &wanted) in query.iter().enumerate() {
                current[column + 1] = (previous[column] + usize::from(letter != wanted))
                    .min(previous[column + 1] + 1)
                    .min(current[column] + 1);
            }
            std::mem::swap(&mut previous, &mut current);
        }
        let edits = previous[query.len()];
        if edits < best {
            best = edits;
            result = Some(*id);
        } else if edits == best {
            result = None;
        }
    }
    result
}
pub(crate) fn best_ship<'a>(ships: &'a [(u32, String, String)], input: &str) -> Option<(u32, &'a str)> {
    if let Ok(id) = input.trim().parse::<u32>() {
        return ships.iter().find(|(type_id, _, _)| *type_id == id).map(|(t, n, _)| (*t, n.as_str()));
    }
    let wanted = crucysian_domain::text::name_key(input.trim());
    if wanted.is_empty() {
        return None;
    }
    let rank = |key: &str| {
        if key == wanted {
            Some(0)
        } else if key.starts_with(&wanted) {
            Some(1)
        } else {
            key.contains(&wanted).then_some(2)
        }
    };
    ships
        .iter()
        .filter_map(|(type_id, name, key)| Some(((rank(key)?, key.chars().count(), *type_id), name)))
        .min_by_key(|(order, _)| *order)
        .map(|((_, _, type_id), name)| (type_id, name.as_str()))
}

#[cfg(test)]
mod tests {
    use super::best_ship;
    #[test]
    fn dummy_names_rank_exact_then_prefix_then_substring() {
        let ship = |id: u32, name: &str| (id, name.to_owned(), crucysian_domain::text::name_key(name));
        let ships = [ship(638, "Raven"), ship(17636, "Raven Navy Issue"), ship(587, "Rifter"), ship(24690, "Drake")];
        assert_eq!(best_ship(&ships, "raven"), Some((638, "Raven")));
        assert_eq!(best_ship(&ships, "RAVEN navy"), Some((17636, "Raven Navy Issue")));
        assert_eq!(best_ship(&ships, "rif"), Some((587, "Rifter")));
        assert_eq!(best_ship(&ships, "rake"), Some((24690, "Drake")));
        assert_eq!(best_ship(&ships, "587"), Some((587, "Rifter")));
        assert_eq!(best_ship(&ships, "1"), None);
        assert_eq!(best_ship(&ships, "Корабль"), None);
        assert_eq!(best_ship(&ships, " "), None);
    }
}

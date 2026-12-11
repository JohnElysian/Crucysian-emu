//! Immutable sorted name indexes for map and type search, prepared before the
//! listeners start. A search is CPU work on a bounded worker and never touches
//! SQLite, so a burst of searches cannot queue on the database thread.
use anyhow::{Result, bail};
use crucysian_domain::name_search::{MAX_SEARCH_CANDIDATES, NameSearch};
use crucysian_storage::Storage;
use std::collections::BTreeMap;

struct Entry {
    folded: String,
    name: String,
    id: u32,
}
pub struct PublicNameCatalog {
    by_category: BTreeMap<u8, Box<[Entry]>>,
}
impl PublicNameCatalog {
    pub fn prepare(storage: &Storage) -> Result<Self> {
        let mut by_category: BTreeMap<u8, Vec<Entry>> = BTreeMap::new();
        for row in storage.public_static_names()? {
            by_category.entry(row.category).or_default().push(Entry {
                folded: crucysian_domain::text::name_key(&row.name),
                name: row.name,
                id: row.id,
            });
        }
        Ok(Self {
            by_category: by_category
                .into_iter()
                .map(|(category, mut entries)| {
                    entries.sort_unstable_by(|a, b| {
                        a.folded.cmp(&b.folded).then(a.id.cmp(&b.id))
                    });
                    (category, entries.into_boxed_slice())
                })
                .collect(),
        })
    }
    /// Same bounded contract as owner search: only the literal prefix is scanned.
    pub(crate) fn search(
        &self,
        query: &NameSearch,
        category: u8,
        limit: usize,
    ) -> Result<Vec<(u32, &str)>> {
        let Some(entries) = self.by_category.get(&category) else {
            return Ok(Vec::new());
        };
        let start = entries.partition_point(|entry| entry.folded.as_str() < query.prefix());
        let mut found = Vec::new();
        for (visited, entry) in entries[start..]
            .iter()
            .take_while(|entry| entry.folded.starts_with(query.prefix()))
            .enumerate()
        {
            if visited == MAX_SEARCH_CANDIDATES {
                bail!(crucysian_storage::Error::Conflict(
                    "public search work budget exhausted"
                ));
            }
            if query.matches_folded(&entry.folded) {
                found.push((entry.id, entry.name.as_str()));
                if found.len() == limit {
                    break;
                }
            }
        }
        Ok(found)
    }
    /// A plain containment scan, for the one small table the client expects it of.
    pub(crate) fn containing(&self, category: u8, needle: &str, limit: usize) -> Vec<(u32, &str)> {
        let needle = crucysian_domain::text::name_key(needle);
        self.by_category
            .get(&category)
            .map(|entries| {
                entries
                    .iter()
                    .filter(|entry| entry.folded.contains(&needle))
                    .take(limit)
                    .map(|entry| (entry.id, entry.name.as_str()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

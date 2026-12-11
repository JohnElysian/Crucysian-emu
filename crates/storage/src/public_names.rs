//! Names of the map and of published types, read once from the static tables so
//! the server can search them in memory instead of on the database thread.
use super::{Result, Storage};

/// Target `const.searchResult*` values.
pub const SEARCH_CONSTELLATION: u8 = 6;
pub const SEARCH_SOLAR_SYSTEM: u8 = 7;
pub const SEARCH_REGION: u8 = 8;
pub const SEARCH_STATION: u8 = 9;
pub const SEARCH_INVENTORY_TYPE: u8 = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicName {
    pub category: u8,
    pub id: u32,
    pub name: String,
}

impl Storage {
    pub fn public_static_names(&self) -> Result<Vec<PublicName>> {
        self.read(|conn| {
            let tx = conn.transaction()?;
            let mut names = Vec::new();
            for (category, sql) in [
                (
                    SEARCH_REGION,
                    "SELECT regionID,regionName FROM static_cache_1400009",
                ),
                (
                    SEARCH_CONSTELLATION,
                    "SELECT constellationID,constellationName FROM static_cache_1400010",
                ),
                (
                    SEARCH_SOLAR_SYSTEM,
                    "SELECT solarSystemID,solarSystemName FROM static_cache_1400011",
                ),
                (
                    SEARCH_STATION,
                    "SELECT stationID,stationName FROM static_cache_2209987",
                ),
                (
                    SEARCH_INVENTORY_TYPE,
                    "SELECT typeID,typeName FROM static_cache_600004 WHERE published=1",
                ),
            ] {
                let mut statement = tx.prepare(sql)?;
                let rows = statement.query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
                })?;
                for row in rows {
                    let (id, name) = row?;
                    if let (Ok(id), Some(name)) = (u32::try_from(id), name)
                        && id > 0
                        && !name.is_empty()
                    {
                        names.push(PublicName { category, id, name });
                    }
                }
            }
            tx.commit()?;
            Ok(names)
        })
    }
}

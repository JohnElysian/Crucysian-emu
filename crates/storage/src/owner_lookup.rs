//! Bounded public owner identity reads. Ownership, runtime playability and
//! pending deletion do not change a character's public name or bloodline.
//! An existing character without origin metadata is unknown, never omitted.
use super::{Error, Result, Storage};
use crucysian_domain::name_search::MAX_SEARCH_CANDIDATES;
use rusqlite::{Transaction, TransactionBehavior, types::ValueRef};
use std::collections::BTreeSet;

pub const MAX_OWNER_LOOKUP: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OrganizationScope {
    Corporations,
    Alliances,
    Both,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicCharacterOwner {
    pub character_id: u32,
    pub name: String,
    pub bloodline_id: u32,
    pub gender_id: u8,
    pub catalog_generation: u64,
    pub catalog_manifest_sha256: [u8; 32],
}

impl Storage {
    /// Player corporations and alliances by name, in every script and letter
    /// case: `(id, name, typeID)`. Uses the name-key index as a range.
    pub fn search_organizations(
        &self,
        pattern: crucysian_domain::name_search::NameSearch,
        limit: usize,
        scope: OrganizationScope,
    ) -> Result<Vec<(u32, String, u32)>> {
        use super::name_keys::{NameKind, with_prefix};
        self.read(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let mut found = Vec::new();
            let mut budget = MAX_SEARCH_CANDIDATES;
            for (kind, type_id, sql) in [
                (NameKind::Corporation, 2, "SELECT name FROM player_corporations WHERE corporation_id=?1"),
                (NameKind::Alliance, 16159, "SELECT name FROM alliances WHERE alliance_id=?1"),
            ] {
                if (scope == OrganizationScope::Corporations && kind == NameKind::Alliance)
                    || (scope == OrganizationScope::Alliances && kind == NameKind::Corporation)
                {
                    continue;
                }
                if found.len() == limit { break; }
                for (owner, key) in with_prefix(&tx, kind, pattern.prefix(), budget + 1)? {
                    if budget == 0 {
                        return Err(Error::Conflict("public search work budget exhausted"));
                    }
                    budget -= 1;
                    if pattern.matches_folded(&key) {
                        let name: String = tx.prepare_cached(sql)?.query_row([owner], |r| r.get(0))?;
                        let owner = u32::try_from(owner)
                            .map_err(|_| Error::Integrity("invalid organization identity".into()))?;
                        found.push((owner, name, type_id));
                        if found.len() == limit { break; }
                    }
                }
            }
            tx.commit()?;
            Ok(found)
        })
    }
    pub fn search_public_character_owners(
        &self,
        pattern: crucysian_domain::name_search::NameSearch,
        limit: usize,
    ) -> Result<Vec<PublicCharacterOwner>> {
        if limit == 0 || limit > crucysian_domain::name_search::MAX_SEARCH_RESULTS {
            return Err(Error::Invalid("public character search bounds"));
        }
        self.read(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let mut requested = BTreeSet::new();
            let candidates = super::name_keys::with_prefix(
                &tx,
                super::name_keys::NameKind::Character,
                pattern.prefix(),
                MAX_SEARCH_CANDIDATES + 1,
            )?;
            for (scanned, (value, key)) in candidates.into_iter().enumerate() {
                if scanned == MAX_SEARCH_CANDIDATES {
                    return Err(Error::Conflict("public search work budget exhausted"));
                }
                if value <= 0 || value > i32::MAX as i64 {
                    return Err(Error::Integrity("invalid public search identity".into()));
                }
                if pattern.matches_folded(&key) {
                    requested.insert(value as u64);
                    if requested.len() == limit {
                        break;
                    }
                }
            }
            let result = read_public_character_owners(&tx, requested)?;
            tx.commit()?;
            Ok(result)
        })
    }
    /// One transaction, only the requested public identities. Missing IDs are
    /// omitted; incomplete existing legacy identities fail the entire read.
    /// This blocking authority call belongs on the bounded blocking worker.
    pub fn public_character_owners(
        &self,
        requested: Vec<u64>,
    ) -> Result<Vec<PublicCharacterOwner>> {
        if requested.len() > MAX_OWNER_LOOKUP
            || requested.iter().any(|&id| id == 0 || id > i32::MAX as u64)
        {
            return Err(Error::Invalid("public owner lookup bounds"));
        }
        let requested = requested.into_iter().collect::<BTreeSet<_>>();
        self.read(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let result = read_public_character_owners(&tx, requested)?;
            tx.commit()?;
            Ok(result)
        })
    }
}

/// Uses the caller's read snapshot for both search and owner identity reads.
fn read_public_character_owners(
    tx: &Transaction<'_>,
    requested: BTreeSet<u64>,
) -> Result<Vec<PublicCharacterOwner>> {
    let mut result = Vec::with_capacity(requested.len());
    {
        let mut query = tx.prepare_cached(
            "SELECT c.name,p.bloodline_id,p.gender_id,p.catalog_generation,
          p.catalog_manifest_sha256,w.kind
         FROM characters c LEFT JOIN character_profiles p ON p.character_id=c.id
         LEFT JOIN world_ids w ON w.id=c.id WHERE c.id=?1",
        )?;
        for character in requested {
            let mut rows = query.query([character as i64])?;
            let Some(row) = rows.next()? else { continue };
            let name = match row.get_ref(0)? {
                ValueRef::Text(bytes)
                    if !bytes.is_empty() && bytes.len() <= 1024 && !bytes.contains(&0) =>
                {
                    std::str::from_utf8(bytes)
                        .map_err(|_| Error::Integrity("invalid public character name".into()))?
                        .to_owned()
                }
                _ => return Err(Error::Integrity("invalid public character name".into())),
            };
            if matches!(row.get_ref(1)?, ValueRef::Null) {
                return Err(Error::IncompleteCharacterProfile);
            }
            let positive = |index| match row.get_ref(index)? {
                ValueRef::Integer(value) if value > 0 => Ok(value as u64),
                _ => Err(Error::Integrity("invalid public character identity".into())),
            };
            let bloodline_id = u32::try_from(positive(1)?)
                .map_err(|_| Error::Integrity("public bloodline exceeds I4".into()))?;
            if bloodline_id > i32::MAX as u32 {
                return Err(Error::Integrity("public bloodline exceeds I4".into()));
            }
            let gender_id = match row.get_ref(2)? {
                ValueRef::Integer(gender @ 0..=1) => gender as u8,
                _ => {
                    return Err(Error::Integrity("invalid public character gender".into()));
                }
            };
            let catalog_generation = positive(3)?;
            let catalog_manifest_sha256 = match row.get_ref(4)? {
                ValueRef::Blob(bytes) if bytes.len() == 32 => {
                    bytes.try_into().expect("length checked")
                }
                _ => {
                    return Err(Error::Integrity(
                        "invalid public character publication".into(),
                    ));
                }
            };
            if !matches!(row.get_ref(5)?, ValueRef::Text(b"character")) {
                return Err(Error::Integrity(
                    "public character world identity missing".into(),
                ));
            }
            result.push(PublicCharacterOwner {
                character_id: character as u32,
                name,
                bloodline_id,
                gender_id,
                catalog_generation,
                catalog_manifest_sha256,
            });
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn an_exhausted_organization_prefix_never_returns_a_false_empty_result() -> Result<()> {
        use crucysian_domain::{ids, name_search::NameSearch};
        let dir = tempfile::tempdir()?;
        let db = crate::characters::tests::fixture(&dir.path().join("organizations.sqlite"))?;
        let creator = db.create_character_transaction(crate::characters::tests::command(1, "Founder", 1))?.character_id;
        db.call(move |conn| {
            let tx = conn.transaction()?;
            {
                let mut insert = tx.prepare("INSERT INTO player_corporations(corporation_id,name,ticker,description,url,ceo_id,creator_id,station_id,shares,member_limit,allowed_races,tax_rate,is_recruiting,created_filetime)
                    VALUES(?1,?2,?3,'','',?4,?4,6,1000,10,1,0,0,1)")?;
                for i in 0..=MAX_SEARCH_CANDIDATES {
                    let name = if i == MAX_SEARCH_CANDIDATES { "River West".into() } else { format!("River {i:05}") };
                    insert.execute(rusqlite::params![ids::FIRST_PLAYER_CORPORATION + i as i64, name, format!("R{i:04}"), creator])?;
                }
            }
            tx.commit()?;
            Ok(())
        })?;
        db.initialize_name_keys()?;
        let search = |s| db.search_organizations(NameSearch::parse(s).unwrap(), 500, OrganizationScope::Both);
        assert_eq!(search("River West")?.len(), 1);
        assert_eq!(search("River*")?.len(), 500);
        assert!(matches!(search("River* West*"), Err(Error::Conflict("public search work budget exhausted"))));
        Ok(())
    }

    #[test]
    fn requested_public_identity_survives_pending_deletion_and_incomplete_is_not_absent()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("owners.sqlite");
        let db = crate::characters::tests::fixture(&path)?;
        let first = db.create_character_transaction(crate::characters::tests::command(
            1,
            "First Public",
            1,
        ))?;
        let second = db.create_character_transaction(crate::characters::tests::command(
            2,
            "Other Account",
            2,
        ))?;
        let rows = db.public_character_owners(vec![
            second.character_id,
            first.character_id,
            first.character_id,
            123,
        ])?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "First Public");
        assert_eq!(rows[1].name, "Other Account");
        assert_eq!(rows[0].catalog_manifest_sha256, [0xab; 32]);
        let search = |name| crucysian_domain::name_search::NameSearch::parse(name).unwrap();
        assert_eq!(
            db.search_public_character_owners(search("FIRST PUBLIC"), 500)?,
            vec![rows[0].clone()]
        );
        assert_eq!(
            db.search_public_character_owners(search("Fi* Pub*"), 500)?,
            vec![rows[0].clone()]
        );
        assert!(
            db.search_public_character_owners(search("First%"), 500)?
                .is_empty()
        );
        assert!(db.search_public_character_owners(search("Fi*"), 0).is_err());
        let conn = Connection::open(&path)?;
        crate::character_publication::register_unfenced(&conn)?;
        let plan: String = conn.prepare_cached("EXPLAIN QUERY PLAN SELECT owner_id,name_key FROM name_keys WHERE kind=2 AND name_key>=?1 AND name_key<?2 ORDER BY name_key LIMIT 500")?.query_row(["fi", "fi\u{10FFFF}"], |row| row.get(3),
        )?;
        assert!(plan.contains("SEARCH") && plan.contains("PRIMARY KEY"), "{plan}");
        // Every script and letter case finds the same pilot.
        let cyrillic = db.create_character_transaction(crate::characters::tests::command(
            1,
            "Иван Петров",
            3,
        ))?;
        assert_eq!(
            db.search_public_character_owners(search("иван*"), 500)?[0].character_id,
            cyrillic.character_id as u32
        );
        assert!(matches!(
            db.create_character_transaction(crate::characters::tests::command(2, "ИВАН ПЕТРОВ", 4)),
            Err(Error::Conflict("character name already exists"))
        ));
        conn.prepare_cached("UPDATE characters SET delete_prepare_time=100 WHERE id=?1")?.execute([first.character_id as i64],
        )?;
        assert!(db.character_state_snapshot(1, first.character_id).is_err());
        assert_eq!(
            db.public_character_owners(vec![first.character_id])?[0],
            rows[0]
        );
        assert_eq!(
            db.search_public_character_owners(search("First*"), 500)?,
            vec![rows[0].clone()]
        );
        conn.prepare_cached("UPDATE characters SET name='Renamed Public' WHERE id=?1")?.execute([first.character_id as i64],
        )?;
        conn.prepare_cached("UPDATE name_keys SET name_key='renamed public' WHERE kind=2 AND owner_id=?1")?.execute([first.character_id as i64],
        )?;
        assert!(
            db.search_public_character_owners(search("First*"), 500)?
                .is_empty()
        );
        let renamed = db.search_public_character_owners(search("Renamed*"), 500)?;
        assert_eq!(renamed.len(), 1);
        assert_eq!(renamed[0].name, "Renamed Public");
        assert_eq!(renamed[0].character_id, first.character_id as u32);

        // A broad prefix with no full matches must fail explicitly once the
        // scan budget is exceeded, rather than returning an incomplete empty set.
        conn.execute_batch("BEGIN")?;
        {
            let mut insert =
                conn.prepare_cached("INSERT INTO characters(id,account_id,name) VALUES(?1,1,?2)")?;
            for i in 0..MAX_SEARCH_CANDIDATES {
                insert.execute(rusqlite::params![
                    96_000_000 + i as i64,
                    format!("Candidate {i:05}")
                ])?;
            }
        }
        conn.execute_batch("COMMIT")?;
        db.initialize_name_keys()?;
        assert!(
            db.search_public_character_owners(search("Candidate* Zzz*"), 500)?
                .is_empty()
        );
        conn.prepare_cached("INSERT INTO characters(id,account_id,name) VALUES(96008192,1,'Candidate 08192')")?.execute([],
        )?;
        db.initialize_name_keys()?;
        assert!(matches!(
            db.search_public_character_owners(search("Candidate* Zzz*"), 500),
            Err(Error::Conflict("public search work budget exhausted"))
        ));
        conn.prepare_cached("INSERT INTO characters(id,account_id,name) VALUES(97000000,1,'Legacy Public')")?.execute([],
        )?;
        db.initialize_name_keys()?;
        assert!(matches!(
            db.public_character_owners(vec![97_000_000]),
            Err(Error::IncompleteCharacterProfile)
        ));
        assert!(matches!(
            db.search_public_character_owners(search("Legacy*"), 500),
            Err(Error::IncompleteCharacterProfile)
        ));
        assert!(matches!(
            db.public_character_owners(vec![second.character_id, 97_000_000]),
            Err(Error::IncompleteCharacterProfile)
        ));
        assert!(db.public_character_owners(vec![0]).is_err());
        assert!(
            db.public_character_owners(vec![i32::MAX as u64 + 1])
                .is_err()
        );
        assert!(
            db.public_character_owners(vec![1; MAX_OWNER_LOOKUP + 1])
                .is_err()
        );
        assert!(db.public_character_owners(vec![])?.is_empty());
        drop(conn);
        db.shutdown()?;
        Ok(())
    }
}

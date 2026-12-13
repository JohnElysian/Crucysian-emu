//! The client details one published universe was built against. The universe
//! builder writes this file beside the database, and the server takes these
//! details from it instead of working them out from the client.
use crate::{Config, read_config, write_atomically};
use anyhow::{Context, Result, ensure};
use crucysian_cache::string_table_hash;
use crucysian_domain::compatibility::{
    TARGET_BUILD, TARGET_CRYPTO_PACK, is_sha256_hex, matches_target_marshal_table,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// The profile's file name, beside the database.
pub const CLIENT_PROFILE_FILE: &str = "client-profile.json";
/// The profile layout this build reads and writes.
pub const CLIENT_PROFILE_FORMAT: u32 = 1;
/// What every profile problem tells the player to do.
const OPEN_SETUP: &str = "Open Setup.bat.";

impl Config {
    /// This universe's client profile, beside its database.
    pub fn client_profile_path(&self) -> PathBuf {
        Path::new(&self.runtime.database).with_file_name(CLIENT_PROFILE_FILE)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientProfile {
    pub format: u32,
    pub build: u32,
    pub version: String,
    pub codename: String,
    pub region: String,
    pub crypto_pack: String,
    /// The static publication this profile was made for.
    pub static_generation: u64,
    pub static_manifest_sha256: String,
    /// The client's marshal string table, in order.
    pub marshal_strings: Vec<String>,
    pub bloodline_constants: BloodlineConstants,
}

impl ClientProfile {
    /// Read the file and check it on its own, without a database.
    pub fn read(path: &Path) -> Result<Self> {
        ensure!(
            path.is_file(),
            "The client details for this universe ({}) are missing. {OPEN_SETUP}",
            path.display()
        );
        let damaged = || {
            format!(
                "The client details in {} are damaged. {OPEN_SETUP}",
                path.display()
            )
        };
        let profile: Self = serde_json::from_str(&read_config(path).with_context(damaged)?)
            .with_context(damaged)?;
        profile.validate().with_context(damaged)?;
        Ok(profile)
    }
    /// Read the file and check it was made for this static publication.
    pub fn load(
        path: &Path,
        generation: u64,
        manifest_sha256: &str,
        string_table_sha256: &str,
    ) -> Result<Self> {
        let profile = Self::read(path)?;
        profile
            .check_publication(generation, manifest_sha256, string_table_sha256)
            .with_context(|| {
                format!(
                    "The client details in {} do not match this universe. {OPEN_SETUP}",
                    path.display()
                )
            })?;
        Ok(profile)
    }
    /// The publication's generation, manifest and marshal string table are this profile's.
    pub fn check_publication(
        &self,
        generation: u64,
        manifest_sha256: &str,
        string_table_sha256: &str,
    ) -> Result<()> {
        ensure!(
            self.static_generation == generation,
            "made for static generation {}, not {generation}",
            self.static_generation
        );
        ensure!(
            self.static_manifest_sha256 == manifest_sha256,
            "made for another static publication"
        );
        ensure!(
            string_table_hash(&self.marshal_strings) == string_table_sha256,
            "the marshal string table differs from the publication's"
        );
        Ok(())
    }
    /// Write the whole file beside its place, then move it in.
    pub fn write(&self, path: &Path) -> Result<()> {
        self.validate()?;
        write_atomically(path, &(serde_json::to_string_pretty(self)? + "\n"))
    }
    /// The marshal string table as the wire uses it: one byte string per entry.
    pub fn marshal_table(&self) -> Vec<Vec<u8>> {
        self.marshal_strings
            .iter()
            .map(|s| s.as_bytes().to_vec())
            .collect()
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            self.format == CLIENT_PROFILE_FORMAT,
            "profile format {} is not {CLIENT_PROFILE_FORMAT}",
            self.format
        );
        ensure!(
            self.build == TARGET_BUILD && self.crypto_pack == TARGET_CRYPTO_PACK,
            "made for build {} ({}), not {TARGET_BUILD} ({TARGET_CRYPTO_PACK})",
            self.build,
            self.crypto_pack
        );
        ensure!(
            self.static_generation > 0 && is_sha256_hex(&self.static_manifest_sha256),
            "invalid static publication identity"
        );
        ensure!(
            matches_target_marshal_table(&self.marshal_table()),
            "the marshal string table is not the target client's"
        );
        self.bloodline_constants.validate()
    }
}

/// Bloodline to character type, as the client's own constants give them, with the
/// hashes of the client sources they came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BloodlineConstants {
    entries: Vec<(u32, u32)>,
    blue_sha256: String,
    evelib_sha256: String,
    encrypted_member_sha256: String,
    decoded_module_sha256: String,
    mapping_sha256: String,
}

impl BloodlineConstants {
    /// Entries in bloodline order; the mapping digest is computed from them.
    pub fn new(
        entries: Vec<(u32, u32)>,
        blue_sha256: String,
        evelib_sha256: String,
        encrypted_member_sha256: String,
        decoded_module_sha256: String,
    ) -> Self {
        let mapping_sha256 = mapping_digest(&entries);
        Self {
            entries,
            blue_sha256,
            evelib_sha256,
            encrypted_member_sha256,
            decoded_module_sha256,
            mapping_sha256,
        }
    }
    pub fn entries(&self) -> &[(u32, u32)] {
        &self.entries
    }
    pub fn blue_sha256(&self) -> &str {
        &self.blue_sha256
    }
    pub fn evelib_sha256(&self) -> &str {
        &self.evelib_sha256
    }
    pub fn encrypted_member_sha256(&self) -> &str {
        &self.encrypted_member_sha256
    }
    pub fn decoded_module_sha256(&self) -> &str {
        &self.decoded_module_sha256
    }
    pub fn mapping_sha256(&self) -> &str {
        &self.mapping_sha256
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.entries.is_empty()
                && self.entries[0].0 > 0
                && self.entries.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "bloodline constants are empty or out of order"
        );
        ensure!(
            [
                &self.blue_sha256,
                &self.evelib_sha256,
                &self.encrypted_member_sha256,
                &self.decoded_module_sha256,
            ]
            .iter()
            .all(|hash| is_sha256_hex(hash)),
            "invalid bloodline source hash"
        );
        ensure!(
            self.mapping_sha256 == mapping_digest(&self.entries),
            "bloodline mapping digest differs from its entries"
        );
        Ok(())
    }
}

/// One `bloodline:type` line per entry, in order.
fn mapping_digest(entries: &[(u32, u32)]) -> String {
    let mut digest = Sha256::new();
    for (bloodline, type_id) in entries {
        digest.update(format!("{bloodline}:{type_id}\n").as_bytes());
    }
    base16ct::lower::encode_string(&digest.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: char) -> String {
        byte.to_string().repeat(64)
    }
    fn profile() -> ClientProfile {
        ClientProfile {
            format: CLIENT_PROFILE_FORMAT,
            build: TARGET_BUILD,
            version: "7.31".into(),
            codename: "EVE-EVE-TRANQUILITY".into(),
            region: "ccp".into(),
            crypto_pack: TARGET_CRYPTO_PACK.into(),
            static_generation: 1,
            static_manifest_sha256: hash('a'),
            marshal_strings: (0..195).map(|i| format!("entry-{i}")).collect(),
            bloodline_constants: BloodlineConstants::new(
                vec![(1, 101), (2, 102)],
                hash('b'),
                hash('c'),
                hash('d'),
                hash('e'),
            ),
        }
    }

    #[test]
    fn a_missing_profile_sends_the_player_to_setup() {
        let dir = tempfile::tempdir().unwrap();
        let error = ClientProfile::read(&dir.path().join(CLIENT_PROFILE_FILE)).unwrap_err();
        assert!(format!("{error:#}").contains(OPEN_SETUP));
    }

    #[test]
    fn only_the_publication_it_was_made_for_matches() {
        let profile = profile();
        let strings = string_table_hash(&profile.marshal_strings);
        assert!(profile.check_publication(1, &hash('a'), &strings).is_ok());
        assert!(profile.check_publication(2, &hash('a'), &strings).is_err());
        assert!(profile.check_publication(1, &hash('f'), &strings).is_err());
        assert!(
            profile
                .check_publication(1, &hash('a'), &hash('0'))
                .is_err()
        );
    }

    #[test]
    fn a_profile_is_rejected_unless_it_is_the_target_clients() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CLIENT_PROFILE_FILE);
        // A made-up string table is not the target client's, so nothing writes it.
        assert!(profile().write(&path).is_err());
        assert!(!path.exists());
        std::fs::write(&path, serde_json::to_vec(&profile()).unwrap()).unwrap();
        let error = ClientProfile::read(&path).unwrap_err();
        assert!(format!("{error:#}").contains("not the target client"));
        assert!(format!("{error:#}").contains(OPEN_SETUP));
    }

    #[test]
    fn bloodline_constants_must_match_their_digest_and_order() {
        let good = profile().bloodline_constants;
        assert!(good.validate().is_ok());
        let mut changed = good.clone();
        changed.entries[1].1 = 999;
        assert!(changed.validate().is_err());
        let unordered = BloodlineConstants::new(
            vec![(2, 102), (1, 101)],
            hash('b'),
            hash('c'),
            hash('d'),
            hash('e'),
        );
        assert!(unordered.validate().is_err());
        let bad_hash = BloodlineConstants::new(
            vec![(1, 101)],
            "B".repeat(64),
            hash('c'),
            hash('d'),
            hash('e'),
        );
        assert!(bad_hash.validate().is_err());
    }
}

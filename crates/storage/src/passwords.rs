//! Account passwords. Argon2id at its memory-hard default cost, a fresh salt per
//! hash, and a server pepper as Argon2's secret: the pepper never enters the
//! database, so a copied database cannot be attacked offline. The pepper's key id
//! travels in the hash (`keyid=`), so peppers rotate and an older hash is replaced
//! on its next successful login. Each hash is bound to its username (`data=`), so a
//! hash moved to another account never verifies. Stored as the standard PHC string.
use super::{Error, Result};
use argon2::{
    Algorithm, Argon2, AssociatedData, KeyId, Params, ParamsBuilder, PasswordHash,
    PasswordHasher, PasswordVerifier, Version, password_hash::SaltString,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use zeroize::Zeroizing;

pub const PEPPER_BYTES: usize = 32;
const SALT_BYTES: usize = 16;
/// The id of a freshly generated keyring's only key.
const FIRST_KEY_ID: &str = "k1";

/// The server's password peppers: the active key hashes new passwords, the others
/// still verify the hashes made with them.
pub struct PepperKeyring {
    active: String,
    keys: BTreeMap<String, Zeroizing<[u8; PEPPER_BYTES]>>,
}
impl PepperKeyring {
    /// One fresh key from the operating system's secure generator.
    pub fn generate() -> Result<Self> {
        let mut key = Zeroizing::new([0u8; PEPPER_BYTES]);
        getrandom::fill(&mut *key).map_err(|_| Error::Password)?;
        Ok(Self {
            active: FIRST_KEY_ID.into(),
            keys: BTreeMap::from([(FIRST_KEY_ID.to_owned(), key)]),
        })
    }
    /// `{"active": "<id>", "keys": {"<id>": "<64 hex digits>", ...}}`.
    pub fn from_json(text: &str) -> Result<Self> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|_| Error::Invalid("pepper file is not JSON"))?;
        let active = value
            .get("active")
            .and_then(serde_json::Value::as_str)
            .filter(|id| valid_key_id(id))
            .ok_or(Error::Invalid("pepper file has no valid active key id"))?
            .to_owned();
        let mut keys = BTreeMap::new();
        for (id, hex) in value
            .get("keys")
            .and_then(serde_json::Value::as_object)
            .ok_or(Error::Invalid("pepper file has no keys"))?
        {
            let hex = hex.as_str().ok_or(Error::Invalid("pepper key is not text"))?;
            if !valid_key_id(id) || hex.len() != PEPPER_BYTES * 2 {
                return Err(Error::Invalid("pepper key is not 32 bytes of hex"));
            }
            let mut key = Zeroizing::new([0u8; PEPPER_BYTES]);
            for (byte, pair) in key.iter_mut().zip(hex.as_bytes().chunks(2)) {
                let pair = std::str::from_utf8(pair).map_err(|_| Error::Invalid("pepper hex"))?;
                *byte = u8::from_str_radix(pair, 16).map_err(|_| Error::Invalid("pepper hex"))?;
            }
            keys.insert(id.clone(), key);
        }
        if !keys.contains_key(&active) {
            return Err(Error::Invalid("pepper file's active key is missing"));
        }
        Ok(Self { active, keys })
    }
    pub fn to_json(&self) -> Zeroizing<String> {
        let keys: serde_json::Map<String, serde_json::Value> = self
            .keys
            .iter()
            .map(|(id, key)| {
                let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
                (id.clone(), serde_json::Value::String(hex))
            })
            .collect();
        Zeroizing::new(
            serde_json::json!({"active": self.active, "keys": keys}).to_string(),
        )
    }
    fn key(&self, id: &str) -> Option<&[u8]> {
        self.keys.get(id).map(|key| key.as_slice())
    }
}
fn valid_key_id(id: &str) -> bool {
    (1..=Params::MAX_KEYID_LEN).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}
/// What binds a hash to its account.
fn binding(username: &str) -> Result<AssociatedData> {
    let digest = Sha256::new()
        .chain_update(b"crucysian account\0")
        .chain_update(username.as_bytes())
        .finalize();
    AssociatedData::new(&digest).map_err(|_| Error::Password)
}
pub(crate) fn hash(keyring: &PepperKeyring, username: &str, password: &str) -> Result<String> {
    let mut salt = [0u8; SALT_BYTES];
    getrandom::fill(&mut salt).map_err(|_| Error::Password)?;
    let salt = SaltString::encode_b64(&salt).map_err(|_| Error::Password)?;
    let params = ParamsBuilder::new()
        .keyid(KeyId::new(keyring.active.as_bytes()).map_err(|_| Error::Password)?)
        .data(binding(username)?)
        .build()
        .map_err(|_| Error::Password)?;
    let key = keyring.key(&keyring.active).ok_or(Error::Password)?;
    Ok(
        Argon2::new_with_secret(key, Algorithm::Argon2id, Version::V0x13, params)
            .map_err(|_| Error::Password)?
            .hash_password(password.as_bytes(), &salt)
            .map_err(|_| Error::Password)?
            .to_string(),
    )
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verified {
    /// `rehash`: made with an older pepper or cost; replace it now the password is known.
    Valid { rehash: bool },
    Invalid,
}
pub(crate) fn verify(
    keyring: &PepperKeyring,
    username: &str,
    stored: &str,
    password: &str,
) -> Verified {
    (|| -> Option<Verified> {
        let parsed = PasswordHash::new(stored).ok()?;
        let params = Params::try_from(&parsed).ok()?;
        if params.data() != binding(username).ok()?.as_bytes() {
            return Some(Verified::Invalid);
        }
        let key_id = std::str::from_utf8(params.keyid()).ok()?;
        let key = keyring.key(key_id)?;
        let current = Params::default();
        let rehash = key_id != keyring.active
            || params.m_cost() != current.m_cost()
            || params.t_cost() != current.t_cost()
            || params.p_cost() != current.p_cost();
        Argon2::new_with_secret(key, Algorithm::Argon2id, Version::V0x13, params)
            .ok()?
            .verify_password(password.as_bytes(), &parsed)
            .ok()
            .map(|()| Verified::Valid { rehash })
    })()
    .unwrap_or(Verified::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peppered_hashes_verify_only_with_their_pepper_password_and_account() -> Result<()> {
        let keyring = PepperKeyring::generate()?;
        let stored = hash(&keyring, "pilot", "test1")?;
        assert!(stored.starts_with("$argon2id$") && stored.contains("keyid=") && stored.contains("data="));
        assert_eq!(verify(&keyring, "pilot", &stored, "test1"), Verified::Valid { rehash: false });
        assert_eq!(verify(&keyring, "pilot", &stored, "test2"), Verified::Invalid);
        // Bound to its account: the same hash under another name never verifies.
        assert_eq!(verify(&keyring, "other", &stored, "test1"), Verified::Invalid);
        // Without the pepper (a copied database alone) it never verifies.
        assert_eq!(verify(&PepperKeyring::generate()?, "pilot", &stored, "test1"), Verified::Invalid);
        assert_eq!(verify(&keyring, "pilot", "not a hash", "test1"), Verified::Invalid);
        // A rotated keyring still verifies the old hash and asks for a rehash.
        let mut rotated = PepperKeyring::from_json(&keyring.to_json())?;
        let fresh = PepperKeyring::generate()?;
        rotated.keys.insert("k2".into(), fresh.keys["k1"].clone());
        rotated.active = "k2".into();
        assert_eq!(verify(&rotated, "pilot", &stored, "test1"), Verified::Valid { rehash: true });
        let renewed = hash(&rotated, "pilot", "test1")?;
        assert_eq!(verify(&rotated, "pilot", &renewed, "test1"), Verified::Valid { rehash: false });
        Ok(())
    }
}

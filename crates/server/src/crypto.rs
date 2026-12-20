//! Native-compatible CryptoAPI primitives. Inputs are already marshalled by the wire layer.
//! Build 360229 Crypto.py supplies 3DES/CBC, zero default IV and per-message final padding.
use anyhow::{Context, Result, bail, ensure};
use cbc::cipher::{BlockModeDecrypt, BlockModeEncrypt, InnerIvInit, KeyInit, block_padding::Pkcs7};
use crucysian_domain::compatibility::NETWORK_KEY_BITS;
use rsa::{PrivateKey, pkcs8::DecodePrivateKey, traits::PublicKeyParts};
use std::{fs, path::Path};
use zeroize::{ZeroizeOnDrop, Zeroizing};

pub struct NetworkIdentity(PrivateKey);
impl NetworkIdentity {
    pub fn load(path: &Path) -> Result<Self> {
        let pem = Zeroizing::new(fs::read_to_string(path).context("Cannot read server identity")?);
        let key = PrivateKey::from_pkcs8_pem(&pem).context("Invalid server identity")?;
        key.validate().context("Invalid RSA private components")?;
        ensure!(
            key.n().bit_width() as usize == NETWORK_KEY_BITS,
            "This server needs a fresh installation with a {NETWORK_KEY_BITS}-bit network key. Existing keys were preserved."
        );
        Ok(Self(key))
    }
    /// Native PUBLICKEYBLOB for the exact Crucible network profile (not the code-signing key).
    pub fn public_key_blob(&self) -> Result<Vec<u8>> {
        let exponent = self.0.e().to_le_bytes_trimmed_vartime();
        ensure!(exponent.len() <= 4, "Unsupported network RSA exponent");
        let mut out = vec![6, 2, 0, 0, 0, 0xa4, 0, 0, b'R', b'S', b'A', b'1'];
        out.extend_from_slice(&self.0.n().bit_width().to_le_bytes());
        let mut public_exponent = [0; 4];
        public_exponent[..exponent.len()].copy_from_slice(&exponent);
        out.extend_from_slice(&public_exponent);
        out.extend_from_slice(&self.0.n().to_le_bytes());
        Ok(out)
    }
    pub fn unwrap_session(&self, blob: &[u8]) -> Result<SessionCipher> {
        let bytes = self.unwrap_material(blob)?;
        let schedule = des::TdesEde3::new_from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid session key"))?;
        Ok(SessionCipher { schedule })
    }
    fn unwrap_material(&self, blob: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        // BLOBHEADER followed by ALG_ID then little-endian RSA PKCS#1 v1.5 ciphertext.
        ensure!(
            blob.len() == 12 + self.0.size(),
            "Invalid session-key blob length"
        );
        ensure!(
            blob[..12] == [1, 2, 0, 0, 3, 0x66, 0, 0, 0, 0xa4, 0, 0],
            "Unsupported session-key blob"
        );
        let mut encrypted = blob[12..].to_vec();
        encrypted.reverse();
        let key = Zeroizing::new(
            self.0
                .pkcs1v15_decrypt(&encrypted)
                .context("Session-key unwrap failed")?,
        );
        ensure!(key.len() == 24, "Invalid 3DES session-key size");
        Ok(key)
    }
    /// CryptoAPI signatures are little endian. Verification is never bypassed.
    pub fn sign_marshaled(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut signature = self
            .0
            .pkcs1v15_sign::<sha1::Sha1>(bytes)
            .context("Handshake signing failed")?;
        signature.reverse();
        Ok(signature)
    }
}

// The immutable cipher schedule belongs to this one connection and is
// zeroized on drop by the library. CBC state is always fresh per frame.
#[derive(ZeroizeOnDrop)]
pub struct SessionCipher {
    schedule: des::TdesEde3,
}
impl SessionCipher {
    /// Frame sizes are bounded by the caller's configured session limits.
    pub fn encrypt(&self, plain: &[u8]) -> Result<Vec<u8>> {
        let cipher = cbc::Encryptor::inner_iv_init(&self.schedule, &Default::default());
        Ok(cipher.encrypt_padded_vec::<Pkcs7>(plain))
    }
    pub fn decrypt(&self, encrypted: &[u8]) -> Result<Vec<u8>> {
        if encrypted.is_empty() || !encrypted.len().is_multiple_of(8) {
            bail!("Invalid encrypted message length");
        }
        let cipher = cbc::Decryptor::inner_iv_init(&self.schedule, &Default::default());
        cipher
            .decrypt_padded_vec::<Pkcs7>(encrypted)
            .map_err(|_| anyhow::anyhow!("Invalid encrypted message"))
    }
}

/// One disposable key per test process. Exercise the same import and full-size
/// SIMPLEBLOB as a newly installed client, without persisting a fixture key.
#[cfg(test)]
pub(crate) fn handshake_fixture() -> (NetworkIdentity, Vec<u8>) {
    use rsa::pkcs8::{EncodePrivateKey, LineEnding};
    use std::sync::LazyLock;
    static KEY: LazyLock<NetworkIdentity> = LazyLock::new(|| {
        let private = PrivateKey::new(&mut getrandom::SysRng, NETWORK_KEY_BITS).unwrap();
        let keyfile = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            keyfile.path(),
            private.to_pkcs8_pem(LineEnding::LF).unwrap().as_bytes(),
        )
        .unwrap();
        NetworkIdentity::load(keyfile.path()).unwrap()
    });
    let mut session = vec![1, 2, 0, 0, 3, 0x66, 0, 0, 0, 0xa4, 0, 0];
    let key: [u8; 24] = std::array::from_fn(|i| i as u8 + 1);
    let encrypted = KEY.0.to_public_key().pkcs1v15_encrypt(&key).unwrap();
    session.extend(encrypted.into_iter().rev());
    (NetworkIdentity(KEY.0.clone()), session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::BoxedUint;
    fn unhex(s: &str) -> Vec<u8> {
        s.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
            .collect()
    }
    #[test]
    fn independent_windows_cryptoapi_fixture() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/cryptoapi-disposable.json")).unwrap();
        let bytes = |name: &str| unhex(fixture[name].as_str().unwrap());
        let blob = bytes("private_blob");
        assert_eq!(
            &blob[..12],
            &[7, 2, 0, 0, 0, 0xa4, 0, 0, b'R', b'S', b'A', b'2']
        );
        let size = u32::from_le_bytes(blob[12..16].try_into().unwrap()) as usize / 8;
        let e = BoxedUint::from(u32::from_le_bytes(blob[16..20].try_into().unwrap()));
        let n = BoxedUint::from_le_slice_vartime(&blob[20..20 + size]);
        let p = BoxedUint::from_le_slice_vartime(&blob[20 + size..20 + size + size / 2]);
        let q = BoxedUint::from_le_slice_vartime(&blob[20 + size + size / 2..20 + 2 * size]);
        let d = BoxedUint::from_le_slice_vartime(&blob[20 + size * 7 / 2..20 + size * 9 / 2]);
        let identity = NetworkIdentity(PrivateKey::from_components(n, e, d, vec![p, q]).unwrap());
        // The archived interoperability vector is useful for checking byte order,
        // but its old key is no longer accepted as a server identity.
        use rsa::pkcs8::{EncodePrivateKey, LineEnding};
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            file.path(),
            identity.0.to_pkcs8_pem(LineEnding::LF).unwrap().as_bytes(),
        )
        .unwrap();
        assert!(NetworkIdentity::load(file.path()).is_err());
        assert_eq!(identity.public_key_blob().unwrap(), bytes("public_blob"));
        let cipher = identity
            .unwrap_session(&bytes("session_simpleblob"))
            .unwrap();
        assert_eq!(
            identity
                .unwrap_material(&bytes("session_simpleblob"))
                .unwrap()
                .as_slice(),
            &bytes("session_plaintext_blob")[12..]
        );
        assert_eq!(
            cipher.encrypt(&bytes("message")).unwrap(),
            bytes("ciphertext")
        );
        assert_eq!(
            cipher.decrypt(&bytes("ciphertext")).unwrap(),
            bytes("message")
        );
        assert_eq!(
            identity.sign_marshaled(&bytes("message")).unwrap(),
            bytes("signature")
        );
        assert!(cipher.decrypt(&[0; 7]).is_err());
        let mut bad = bytes("session_simpleblob");
        bad[4] ^= 1;
        assert!(identity.unwrap_session(&bad).is_err());
    }
}

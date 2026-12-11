//! Native-compatible CryptoAPI primitives. Inputs are already marshalled by the wire layer.
//! Build 360229 Crypto.py supplies 3DES/CBC, zero default IV and per-message final padding.
use anyhow::{Context, Result, bail, ensure};
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use rsa::{
    Pkcs1v15Encrypt, Pkcs1v15Sign, RsaPrivateKey, pkcs8::DecodePrivateKey, traits::PublicKeyParts,
};
use sha1::Digest;
use std::{fs, path::Path};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

pub struct NetworkIdentity(RsaPrivateKey);
impl NetworkIdentity {
    pub fn load(path: &Path) -> Result<Self> {
        let pem = Zeroizing::new(fs::read_to_string(path).context("Cannot read server identity")?);
        let key = RsaPrivateKey::from_pkcs8_pem(&pem).context("Invalid server identity")?;
        key.validate().context("Invalid RSA private components")?;
        ensure!(
            key.n().bits() == 512,
            "Server identity must match Crucible's 512-bit network-key profile"
        );
        Ok(Self(key))
    }
    /// Native PUBLICKEYBLOB for the exact Crucible network profile (not the code-signing key).
    pub fn public_key_blob(&self) -> Result<Vec<u8>> {
        ensure!(self.0.n().bits() == 512, "Unsupported network RSA modulus");
        let exponent = self.0.e().to_bytes_le();
        ensure!(exponent.len() <= 4, "Unsupported network RSA exponent");
        let mut out = vec![6, 2, 0, 0, 0, 0xa4, 0, 0, b'R', b'S', b'A', b'1'];
        out.extend_from_slice(&512u32.to_le_bytes());
        let mut public_exponent = [0; 4];
        public_exponent[..exponent.len()].copy_from_slice(&exponent);
        out.extend_from_slice(&public_exponent);
        let mut modulus = self.0.n().to_bytes_le();
        modulus.resize(64, 0);
        out.extend_from_slice(&modulus);
        Ok(out)
    }
    pub fn unwrap_session(&self, blob: &[u8]) -> Result<SessionCipher> {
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
                .decrypt_blinded(&mut rsa::rand_core::OsRng, Pkcs1v15Encrypt, &encrypted)
                .context("Session-key unwrap failed")?,
        );
        ensure!(key.len() == 24, "Invalid 3DES session-key size");
        let mut key_bytes = [0; 24];
        key_bytes.copy_from_slice(&key);
        Ok(SessionCipher { key: key_bytes })
    }
    /// CryptoAPI signatures are little endian. Verification is never bypassed.
    pub fn sign_marshaled(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut signature = self
            .0
            .sign_with_rng(
                &mut rsa::rand_core::OsRng,
                Pkcs1v15Sign::new::<sha1::Sha1>(),
                &sha1::Sha1::digest(bytes),
            )
            .context("Handshake signing failed")?;
        signature.reverse();
        Ok(signature)
    }
}

#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SessionCipher {
    key: [u8; 24],
}
impl SessionCipher {
    /// Frame sizes are bounded by the caller's configured session limits.
    pub fn encrypt(&self, plain: &[u8]) -> Result<Vec<u8>> {
        let cipher = cbc::Encryptor::<des::TdesEde3>::new_from_slices(&self.key, &[0; 8])
            .map_err(|_| anyhow::anyhow!("Invalid session key"))?;
        Ok(cipher.encrypt_padded_vec_mut::<Pkcs7>(plain))
    }
    pub fn decrypt(&self, encrypted: &[u8]) -> Result<Vec<u8>> {
        if encrypted.is_empty() || !encrypted.len().is_multiple_of(8) {
            bail!("Invalid encrypted message length");
        }
        let cipher = cbc::Decryptor::<des::TdesEde3>::new_from_slices(&self.key, &[0; 8])
            .map_err(|_| anyhow::anyhow!("Invalid session key"))?;
        cipher
            .decrypt_padded_vec_mut::<Pkcs7>(encrypted)
            .map_err(|_| anyhow::anyhow!("Invalid encrypted message"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::BigUint;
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
        let e = BigUint::from(u32::from_le_bytes(blob[16..20].try_into().unwrap()));
        let n = BigUint::from_bytes_le(&blob[20..20 + size]);
        let p = BigUint::from_bytes_le(&blob[20 + size..20 + size + size / 2]);
        let q = BigUint::from_bytes_le(&blob[20 + size + size / 2..20 + 2 * size]);
        let d = BigUint::from_bytes_le(&blob[20 + size * 7 / 2..20 + size * 9 / 2]);
        let identity =
            NetworkIdentity(RsaPrivateKey::from_components(n, e, d, vec![p, q]).unwrap());
        assert_eq!(identity.public_key_blob().unwrap(), bytes("public_blob"));
        let cipher = identity
            .unwrap_session(&bytes("session_simpleblob"))
            .unwrap();
        assert_eq!(
            cipher.key.as_slice(),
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

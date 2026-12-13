//! Build-specific compatibility metadata. Filenames are source identifiers, not client assets.
use sha2::{Digest, Sha256};

/// The one client build this server speaks to.
pub const TARGET_BUILD: u32 = 360229;
/// That build's crypto pack (common.ini `cryptopack`).
pub const TARGET_CRYPTO_PACK: &str = "CryptoAPI";

/// The network key is a length-prefixed CryptoAPI blob (00282, 00954).
/// The archive signing slot in Blue is separate and fixed at 1024 bits.
pub const NETWORK_KEY_BITS: usize = 2048;
pub const ARCHIVE_KEY_BITS: usize = 1024;

pub const EXPECTED_MARSHAL_STRING_TABLE_SHA256: &str =
    "3ef833d3cadf4c2b636f26a363291bd1e29e2824a8a79ba05b95196fef45745e";

/// Compare a binary digest with its canonical lowercase representation without
/// allocating temporary strings on request paths.
pub fn sha256_matches_hex(digest: &[u8; 32], encoded: &str) -> bool {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let text = encoded.as_bytes();
    text.len() == 64
        && digest.iter().enumerate().all(|(i, byte)| {
            text[2 * i] == HEX[usize::from(byte >> 4)]
                && text[2 * i + 1] == HEX[usize::from(byte & 15)]
        })
}

/// A SHA-256 written as 64 lowercase hex digits.
pub fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Check the ordered, length-prefixed Blue table for target build 360229.
/// This proves table contents, not the provenance of its containing binary.
pub fn matches_target_marshal_table(strings: &[Vec<u8>]) -> bool {
    if strings.len() != 195 || strings.iter().any(|s| s.is_empty() || s.len() > 256) {
        return false;
    }
    let mut hash = Sha256::new();
    for value in strings {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value);
    }
    base16ct::lower::encode_string(&hash.finalize()) == EXPECTED_MARSHAL_STRING_TABLE_SHA256
}

pub const EXPECTED_CACHE_SET_SHA256: &str =
    "820fa73643efade9785f86815108ca27cfa94e58fd476ba025c30a2a40d94928";
pub const EXPECTED_CACHE_FILENAMES: [&str; 83] = [
    "1000001.cache2",
    "1200001.cache2",
    "1400002.cache2",
    "1400008.cache2",
    "1400009.cache2",
    "1400010.cache2",
    "1400011.cache2",
    "1400016.cache2",
    "1800001.cache2",
    "1800003.cache2",
    "1800004.cache2",
    "1800005.cache2",
    "1800006.cache2",
    "1800007.cache2",
    "2000001.cache2",
    "2001600002.cache2",
    "2001600003.cache2",
    "2001600004.cache2",
    "2001600005.cache2",
    "2001600006.cache2",
    "2001600007.cache2",
    "2001700035.cache2",
    "2001800001.cache2",
    "2001800002.cache2",
    "2001800004.cache2",
    "2001800005.cache2",
    "2001900002.cache2",
    "2001900003.cache2",
    "2002200001.cache2",
    "2002200002.cache2",
    "2002200006.cache2",
    "2002200009.cache2",
    "2002200010.cache2",
    "2002200011.cache2",
    "2002400001.cache2",
    "2002400002.cache2",
    "2002400003.cache2",
    "2002400004.cache2",
    "2002400005.cache2",
    "2002500001.cache2",
    "2002500002.cache2",
    "2002500005.cache2",
    "2002600001.cache2",
    "2002600002.cache2",
    "2002600004.cache2",
    "2002600005.cache2",
    "2002600010.cache2",
    "2002600011.cache2",
    "2002600012.cache2",
    "2003100001.cache2",
    "2003100002.cache2",
    "2003100003.cache2",
    "2209987.cache2",
    "2209999.cache2",
    "2800006.cache2",
    "2809992.cache2",
    "3200001.cache2",
    "3200002.cache2",
    "3200010.cache2",
    "3200011.cache2",
    "3200012.cache2",
    "3200015.cache2",
    "3200016.cache2",
    "5100001.cache2",
    "5100004.cache2",
    "600001.cache2",
    "600002.cache2",
    "600004.cache2",
    "600005.cache2",
    "600006.cache2",
    "600007.cache2",
    "600008.cache2",
    "600010.cache2",
    "6400004.cache2",
    "7300003.cache2",
    "7300004.cache2",
    "7300005.cache2",
    "800003.cache2",
    "800004.cache2",
    "800005.cache2",
    "800006.cache2",
    "800007.cache2",
    "800009.cache2",
];

/// Hash the multiset in lexicographic UTF-8 order. Duplicates remain represented.
pub fn cache_set_sha256<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let mut names: Vec<_> = names.into_iter().collect();
    names.sort_unstable();
    let mut hash = Sha256::new();
    hash.update(b"crucysian-cache-set-v1\0");
    for name in names {
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
    }
    base16ct::lower::encode_string(&hash.finalize())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn target_inventory_and_replacements() {
        assert_eq!(
            cache_set_sha256(EXPECTED_CACHE_FILENAMES),
            EXPECTED_CACHE_SET_SHA256
        );
        assert_ne!(
            cache_set_sha256(EXPECTED_CACHE_FILENAMES.iter().copied().skip(1)),
            EXPECTED_CACHE_SET_SHA256
        );
        let mut replacement = EXPECTED_CACHE_FILENAMES.to_vec();
        replacement[0] = "99999999.cache2";
        assert_ne!(cache_set_sha256(replacement), EXPECTED_CACHE_SET_SHA256);
    }
}

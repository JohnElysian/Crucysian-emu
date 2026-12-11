//! Text from every language: one implementation of each rule, shared by every
//! text feature (names, chat, mail, notes, bookmarks, searches).
//!
//! The client is a Python 2.7 narrow build: its `unicode` strings are UTF-16 code
//! units, `len()` counts units, its byte strings are cp1252 (`setdefaultencoding`),
//! and `util.CaseFold` folds each unit through Python 2.7's own Unicode tables.
use unicode_normalization::UnicodeNormalization;

/// Python 2.7.18 narrow-build `unicode.lower()` for every BMP unit it changes,
/// as little-endian `(unit, folded)` pairs sorted by unit.
const PY27_UCS2_FOLD: &[u8; 4012] = include_bytes!("py27_unicode_casefold.bin");

/// One UTF-16 unit through the client's case fold. Units the table does not list,
/// surrogates included, are unchanged.
pub fn fold_unit(unit: u16) -> u16 {
    let entries = PY27_UCS2_FOLD.as_chunks::<4>().0;
    match entries.binary_search_by_key(&unit, |row| u16::from_le_bytes([row[0], row[1]])) {
        Ok(i) => u16::from_le_bytes([entries[i][2], entries[i][3]]),
        Err(_) => unit,
    }
}

/// The key under which two names are the same name: compatibility composition
/// (so "é" typed as one character or as "e" plus an accent agree, and full-width
/// "Ｐｉｌｏｔ" is "Pilot"), then the client's own case fold. "Иван" and "иван",
/// "ÉLODIE" and "élodie" share a key.
pub fn name_key(text: &str) -> String {
    let composed: String = text.nfkc().collect();
    let folded: Vec<u16> = composed.encode_utf16().map(fold_unit).collect();
    // The fold maps letters to letters and never touches surrogates.
    String::from_utf16_lossy(&folded)
}

/// Canonical composition (NFC): the form names are stored in.
pub fn composed(text: &str) -> String {
    text.nfc().collect()
}

/// Length as the client measures it: UTF-16 code units, which is what an edit
/// field's `maxLength` and Python 2.7's `len()` count.
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The longest prefix of `text` within `units` UTF-16 units, never splitting a
/// character.
pub fn utf16_prefix(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (index, ch) in text.char_indices() {
        used += ch.len_utf16();
        if used > units {
            return &text[..index];
        }
    }
    text
}

/// A client byte string (cp1252, the client's default encoding) as text. `None`
/// for the five bytes cp1252 leaves undefined, which Python refuses to decode.
pub fn decode_cp1252(input: &[u8]) -> Option<String> {
    const HIGH: [u32; 32] = [
        0x20ac, 0, 0x201a, 0x192, 0x201e, 0x2026, 0x2020, 0x2021, 0x2c6, 0x2030, 0x160, 0x2039,
        0x152, 0, 0x17d, 0, 0, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014, 0x2dc,
        0x2122, 0x161, 0x203a, 0x153, 0, 0x17e, 0x178,
    ];
    let mut out = String::with_capacity(input.len());
    for &b in input {
        let code = if (0x80..=0x9f).contains(&b) {
            HIGH[(b - 0x80) as usize]
        } else {
            u32::from(b)
        };
        if code == 0 && b != 0 {
            return None;
        }
        out.push(char::from_u32(code)?);
    }
    Some(out)
}

/// Whether the client can send this text where it must be cp1252: its web requests
/// carry the account name encoded so (patchservice `GetWebRequestParameters`), and a
/// name outside cp1252 makes them fail. Character names and all other text have no
/// such limit.
pub fn cp1252_encodable(text: &str) -> bool {
    text.chars().all(|c| {
        let code = u32::from(c);
        !(0x80..=0x9f).contains(&code)
            && (code <= 0xff
                || (0x80..=0x9f_u8)
                    .any(|b| decode_cp1252(&[b]).and_then(|s| s.chars().next()) == Some(c)))
    })
}

/// Text as cp1252 bytes, for what the client reads as a byte string (its default
/// encoding). A character cp1252 cannot hold becomes `?`.
pub fn encode_cp1252(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| {
            let code = u32::from(c);
            if code < 0x80 || (0xa0..=0xff).contains(&code) {
                code as u8
            } else {
                (0x80..=0x9f_u8)
                    .find(|b| decode_cp1252(&[*b]).and_then(|s| s.chars().next()) == Some(c))
                    .unwrap_or(b'?')
            }
        })
        .collect()
}

/// A client byte string as Windows reads cp1252: the five bytes cp1252 leaves
/// undefined become the C1 controls of the same value, so nothing is lost.
pub fn cp1252_text(input: &[u8]) -> String {
    match decode_cp1252(input) {
        Some(text) => text,
        None => input
            .iter()
            .map(|&b| {
                decode_cp1252(&[b])
                    .and_then(|s| s.chars().next())
                    .unwrap_or(char::from(b))
            })
            .collect(),
    }
}

/// Upper case for display (tickers): full Unicode, not just A-Z.
pub fn upper(text: &str) -> String {
    text.chars().flat_map(char::to_uppercase).collect()
}

/// The exclusive upper bound of every key that starts with `prefix`, for an
/// indexed range scan: `prefix <= key < prefix_end(prefix)`. Names never contain
/// U+10FFFF, so appending it bounds every continuation.
pub fn prefix_end(prefix: &str) -> String {
    let mut end = String::with_capacity(prefix.len() + 4);
    end.push_str(prefix);
    end.push(char::MAX);
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keys_fold_every_script_and_composition() {
        assert_eq!(name_key("Иван Петров"), name_key("иван петров"));
        assert_eq!(name_key("ÉLODIE"), name_key("élodie"));
        // "e" + combining acute is the same name as the composed "é".
        assert_eq!(name_key("Jose\u{301}"), name_key("JOSÉ"));
        assert_eq!(name_key("Pilot"), "pilot");
        assert_ne!(name_key("李小龙"), name_key("李小虎"));
        assert_eq!(name_key("李小龙"), "李小龙");
        assert_eq!(name_key("ΣΊΣΥΦΟΣ"), name_key("σίσυφοσ"));
        assert_ne!(name_key("Pilot"), name_key("Pilоt")); // Cyrillic "о"
        assert_eq!(name_key("Ｐｉｌｏｔ"), "pilot");
    }
    #[test]
    fn lengths_and_prefixes_count_utf16_units() {
        assert_eq!(utf16_len("Жук"), 3);
        assert_eq!(utf16_len("😀"), 2);
        assert_eq!(utf16_prefix("a😀b", 2), "a");
        assert_eq!(utf16_prefix("a😀b", 3), "a😀");
        assert_eq!(utf16_prefix("李小龙", 10), "李小龙");
    }
    #[test]
    fn cp1252_matches_python() {
        assert_eq!(decode_cp1252(&[0x43, 0x61, 0x66, 0xe9]).as_deref(), Some("Café"));
        assert_eq!(decode_cp1252(&[0x80, 0x8a]).as_deref(), Some("€Š"));
        assert_eq!(decode_cp1252(&[0x81]), None);
        assert_eq!(decode_cp1252(&[0]).as_deref(), Some("\0"));
        assert_eq!(cp1252_text(&[0x80, 0x81, 0xe9]), "€\u{81}é");
        assert!(cp1252_encodable("Pilot José Œuvre €"));
        assert!(!cp1252_encodable("пилот"));
        assert!(!cp1252_encodable("李明"));
        assert!(!cp1252_encodable("\u{81}"));
    }
    #[test]
    fn prefix_ranges_cover_every_continuation() {
        let end = prefix_end("ив");
        assert!("ив".to_owned() < end && "иван".to_owned() < end && "ивz".to_owned() < end);
        assert!("иг".to_owned() > end);
        assert_eq!(upper("жук"), "ЖУК");
    }
}

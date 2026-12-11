//! Server policy for new character names.
//!
//! The build-360229 client limits its name-entry fields to 24 (first name) and
//! 12 (last name) characters, filters no characters, and displays the return
//! codes below. Names may be written in any script:
//! letters and digits of every language, with single spaces, apostrophes and
//! hyphens between them. One name never mixes Latin, Cyrillic and Greek letters,
//! so a name cannot pass for another one with look-alike letters. Uniqueness is
//! decided separately by `text::name_key`, which also folds full-width and other
//! compatibility forms, inside the creating transaction.
//!
//! This validation accepts the combined name; separate field boundaries cannot be
//! recovered from the RPC's single string. Lengths count UTF-16 units, as the
//! client's edit fields do.

use unicode_normalization::char::is_combining_mark;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharacterNameError {
    TooShort,
    TooLong,
    IllegalCharacter,
    TooManySpaces,
    ConsecutiveSpaces,
}
impl CharacterNameError {
    pub const fn client_code(self) -> i64 {
        match self {
            Self::TooShort => -1,
            Self::TooLong => -2,
            Self::IllegalCharacter => -5,
            Self::TooManySpaces => -6,
            Self::ConsecutiveSpaces => -7,
        }
    }
}

/// First name, a space and last name: 24 + 1 + 12 units.
pub const MAX_NAME_UNITS: usize = 37;
const MIN_NAME_UNITS: usize = 3;
/// Two-character names are ordinary in Chinese, Japanese and Korean.
const MIN_EAST_ASIAN_NAME_UNITS: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Alphabet {
    Latin,
    Greek,
    Cyrillic,
}

/// The look-alike alphabets: letters from two of these never share a name.
fn alphabet(c: char) -> Option<Alphabet> {
    match u32::from(c) {
        0x41..=0x5a | 0x61..=0x7a | 0xc0..=0x24f | 0x1e00..=0x1eff | 0xff21..=0xff3a
        | 0xff41..=0xff5a => Some(Alphabet::Latin),
        0x370..=0x3ff | 0x1f00..=0x1fff => Some(Alphabet::Greek),
        0x400..=0x52f | 0x1c80..=0x1c8f | 0x2de0..=0x2dff | 0xa640..=0xa69f => {
            Some(Alphabet::Cyrillic)
        }
        _ => None,
    }
}

fn east_asian(c: char) -> bool {
    matches!(u32::from(c),
        0x1100..=0x11ff | 0x3040..=0x30ff | 0x3130..=0x318f | 0x3400..=0x4dbf
        | 0x4e00..=0x9fff | 0xac00..=0xd7af | 0xf900..=0xfaff | 0xff66..=0xff9f
        | 0x20000..=0x3134f)
}

/// Returns a lexical error, or `None` if the name meets this server's lexical
/// policy. Pass the name in its stored (composed) form.
pub fn character_name_policy_error(name: &str) -> Option<CharacterNameError> {
    let units = crate::text::utf16_len(name);
    if units > MAX_NAME_UNITS {
        return Some(CharacterNameError::TooLong);
    }
    let minimum = if name.chars().any(east_asian) {
        MIN_EAST_ASIAN_NAME_UNITS
    } else {
        MIN_NAME_UNITS
    };
    if units < minimum {
        return Some(CharacterNameError::TooShort);
    }
    let separator = |c: char| matches!(c, ' ' | '\'' | '-');
    let (first, last) = (name.chars().next()?, name.chars().next_back()?);
    if separator(first) || separator(last) || is_combining_mark(first) {
        return Some(CharacterNameError::IllegalCharacter);
    }
    if name.chars().filter(|&c| c == ' ').count() > 2 {
        return Some(CharacterNameError::TooManySpaces);
    }
    if name.contains("  ") {
        return Some(CharacterNameError::ConsecutiveSpaces);
    }
    let mut seen = None;
    let mut previous = ' ';
    for c in name.chars() {
        // An accent or vowel sign belongs to the letter before it.
        let mark = is_combining_mark(c) && !separator(previous);
        if !(c.is_alphanumeric() || separator(c) || mark) {
            return Some(CharacterNameError::IllegalCharacter);
        }
        if let Some(alphabet) = alphabet(c) {
            if seen.is_some_and(|s| s != alphabet) {
                return Some(CharacterNameError::IllegalCharacter);
            }
            seen = Some(alphabet);
        }
        previous = c;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{CharacterNameError, character_name_policy_error};
    fn check(name: &str) -> Option<i64> {
        character_name_policy_error(name).map(CharacterNameError::client_code)
    }
    #[test]
    fn documented_lexical_policy_and_ui_codes() {
        assert_eq!(check("Pilot42"), None);
        assert_eq!(check("Jean-Luc O'Brien"), None);
        assert_eq!(check("A"), Some(-1));
        assert_eq!(check(&"A".repeat(38)), Some(-2));
        assert_eq!(check("-John"), Some(-5));
        assert_eq!(check("a b c d"), Some(-6));
        assert_eq!(check("a  b"), Some(-7));
        assert_eq!(check("Pilot!"), Some(-5));
    }
    #[test]
    fn every_script_is_a_name() {
        assert_eq!(check("Jöhn Åström"), None);
        assert_eq!(check("Иван Петров"), None);
        assert_eq!(check("李小龙"), None);
        assert_eq!(check("李明"), None);
        assert_eq!(check("山田 太郎"), None);
        assert_eq!(check("김민준"), None);
        assert_eq!(check("Σωκράτης"), None);
        assert_eq!(check("देवनागरी"), None);
        assert_eq!(check("Nguyễn Văn"), None);
        // 24 Chinese characters fit, as they do in the client's field.
        assert_eq!(check(&"龙".repeat(24)), None);
        assert_eq!(check(&"龙".repeat(38)), Some(-2));
        // Emoji and symbols are not letters.
        assert_eq!(check("Pilot😀"), Some(-5));
        assert_eq!(check("Pi\u{200b}lot"), Some(-5));
        // Latin with a Cyrillic "о" could pass for "Pilot".
        assert_eq!(check("Pilоt"), Some(-5));
        assert_eq!(check("Иван Smith"), Some(-5));
        assert_eq!(check("\u{301}Pilot"), Some(-5));
    }
}

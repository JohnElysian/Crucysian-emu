//! Shared bounded name matching for public identity searches.
//!
//! The target supplies literal exact queries or `*`-suffixed search terms.
//! Queries and names compare by `text::name_key`, the same key that decides
//! name uniqueness, so every script and letter case matches.
//! Wildcard placement/ranking is a local reconstruction, not recovered server
//! code. Other SQL pattern characters remain literal.

pub const MAX_SEARCH_RESULTS: usize = 500;
pub const MAX_SEARCH_CANDIDATES: usize = 8192;

#[derive(Clone, Debug)]
pub struct NameSearch {
    folded: String,
    prefix: String,
}
impl NameSearch {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty()
            || text.encode_utf16().count() >= 100
            || text.chars().any(char::is_control)
        {
            return None;
        }
        let folded = crate::text::name_key(text);
        let prefix = folded.split('*').next()?.to_owned();
        // Reject an unanchored global scan. The stock search UI supplies a
        // literal first term before adding stars; exact one-letter queries work.
        if prefix.is_empty() {
            return None;
        }
        Some(Self { folded, prefix })
    }
    /// The folded literal before the first star: every match's key starts with it.
    pub fn prefix(&self) -> &str {
        &self.prefix
    }
    /// Whether a name's key (`text::name_key`) matches this query.
    pub fn matches_folded(&self, text: &str) -> bool {
        // Bounded wildcard matching with at most 99 UTF-16 query units. Static
        // indexes retain folded keys once; no per-request name normalization.
        // UTF-8 is self-synchronizing, so byte matching never splits a character.
        let (pattern, text) = (self.folded.as_bytes(), text.as_bytes());
        let (mut p, mut t, mut star, mut retry) = (0, 0, None, 0);
        while t < text.len() {
            if p < pattern.len() && pattern[p] == text[t] {
                p += 1;
                t += 1;
            } else if p < pattern.len() && pattern[p] == b'*' {
                star = Some(p);
                p += 1;
                retry = t;
            } else if let Some(s) = star {
                retry += 1;
                t = retry;
                p = s + 1;
            } else {
                return false;
            }
        }
        while p < pattern.len() && pattern[p] == b'*' {
            p += 1;
        }
        p == pattern.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn literal_and_wildcard_queries_share_one_match_contract() {
        let exact = NameSearch::parse("  Sol Antollare ").unwrap();
        assert!(exact.matches_folded("sol antollare"));
        assert!(!exact.matches_folded("sol antollare ii"));
        let prefix = NameSearch::parse("So* Ant*").unwrap();
        assert_eq!(prefix.prefix(), "so");
        assert!(prefix.matches_folded("sol antollare"));
        assert!(!prefix.matches_folded("another sol antollare"));
        // SQL pattern characters are literal.
        assert!(NameSearch::parse("x_%*").unwrap().matches_folded("x_%y"));
        assert!(!NameSearch::parse("x_%*").unwrap().matches_folded("xay"));
        // Every script and letter case.
        let key = crate::text::name_key;
        assert!(NameSearch::parse("иван*").unwrap().matches_folded(&key("Иван Петров")));
        assert!(NameSearch::parse("ÉLODIE").unwrap().matches_folded(&key("élodie")));
        assert!(NameSearch::parse("李*").unwrap().matches_folded(&key("李小龙")));
        assert_eq!(NameSearch::parse("Ив* Пет*").unwrap().prefix(), "ив");
        assert!(NameSearch::parse("*").is_none());
        assert!(NameSearch::parse(&"x".repeat(100)).is_none());
    }
}

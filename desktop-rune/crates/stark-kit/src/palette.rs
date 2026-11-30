//! Search matching shared by the command palette and in-session find.
//!
//! The reference palette matches a query as a case-insensitive substring over
//! a row's title, description, category and keywords, then ranks commands
//! before sessions. This module keeps that contract pure so the same ordering
//! can be tested without a renderer.

/// A case-insensitive substring match over one row.
///
/// `score` is higher for a closer title match. Callers keep their own type
/// order (actions before sessions) and use this only inside a group.
pub fn score(query: &str, title: &str, extras: &[&str]) -> Option<i32> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Some(0);
    }

    let title_lower = title.to_lowercase();
    let short_bonus = (64_i32 - title.chars().count() as i32).max(0) / 4;

    if title_lower == needle {
        return Some(1_000 + short_bonus);
    }
    if title_lower.starts_with(&needle) {
        return Some(900 + short_bonus);
    }
    if let Some(at) = title_lower.find(&needle) {
        // A match at a word boundary reads as a better hit than one inside a
        // word, and an earlier match beats a later one.
        let boundary = at == 0
            || title_lower[..at]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_alphanumeric());
        let base = if boundary { 850 } else { 800 };
        return Some(base - at.min(100) as i32 + short_bonus);
    }

    for extra in extras {
        if let Some(at) = extra.to_lowercase().find(&needle) {
            return Some(500 - at.min(100) as i32);
        }
    }

    None
}

/// The first case-insensitive match of `query` in `text` as a byte range.
///
/// Case folding can change a string's byte length for a few scripts. When it
/// does, the offsets no longer map back to the original text, so the range is
/// omitted rather than highlighting the wrong glyphs.
pub fn find_range(text: &str, query: &str) -> Option<(usize, usize)> {
    let needle = query.trim();
    if needle.is_empty() {
        return None;
    }

    let lower = text.to_lowercase();
    if lower.len() != text.len() {
        return None;
    }

    let needle = needle.to_lowercase();
    lower
        .find(&needle)
        .map(|at| (at, at.saturating_add(needle.len()).min(text.len())))
}

/// Whether `query` matches anywhere in a row's searchable fields.
pub fn matches(query: &str, title: &str, extras: &[&str]) -> bool {
    score(query, title, extras).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_matches_with_neutral_score() {
        assert_eq!(score("", "Settings", &[]), Some(0));
        assert_eq!(score("   ", "Settings", &[]), Some(0));
        assert!(matches("", "Anything", &[]));
    }

    #[test]
    fn title_matches_are_case_insensitive_and_ranked() {
        let exact = score("settings", "Settings", &[]).unwrap();
        let prefix = score("set", "Settings", &[]).unwrap();
        let boundary = score("settings", "Open settings", &[]).unwrap();
        let inside = score("ting", "Settings", &[]).unwrap();

        assert!(exact > prefix, "exact beats prefix");
        assert!(prefix > boundary, "title prefix beats word boundary");
        assert!(boundary > inside, "word boundary beats inside a word");
    }

    #[test]
    fn extras_match_but_rank_below_titles() {
        let title = score("memory", "Project memory", &[]).unwrap();
        let keyword = score("memory", "Open settings", &["memory panel"]).unwrap();

        assert!(title > keyword);
        assert!(matches("memory", "Open settings", &["memory panel"]));
    }

    #[test]
    fn no_match_is_none() {
        assert_eq!(score("zzz", "Settings", &["General", "Ctrl+K"]), None);
        assert!(!matches("zzz", "Settings", &["General"]));
    }

    #[test]
    fn find_range_returns_the_first_match() {
        assert_eq!(find_range("Open settings", "set"), Some((5, 8)));
        assert_eq!(find_range("Open settings", "SET"), Some((5, 8)));
        assert_eq!(find_range("Open settings", "nope"), None);
        assert_eq!(find_range("Open settings", "  "), None);
    }

    #[test]
    fn find_range_skips_case_folded_length_changes() {
        // `İ` lowercases to two code points and changes the byte length; the
        // range cannot be mapped back to the original string.
        assert_eq!(find_range("İstanbul", "stan"), None);
    }
}

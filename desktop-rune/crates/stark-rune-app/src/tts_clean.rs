//! Spoken-text cleanup shared by the native and browser TTS players.
//!
//! Code blocks, tables, markup and URLs do not read well. The same function
//! runs before either engine so desktop and web speak the same words.

pub const MAX_SPOKEN_CHARS: usize = 4_000;

/// Strip non-spoken markdown and tool noise. Code blocks are removed before
/// inline punctuation so a fenced block never leaks half a line into speech.
pub fn clean_for_tts(text: &str) -> String {
    let mut out = String::new();
    let mut fenced = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        // Tables and bare rules do not read well.
        if trimmed.starts_with('|') || trimmed.chars().all(|ch| "-=*_".contains(ch)) {
            continue;
        }
        out.push_str(line);
        out.push(' ');
    }
    let mut clean = out
        .replace(['#', '*', '_', '>', '~', '`'], " ")
        .replace("![", " ")
        .replace("](", " ")
        .replace('|', " ");
    // Drop link targets and bare URLs.
    let mut words = Vec::new();
    for word in clean.split_whitespace() {
        if word.starts_with("http://") || word.starts_with("https://") || word.starts_with("www.") {
            continue;
        }
        words.push(word);
    }
    clean = words.join(" ");
    clean = clean
        .replace("  ", " ")
        .replace(" .", ".")
        .replace(" ,", ",")
        .replace(" !", "!")
        .replace(" ?", "?")
        .trim()
        .to_string();
    if clean.chars().count() > MAX_SPOKEN_CHARS {
        clean = clean.chars().take(MAX_SPOKEN_CHARS).collect();
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::{clean_for_tts, MAX_SPOKEN_CHARS};

    #[test]
    fn strips_code_tables_and_urls() {
        let text = "Here is the change.\n```rust\nfn main() {}\n```\n| a | b |\nSee https://example.com now.\n**Done**";
        let clean = clean_for_tts(text);
        assert!(clean.contains("Here is the change"));
        assert!(clean.contains("Done"));
        assert!(!clean.contains("fn main"));
        assert!(!clean.contains("example.com"));
        assert!(!clean.contains('*'));
    }

    #[test]
    fn caps_long_replies() {
        let clean = clean_for_tts(&"word ".repeat(2_000));
        assert!(clean.chars().count() <= MAX_SPOKEN_CHARS);
    }
}

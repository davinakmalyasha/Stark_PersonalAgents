//! Optional post-dictation cleanup, following Hex's Output pipeline.
//!
//! Everything here is off unless the person turns it on in Settings. The
//! order matches Hex: spoken formatting, spoken symbols, filler removal, then
//! the user's text replacements. The transcript is otherwise left verbatim.

use regex::{Regex, RegexBuilder};

use crate::prefs::{PostProcessing, TextReplacement};

/// Apply the enabled cleanup steps to one finished transcript.
pub fn process(text: &str, options: &PostProcessing) -> String {
    let mut out = text.to_string();
    if options.spoken_formatting {
        out = spoken_formatting(&out);
    }
    if options.spoken_symbols {
        out = spoken_symbols(&out);
    }
    if options.filler_words {
        out = remove_fillers(&out);
    }
    out = apply_replacements(&out, &options.replacements);
    tidy(&out)
}

fn regex(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .expect("static dictation regex")
}

fn spoken_formatting(text: &str) -> String {
    let mut out = text.to_string();
    for (pattern, replacement) in [
        (r"\bnew\s+paragraph\b[.,]?[ \t]*", "\n\n"),
        (r"\b(?:new\s+line|line\s+break)\b[.,]?[ \t]*", "\n"),
        (r"\bopen\s+quote\b[.,]?[ \t]*", "“"),
        (r"[ \t]*\bclose\s+quote\b[.,]?[ \t]*", "”"),
    ] {
        out = regex(pattern).replace_all(&out, replacement).into_owned();
    }
    // `quote … unquote` around words; run after the explicit open/close
    // phrases so "open quote" is not read as a bare "quote".
    let quoted = RegexBuilder::new(r"\bquote\b\s*(.*?)\s*\bunquote\b")
        .case_insensitive(true)
        .dot_matches_new_line(true)
        .build()
        .expect("static quote regex");
    quoted.replace_all(&out, "“$1”").into_owned()
}

fn spoken_symbols(text: &str) -> String {
    let mut out = text.to_string();
    for (pattern, replacement) in [
        (r"\bat\s+sign\b[ \t]*", "@"),
        (r"\b(?:hashtag|hash\s+sign)\b[ \t]*", "#"),
        (r"[ \t]*\bunderscore\b[ \t]*", "_"),
        (r"[ \t]*\bhyphen\b[ \t]*", "-"),
        (r"[ \t]*\bslash\b[ \t]*", "/"),
        (r"[ \t]*\bcomma\b[ \t]*", ", "),
        (r"[ \t]*\bsemicolon\b[ \t]*", "; "),
        (r"[ \t]*\bcolon\b[ \t]*", ": "),
    ] {
        out = regex(pattern).replace_all(&out, replacement).into_owned();
    }
    out
}

fn remove_fillers(text: &str) -> String {
    // Lowercase or first-letter capital only; `UM` and `uH` are left alone,
    // and `umbrella`, `ahead`, `error`, `uh-huh` never match the word bounds.
    let filler = regex(r"\b(?:um|umm|uh|uhh|erm|er|ah)\b[,.…]*([ \t\n]|$)");
    let mut out = filler.replace_all(text, "$1").into_owned();
    // A filler often leaves ", ," or a stranded comma.
    out = regex(r"\s*,\s*,").replace_all(&out, ",").into_owned();
    out = regex(r",\s*([.!?;:])").replace_all(&out, "$1").into_owned();
    tidy(&out)
}

fn apply_replacements(text: &str, rules: &[TextReplacement]) -> String {
    let mut ordered: Vec<&TextReplacement> = rules.iter().collect();
    ordered.sort_by(|left, right| right.from.chars().count().cmp(&left.from.chars().count()));
    let mut out = text.to_string();
    for rule in ordered {
        if rule.from.is_empty() {
            continue;
        }
        let escaped = regex::escape(&rule.from);
        let first = rule
            .from
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric());
        let last = rule
            .from
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric());
        let pattern = if first && last {
            format!(r"\b{escaped}\b")
        } else {
            escaped
        };
        let Ok(matcher) = RegexBuilder::new(&pattern).case_insensitive(true).build() else {
            continue;
        };
        let replacement = rule.to.as_str();
        out = matcher
            .replace_all(&out, |_: &regex::Captures<'_>| replacement)
            .into_owned();
    }
    out
}

/// Collapse the spacing the transforms leave behind without touching line
/// breaks: no double spaces, no space before punctuation, at most one blank
/// line, and no trailing spaces.
fn tidy(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    let mut newlines = 0;
    for c in text.chars() {
        if c == '\n' {
            while out.ends_with(' ') {
                out.pop();
            }
            newlines += 1;
            if newlines <= 2 {
                out.push('\n');
            }
            space = false;
            continue;
        }
        newlines = 0;
        if c == ' ' || c == '\t' {
            space = true;
            continue;
        }
        if space
            && !out.is_empty()
            && !out.ends_with('\n')
            && !matches!(c, ',' | '.' | '!' | '?' | ';' | ':' | ')' | ']' | '}')
        {
            out.push(' ');
        }
        space = false;
        out.push(c);
    }
    out.trim_matches([' ', '\n']).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> PostProcessing {
        PostProcessing {
            filler_words: true,
            spoken_formatting: true,
            spoken_symbols: true,
            replacements: vec![TextReplacement {
                from: "open code".to_string(),
                to: "OpenCode".to_string(),
            }],
        }
    }

    #[test]
    fn fillers_leave_real_words_alone() {
        assert_eq!(
            remove_fillers("Um, I use umbrella and uh, error, uh-huh."),
            "I use umbrella and error, uh-huh."
        );
        assert_eq!(remove_fillers("uh"), "");
    }

    #[test]
    fn formatting_turns_spoken_layout_into_text() {
        assert_eq!(
            spoken_formatting("First line. new line Second line. new paragraph Last."),
            "First line. \nSecond line. \n\nLast."
        );
        assert_eq!(
            spoken_formatting("He said open quote hello close quote."),
            "He said “hello”"
        );
        assert_eq!(spoken_formatting("quote keep this unquote"), "“keep this”");
    }

    #[test]
    fn symbols_join_the_word_they_belong_to() {
        assert_eq!(
            spoken_symbols("hashtag release and at sign stark"),
            "#release and @stark"
        );
        assert_eq!(
            spoken_symbols("my underscore variable and done comma thanks"),
            "my_variable and done, thanks"
        );
    }

    #[test]
    fn replacements_are_case_insensitive_and_do_not_expand_dollars() {
        let mut opts = options();
        opts.replacements = vec![TextReplacement {
            from: "open code".to_string(),
            to: "$OpenCode".to_string(),
        }];
        assert_eq!(
            apply_replacements("I use Open Code daily.", &opts.replacements),
            "I use $OpenCode daily."
        );
    }

    #[test]
    fn the_whole_pipeline_matches_hex_order() {
        let text = "um, hashtag release comma new line quote open code unquote uh";
        assert_eq!(process(text, &options()), "#release,\n“OpenCode”");
    }

    #[test]
    fn everything_off_keeps_the_raw_transcript() {
        let raw = "um, hashtag release, new line open code";
        assert_eq!(process(raw, &PostProcessing::default()), raw);
    }
}

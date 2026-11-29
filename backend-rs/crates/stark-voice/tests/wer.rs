//! Word-error-rate scoring for dictation changes.
//!
//! The pure tests always run. The corpus test is ignored by default; point
//! `STARK_WER_CORPUS` at a directory with a manifest like:
//!
//! ```json
//! {
//!   "clips": [
//!     { "audio": "hello.wav", "expected": "hello there", "terms": ["Stark"] }
//!   ]
//! }
//! ```
//!
//! and `STARK_MODELS_DIR` at the models root, then run:
//! `cargo test -p stark-voice --features stt --test wer -- --ignored`.

#[cfg(feature = "stt")]
use std::collections::HashSet;
#[cfg(feature = "stt")]
use std::path::Path;

/// Words as WER sees them: lowercased alphanumerics, punctuation removed.
fn words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|word| {
            word.chars()
                .filter(|character| character.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .collect()
}

fn edit_distance(reference: &[String], hypothesis: &[String]) -> usize {
    let mut previous: Vec<usize> = (0..=hypothesis.len()).collect();
    let mut current = vec![0; hypothesis.len() + 1];
    for (i, expected) in reference.iter().enumerate() {
        current[0] = i + 1;
        for (j, heard) in hypothesis.iter().enumerate() {
            let substitution = previous[j] + usize::from(expected != heard);
            current[j + 1] = substitution.min(previous[j + 1] + 1).min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[hypothesis.len()]
}

/// Word error rate in `0.0..`, or 0 for an empty reference.
fn wer(reference: &str, hypothesis: &str) -> f64 {
    let reference = words(reference);
    if reference.is_empty() {
        return 0.0;
    }
    let hypothesis = words(hypothesis);
    edit_distance(&reference, &hypothesis) as f64 / reference.len() as f64
}

fn term_recall(reference: &str, hypothesis: &str, terms: &[String]) -> f64 {
    if terms.is_empty() {
        return 1.0;
    }
    // Hex treats `OpenCode` and `open code` as the same term: compare the
    // letters of consecutive words, not just one whitespace-delimited token.
    let reference: String = words(reference).concat();
    let hypothesis: String = words(hypothesis).concat();
    let mut found = 0;
    for term in terms {
        let parts: Vec<String> = words(term);
        if parts.is_empty() {
            continue;
        }
        let term = parts.concat();
        if reference.contains(&term) && hypothesis.contains(&term) {
            found += 1;
        }
    }
    found as f64 / terms.len() as f64
}

#[test]
fn wer_is_levenshtein_over_reference_words() {
    assert!((wer("hello there", "hello there") - 0.0).abs() < f64::EPSILON);
    assert!((wer("hello there", "hello") - 0.5).abs() < f64::EPSILON);
    assert!((wer("hello there", "hello their") - 0.5).abs() < f64::EPSILON);
    assert!((wer("one two three", "one too tree") - 2.0 / 3.0).abs() < 1e-9);
    assert_eq!(wer("", "anything"), 0.0);
}

#[test]
fn term_recall_counts_expected_names_only_when_both_sides_have_them() {
    let terms = vec!["OpenCode".to_string(), "Stark".to_string()];
    assert_eq!(
        term_recall(
            "I use OpenCode and Stark",
            "i use open code and stark",
            &terms
        ),
        1.0
    );
    assert_eq!(
        term_recall("I use OpenCode and Stark", "i use open code", &terms),
        0.5
    );
    assert_eq!(term_recall("no names", "no names", &terms), 0.0);
}

#[cfg(feature = "stt")]
#[test]
#[ignore = "set STARK_WER_CORPUS and STARK_MODELS_DIR (downloads/models required)"]
fn external_corpus_reports_wer_and_term_recall() {
    #[derive(serde::Deserialize)]
    struct Manifest {
        clips: Vec<Clip>,
    }
    #[derive(serde::Deserialize)]
    struct Clip {
        audio: String,
        expected: String,
        #[serde(default)]
        terms: Vec<String>,
    }

    let corpus = std::env::var("STARK_WER_CORPUS").expect("STARK_WER_CORPUS");
    let models = std::env::var("STARK_MODELS_DIR").expect("STARK_MODELS_DIR");
    let manifest: Manifest = serde_json::from_str(
        &std::fs::read_to_string(Path::new(&corpus).join("manifest.json"))
            .expect("read manifest.json"),
    )
    .expect("parse manifest.json");
    let stt = stark_voice::SttService::load(Path::new(&models)).expect("load Parakeet");

    let mut reference_words = 0;
    let mut errors = 0.0;
    let mut term_expected = 0;
    let mut term_found = 0;
    let mut seen = HashSet::new();
    for clip in &manifest.clips {
        let text = stt
            .transcribe_file(
                &Path::new(&corpus).join(&clip.audio),
                &stark_voice::Vocabulary::default(),
            )
            .expect("transcribe")
            .unwrap_or_default();
        let reference_count = words(&clip.expected).len();
        reference_words += reference_count;
        errors += wer(&clip.expected, &text) * reference_count as f64;
        let recall = term_recall(&clip.expected, &text, &clip.terms);
        if !clip.terms.is_empty() {
            term_expected += clip.terms.len();
            term_found += (recall * clip.terms.len() as f64).round() as usize;
        }
        seen.insert(clip.audio.clone());
        println!(
            "{}",
            serde_json::json!({
                "clip": clip.audio,
                "wer": wer(&clip.expected, &text),
                "term_recall": recall,
                "text": text,
            })
        );
    }
    let overall = if reference_words == 0 {
        0.0
    } else {
        errors / reference_words as f64
    };
    println!(
        "{}",
        serde_json::json!({
            "clips": seen.len(),
            "wer": overall,
            "term_recall": if term_expected == 0 { 1.0 } else { term_found as f64 / term_expected as f64 },
        })
    );
}

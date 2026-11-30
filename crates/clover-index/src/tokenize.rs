//! The one tokenizer shared by the builder (registered in tantivy) and the UI.

use rust_stemmers::{Algorithm, Stemmer};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

/// Bumped whenever `tokenize` changes output; stored in the manifest so a UI can
/// detect an index built with a different tokenizer.
pub const TOKENIZER_VERSION: u32 = 1;

/// Split text into index terms: NFKC, lowercase, Unicode (UAX #29) words, and the
/// English Snowball stemmer applied to every pure-ASCII word.
///
/// Stemming is decided per word, not by detecting the document's language: query
/// strings are too short for reliable detection, and a document and a query must
/// map the same word to the same term. Non-ASCII words (accented Latin, Cyrillic,
/// CJK, ...) are kept unstemmed; CJK ideographs come out one per term.
pub fn tokenize(text: &str) -> Vec<String> {
    let normalized = text.nfkc().collect::<String>().to_lowercase();
    let stemmer = Stemmer::create(Algorithm::English);
    normalized
        .unicode_words()
        .map(|w| {
            if w.is_ascii() {
                stemmer.stem(w).into_owned()
            } else {
                w.to_owned()
            }
        })
        .collect()
}

/// Tokenize a search query. Identical to [`tokenize`] by construction; kept as its
/// own entry point so query-only behaviour (prefix terms, later) has a home.
pub fn tokenize_query(q: &str) -> Vec<String> {
    tokenize(q)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stems_english() {
        assert_eq!(tokenize("Running runners ran"), ["run", "runner", "ran"]);
        assert_eq!(tokenize_query("running"), tokenize("runs"));
    }

    #[test]
    fn nfkc_fullwidth() {
        assert_eq!(
            tokenize("ＦＲＥＥＮＥＴ ｓｅａｒｃｈ"),
            ["freenet", "search"]
        );
    }

    #[test]
    fn non_ascii_unstemmed_and_cjk() {
        assert_eq!(tokenize("Größe"), ["größe"]);
        assert_eq!(
            tokenize("自由网络 search"),
            ["自", "由", "网", "络", "search"]
        );
        assert!(tokenize("").is_empty());
        assert!(tokenize("  — !! ").is_empty());
    }
}

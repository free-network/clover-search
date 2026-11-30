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

/// Tokenize a search query. Identical to [`tokenize`] by construction; the unfinished
/// last word is [`query_prefix`].
pub fn tokenize_query(q: &str) -> Vec<String> {
    tokenize(q)
}

/// The query's unfinished last word, for prefix search: the last word, normalized like
/// [`tokenize`] (NFKC, lowercase) but not stemmed, when it runs to the end of the query
/// (no trailing space or punctuation) and has at least [`crate::PREFIX_MIN_CHARS`]
/// chars.
pub fn query_prefix(q: &str) -> Option<String> {
    let normalized = q.nfkc().collect::<String>().to_lowercase();
    let (start, word) = normalized.unicode_word_indices().next_back()?;
    (start + word.len() == normalized.len() && word.chars().count() >= crate::PREFIX_MIN_CHARS)
        .then(|| word.to_owned())
}

/// The unfinished last word a search expands: [`query_prefix`] when it has at least
/// [`crate::EXPAND_MIN_CHARS`] chars.
pub fn expansion_prefix(q: &str) -> Option<String> {
    query_prefix(q).filter(|w| w.chars().count() >= crate::EXPAND_MIN_CHARS)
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
    fn prefix_is_the_unfinished_last_word() {
        assert_eq!(query_prefix("Freenet SEARCHI").as_deref(), Some("searchi"));
        assert_eq!(query_prefix("ｆｒｅｅ").as_deref(), Some("free"));
        assert_eq!(query_prefix("Größ").as_deref(), Some("größ"));
        assert_eq!(query_prefix("freenet "), None);
        assert_eq!(query_prefix("freenet."), None);
        assert_eq!(query_prefix("search f"), None);
        assert_eq!(query_prefix("自由"), None);
        assert_eq!(query_prefix(""), None);
        // Searches expand only from 3 chars; autocomplete starts at 2.
        assert_eq!(query_prefix("fr").as_deref(), Some("fr"));
        assert_eq!(expansion_prefix("fr"), None);
        assert_eq!(expansion_prefix("fre").as_deref(), Some("fre"));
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

//! Passages (DESIGN §12): a doc's text split into passages of about
//! [`PASSAGE_MIN_WORDS`]–[`PASSAGE_MAX_WORDS`] words, the snippet shown for a hit (its
//! best-matching passage) and its highlighting on the client.

use rust_stemmers::{Algorithm, Stemmer};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

/// A passage ends at the first sentence end after this many words…
pub const PASSAGE_MIN_WORDS: usize = 100;
/// …or after this many words at the latest.
pub const PASSAGE_MAX_WORDS: usize = 300;
/// Teasers (inline in tier A) are the start of the text, at most this many chars.
pub const TEASER_CHARS: usize = 160;

/// Split `text` into passages: whitespace collapsed, each ending at the first word
/// ending in `.`, `!` or `?` once it has [`PASSAGE_MIN_WORDS`] words, or at
/// [`PASSAGE_MAX_WORDS`]. Empty text gives no passages.
pub fn split_passages(text: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut n = 0;
    for word in text.split_whitespace() {
        if n > 0 {
            cur.push(' ');
        }
        cur.push_str(word);
        n += 1;
        let sentence_end = word.ends_with(['.', '!', '?']);
        if n >= PASSAGE_MAX_WORDS || (n >= PASSAGE_MIN_WORDS && sentence_end) {
            out.push(std::mem::take(&mut cur));
            n = 0;
        }
    }
    if n > 0 {
        out.push(cur);
    }
    out
}

/// Start of `text`, whitespace collapsed, at most `max` chars, cut at a word boundary
/// (a single longer word is cut).
pub fn cut_words(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut chars = 0;
    for word in text.split_whitespace() {
        let sep = usize::from(!out.is_empty());
        let len = word.chars().count();
        if chars + sep + len > max {
            if out.is_empty() {
                out.extend(word.chars().take(max));
            }
            break;
        }
        if sep == 1 {
            out.push(' ');
        }
        out.push_str(word);
        chars += sep + len;
    }
    out
}

/// The teaser of a doc's text.
pub fn teaser(text: &str) -> String {
    cut_words(text, TEASER_CHARS)
}

/// `text` cut into runs, each marked whether it is a word whose index term is one of
/// `terms` (the query's terms, expansions included). Concatenated, the runs are `text`.
pub fn highlight(text: &str, terms: &[String]) -> Vec<(String, bool)> {
    let stemmer = Stemmer::create(Algorithm::English);
    let mut out: Vec<(String, bool)> = vec![];
    let mut push = |s: &str, hit: bool| match out.last_mut() {
        Some((last, h)) if *h == hit => last.push_str(s),
        _ => out.push((s.to_owned(), hit)),
    };
    let mut at = 0;
    for (start, word) in text.unicode_word_indices() {
        push(&text[at..start], false);
        let norm: String = word.nfkc().collect::<String>().to_lowercase();
        let term = if norm.is_ascii() {
            stemmer.stem(&norm).into_owned()
        } else {
            norm
        };
        push(word, terms.contains(&term));
        at = start + word.len();
    }
    push(&text[at..], false);
    out.retain(|(s, _)| !s.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passages_are_sentence_aligned_and_bounded() {
        assert!(split_passages("  \n ").is_empty());
        assert_eq!(split_passages("a  b\nc."), ["a b c."]);
        let sentence = "word ".repeat(9) + "end. ";
        let text = sentence.repeat(30); // 300 words in sentences of 10
        let p = split_passages(&text);
        assert_eq!(p.len(), 3);
        assert!(
            p.iter()
                .all(|x| x.split(' ').count() == 100 && x.ends_with('.'))
        );
        // No sentence end: cut at the maximum.
        let p = split_passages(&"w ".repeat(650));
        assert_eq!(
            p.iter().map(|x| x.split(' ').count()).collect::<Vec<_>>(),
            [300, 300, 50]
        );
        // Every word is kept, in order.
        assert_eq!(p.join(" "), "w ".repeat(650).trim_end());
    }

    #[test]
    fn teasers() {
        assert_eq!(teaser("  a\n\tb  c "), "a b c");
        let t = teaser(&"word ".repeat(100));
        assert!(t.chars().count() <= TEASER_CHARS && t.ends_with("word"));
        assert_eq!(teaser(&"x".repeat(300)).chars().count(), TEASER_CHARS);
    }

    #[test]
    fn highlights_stemmed_words() {
        let terms = crate::tokenize("running freenet");
        let h = highlight("Runs on Freenet, the runner ran.", &terms);
        assert_eq!(
            h,
            [
                ("Runs".to_string(), true),
                (" on ".into(), false),
                ("Freenet".into(), true),
                (", the runner ran.".into(), false),
            ]
        );
        let all: String = h.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(all, "Runs on Freenet, the runner ran.");
        assert_eq!(highlight("", &terms), []);
        let h = highlight("自由网络", &crate::tokenize("由"));
        assert_eq!(
            h,
            [
                ("自".to_string(), false),
                ("由".into(), true),
                ("网络".into(), false)
            ]
        );
    }
}

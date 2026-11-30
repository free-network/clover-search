//! Prefix search (DESIGN §5, §6) over the ordered term ranges of the manifest: the
//! range chunks a typed prefix falls into ([`range_chunks`]), autocomplete
//! ([`completions`]) and the expansion of an unfinished last query word into its
//! completions ([`expand`]).
//!
//! Terms are index terms, i.e. the clover tokenizer's output (NFKC, lowercase, UAX #29
//! words, English stems for ASCII words), so completions are stems (`librari`).

use std::collections::HashMap;

use crate::format::{ChunkHash, Manifest, RangeChunk};

/// Shortest prefix that gets completions.
pub const PREFIX_MIN_CHARS: usize = 2;
/// Shortest unfinished last word that is expanded into its completions in a search
/// (user decision 2026-11-30); a shorter one is matched exactly. Autocomplete still
/// suggests from [`PREFIX_MIN_CHARS`].
pub const EXPAND_MIN_CHARS: usize = 3;
/// Completions shown in the autocomplete list (the most frequent ones); [`expand`]
/// uses every one.
pub const MAX_COMPLETIONS: usize = 10;
/// Weight of an expansion term relative to a typed term (its idf is multiplied by it).
pub const PREFIX_WEIGHT: f32 = 0.5;

/// Indexes into [`Manifest::ranges`] of the ranges that can hold terms starting with
/// `prefix`: the one `prefix` falls into, and every following one whose first term
/// starts with it.
pub fn range_indexes(manifest: &Manifest, prefix: &str) -> Vec<usize> {
    let ranges = &manifest.ranges;
    let start = ranges
        .partition_point(|r| r.first.as_str() <= prefix)
        .saturating_sub(1);
    let mut out = vec![];
    for (i, r) in ranges.iter().enumerate().skip(start) {
        if i > start && !r.first.starts_with(prefix) {
            break;
        }
        out.push(i);
    }
    out
}

/// The range chunks to fetch for `prefix` (none when shorter than
/// [`PREFIX_MIN_CHARS`]).
pub fn range_chunks(manifest: &Manifest, prefix: &str) -> Vec<ChunkHash> {
    if prefix.chars().count() < PREFIX_MIN_CHARS {
        return vec![];
    }
    range_indexes(manifest, prefix)
        .into_iter()
        .map(|i| manifest.ranges[i].chunk)
        .collect()
}

/// Every term starting with `prefix`, most frequent first (ties: the smaller term),
/// given the fetched range chunks by hash. Errors name a needed chunk that is missing.
pub fn completions(
    manifest: &Manifest,
    prefix: &str,
    ranges: &HashMap<ChunkHash, RangeChunk>,
) -> Result<Vec<String>, ChunkHash> {
    let mut found: Vec<(u32, &str)> = vec![];
    for h in range_chunks(manifest, prefix) {
        let chunk = ranges.get(&h).ok_or(h)?;
        let start = chunk.terms.partition_point(|(t, _)| t.as_str() < prefix);
        found.extend(
            chunk.terms[start..]
                .iter()
                .take_while(|(t, _)| t.starts_with(prefix))
                .map(|(t, df)| (*df, t.as_str())),
        );
    }
    found.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    Ok(found.into_iter().map(|(_, t)| t.to_owned()).collect())
}

/// An unfinished last word expands to this many of its completions, the most
/// frequent (user decision 2026-11-30); the rest only on request ("show all words
/// starting with …"), so a short prefix doesn't read most of the index.
pub const EXPAND_TOP: usize = 8;

/// A query's terms with weights, from [`expand`].
#[derive(Debug, Clone, PartialEq)]
pub struct Expansion {
    /// The typed terms (weight 1), then the completions used ([`PREFIX_WEIGHT`]).
    pub terms: Vec<(String, f32)>,
    /// Completions left out by the limit.
    pub left_out: usize,
}

/// `terms` (from [`crate::tokenize_query`]) with weight 1, then the completions of
/// `prefix` (from [`crate::expansion_prefix`]) that are not typed terms already, with
/// [`PREFIX_WEIGHT`]: the `limit` most frequent ([`EXPAND_TOP`] by default in the
/// readers), or every one with `None`.
pub fn expand(
    manifest: &Manifest,
    terms: &[String],
    prefix: Option<&str>,
    ranges: &HashMap<ChunkHash, RangeChunk>,
    limit: Option<usize>,
) -> Result<Expansion, ChunkHash> {
    let mut out: Vec<(String, f32)> = terms.iter().map(|t| (t.clone(), 1.0)).collect();
    let mut left_out = 0;
    if let Some(prefix) = prefix {
        let all: Vec<String> = completions(manifest, prefix, ranges)?
            .into_iter()
            .filter(|t| !terms.contains(t))
            .collect();
        let keep = limit.unwrap_or(usize::MAX).min(all.len());
        left_out = all.len() - keep;
        out.extend(all.into_iter().take(keep).map(|t| (t, PREFIX_WEIGHT)));
    }
    Ok(Expansion {
        terms: out,
        left_out,
    })
}

/// Cut `terms` (ascending, with df) into ranges of about `target` bytes of CBOR each;
/// the first range starts at "". Used by the builder.
pub fn cut_ranges(terms: &[(String, u32)], target: usize) -> Vec<(String, RangeChunk)> {
    let mut out: Vec<(String, RangeChunk)> = vec![];
    let mut cur = RangeChunk::default();
    let mut size = 0;
    for (t, df) in terms {
        if size >= target && !cur.terms.is_empty() {
            let first = if out.is_empty() {
                String::new()
            } else {
                cur.terms[0].0.clone()
            };
            out.push((first, std::mem::take(&mut cur)));
            size = 0;
        }
        size += t.len() + 6;
        cur.terms.push((t.clone(), *df));
    }
    let first = if out.is_empty() {
        String::new()
    } else {
        cur.terms.first().map(|t| t.0.clone()).unwrap_or_default()
    };
    if !cur.terms.is_empty() || out.is_empty() {
        out.push((first, cur));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{RangeRef, tests};

    fn index(terms: &[(&str, u32)], target: usize) -> (Manifest, HashMap<ChunkHash, RangeChunk>) {
        let mut sorted: Vec<(String, u32)> =
            terms.iter().map(|(t, d)| (t.to_string(), *d)).collect();
        sorted.sort();
        let mut m = tests::manifest();
        let mut chunks = HashMap::new();
        m.ranges = cut_ranges(&sorted, target)
            .into_iter()
            .enumerate()
            .map(|(i, (first, c))| {
                let h = ChunkHash([100 + i as u8; 32]);
                chunks.insert(h, c);
                RangeRef { first, chunk: h }
            })
            .collect();
        m.check().unwrap();
        (m, chunks)
    }

    const TERMS: &[(&str, u32)] = &[
        ("freenet", 50),
        ("free", 80),
        ("freedom", 40),
        ("fresh", 3),
        ("frog", 2),
        ("from", 100),
        ("frame", 1),
        ("search", 9),
        ("a", 5),
        ("größe", 2),
    ];

    #[test]
    fn completions_across_small_ranges() {
        // Tiny ranges: completions span several chunks.
        for target in [1, 20, 1 << 20] {
            let (m, c) = index(TERMS, target);
            assert_eq!(
                completions(&m, "fr", &c).unwrap(),
                [
                    "from", "free", "freenet", "freedom", "fresh", "frog", "frame"
                ],
                "target {target}"
            );
            assert_eq!(completions(&m, "freen", &c).unwrap(), ["freenet"]);
            assert!(completions(&m, "freenets", &c).unwrap().is_empty());
            assert!(completions(&m, "f", &c).unwrap().is_empty(), "too short");
            assert_eq!(completions(&m, "grö", &c).unwrap(), ["größe"]);
            assert!(completions(&m, "zz", &c).unwrap().is_empty());
        }
        let (m, c) = index(TERMS, 1);
        assert!(range_chunks(&m, "fr").len() >= 7);
        assert!(range_chunks(&m, "freen").len() <= 2);
        let missing = completions(&m, "fr", &HashMap::new()).unwrap_err();
        assert!(c.contains_key(&missing));
    }

    #[test]
    fn expansion() {
        let (m, c) = index(TERMS, 30);
        let typed = crate::tokenize_query("search fr");
        let all = expand(&m, &typed, Some("fr"), &c, None).unwrap();
        assert_eq!(all.left_out, 0);
        let e = all.terms;
        assert_eq!(e[0], ("search".to_string(), 1.0));
        assert_eq!(e[1], ("fr".to_string(), 1.0));
        assert_eq!(e[2], ("from".to_string(), PREFIX_WEIGHT));
        assert_eq!(e.len(), 2 + 7);
        // The most frequent completions only: from (100), free (80), freenet (50).
        let top = expand(&m, &typed, Some("fr"), &c, Some(3)).unwrap();
        assert_eq!(top.terms[..], e[..5]);
        assert_eq!(top.left_out, 4);
        let e = expand(
            &m,
            &crate::tokenize_query("free"),
            Some("free"),
            &c,
            Some(EXPAND_TOP),
        )
        .unwrap()
        .terms;
        assert_eq!(
            e,
            [
                ("free".to_string(), 1.0),
                ("freenet".into(), PREFIX_WEIGHT),
                ("freedom".into(), PREFIX_WEIGHT)
            ]
        );
        let e = expand(
            &m,
            &crate::tokenize_query("free "),
            None,
            &c,
            Some(EXPAND_TOP),
        )
        .unwrap();
        assert_eq!(e.terms, [("free".to_string(), 1.0)]);
        assert_eq!(e.left_out, 0);
    }

    #[test]
    fn empty_index_has_one_range() {
        let r = cut_ranges(&[], 10);
        assert_eq!(r.len(), 1);
        assert!(r[0].0.is_empty() && r[0].1.terms.is_empty());
    }
}

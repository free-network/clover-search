//! Prefix search (DESIGN §5, §6): the completion table the builder writes into the
//! prefix shards `p/<i>`, and the query side that reads it — autocomplete
//! ([`completions`]) and the expansion of an unfinished last query word into its
//! completions ([`expand`]).
//!
//! Prefixes are defined on index terms, i.e. on the clover tokenizer's output (NFKC,
//! lowercase, UAX #29 words, English stems for ASCII words): every term of at least
//! [`PREFIX_MIN_CHARS`] chars (Unicode scalar values) is listed under its prefixes of
//! [`PREFIX_MIN_CHARS`]..=[`PREFIX_MAX_CHARS`] chars, the term itself included when it
//! is that short. A typed prefix longer than [`PREFIX_MAX_CHARS`] is looked up by its
//! first [`PREFIX_MAX_CHARS`] chars and the completions filtered by the whole of it.

use std::collections::{BTreeMap, HashMap};

use crate::format::{Manifest, PrefixShard, prefix_shard_of};

/// Shortest prefix that gets completions.
pub const PREFIX_MIN_CHARS: usize = 2;
/// Shortest unfinished last word that is expanded into its completions in a search
/// (user decision 2026-11-30): a shorter one is matched exactly, since expanding e.g.
/// `fr` reads most of the index. Autocomplete still suggests from [`PREFIX_MIN_CHARS`].
pub const EXPAND_MIN_CHARS: usize = 3;
/// Longest prefix stored as a key.
pub const PREFIX_MAX_CHARS: usize = 4;
/// Completions shown in the autocomplete list (the most frequent ones). The prefix
/// shards store every completion, and [`expand`] uses every one.
pub const MAX_COMPLETIONS: usize = 10;
/// Weight of an expansion term relative to a typed term: its idf is multiplied by
/// this, so a doc matching only a completion ranks below one matching a typed word
/// equally well.
pub const PREFIX_WEIGHT: f32 = 0.5;

/// The prefix-shard key for a typed prefix: its first [`PREFIX_MAX_CHARS`] chars, or
/// `None` when it is shorter than [`PREFIX_MIN_CHARS`].
pub fn prefix_key(prefix: &str) -> Option<&str> {
    let n = prefix.chars().count();
    if n < PREFIX_MIN_CHARS {
        return None;
    }
    let end = prefix
        .char_indices()
        .nth(PREFIX_MAX_CHARS)
        .map_or(prefix.len(), |(i, _)| i);
    Some(&prefix[..end])
}

/// The completion table of a corpus: for every prefix key of every `(term, df)`, every
/// term with it, highest `df` first (ties: the smaller term first).
pub fn completion_table<'a>(
    terms: impl IntoIterator<Item = (&'a str, u32)>,
) -> BTreeMap<String, Vec<String>> {
    let mut all: HashMap<&'a str, Vec<(u32, &'a str)>> = HashMap::new();
    for (term, df) in terms {
        let ends = term.char_indices().map(|(i, _)| i).chain([term.len()]);
        // Byte ends of the prefixes of 2..=4 chars.
        for end in ends
            .skip(PREFIX_MIN_CHARS)
            .take(PREFIX_MAX_CHARS - PREFIX_MIN_CHARS + 1)
        {
            all.entry(&term[..end]).or_default().push((df, term));
        }
    }
    all.into_iter()
        .map(|(prefix, mut list)| {
            list.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
            let terms = list.into_iter().map(|(_, t)| t.to_owned()).collect();
            (prefix.to_owned(), terms)
        })
        .collect()
}

/// The prefix shard to fetch for a typed prefix, if it is long enough to have one.
pub fn prefix_shard(manifest: &Manifest, prefix: &str) -> Option<u32> {
    prefix_key(prefix).map(|k| prefix_shard_of(k, manifest.n_prefix_shards))
}

/// Completions from [`completions`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Completions {
    /// Index terms starting with the prefix, most frequent first.
    pub terms: Vec<String>,
    /// The prefix shard carries another generation than the manifest lists for it, or
    /// it was missing from the map.
    pub stale: bool,
}

/// The stored completions of `prefix` (a normalized word, see
/// [`crate::query_prefix`]) that start with all of it, given the fetched prefix
/// shards keyed by shard id. A missing shard gives none and marks the result stale.
pub fn completions(
    manifest: &Manifest,
    prefix: &str,
    shards: &HashMap<u32, PrefixShard>,
) -> Completions {
    let Some(key) = prefix_key(prefix) else {
        return Completions::default();
    };
    let i = prefix_shard_of(key, manifest.n_prefix_shards);
    let Some(shard) = shards.get(&i) else {
        return Completions {
            terms: vec![],
            stale: true,
        };
    };
    let terms = shard
        .prefixes
        .get(key)
        .into_iter()
        .flatten()
        .filter(|t| t.starts_with(prefix))
        .cloned()
        .collect();
    Completions {
        terms,
        stale: !manifest.prefix_current(i, shard.generation),
    }
}

/// A query's terms with weights, from [`expand`].
#[derive(Debug, Clone, PartialEq)]
pub struct Expanded {
    /// The typed terms with weight 1, then every completion of the unfinished last word
    /// with [`PREFIX_WEIGHT`].
    pub terms: Vec<(String, f32)>,
    /// See [`Completions::stale`].
    pub stale: bool,
}

impl Expanded {
    pub fn names(&self) -> Vec<String> {
        self.terms.iter().map(|(t, _)| t.clone()).collect()
    }
}

/// Add to `terms` (from [`crate::tokenize_query`]) every completion of `prefix` (from
/// [`crate::query_prefix`]) that is not a typed term already, so no doc matching the
/// unfinished word is left out. The typed terms, the last word itself included, keep
/// weight 1.
pub fn expand(
    manifest: &Manifest,
    terms: &[String],
    prefix: Option<&str>,
    shards: &HashMap<u32, PrefixShard>,
) -> Expanded {
    let mut out: Vec<(String, f32)> = terms.iter().map(|t| (t.clone(), 1.0)).collect();
    let Some(prefix) = prefix else {
        return Expanded {
            terms: out,
            stale: false,
        };
    };
    let c = completions(manifest, prefix, shards);
    out.extend(
        c.terms
            .into_iter()
            .filter(|t| !terms.contains(t))
            .map(|t| (t, PREFIX_WEIGHT)),
    );
    Expanded {
        terms: out,
        stale: c.stale,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FORMAT_VERSION, ShardGenerations, Weights};

    #[test]
    fn keys() {
        assert_eq!(prefix_key("f"), None);
        assert_eq!(prefix_key(""), None);
        assert_eq!(prefix_key("fr"), Some("fr"));
        assert_eq!(prefix_key("free"), Some("free"));
        assert_eq!(prefix_key("freenet"), Some("free"));
        assert_eq!(prefix_key("größe"), Some("größ"));
        assert_eq!(prefix_key("сво"), Some("сво"));
    }

    #[test]
    fn table_ranks_by_df() {
        let mut terms: Vec<(String, u32)> = vec![
            ("freenet".into(), 50),
            ("free".into(), 80),
            ("freedom".into(), 50),
            ("fresh".into(), 3),
            ("f".into(), 1000),
            ("größe".into(), 2),
        ];
        // More than MAX_COMPLETIONS terms under "fr": all are kept.
        terms.extend((0..20).map(|i| (format!("frz{i:02}"), i)));
        let t = completion_table(terms.iter().map(|(t, df)| (t.as_str(), *df)));
        assert_eq!(t["fre"], ["free", "freedom", "freenet", "fresh"]);
        assert_eq!(t["free"], ["free", "freedom", "freenet"]);
        assert_eq!(t["fr"].len(), 4 + 20);
        assert_eq!(t["fr"][23], "frz00");
        assert_eq!(
            t["fr"][..5],
            ["free", "freedom", "freenet", "frz19", "frz18"]
        );
        assert_eq!(t["gr"], ["größe"]);
        assert_eq!(t["größ"], ["größe"]);
        // No keys of one char or of more than four.
        assert!(!t.contains_key("f"));
        assert!(!t.contains_key("freen"));
        assert!(t.keys().all(|k| (2..=4).contains(&k.chars().count())));
    }

    fn manifest(n: u32, generation: u64) -> Manifest {
        Manifest {
            format_version: FORMAT_VERSION,
            generation,
            tokenizer_version: crate::TOKENIZER_VERSION,
            n_term_shards: 1,
            n_doc_shards: 1,
            n_factor_shards: 1,
            n_prefix_shards: n,
            n_docs: 1,
            avgdl: 1.0,
            weights: Weights::default(),
            built_at: 0,
            shard_generations: ShardGenerations {
                term: vec![generation],
                factor: vec![generation],
                doc: vec![generation],
                prefix: vec![generation; n as usize],
            },
            apps: vec![],
        }
    }

    fn shards(m: &Manifest, terms: &[(&str, u32)]) -> HashMap<u32, PrefixShard> {
        let mut out: HashMap<u32, PrefixShard> = (0..m.n_prefix_shards)
            .map(|i| {
                (
                    i,
                    PrefixShard {
                        generation: m.generation,
                        prefixes: BTreeMap::new(),
                    },
                )
            })
            .collect();
        for (k, v) in completion_table(terms.iter().copied()) {
            let i = prefix_shard_of(&k, m.n_prefix_shards);
            out.get_mut(&i).unwrap().prefixes.insert(k, v);
        }
        out
    }

    #[test]
    fn completions_filter_by_the_whole_prefix() {
        let m = manifest(4, 1);
        let s = shards(
            &m,
            &[("freenet", 50), ("free", 80), ("freedom", 40), ("fresh", 3)],
        );
        let c = |p| completions(&m, p, &s);
        assert_eq!(c("fr").terms, ["free", "freenet", "freedom", "fresh"]);
        assert_eq!(c("freen").terms, ["freenet"]);
        assert_eq!(c("freenets").terms, Vec::<String>::new());
        assert_eq!(c("f"), Completions::default());
        assert!(c("zz").terms.is_empty() && !c("zz").stale);
        assert_eq!(prefix_shard(&m, "freen"), Some(prefix_shard_of("free", 4)));
        assert_eq!(prefix_shard(&m, "f"), None);

        // Missing or out-of-date shard: stale.
        assert!(completions(&m, "fr", &HashMap::new()).stale);
        let mut m2 = m.clone();
        m2.shard_generations.prefix = vec![2; 4];
        assert!(completions(&m2, "fr", &s).stale);
    }

    #[test]
    fn expansion() {
        let m = manifest(2, 1);
        let s = shards(
            &m,
            &[
                ("freenet", 50),
                ("free", 80),
                ("freedom", 40),
                ("fresh", 3),
                ("frog", 2),
                ("from", 100),
                ("frame", 1),
                ("search", 9),
            ],
        );
        let typed = |q: &str| crate::tokenize_query(q);

        // "search fr": the typed terms keep weight 1, then every completion.
        let e = expand(&m, &typed("search fr"), Some("fr"), &s);
        assert!(!e.stale);
        assert_eq!(
            e.terms,
            [
                ("search".to_string(), 1.0),
                ("fr".into(), 1.0),
                ("from".into(), PREFIX_WEIGHT),
                ("free".into(), PREFIX_WEIGHT),
                ("freenet".into(), PREFIX_WEIGHT),
                ("freedom".into(), PREFIX_WEIGHT),
                ("fresh".into(), PREFIX_WEIGHT),
                ("frog".into(), PREFIX_WEIGHT),
                ("frame".into(), PREFIX_WEIGHT),
            ]
        );
        assert_eq!(e.names()[2], "from");

        // A completion that is a typed term is not added again.
        let e = expand(&m, &typed("free"), Some("free"), &s);
        assert_eq!(
            e.terms,
            [
                ("free".to_string(), 1.0),
                ("freenet".into(), PREFIX_WEIGHT),
                ("freedom".into(), PREFIX_WEIGHT)
            ]
        );

        // No prefix (trailing space): the typed terms only.
        let e = expand(&m, &typed("free "), None, &s);
        assert_eq!(e.terms, [("free".to_string(), 1.0)]);
        // Missing shard: stale, typed terms only.
        let e = expand(&m, &typed("fr"), Some("fr"), &HashMap::new());
        assert!(e.stale);
        assert_eq!(e.terms, [("fr".to_string(), 1.0)]);
    }
}

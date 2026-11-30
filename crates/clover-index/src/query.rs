//! Ranking (DESIGN §4) and the query-side merge (DESIGN §6).
//!
//! `bm25 · (1 + α·pagerank) · freshness(kind, ts)` is folded into each posting at
//! build time by [`posting_score`]. The per-doc factor distributes over the sum of
//! per-term BM25 scores, so summing posting scores at query time yields exactly
//! the DESIGN formula, without shipping per-doc pagerank/ts to the client.

use std::collections::HashMap;

use crate::format::{DocKind, Manifest, TermShard, Weights, dequantize_score, term_shard_of};

/// Freshness factor: peeps decay with half-life `w.peep_half_life_ms` from `now_ms`;
/// every other kind (and a peep without a timestamp) gets 1.
pub fn freshness(kind: DocKind, ts: Option<u64>, now_ms: u64, w: &Weights) -> f32 {
    match (kind, ts) {
        (DocKind::Peep, Some(ts)) => {
            let age = now_ms.saturating_sub(ts) as f64;
            0.5f64.powf(age / w.peep_half_life_ms.max(1) as f64) as f32
        }
        _ => 1.0,
    }
}

/// Build-time score of one posting, before [`crate::quantize_score`].
/// `pagerank` is expected normalized to `[0, 1]` (divided by the corpus maximum).
pub fn posting_score(
    bm25: f32,
    pagerank: f32,
    kind: DocKind,
    ts: Option<u64>,
    now_ms: u64,
    w: &Weights,
) -> f32 {
    bm25 * (1.0 + w.alpha * pagerank) * freshness(kind, ts, now_ms, w)
}

/// Distinct term-shard ids to fetch for these query terms.
pub fn term_shards(manifest: &Manifest, terms: &[String]) -> Vec<u32> {
    let mut ids: Vec<u32> = terms
        .iter()
        .map(|t| term_shard_of(t, manifest.n_term_shards))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hits {
    /// `(doc_id, score)`, best first; ties broken by ascending doc id.
    pub hits: Vec<(u32, f32)>,
    /// A shard used came from a different generation than the manifest: show "index updating".
    pub stale: bool,
}

/// Top-`k` docs for `terms` (from [`crate::tokenize_query`]), given the fetched term
/// shards keyed by shard id. Repeated terms count once; a term whose shard is
/// missing from `shards` contributes nothing.
pub fn search(
    manifest: &Manifest,
    terms: &[String],
    shards: &HashMap<u32, TermShard>,
    k: usize,
) -> Hits {
    let mut unique: Vec<&String> = terms.iter().collect();
    unique.sort_unstable();
    unique.dedup();

    let mut scores: HashMap<u32, f32> = HashMap::new();
    let mut stale = false;
    for term in unique {
        let Some(shard) = shards.get(&term_shard_of(term, manifest.n_term_shards)) else {
            continue;
        };
        stale |= shard.generation != manifest.generation;
        for &(doc, q) in shard
            .terms
            .get(term)
            .map(|p| p.as_slice())
            .unwrap_or_default()
        {
            *scores.entry(doc).or_default() += dequantize_score(q, manifest.score_max);
        }
    }

    let mut hits: Vec<(u32, f32)> = scores.into_iter().collect();
    hits.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    hits.truncate(k);
    Hits { hits, stale }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{Postings, decode, encode, quantize_score, tokenize, tokenize_query};

    const NOW: u64 = 1_790_000_000_000;
    const DAY: u64 = 24 * 3600 * 1000;

    struct TestDoc {
        text: &'static str,
        pagerank: f32,
        kind: DocKind,
        ts: Option<u64>,
    }

    /// Tiny builder: term frequency normalized by doc length stands in for BM25.
    fn build(docs: &[TestDoc], generation: u64) -> (Manifest, HashMap<u32, TermShard>) {
        let w = Weights::default();
        let mut scored: BTreeMap<String, Vec<(u32, f32)>> = BTreeMap::new();
        for (id, d) in docs.iter().enumerate() {
            let terms = tokenize(d.text);
            for t in &terms {
                let tf = terms.iter().filter(|x| *x == t).count() as f32 / terms.len() as f32;
                let s = posting_score(tf, d.pagerank, d.kind, d.ts, NOW, &w);
                let list = scored.entry(t.clone()).or_default();
                if !list.iter().any(|(doc, _)| *doc == id as u32) {
                    list.push((id as u32, s));
                }
            }
        }
        let score_max = scored.values().flatten().map(|p| p.1).fold(0.0, f32::max);
        let manifest = Manifest {
            generation,
            tokenizer_version: crate::TOKENIZER_VERSION,
            n_term_shards: 4,
            n_doc_shards: 2,
            n_docs: docs.len() as u64,
            avgdl: 4.0,
            score_max,
            weights: w,
            built_at: NOW,
        };
        let mut shards: HashMap<u32, TermShard> = HashMap::new();
        for (term, list) in scored {
            let postings = Postings::new(
                list.iter()
                    .map(|&(d, s)| (d, quantize_score(s, score_max)))
                    .collect(),
            );
            shards
                .entry(term_shard_of(&term, manifest.n_term_shards))
                .or_insert_with(|| TermShard {
                    generation,
                    terms: BTreeMap::new(),
                })
                .terms
                .insert(term, postings);
        }
        // Go through the wire format like the UI does.
        let shards = shards
            .into_iter()
            .map(|(i, s)| (i, decode::<TermShard>(&encode(&s)).unwrap()))
            .collect();
        (manifest, shards)
    }

    fn page(text: &'static str, pagerank: f32) -> TestDoc {
        TestDoc {
            text,
            pagerank,
            kind: DocKind::Page,
            ts: None,
        }
    }

    fn ids(h: &Hits) -> Vec<u32> {
        h.hits.iter().map(|h| h.0).collect()
    }

    #[test]
    fn ranks_tiny_corpus() {
        let docs = [
            page("freenet search engine", 0.0),        // 0
            page("running a freenet node", 0.0),       // 1
            page("freenet freenet freenet blog", 0.0), // 2
            page("cooking recipes", 0.0),              // 3
            page("search the darknet runs", 0.0),      // 4
        ];
        let (m, shards) = build(&docs, 1);

        let q = tokenize_query("Freenet");
        assert_eq!(term_shards(&m, &q).len(), 1);
        let h = search(&m, &q, &shards, 10);
        assert!(!h.stale);
        assert_eq!(ids(&h), [2, 0, 1]);

        // Both terms beat one; stemming joins "run"/"running"/"runs".
        let h = search(&m, &tokenize_query("search running"), &shards, 10);
        assert_eq!(ids(&h)[0], 4);
        assert_eq!(ids(&h).len(), 3);

        // Repeating a term does not change scores; k truncates.
        let h1 = search(&m, &tokenize_query("freenet"), &shards, 2);
        let h2 = search(&m, &tokenize_query("freenet FREENET"), &shards, 2);
        assert_eq!(h1, h2);
        assert_eq!(ids(&h1), [2, 0]);

        assert!(
            search(&m, &tokenize_query("absent"), &shards, 10)
                .hits
                .is_empty()
        );
    }

    #[test]
    fn pagerank_and_freshness() {
        let peep = |ts| TestDoc {
            text: "hello freenet",
            pagerank: 0.0,
            kind: DocKind::Peep,
            ts: Some(ts),
        };
        let docs = [
            page("hello freenet", 0.0),
            page("hello freenet", 1.0),
            peep(NOW - 60 * DAY),
            peep(NOW),
        ];
        let (m, shards) = build(&docs, 1);
        let h = search(&m, &tokenize_query("hello freenet"), &shards, 10);
        assert_eq!(ids(&h), [1, 0, 3, 2]);
        let (s1, s0, s2) = (h.hits[0].1, h.hits[1].1, h.hits[3].1);
        assert!(
            (s1 / s0 - 2.0).abs() < 0.05,
            "alpha=1, pagerank=1 doubles: {s1}/{s0}"
        );
        assert!(
            (s2 / s0 - 0.25).abs() < 0.02,
            "two half-lives quarter: {s2}/{s0}"
        );
    }

    #[test]
    fn stale_and_missing_shards() {
        let (mut m, mut shards) = build(&[page("freenet", 0.0)], 1);
        m.generation = 2;
        let q = tokenize_query("freenet");
        let h = search(&m, &q, &shards, 10);
        assert!(h.stale);
        assert_eq!(ids(&h), [0]);
        shards.clear();
        assert_eq!(
            search(&m, &q, &shards, 10),
            Hits {
                hits: vec![],
                stale: false
            }
        );
    }
}

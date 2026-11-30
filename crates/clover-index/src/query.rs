//! Ranking (DESIGN §4) and the query-side merge (DESIGN §6).
//!
//! Postings carry pure BM25. The query runs in the network round trips the UI
//! makes: [`term_shards`] → [`candidates`] (top-n by BM25) → [`factor_shards`] →
//! [`rerank`] (`bm25 · (1 + α·pagerank) · freshness(kind, ts)`) → [`doc_shards`].

use std::collections::HashMap;

use crate::format::{
    DocKind, FactorShard, Manifest, TermShard, Weights, dequantize_pagerank, dequantize_score,
    doc_shard_of, factor_shard_of, term_shard_of,
};

/// Default number of BM25 candidates handed to [`rerank`] (DESIGN §6).
pub const N_CANDIDATES: usize = 200;

/// Freshness factor: peeps decay with half-life `w.peep_half_life_ms` from `now_ms`;
/// every other kind (pages, profiles, rooms, app records) and a peep without a
/// timestamp gets 1.
pub fn freshness(kind: DocKind, ts: Option<u64>, now_ms: u64, w: &Weights) -> f32 {
    match (kind, ts) {
        (DocKind::Peep, Some(ts)) => {
            let age = now_ms.saturating_sub(ts) as f64;
            0.5f64.powf(age / w.peep_half_life_ms.max(1) as f64) as f32
        }
        _ => 1.0,
    }
}

/// Distinct term-shard ids to fetch for these query terms.
pub fn term_shards(manifest: &Manifest, terms: &[String]) -> Vec<u32> {
    distinct(
        terms
            .iter()
            .map(|t| term_shard_of(t, manifest.n_term_shards)),
    )
}

/// BM25 candidates from [`candidates`].
#[derive(Debug, Clone, PartialEq)]
pub struct Candidates {
    /// `(doc_id, bm25)`, best first; ties broken by ascending doc id.
    pub hits: Vec<(u32, f32)>,
    /// A term shard used carries a different generation than the manifest lists for
    /// it, or a requested term shard was missing.
    pub stale: bool,
}

/// Final ranking from [`rerank`].
#[derive(Debug, Clone, PartialEq)]
pub struct Hits {
    /// `(doc_id, score)`, best first; ties broken by ascending doc id.
    pub hits: Vec<(u32, f32)>,
    /// [`Candidates::stale`], or a factor shard used carries a different generation
    /// than the manifest lists for it, or a candidate's ranking factors were
    /// missing: show "index updating".
    pub stale: bool,
}

/// Top-`n` docs by summed BM25 for `terms` (from [`crate::tokenize_query`]), given
/// the fetched term shards keyed by shard id. Repeated terms count once.
///
/// A term whose shard is missing from `shards` contributes nothing and marks the
/// result stale, like a missing factor shard in [`rerank`]. This is for library
/// callers that read a partial set of shards (e.g. `clover-search query --built` on
/// a directory missing some files). The UI never gets here with a missing shard:
/// a shard it can't fetch or verify fails the whole search instead.
pub fn candidates(
    manifest: &Manifest,
    terms: &[String],
    shards: &HashMap<u32, TermShard>,
    n: usize,
) -> Candidates {
    let mut unique: Vec<&String> = terms.iter().collect();
    unique.sort_unstable();
    unique.dedup();

    let mut scores: HashMap<u32, f32> = HashMap::new();
    let mut stale = false;
    for term in unique {
        let i = term_shard_of(term, manifest.n_term_shards);
        let Some(shard) = shards.get(&i) else {
            stale = true;
            continue;
        };
        stale |= !manifest.term_current(i, shard.generation);
        for &(doc, q) in shard
            .terms
            .get(term)
            .map(|p| p.as_slice())
            .unwrap_or_default()
        {
            *scores.entry(doc).or_default() += dequantize_score(q, manifest.score_max);
        }
    }

    Candidates {
        hits: top(scores.into_iter().collect(), n),
        stale,
    }
}

/// Distinct factor-shard ids covering the candidates.
pub fn factor_shards(manifest: &Manifest, candidates: &Candidates) -> Vec<u32> {
    distinct(
        candidates
            .hits
            .iter()
            .map(|&(doc, _)| factor_shard_of(doc, manifest.n_factor_shards)),
    )
}

/// Apply PageRank and freshness to the candidates and keep the top `k`.
/// A candidate whose factor shard or entry is missing keeps its BM25 score
/// (pagerank 0, no decay) and marks the result stale; so does a factor shard whose
/// generation differs from the manifest's entry for it.
pub fn rerank(
    manifest: &Manifest,
    candidates: Candidates,
    shards: &HashMap<u32, FactorShard>,
    now_ms: u64,
    k: usize,
) -> Hits {
    let w = &manifest.weights;
    let mut stale = candidates.stale;
    let scored = candidates
        .hits
        .into_iter()
        .map(|(doc, bm25)| {
            let k = factor_shard_of(doc, manifest.n_factor_shards);
            let shard = shards.get(&k);
            if let Some(shard) = shard {
                stale |= !manifest.factor_current(k, shard.generation);
            }
            match shard.and_then(|s| s.docs.get(&doc)) {
                Some(f) => {
                    let pr = dequantize_pagerank(f.pagerank);
                    let score = bm25 * (1.0 + w.alpha * pr) * freshness(f.kind, f.ts, now_ms, w);
                    (doc, score)
                }
                None => {
                    stale = true;
                    (doc, bm25)
                }
            }
        })
        .collect();
    Hits {
        hits: top(scored, k),
        stale,
    }
}

/// Distinct doc-shard ids covering the hits.
pub fn doc_shards(manifest: &Manifest, hits: &Hits) -> Vec<u32> {
    distinct(
        hits.hits
            .iter()
            .map(|&(doc, _)| doc_shard_of(doc, manifest.n_doc_shards)),
    )
}

fn distinct(ids: impl Iterator<Item = u32>) -> Vec<u32> {
    let mut ids: Vec<u32> = ids.collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn top(mut hits: Vec<(u32, f32)>, k: usize) -> Vec<(u32, f32)> {
    hits.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    hits.truncate(k);
    hits
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        Factors, Postings, ShardGenerations, quantize_pagerank, quantize_score, tokenize,
        tokenize_query,
    };

    const NOW: u64 = 1_790_000_000_000;
    const DAY: u64 = 24 * 3600 * 1000;

    struct TestDoc {
        text: &'static str,
        pagerank: f32,
        kind: DocKind,
        ts: Option<u64>,
    }

    struct Index {
        manifest: Manifest,
        terms: HashMap<u32, TermShard>,
        factors: HashMap<u32, FactorShard>,
    }

    /// Round-trip through the wire format like the UI does (needs `encode`).
    #[cfg(feature = "build")]
    fn wire<T: serde::Serialize + serde::de::DeserializeOwned>(shard: T) -> T {
        crate::decode(&crate::encode(&shard)).unwrap()
    }

    #[cfg(not(feature = "build"))]
    fn wire<T>(shard: T) -> T {
        shard
    }

    /// Tiny builder: term frequency normalized by doc length stands in for BM25.
    fn build(docs: &[TestDoc], generation: u64) -> Index {
        let mut scored: BTreeMap<String, Vec<(u32, f32)>> = BTreeMap::new();
        for (id, d) in docs.iter().enumerate() {
            let terms = tokenize(d.text);
            for t in &terms {
                let tf = terms.iter().filter(|x| *x == t).count() as f32 / terms.len() as f32;
                let list = scored.entry(t.clone()).or_default();
                if !list.iter().any(|(doc, _)| *doc == id as u32) {
                    list.push((id as u32, tf));
                }
            }
        }
        let score_max = scored.values().flatten().map(|p| p.1).fold(0.0, f32::max);
        let manifest = Manifest {
            generation,
            tokenizer_version: crate::TOKENIZER_VERSION,
            n_term_shards: 4,
            n_doc_shards: 2,
            n_factor_shards: 2,
            n_docs: docs.len() as u64,
            avgdl: 4.0,
            score_max,
            weights: Weights::default(),
            built_at: NOW,
            shard_generations: ShardGenerations {
                term: vec![generation; 4],
                factor: vec![generation; 2],
                doc: vec![generation; 2],
            },
        };
        let mut terms: HashMap<u32, TermShard> = HashMap::new();
        for (term, list) in scored {
            let postings = Postings::new(
                list.iter()
                    .map(|&(d, s)| (d, quantize_score(s, score_max)))
                    .collect(),
            );
            terms
                .entry(term_shard_of(&term, manifest.n_term_shards))
                .or_insert_with(|| TermShard {
                    generation,
                    terms: BTreeMap::new(),
                })
                .terms
                .insert(term, postings);
        }
        let mut factors: HashMap<u32, FactorShard> = HashMap::new();
        for (id, d) in docs.iter().enumerate() {
            let id = id as u32;
            factors
                .entry(factor_shard_of(id, manifest.n_factor_shards))
                .or_insert_with(|| FactorShard {
                    generation,
                    docs: BTreeMap::new(),
                })
                .docs
                .insert(
                    id,
                    Factors {
                        pagerank: quantize_pagerank(d.pagerank),
                        kind: d.kind,
                        ts: d.ts,
                    },
                );
        }
        Index {
            manifest,
            terms: terms.into_iter().map(|(i, s)| (i, wire(s))).collect(),
            factors: factors.into_iter().map(|(i, s)| (i, wire(s))).collect(),
        }
    }

    fn page(text: &'static str, pagerank: f32) -> TestDoc {
        TestDoc {
            text,
            pagerank,
            kind: DocKind::Page,
            ts: None,
        }
    }

    fn ids(hits: &[(u32, f32)]) -> Vec<u32> {
        hits.iter().map(|h| h.0).collect()
    }

    /// The whole two-stage pipeline, fetching only the shards each step asks for.
    fn search(ix: &Index, q: &str, k: usize) -> Hits {
        let m = &ix.manifest;
        let q = tokenize_query(q);
        fn fetch<S: Clone>(all: &HashMap<u32, S>, wanted: Vec<u32>) -> HashMap<u32, S> {
            wanted
                .into_iter()
                .filter_map(|i| all.get(&i).cloned().map(|s| (i, s)))
                .collect()
        }
        let terms: HashMap<u32, TermShard> = fetch(&ix.terms, term_shards(m, &q));
        let c = candidates(m, &q, &terms, N_CANDIDATES);
        let factors: HashMap<u32, FactorShard> = fetch(&ix.factors, factor_shards(m, &c));
        rerank(m, c, &factors, NOW, k)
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
        let ix = build(&docs, 1);
        let m = &ix.manifest;

        let q = tokenize_query("Freenet");
        assert_eq!(term_shards(m, &q).len(), 1);
        let c = candidates(m, &q, &ix.terms, N_CANDIDATES);
        assert!(!c.stale);
        assert_eq!(ids(&c.hits), [2, 0, 1]);
        assert_eq!(factor_shards(m, &c), [0, 1]);
        let h = search(&ix, "Freenet", 10);
        assert!(!h.stale);
        assert_eq!(ids(&h.hits), [2, 0, 1]);
        assert_eq!(doc_shards(m, &h), [0, 1]);

        // Both terms beat one; stemming joins "run"/"running"/"runs".
        let h = search(&ix, "search running", 10);
        assert_eq!(ids(&h.hits)[0], 4);
        assert_eq!(ids(&h.hits).len(), 3);

        // Repeating a term does not change scores; n and k truncate.
        let h1 = search(&ix, "freenet", 2);
        let h2 = search(&ix, "freenet FREENET", 2);
        assert_eq!(h1, h2);
        assert_eq!(ids(&h1.hits), [2, 0]);
        assert_eq!(ids(&candidates(m, &q, &ix.terms, 1).hits), [2]);

        assert!(search(&ix, "absent", 10).hits.is_empty());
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
        let ix = build(&docs, 1);
        let h = search(&ix, "hello freenet", 10);
        assert!(!h.stale);
        assert_eq!(ids(&h.hits), [1, 0, 3, 2]);
        let (s1, s0, s3, s2) = (h.hits[0].1, h.hits[1].1, h.hits[2].1, h.hits[3].1);
        assert!(
            (s1 / s0 - 2.0).abs() < 1e-5,
            "alpha=1, pagerank=1 doubles: {s1}/{s0}"
        );
        assert_eq!(s3, s0, "a fresh peep is not decayed");
        assert!(
            (s2 / s0 - 0.25).abs() < 1e-5,
            "two half-lives quarter: {s2}/{s0}"
        );

        // Weights come from the manifest, at query time.
        let mut ix = ix;
        ix.manifest.weights.alpha = 0.0;
        ix.manifest.weights.peep_half_life_ms = 60 * DAY;
        let h = search(&ix, "hello freenet", 10);
        assert_eq!(ids(&h.hits), [0, 1, 3, 2]);
        assert!((h.hits[3].1 / h.hits[0].1 - 0.5).abs() < 1e-5);
    }

    #[test]
    fn missing_factors_are_neutral_and_stale() {
        let docs = [page("freenet", 0.0), page("freenet freenet", 1.0)];
        let ix = build(&docs, 1);
        let m = &ix.manifest;
        let q = tokenize_query("freenet");
        let c = candidates(m, &q, &ix.terms, N_CANDIDATES);
        let bm25 = c.hits.clone();

        let h = rerank(m, c.clone(), &HashMap::new(), NOW, 10);
        assert!(h.stale);
        assert_eq!(h.hits, bm25);

        // Shard present but the doc missing from it: same.
        let mut factors = ix.factors.clone();
        for s in factors.values_mut() {
            s.docs.clear();
        }
        let h = rerank(m, c.clone(), &factors, NOW, 10);
        assert!(h.stale);
        assert_eq!(h.hits, bm25);

        // A factor shard from another generation is used but marks stale.
        let mut factors = ix.factors.clone();
        for s in factors.values_mut() {
            s.generation = 0;
        }
        let h = rerank(m, c.clone(), &factors, NOW, 10);
        assert!(h.stale);
        assert_eq!(h.hits, search(&ix, "freenet", 10).hits);

        // Only a mismatch against that shard's own entry counts, not the build's
        // generation: an unchanged shard from an older build is current.
        let mut ix = ix;
        ix.manifest.generation = 5;
        let h = rerank(&ix.manifest, c, &ix.factors, NOW, 10);
        assert!(!h.stale);
    }

    #[test]
    fn stale_and_missing_term_shards() {
        let mut ix = build(&[page("freenet", 0.0), page("cooking", 0.0)], 1);
        let q = tokenize_query("freenet");
        let i = term_shard_of(&q[0], ix.manifest.n_term_shards);

        // A newer build that left this shard alone: current.
        ix.manifest.generation = 2;
        let c = candidates(&ix.manifest, &q, &ix.terms, N_CANDIDATES);
        assert!(!c.stale);
        assert_eq!(ids(&c.hits), [0]);

        // The manifest expects a newer version of the shard than we have.
        ix.manifest.shard_generations.term[i as usize] = 2;
        let c = candidates(&ix.manifest, &q, &ix.terms, N_CANDIDATES);
        assert!(c.stale);
        assert_eq!(ids(&c.hits), [0]);

        // Another shard's generation does not matter.
        ix.manifest.shard_generations.term[i as usize] = 1;
        let other = (i + 1) % ix.manifest.n_term_shards;
        ix.manifest.shard_generations.term[other as usize] = 2;
        assert!(!candidates(&ix.manifest, &q, &ix.terms, N_CANDIDATES).stale);

        // A requested shard that is missing marks stale, like missing factors.
        assert_eq!(
            candidates(&ix.manifest, &q, &HashMap::new(), N_CANDIDATES),
            Candidates {
                hits: vec![],
                stale: true
            }
        );
        // No terms, nothing requested: not stale.
        assert!(!candidates(&ix.manifest, &[], &HashMap::new(), N_CANDIDATES).stale);
    }
}

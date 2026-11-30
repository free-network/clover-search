//! Ranking (DESIGN §4) and the query-side merge (DESIGN §6).
//!
//! Postings carry weighted term frequencies and a doc-local proxy, not scores: BM25 is
//! computed here, from the term's `df`, the manifest's `n_docs` and `avgdl`, and each
//! doc's length from its factor shard. The query runs in the network round trips the
//! UI makes: [`term_shards`] → [`candidates`] (top-n by the proxy, weighted by idf) →
//! [`factor_shards`] → [`rerank`] (exact `bm25 · (1 + α·pagerank) · freshness(kind,
//! ts)`) → [`doc_shards`].

use std::collections::HashMap;

use crate::format::{
    BM25_K1, DocKind, FactorShard, Manifest, TermShard, Weights, bm25_tf, dequantize_pagerank,
    dequantize_proxy, doc_shard_of, factor_shard_of, idf, term_shard_of,
};
use crate::types::TypeFilter;

/// Default number of candidates handed to [`rerank`] (DESIGN §6).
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

/// One doc matching the query, before its length is known.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub doc: u32,
    /// `Σ idf · (k1+1) · proxy` over the query terms: BM25 with the fixed reference
    /// length in place of the doc's own length and the corpus average.
    pub approx: f32,
    /// `(idf, weighted tf)` of every query term the doc's postings hold, for the exact
    /// BM25 in [`rerank`]; the idf is multiplied by the term's query weight.
    pub matches: Vec<(f32, u16)>,
}

/// Candidates from [`candidates`].
#[derive(Debug, Clone, PartialEq)]
pub struct Candidates {
    /// Best [`Candidate::approx`] first; ties broken by ascending doc id.
    pub hits: Vec<Candidate>,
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

/// Top-`n` docs by summed idf-weighted proxy for `terms` (from
/// [`crate::tokenize_query`]), given the fetched term shards keyed by shard id.
/// Repeated terms count once. Each term's idf comes from its `df` and the manifest's
/// `n_docs`.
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
    let weighted: Vec<(String, f32)> = terms.iter().map(|t| (t.clone(), 1.0)).collect();
    candidates_weighted(manifest, &weighted, shards, n)
}

/// [`candidates`] with a weight per term (prefix expansions, [`crate::expand`]): a
/// term's idf is multiplied by its weight, here and in [`rerank`]. A term listed more
/// than once counts once, with its highest weight.
pub fn candidates_weighted(
    manifest: &Manifest,
    terms: &[(String, f32)],
    shards: &HashMap<u32, TermShard>,
    n: usize,
) -> Candidates {
    let mut unique: Vec<(&String, f32)> = terms.iter().map(|(t, w)| (t, *w)).collect();
    unique.sort_unstable_by(|a, b| a.0.cmp(b.0).then(b.1.total_cmp(&a.1)));
    unique.dedup_by(|later, first| later.0 == first.0);

    let mut acc: HashMap<u32, Candidate> = HashMap::new();
    let mut stale = false;
    for (term, weight) in unique {
        let i = term_shard_of(term, manifest.n_term_shards);
        let Some(shard) = shards.get(&i) else {
            stale = true;
            continue;
        };
        stale |= !manifest.term_current(i, shard.generation);
        let Some(entry) = shard.terms.get(term) else {
            continue;
        };
        let idf = weight * idf(manifest.n_docs, entry.df);
        for p in entry.postings.as_slice() {
            let c = acc.entry(p.doc).or_insert_with(|| Candidate {
                doc: p.doc,
                approx: 0.0,
                matches: Vec::new(),
            });
            c.approx += idf * (BM25_K1 + 1.0) * dequantize_proxy(p.proxy);
            c.matches.push((idf, p.tf));
        }
    }

    let mut hits: Vec<Candidate> = acc.into_values().collect();
    hits.sort_unstable_by(|a, b| b.approx.total_cmp(&a.approx).then(a.doc.cmp(&b.doc)));
    hits.truncate(n);
    Candidates { hits, stale }
}

/// Distinct factor-shard ids covering the candidates.
pub fn factor_shards(manifest: &Manifest, candidates: &Candidates) -> Vec<u32> {
    distinct(
        candidates
            .hits
            .iter()
            .map(|c| factor_shard_of(c.doc, manifest.n_factor_shards)),
    )
}

/// Score the candidates with exact BM25 (their lengths from the factor shards, the
/// manifest's `avgdl`), PageRank and freshness, and keep the top `k`.
/// A candidate whose factor shard or entry is missing keeps its approximate score
/// (pagerank 0, no decay) and marks the result stale; so does a factor shard whose
/// generation differs from the manifest's entry for it.
pub fn rerank(
    manifest: &Manifest,
    candidates: Candidates,
    shards: &HashMap<u32, FactorShard>,
    now_ms: u64,
    k: usize,
) -> Hits {
    rerank_filtered(
        manifest,
        candidates,
        shards,
        now_ms,
        k,
        &TypeFilter::default(),
    )
}

/// [`rerank`], keeping only the candidates whose factors pass `filter` (`type:`
/// search). With a non-empty filter a candidate without factors can't be checked: it
/// is dropped, and the result marked stale. A candidate without term matches (from
/// [`crate::type_candidates`], a query without words) scores `(1 + α·pagerank) ·
/// freshness`, i.e. as if its BM25 were 1.
pub fn rerank_filtered(
    manifest: &Manifest,
    candidates: Candidates,
    shards: &HashMap<u32, FactorShard>,
    now_ms: u64,
    k: usize,
    filter: &TypeFilter,
) -> Hits {
    let w = &manifest.weights;
    let mut stale = candidates.stale;
    let scored = candidates
        .hits
        .into_iter()
        .filter_map(|c| {
            let k = factor_shard_of(c.doc, manifest.n_factor_shards);
            let shard = shards.get(&k);
            if let Some(shard) = shard {
                stale |= !manifest.factor_current(k, shard.generation);
            }
            match shard.and_then(|s| s.docs.get(&c.doc)) {
                Some(f) => {
                    if !filter.matches(manifest, f) {
                        return None;
                    }
                    let bm25: f32 = if c.matches.is_empty() {
                        1.0
                    } else {
                        c.matches
                            .iter()
                            .map(|&(idf, tf)| {
                                idf * bm25_tf(f32::from(tf), f.dl as f32, manifest.avgdl)
                            })
                            .sum()
                    };
                    let pr = dequantize_pagerank(f.pagerank);
                    let score = bm25 * (1.0 + w.alpha * pr) * freshness(f.kind, f.ts, now_ms, w);
                    Some((c.doc, score))
                }
                None => {
                    stale = true;
                    filter.is_empty().then_some((c.doc, c.approx))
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
        FORMAT_VERSION, Factors, Posting, Postings, ShardGenerations, TermEntry, proxy,
        quantize_pagerank, quantize_proxy, tokenize, tokenize_query,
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

    /// Tiny builder, like the real one with a single field of weight 1: raw term
    /// frequencies, token counts as lengths, the mean length as `avgdl`.
    fn build(docs: &[TestDoc], generation: u64) -> Index {
        let mut postings: BTreeMap<String, Vec<Posting>> = BTreeMap::new();
        let mut dls = Vec::new();
        for (id, d) in docs.iter().enumerate() {
            let terms = tokenize(d.text);
            let dl = terms.len() as u32;
            dls.push(dl);
            let mut tfs: BTreeMap<&String, u16> = BTreeMap::new();
            for t in &terms {
                *tfs.entry(t).or_default() += 1;
            }
            for (t, tf) in tfs {
                postings.entry(t.clone()).or_default().push(Posting {
                    doc: id as u32,
                    tf,
                    proxy: quantize_proxy(proxy(tf, dl)),
                });
            }
        }
        let manifest = Manifest {
            format_version: FORMAT_VERSION,
            generation,
            tokenizer_version: crate::TOKENIZER_VERSION,
            n_term_shards: 4,
            n_doc_shards: 2,
            n_factor_shards: 2,
            n_prefix_shards: 1,
            n_docs: docs.len() as u64,
            avgdl: dls.iter().sum::<u32>() as f32 / docs.len().max(1) as f32,
            weights: Weights::default(),
            built_at: NOW,
            shard_generations: ShardGenerations {
                term: vec![generation; 4],
                factor: vec![generation; 2],
                doc: vec![generation; 2],
                prefix: vec![generation],
            },
            apps: vec!["website".into()],
        };
        let mut terms: HashMap<u32, TermShard> = HashMap::new();
        for (term, list) in postings {
            let entry = TermEntry {
                df: list.len() as u32,
                postings: Postings::new(list),
            };
            terms
                .entry(term_shard_of(&term, manifest.n_term_shards))
                .or_insert_with(|| TermShard {
                    generation,
                    terms: BTreeMap::new(),
                })
                .terms
                .insert(term, entry);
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
                        dl: dls[id as usize],
                        app: Some(0),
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

    fn cand_ids(c: &Candidates) -> Vec<u32> {
        c.hits.iter().map(|c| c.doc).collect()
    }

    /// Candidates as `(doc, approximate score)`.
    fn approx(c: &Candidates) -> Vec<(u32, f32)> {
        c.hits.iter().map(|c| (c.doc, c.approx)).collect()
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
        assert_eq!(cand_ids(&c), [2, 0, 1]);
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
        assert_eq!(cand_ids(&candidates(m, &q, &ix.terms, 1)), [2]);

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
        let bm25 = approx(&c);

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
        assert_eq!(cand_ids(&c), [0]);

        // The manifest expects a newer version of the shard than we have.
        ix.manifest.shard_generations.term[i as usize] = 2;
        let c = candidates(&ix.manifest, &q, &ix.terms, N_CANDIDATES);
        assert!(c.stale);
        assert_eq!(cand_ids(&c), [0]);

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

    /// Final scores are exact BM25 with the manifest's corpus stats and each doc's
    /// own length, whatever the proxy's fixed reference length.
    #[test]
    fn exact_bm25_at_query_time() {
        let docs = [
            page("freenet search engine", 0.0),
            page("freenet", 0.0),
            page("cooking recipes for a long evening at home", 0.0),
        ];
        let ix = build(&docs, 1);
        let m = &ix.manifest;
        assert_eq!(m.avgdl, (3 + 1 + 8) as f32 / 3.0);
        let h = search(&ix, "freenet search", 10);
        assert_eq!(ids(&h.hits), [0, 1]);
        let freenet = idf(3, 2) * bm25_tf(1.0, 3.0, m.avgdl);
        let search_ = idf(3, 1) * bm25_tf(1.0, 3.0, m.avgdl);
        assert!((h.hits[0].1 - (freenet + search_)).abs() < 1e-5);
        assert!((h.hits[1].1 - idf(3, 2) * bm25_tf(1.0, 1.0, m.avgdl)).abs() < 1e-5);

        // The same postings under other corpus stats: the scores follow the manifest.
        let mut ix = ix;
        ix.manifest.n_docs = 1000;
        ix.manifest.avgdl = 50.0;
        let h = search(&ix, "freenet", 10);
        assert!((h.hits[0].1 - idf(1000, 2) * bm25_tf(1.0, 1.0, 50.0)).abs() < 1e-5);
    }

    /// Ranking sanity: a match on a rare term beats one on a common term, and of two
    /// docs with the same matches the shorter wins.
    #[test]
    fn rare_terms_and_short_docs_win() {
        let docs = [
            page("common words here", 0.0),       // 0
            page("common words there", 0.0),      // 1
            page("common words everywhere", 0.0), // 2
            page("rare words here", 0.0),         // 3
            page("common", 0.0),                  // 4
            page(
                "common and a great many other words that make this page long",
                0.0,
            ), // 5
        ];
        let ix = build(&docs, 1);
        let h = search(&ix, "common rare", 10);
        assert_eq!(ids(&h.hits)[0], 3, "rare-term doc first: {:?}", h.hits);
        let h = search(&ix, "common", 10);
        let order = ids(&h.hits);
        assert_eq!(order[0], 4, "the shortest doc first: {order:?}");
        assert_eq!(*order.last().unwrap(), 5, "the longest doc last: {order:?}");
        // The approximate candidate order agrees here.
        let q = tokenize_query("common");
        let c = candidates(&ix.manifest, &q, &ix.terms, N_CANDIDATES);
        assert_eq!(cand_ids(&c)[0], 4);
        assert_eq!(*cand_ids(&c).last().unwrap(), 5);
    }

    /// A weighted term counts its idf times its weight; a repeated term counts once,
    /// with its highest weight.
    #[test]
    fn weighted_terms() {
        let docs = [
            page("freenet search", 0.0),
            page("freedom fighters", 0.0),
            page("cooking", 0.0),
        ];
        let ix = build(&docs, 1);
        let m = &ix.manifest;
        let w = |terms: &[(&str, f32)]| -> Vec<(String, f32)> {
            terms.iter().map(|&(t, w)| (t.to_string(), w)).collect()
        };
        let full = candidates_weighted(m, &w(&[("freedom", 1.0)]), &ix.terms, N_CANDIDATES);
        let half = candidates_weighted(m, &w(&[("freedom", 0.5)]), &ix.terms, N_CANDIDATES);
        assert_eq!(cand_ids(&half), [1]);
        assert!((half.hits[0].approx - 0.5 * full.hits[0].approx).abs() < 1e-6);
        assert_eq!(half.hits[0].matches[0].0, 0.5 * full.hits[0].matches[0].0);
        let twice = w(&[("freedom", 0.5), ("freedom", 1.0)]);
        assert_eq!(
            candidates_weighted(m, &twice, &ix.terms, N_CANDIDATES),
            full
        );

        // A typed term at weight 1 beats an expansion at weight 0.5 of similar idf.
        let q = w(&[("freenet", 1.0), ("freedom", 0.5)]);
        let c = candidates_weighted(m, &q, &ix.terms, N_CANDIDATES);
        assert_eq!(cand_ids(&c), [0, 1]);
        let f: HashMap<u32, FactorShard> = ix.factors.clone();
        let h = rerank(m, c, &f, NOW, 10);
        assert_eq!(ids(&h.hits), [0, 1]);
        let exact = 0.5 * idf(3, 1) * bm25_tf(1.0, 2.0, m.avgdl);
        assert!((h.hits[1].1 - exact).abs() < 1e-5);

        // Unweighted `candidates` is weight 1.
        let plain = candidates(m, &tokenize_query("freedom"), &ix.terms, N_CANDIDATES);
        assert_eq!(plain, full);
    }

    /// `type:` with words: the filter is exact, applied at rerank to the factors.
    #[test]
    fn type_filter_at_rerank() {
        let peep = |text| TestDoc {
            text,
            pagerank: 0.0,
            kind: DocKind::Peep,
            ts: Some(NOW),
        };
        let docs = [
            page("freenet page", 0.0),
            peep("freenet peep"),
            page("cooking", 0.0),
        ];
        let ix = build(&docs, 1);
        let m = &ix.manifest;
        let run = |q: &str| {
            let p = crate::parse_query(q);
            let terms = tokenize_query(&p.text);
            let c = candidates(m, &terms, &ix.terms, N_CANDIDATES);
            rerank_filtered(m, c, &ix.factors, NOW, 10, &p.filter())
        };
        assert_eq!(ids(&run("freenet").hits).len(), 2);
        assert_eq!(ids(&run("type:peep freenet").hits), [1]);
        assert_eq!(ids(&run("freenet -type:peep").hits), [0]);
        assert_eq!(ids(&run("type:page type:peep freenet").hits).len(), 2);
        assert_eq!(ids(&run("type:website freenet").hits).len(), 2);
        assert!(run("type:river freenet").hits.is_empty());
        // The filter doesn't change scores.
        let unfiltered = search(&ix, "freenet", 10);
        let peep_hit = unfiltered.hits.iter().find(|h| h.0 == 1).copied().unwrap();
        assert_eq!(run("type:peep freenet").hits[0], peep_hit);

        // Missing factors: dropped (and stale) when filtering, kept otherwise.
        let p = crate::parse_query("type:peep freenet");
        let c = candidates(m, &tokenize_query(&p.text), &ix.terms, N_CANDIDATES);
        let h = rerank_filtered(m, c.clone(), &HashMap::new(), NOW, 10, &p.filter());
        assert!(h.stale && h.hits.is_empty());
        assert_eq!(rerank(m, c, &HashMap::new(), NOW, 10).hits.len(), 2);
    }

    /// `type:` alone: the type term's postings are the candidates, ranked by PageRank
    /// and freshness.
    #[test]
    fn type_only_listing() {
        let peep = |ts| TestDoc {
            text: "hello",
            pagerank: 0.0,
            kind: DocKind::Peep,
            ts: Some(ts),
        };
        let docs = [
            page("a", 0.0),
            page("b", 1.0),
            peep(NOW - 30 * DAY),
            peep(NOW),
        ];
        let mut ix = build(&docs, 1);
        let m = ix.manifest.clone();
        // Type terms (all with the same stored quality: the ranking comes from the
        // factors at query time).
        let mut by_type: BTreeMap<String, Vec<Posting>> = BTreeMap::new();
        for (id, d) in docs.iter().enumerate() {
            for t in [d.kind.name(), "website"] {
                by_type.entry(t.into()).or_default().push(Posting {
                    doc: id as u32,
                    tf: 0,
                    proxy: 1,
                });
            }
        }
        for (t, p) in by_type {
            let term = crate::type_term(&t);
            ix.terms
                .entry(term_shard_of(&term, m.n_term_shards))
                .or_insert_with(|| TermShard {
                    generation: 1,
                    terms: BTreeMap::new(),
                })
                .terms
                .insert(
                    term,
                    TermEntry {
                        df: p.len() as u32,
                        postings: Postings::new(p),
                    },
                );
        }
        let list = |q: &str| {
            let f = crate::parse_query(q).filter();
            assert!(crate::type_shards(&m, &f).len() <= f.include.len());
            let c = crate::type_candidates(&m, &f, &ix.terms, N_CANDIDATES);
            rerank_filtered(&m, c, &ix.factors, NOW, 10, &f)
        };
        let h = list("type:peep");
        assert!(!h.stale);
        assert_eq!(ids(&h.hits), [3, 2]);
        assert!(
            (h.hits[1].1 - 0.5).abs() < 1e-5,
            "one half-life: {:?}",
            h.hits
        );
        assert_eq!(ids(&list("type:page").hits), [1, 0]);
        assert_eq!(ids(&list("type:website").hits), [1, 0, 3, 2]);
        assert_eq!(ids(&list("type:website -type:peep").hits), [1, 0]);
        assert_eq!(ids(&list("type:page type:peep").hits), [1, 0, 3, 2]);
        assert!(list("type:room").hits.is_empty());
        // A missing type-term shard marks stale.
        let f = crate::parse_query("type:peep").filter();
        assert!(crate::type_candidates(&m, &f, &HashMap::new(), 10).stale);
    }
}

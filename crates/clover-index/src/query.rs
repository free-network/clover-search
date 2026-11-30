//! Ranking over impact tiers (DESIGN §4, §6, §12).
//!
//! A query reads its terms' bucket heads first (wave 1): each term's tier-A postings,
//! with every doc's query-time inputs (length, PageRank, kind, app, timestamp) inline,
//! so exact `bm25 · (1 + α·pagerank) · freshness` is computed here for every doc seen.
//! The rest of a term's postings is in tier chunks, each with an upper bound
//! ([`crate::Bound`]). [`rank`] ranks every doc seen so far by its score from the loaded
//! postings, says whether the order of the requested page is already exact (no unseen
//! doc and no unseen part of a seen doc's score can change it), and if not which tier
//! chunks to load next ([`Ranking::want`]). Once every tier is loaded the ranking is the
//! complete, exact one.

use std::collections::HashMap;
use std::ops::Range;

use crate::format::{
    Bound, ChunkHash, ChunkKind, Display, DocInputs, HeadChunk, Manifest, Posting, TierChunk,
    Weights, bm25_tf, bucket_of, dequantize_pagerank, freshness, idf,
};
use crate::types::TypeFilter;

/// Results per page (the UI's and `clover-search query --built`'s).
pub const PAGE_SIZE: usize = 20;

/// Number of pages for `total` results (at least 1).
pub fn page_count(total: usize) -> usize {
    total.div_ceil(PAGE_SIZE).max(1)
}

/// The slice of a ranked list of `total` hits that is page `page` (1-based; 0 counts as
/// 1, a page past the end is clamped to the last), and that page's number.
pub fn page_range(total: usize, page: usize) -> (Range<usize>, usize) {
    let page = page.clamp(1, page_count(total));
    let start = (page - 1) * PAGE_SIZE;
    (start..(start + PAGE_SIZE).min(total), page)
}

/// A query's weighted terms and type filter.
#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    terms: Vec<(String, f32)>,
    filter: TypeFilter,
    type_only: bool,
}

impl Query {
    /// `terms` (typed terms and prefix expansions, see [`crate::expand`]); a term listed
    /// more than once counts once, with its highest weight. Without terms the included
    /// types' type terms are the candidates (every doc of those types).
    pub fn new(terms: Vec<(String, f32)>, filter: TypeFilter) -> Self {
        let type_only = terms.is_empty();
        let mut terms = if type_only {
            filter.type_terms().into_iter().map(|t| (t, 1.0)).collect()
        } else {
            terms
        };
        terms.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.total_cmp(&a.1)));
        terms.dedup_by(|later, first| later.0 == first.0);
        Self {
            terms,
            filter,
            type_only,
        }
    }

    /// The terms looked up (type terms for a query without words).
    pub fn terms(&self) -> &[(String, f32)] {
        &self.terms
    }

    pub fn filter(&self) -> &TypeFilter {
        &self.filter
    }

    pub fn is_type_only(&self) -> bool {
        self.type_only
    }

    /// The words to highlight in passages (none for a query without words).
    pub fn highlight_terms(&self) -> Vec<String> {
        if self.type_only {
            return vec![];
        }
        self.terms.iter().map(|(t, _)| t.clone()).collect()
    }

    /// Head chunks to fetch (wave 1), each once.
    pub fn heads(&self, m: &Manifest) -> Vec<ChunkHash> {
        let n = m.buckets.len() as u32;
        let mut out: Vec<ChunkHash> = self
            .terms
            .iter()
            .map(|(t, _)| m.buckets[bucket_of(t, n) as usize].head)
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RankError {
    /// A chunk the ranking needs is not in the maps given.
    #[error("{kind} chunk {0} is not loaded", kind = .1.name())]
    Missing(ChunkHash, ChunkKind),
    /// A chunk contradicts the manifest or itself.
    #[error("{0}")]
    Invalid(String),
}

/// One ranked doc.
#[derive(Debug, Clone, PartialEq)]
pub struct RankedHit {
    pub doc: u32,
    /// Its score from the postings loaded (exact when [`Ranking::page_exact`] covers it).
    pub score: f32,
    /// The passage to show: the one most of the query's matches point at (by idf).
    pub passage: u32,
    pub inputs: DocInputs,
    /// Title and teaser, when a loaded head carries them.
    pub display: Option<Display>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ranking {
    /// Every doc seen that passes the filter, best first (ties: smaller doc id).
    pub hits: Vec<RankedHit>,
    /// Every tier of every term is loaded: `hits` is the complete, exact ranking.
    pub complete: bool,
    /// The order of `hits` up to the end of the requested page is final: no unloaded
    /// posting can change it.
    pub page_exact: bool,
    /// An upper bound on the number of matching docs (exact when `complete`).
    pub total_upper: usize,
    /// Tier chunks to load next towards an exact page (empty when it is exact).
    pub want: Vec<ChunkHash>,
    /// Every tier chunk of the query's terms not loaded yet.
    pub unloaded: Vec<ChunkHash>,
}

impl Ranking {
    /// The number of matching docs: exact when complete, else at least this many.
    pub fn total(&self) -> usize {
        if self.complete {
            self.hits.len()
        } else {
            self.total_upper.max(self.hits.len())
        }
    }
}

/// A term with unloaded pieces: its index, weight times idf, and each piece's bound
/// and tier chunk.
type Incomplete = (usize, f32, Vec<(Bound, ChunkHash)>);

struct Acc {
    sum: f32,
    seen: Vec<usize>,
    votes: Vec<(u32, f32)>,
    inputs: DocInputs,
}

/// Rank `q` over the loaded head and tier chunks (by hash) at `now_ms`, deciding
/// exactness for page `page` (1-based). Every head of [`Query::heads`] must be loaded.
pub fn rank(
    m: &Manifest,
    q: &Query,
    heads: &HashMap<ChunkHash, HeadChunk>,
    tiers: &HashMap<ChunkHash, TierChunk>,
    now_ms: u64,
    page: usize,
) -> Result<Ranking, RankError> {
    let w = &m.weights;
    let n_buckets = m.buckets.len() as u32;
    let mut acc: HashMap<u32, Acc> = HashMap::new();
    let mut display: HashMap<u32, &Display> = HashMap::new();
    // Per term: its weight times idf and the bounds of its unloaded pieces.
    let mut incomplete: Vec<Incomplete> = vec![];
    let mut df_sum: u64 = 0;

    for (ti, (term, weight)) in q.terms.iter().enumerate() {
        let bucket = &m.buckets[bucket_of(term, n_buckets) as usize];
        let head = heads
            .get(&bucket.head)
            .ok_or(RankError::Missing(bucket.head, ChunkKind::Head))?;
        let Some(entry) = head.terms.get(term) else {
            continue;
        };
        df_sum += u64::from(entry.df);
        let iw = if q.type_only {
            1.0
        } else {
            weight * idf(m.n_docs, entry.df)
        };
        let mut add = |p: &Posting, docs: &std::collections::BTreeMap<u32, DocInputs>| {
            let inputs = *docs.get(&p.doc).ok_or_else(|| {
                RankError::Invalid(format!("term {term:?}: doc {} has no inputs", p.doc))
            })?;
            let a = acc.entry(p.doc).or_insert_with(|| Acc {
                sum: 0.0,
                seen: vec![],
                votes: vec![],
                inputs,
            });
            if !q.type_only {
                a.sum += iw * bm25_tf(f32::from(p.tf), inputs.dl as f32, m.avgdl);
                a.seen.push(ti);
                match a.votes.iter_mut().find(|v| v.0 == p.passage) {
                    Some(v) => v.1 += iw,
                    None => a.votes.push((p.passage, iw)),
                }
            }
            Ok::<_, RankError>(())
        };
        for p in entry.top.as_slice() {
            add(p, &head.docs)?;
            if let Some(d) = head.display.get(&p.doc) {
                display.insert(p.doc, d);
            }
        }
        let mut unloaded = vec![];
        for piece in &entry.pieces {
            let h = *bucket.tiers.get(usize::from(piece.tier)).ok_or_else(|| {
                RankError::Invalid(format!("term {term:?}: tier {} is not listed", piece.tier))
            })?;
            match tiers.get(&h) {
                Some(chunk) => {
                    let postings = chunk.terms.get(term).ok_or_else(|| {
                        RankError::Invalid(format!("tier chunk {h} lacks term {term:?}"))
                    })?;
                    if postings.len() != piece.count as usize {
                        return Err(RankError::Invalid(format!(
                            "tier chunk {h}: {} postings of {term:?}, its head says {}",
                            postings.len(),
                            piece.count
                        )));
                    }
                    for p in postings.as_slice() {
                        add(p, &chunk.docs)?;
                    }
                }
                None => unloaded.push((piece.bound, h)),
            }
        }
        if !unloaded.is_empty() {
            incomplete.push((ti, iw, unloaded));
        }
    }

    let quality = |d: &DocInputs| {
        (1.0 + w.alpha * dequantize_pagerank(d.pagerank)) * freshness(d.kind, d.ts, now_ms, w)
    };
    // The most an unloaded piece can add for any doc. The impacts it was tiered by
    // bound it when they were computed as at query time (default weights, freshness
    // at the build time or later).
    let by_impact = *w == Weights::default() && now_ms >= m.built_at;
    let piece_bound = |iw: f32, b: &Bound| b.score(iw, q.type_only, m.avgdl, w, now_ms, by_impact);
    // A doc not seen at all.
    let unseen: f32 = if q.type_only {
        incomplete
            .iter()
            .flat_map(|(_, iw, ps)| ps.iter().map(|(b, _)| piece_bound(*iw, b)))
            .fold(0.0, f32::max)
    } else {
        incomplete
            .iter()
            .map(|(_, iw, ps)| {
                ps.iter()
                    .map(|(b, _)| piece_bound(*iw, b))
                    .fold(0.0, f32::max)
            })
            .sum()
    };

    // (hit, missing part of its score)
    let mut ranked: Vec<(RankedHit, f32)> = acc
        .into_iter()
        .filter(|(_, a)| q.filter.is_empty() || q.filter.matches(m, &a.inputs))
        .map(|(doc, a)| {
            let mult = quality(&a.inputs);
            let (score, missing) = if q.type_only {
                (mult, 0.0)
            } else {
                let missing: f32 = incomplete
                    .iter()
                    .filter(|(ti, _, _)| !a.seen.contains(ti))
                    .map(|(_, iw, ps)| {
                        ps.iter()
                            .map(|(b, _)| iw * b.tf_part(m.avgdl, Some(a.inputs.dl)))
                            .fold(0.0, f32::max)
                    })
                    .sum();
                (a.sum * mult, missing * mult)
            };
            let passage = a
                .votes
                .iter()
                .max_by(|x, y| x.1.total_cmp(&y.1).then(y.0.cmp(&x.0)))
                .map_or(0, |v| v.0);
            let hit = RankedHit {
                doc,
                score,
                passage,
                inputs: a.inputs,
                display: display.get(&doc).map(|d| (*d).clone()),
            };
            (hit, missing)
        })
        .collect();
    ranked.sort_unstable_by(|a, b| b.0.score.total_cmp(&a.0.score).then(a.0.doc.cmp(&b.0.doc)));

    let complete = incomplete.is_empty();
    let end = page.max(1) * PAGE_SIZE;
    let page_exact = complete
        || (ranked.len() >= end && ranked[..end].iter().all(|(_, missing)| *missing == 0.0) && {
            let cut = ranked[end - 1].0.score;
            let rest = ranked[end..]
                .iter()
                .map(|(h, missing)| h.score + missing)
                .fold(unseen, f32::max);
            cut > rest
        });
    let unloaded: Vec<ChunkHash> = dedup(
        incomplete
            .iter()
            .flat_map(|(_, _, ps)| ps.iter().map(|(_, h)| *h)),
    );
    let want = if page_exact {
        vec![]
    } else {
        let threshold = if ranked.len() >= end {
            ranked[end - 1].0.score
        } else {
            f32::NEG_INFINITY
        };
        let over = dedup(incomplete.iter().flat_map(|(_, iw, ps)| {
            ps.iter()
                .filter(move |(b, _)| piece_bound(*iw, b) >= threshold)
                .map(|(_, h)| *h)
        }));
        if over.is_empty() {
            dedup(incomplete.iter().map(|(_, _, ps)| ps[0].1))
        } else {
            over
        }
    };
    let hits: Vec<RankedHit> = ranked.into_iter().map(|(h, _)| h).collect();
    let total_upper = if complete {
        hits.len()
    } else {
        (df_sum.min(m.n_docs) as usize).max(hits.len())
    };
    Ok(Ranking {
        hits,
        complete,
        page_exact,
        total_upper,
        want,
        unloaded,
    })
}

fn dedup(hashes: impl Iterator<Item = ChunkHash>) -> Vec<ChunkHash> {
    let mut seen = std::collections::HashSet::new();
    hashes.filter(|h| seen.insert(*h)).collect()
}

#[cfg(all(test, feature = "build"))]
mod tests;

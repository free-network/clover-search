use std::collections::HashMap;

use super::*;
use crate::format::{DocKind, RangeChunk, decode};
use crate::mini::{MiniDoc, MiniIndex, mini_build};
use crate::{
    TIER_A, TIER_B_END, TIER_CHUNK_POSTINGS, expand, expansion_prefix, parse_query, tokenize_query,
};

const NOW: u64 = 1_790_000_000_000;
const DAY: u64 = 24 * 3600 * 1000;

struct Reader<'a> {
    ix: &'a MiniIndex,
    heads: HashMap<ChunkHash, HeadChunk>,
    tiers: HashMap<ChunkHash, TierChunk>,
    /// Tier waves read so far.
    tier_waves: usize,
}

impl<'a> Reader<'a> {
    fn new(ix: &'a MiniIndex) -> Self {
        Self {
            ix,
            heads: HashMap::new(),
            tiers: HashMap::new(),
            tier_waves: 0,
        }
    }

    fn state(&self, h: &ChunkHash) -> &[u8] {
        &self.ix.chunks[h].1
    }

    fn query(&self, q: &str) -> Query {
        let m = &self.ix.manifest;
        let parsed = parse_query(q);
        let prefix = expansion_prefix(&parsed.text);
        let ranges: HashMap<ChunkHash, RangeChunk> = prefix
            .as_deref()
            .map(|p| crate::range_chunks(m, p))
            .unwrap_or_default()
            .into_iter()
            .map(|h| (h, decode(self.state(&h)).unwrap()))
            .collect();
        let terms = expand(
            m,
            &tokenize_query(&parsed.text),
            prefix.as_deref(),
            &ranges,
            None,
        )
        .unwrap()
        .terms;
        Query::new(terms, parsed.filter())
    }

    /// Wave 1 and the ranking from tier A alone.
    fn first(&mut self, q: &Query, page: usize) -> Ranking {
        let m = &self.ix.manifest;
        for h in q.heads(m) {
            self.heads.insert(h, decode(self.state(&h)).unwrap());
        }
        rank(m, q, &self.heads, &self.tiers, NOW, page).unwrap()
    }

    /// Load tier waves until `page` is exact.
    fn exact(&mut self, q: &Query, page: usize) -> Ranking {
        let mut r = self.first(q, page);
        while !r.page_exact {
            assert!(!r.want.is_empty());
            for h in &r.want {
                self.tiers.insert(*h, decode(self.state(h)).unwrap());
            }
            self.tier_waves += 1;
            r = rank(&self.ix.manifest, q, &self.heads, &self.tiers, NOW, page).unwrap();
        }
        r
    }

    fn complete(&mut self, q: &Query) -> Ranking {
        let mut r = self.first(q, 1);
        for h in r.unloaded.clone() {
            self.tiers.insert(h, decode(self.state(&h)).unwrap());
        }
        r = rank(&self.ix.manifest, q, &self.heads, &self.tiers, NOW, 1).unwrap();
        assert!(r.complete && r.page_exact && r.unloaded.is_empty());
        r
    }
}

fn ids(r: &Ranking) -> Vec<u32> {
    r.hits.iter().map(|h| h.doc).collect()
}

fn page_ids(r: &Ranking, page: usize) -> Vec<u32> {
    let (range, _) = page_range(r.hits.len(), page);
    r.hits[range].iter().map(|h| h.doc).collect()
}

fn pages(docs: &[&str]) -> Vec<MiniDoc> {
    docs.iter().map(|t| MiniDoc::page(t, 0.0)).collect()
}

#[test]
fn exact_bm25_from_inline_inputs() {
    let ix = mini_build(
        &pages(&[
            "freenet search engine",
            "freenet",
            "cooking recipes for a long evening at home",
        ]),
        4,
        2,
        NOW,
    );
    let mut r = Reader::new(&ix);
    let q = r.query("freenet search ");
    let res = r.first(&q, 1);
    assert!(res.complete && res.page_exact, "small terms are all tier A");
    assert_eq!(ids(&res), [0, 1]);
    let m = &ix.manifest;
    assert_eq!(m.avgdl, (3 + 1 + 8) as f32 / 3.0);
    let freenet = idf(3, 2) * bm25_tf(1.0, 3.0, m.avgdl);
    let search = idf(3, 1) * bm25_tf(1.0, 3.0, m.avgdl);
    assert!((res.hits[0].score - (freenet + search)).abs() < 1e-5);
    assert!((res.hits[1].score - idf(3, 2) * bm25_tf(1.0, 1.0, m.avgdl)).abs() < 1e-5);
    // Titles and teasers come inline.
    assert_eq!(res.hits[1].display.as_ref().unwrap().teaser, "freenet");
    assert!(r.first(&r.query("absent "), 1).hits.is_empty());
}

#[test]
fn pagerank_and_freshness() {
    let peep = |ts| MiniDoc {
        kind: DocKind::Peep,
        ts: Some(ts),
        ..MiniDoc::page("hello freenet", 0.0)
    };
    let docs = [
        MiniDoc::page("hello freenet", 0.0),
        MiniDoc::page("hello freenet", 1.0),
        peep(NOW - 60 * DAY),
        peep(NOW),
    ];
    let ix = mini_build(&docs, 2, 4, NOW);
    let mut r = Reader::new(&ix);
    let h = r.first(&r.query("hello freenet "), 1);
    assert_eq!(ids(&h), [1, 0, 3, 2]);
    let s: Vec<f32> = h.hits.iter().map(|x| x.score).collect();
    assert!((s[0] / s[1] - 2.0).abs() < 1e-5);
    assert_eq!(s[2], s[1]);
    assert!((s[3] / s[1] - 0.25).abs() < 1e-5);
}

/// A term in more docs than tier A and tier B and one tier chunk: page 1 can come
/// from tier A, later pages load tiers, and the order on every page is the complete
/// ranking's once the page is exact. Every doc is on exactly one page.
#[test]
fn large_term_pages_are_exact_and_complete() {
    let n = TIER_B_END + TIER_CHUNK_POSTINGS + 300;
    let texts: Vec<String> = (0..n)
        .map(|i| {
            format!(
                "{}{}doc{i}",
                "common ".repeat(1 + i % 3),
                "x ".repeat(i % 13)
            )
        })
        .collect();
    let docs: Vec<MiniDoc> = texts
        .iter()
        .enumerate()
        .map(|(i, t)| MiniDoc::page(t, (i % 7) as f32 / 7.0))
        .collect();
    let ix = mini_build(&docs, 2, 4096, NOW);
    let mut full = Reader::new(&ix);
    let q = full.query("common ");
    let all = full.complete(&q);
    assert_eq!(all.hits.len(), n);
    assert_eq!(all.total(), n);

    let mut r = Reader::new(&ix);
    let first = r.first(&q, 1);
    assert_eq!(first.hits.len(), TIER_A);
    assert!(!first.complete);
    assert_eq!(first.total(), n, "df");
    let last = page_count(n);
    for p in [1, 2, 3, 25, 26, last / 2, last] {
        let res = r.exact(&q, p);
        assert_eq!(page_ids(&res, p), page_ids(&all, p), "page {p}");
        // Scores match the complete ranking's.
        let (range, _) = page_range(res.hits.len(), p);
        for (a, b) in res.hits[range.clone()].iter().zip(&all.hits[range]) {
            assert_eq!(a.score, b.score);
        }
    }
    // The pages of the complete ranking hold every doc once.
    let mut seen: Vec<u32> = (1..=last).flat_map(|p| page_ids(&all, p)).collect();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), n);
    assert!(
        all.hits
            .windows(2)
            .all(|w| w[0].score > w[1].score || (w[0].score == w[1].score && w[0].doc < w[1].doc))
    );
}

/// Page 2 of a term with more postings than tier A is not exact from tier A; it is
/// once the wanted tiers are read.
#[test]
fn approximate_until_tiers_load() {
    let docs: Vec<MiniDoc> = (0..100)
        .map(|i| MiniDoc::page(&format!("bulk w{i}"), 0.0))
        .collect();
    let ix = mini_build(&docs, 1, 50, NOW);
    let mut r = Reader::new(&ix);
    let q = r.query("bulk ");
    let p2 = r.first(&q, 2);
    assert!(!p2.page_exact && !p2.want.is_empty());
    let p2 = r.exact(&q, 2);
    assert_eq!(r.tier_waves, 1);
    assert_eq!(
        page_ids(&p2, 2),
        (20..40).collect::<Vec<_>>(),
        "equal scores: by doc id"
    );
}

/// Several terms, some docs matching both: every page's exact order equals the
/// complete ranking's, wherever a doc's postings sit.
#[test]
fn multi_term_pages_match_the_complete_ranking() {
    let n = 1500;
    let docs: Vec<MiniDoc> = (0..n)
        .map(|i| {
            let mut t = String::new();
            if i % 2 == 0 {
                t += &"alpha ".repeat(1 + i % 4);
            }
            if i % 3 == 0 {
                t += &"beta ".repeat(1 + i % 5);
            }
            t += &"pad ".repeat(i % 17);
            MiniDoc::page(&t, ((i * 37) % 100) as f32 / 100.0)
        })
        .collect();
    let ix = mini_build(&docs, 4, 300, NOW);
    let mut full = Reader::new(&ix);
    let q = full.query("alpha beta ");
    let all = full.complete(&q);
    assert_eq!(
        all.hits.len(),
        (0..n).filter(|i| i % 2 == 0 || i % 3 == 0).count()
    );
    for p in [1, 2, 5, 20, page_count(all.hits.len())] {
        let mut r = Reader::new(&ix);
        let res = r.exact(&q, p);
        assert_eq!(page_ids(&res, p), page_ids(&all, p), "page {p}");
    }
}

#[test]
fn type_filters_and_type_listings() {
    let peep = |text: &str, ts| MiniDoc {
        kind: DocKind::Peep,
        ts: Some(ts),
        app: Some(1),
        ..MiniDoc::page(text, 0.0)
    };
    let mut docs = vec![
        MiniDoc::page("freenet page", 0.0),
        peep("freenet peep", NOW),
        MiniDoc::page("cooking", 1.0),
        peep("old", NOW - 30 * DAY),
    ];
    // Many website pages: type:website spans tiers.
    docs.extend((0..700).map(|i| MiniDoc::page(&format!("filler{i}"), 0.0)));
    let ix = mini_build(&docs, 2, 128, NOW);
    let mut r = Reader::new(&ix);
    let ids_of = |r: &mut Reader, q: &str| {
        let q = r.query(q);
        ids(&r.complete(&q))
    };
    assert_eq!(ids_of(&mut r, "type:peep freenet "), [1]);
    assert_eq!(ids_of(&mut r, "freenet -type:peep "), [0]);
    assert_eq!(ids_of(&mut r, "type:freebird freenet "), [1]);
    assert_eq!(ids_of(&mut r, "type:peep"), [1, 3], "newest first");
    let web = ids_of(&mut r, "type:website");
    assert_eq!(web.len(), 702);
    assert_eq!(web[0], 2, "PageRank first");
    assert!(ids_of(&mut r, "type:room").is_empty());
    assert!(ids_of(&mut r, "type:website -type:page").is_empty());
    // Type listings page exactly too.
    let q = r.query("type:website");
    for p in [1, 2, 36] {
        let mut fresh = Reader::new(&ix);
        assert_eq!(
            page_ids(&fresh.exact(&q, p), p),
            web[(p - 1) * 20..(p * 20).min(702)]
        );
    }
}

#[test]
fn best_passage_is_chosen() {
    let text = format!(
        "{} intro. {} freenet search here. {} search search.",
        "a ".repeat(120),
        "b ".repeat(120),
        "c ".repeat(120)
    );
    let ix = mini_build(&[MiniDoc::page(&text, 0.0)], 1, 1, NOW);
    let mut r = Reader::new(&ix);
    let p = |r: &mut Reader, q: &str| {
        let q = r.query(q);
        r.first(&q, 1).hits[0].passage
    };
    assert_eq!(p(&mut r, "freenet "), 1);
    assert_eq!(p(&mut r, "search "), 2);
    // Both: the passage the most (idf-weighted) matches point at; ties: the first.
    assert_eq!(p(&mut r, "freenet search "), 1);
    assert_eq!(p(&mut r, "intro search "), 0);
}

#[test]
fn missing_heads_are_errors() {
    let ix = mini_build(&pages(&["freenet"]), 2, 1, NOW);
    let q = Query::new(vec![("freenet".into(), 1.0)], Default::default());
    let err = rank(&ix.manifest, &q, &HashMap::new(), &HashMap::new(), NOW, 1).unwrap_err();
    assert!(matches!(err, RankError::Missing(_, ChunkKind::Head)));
}

#[test]
fn paging() {
    assert_eq!(page_count(0), 1);
    assert_eq!(page_count(21), 2);
    assert_eq!(page_range(45, 0), (0..20, 1));
    assert_eq!(page_range(45, 9), (40..45, 3));
}

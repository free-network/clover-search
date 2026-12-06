//! How a bucket's terms are laid out in its head and tier chunks (DESIGN §5, §12). Used
//! by the builder (and by tests that publish small indexes).
//!
//! Each term's postings are ordered by a doc-local impact, [`impact`]: BM25's
//! saturation at a fixed reference length ([`crate::proxy`]) times `(1 + α·pagerank)`
//! times the freshness at build time (type terms: the last two only), ties by doc id.
//! The first [`TIER_A`] are tier A, in the head chunk with their docs' titles and
//! teasers; postings up to [`TIER_B_END`] are tier B, the rest tier C. The bucket's tier
//! chunks hold every term's tier B, then every term's tier C, cut every
//! [`TIER_CHUNK_POSTINGS`] postings; a term's postings in one tier chunk are one
//! [`Piece`] with its [`Bound`].

use std::collections::BTreeMap;

use crate::format::{
    Bound, Display, DocInputs, HeadChunk, Piece, Posting, Postings, TermEntry, TierChunk, Weights,
    dequantize_quality, freshness, proxy,
};
use crate::types::TYPE_TERM_PREFIX;

/// Postings per term in its head chunk (tier A, with titles and teasers): enough for the
/// first page and a margin for its order to be exact.
pub const TIER_A: usize = 32;
/// Tier B holds a term's postings from [`TIER_A`] up to this rank.
pub const TIER_B_END: usize = 512;
/// Postings per tier chunk.
pub const TIER_CHUNK_POSTINGS: usize = 32768;

/// The doc-local impact postings are tiered by.
pub fn impact(term: &str, p: &Posting, d: &DocInputs, built_at: u64, w: &Weights) -> f32 {
    let quality =
        (1.0 + w.alpha * dequantize_quality(d.quality)) * freshness(d.kind, d.ts, built_at, w);
    if term.starts_with(TYPE_TERM_PREFIX) {
        quality
    } else {
        proxy(p.tf, d.dl) * quality
    }
}

/// Lay out one bucket: `terms` with all their postings, every doc's inputs and display.
/// Returns the head chunk and the tier chunks (the head's pieces index them).
pub fn layout_bucket(
    terms: Vec<(String, Vec<Posting>)>,
    inputs: &dyn Fn(u32) -> DocInputs,
    display: &dyn Fn(u32) -> Display,
    built_at: u64,
    w: &Weights,
) -> (HeadChunk, Vec<TierChunk>) {
    let mut head = HeadChunk::default();
    // (term, segment) in stream order: every tier B, then every tier C.
    let mut tier_b: Vec<(String, Vec<Posting>)> = vec![];
    let mut tier_c: Vec<(String, Vec<Posting>)> = vec![];
    let mut terms = terms;
    terms.sort_by(|a, b| a.0.cmp(&b.0));
    for (term, mut postings) in terms {
        let keyed: Vec<(f32, Posting)> = postings
            .drain(..)
            .map(|p| (impact(&term, &p, &inputs(p.doc), built_at, w), p))
            .collect();
        let mut keyed = keyed;
        keyed.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.doc.cmp(&b.1.doc)));
        let ordered: Vec<Posting> = keyed.into_iter().map(|(_, p)| p).collect();
        let df = u32::try_from(ordered.len()).expect("doc ids are u32");
        let a_end = ordered.len().min(TIER_A);
        let b_end = ordered.len().min(TIER_B_END);
        for p in &ordered[..a_end] {
            head.docs.insert(p.doc, inputs(p.doc));
            head.display.insert(p.doc, display(p.doc));
        }
        if b_end > a_end {
            tier_b.push((term.clone(), ordered[a_end..b_end].to_vec()));
        }
        if ordered.len() > b_end {
            tier_c.push((term.clone(), ordered[b_end..].to_vec()));
        }
        head.terms.insert(
            term,
            TermEntry {
                df,
                top: Postings::new(ordered[..a_end].to_vec()),
                pieces: vec![],
            },
        );
    }
    // Cut the stream into tier chunks; a term's postings within one chunk are one piece.
    let mut chunks: Vec<BTreeMap<String, Vec<Posting>>> = vec![];
    let mut room = 0;
    for (term, seg) in tier_b.into_iter().chain(tier_c) {
        let mut rest = &seg[..];
        while !rest.is_empty() {
            if room == 0 {
                chunks.push(BTreeMap::new());
                room = TIER_CHUNK_POSTINGS;
            }
            let n = rest.len().min(room);
            chunks
                .last_mut()
                .expect("pushed above")
                .entry(term.clone())
                .or_default()
                .extend_from_slice(&rest[..n]);
            rest = &rest[n..];
            room -= n;
        }
    }
    let mut tiers = Vec::with_capacity(chunks.len());
    for (i, chunk) in chunks.into_iter().enumerate() {
        let mut tc = TierChunk::default();
        for (term, postings) in chunk {
            let docs: Vec<DocInputs> = postings.iter().map(|p| inputs(p.doc)).collect();
            for (p, d) in postings.iter().zip(&docs) {
                tc.docs.insert(p.doc, *d);
            }
            let impacts: Vec<f32> = postings
                .iter()
                .zip(&docs)
                .map(|(p, d)| impact(&term, p, d, built_at, w))
                .collect();
            let bound = Bound::of(
                postings
                    .iter()
                    .zip(&docs)
                    .zip(&impacts)
                    .map(|((p, d), i)| (p, d, *i)),
            );
            head.terms
                .get_mut(&term)
                .expect("tier terms come from the head")
                .pieces
                .push(Piece {
                    tier: u16::try_from(i).expect("a bucket has fewer than 65536 tier chunks"),
                    count: postings.len() as u32,
                    bound,
                });
            tc.terms.insert(term, Postings::new(postings));
        }
        tiers.push(tc);
    }
    (head, tiers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::DocKind;

    #[test]
    fn tiers_hold_every_posting_once_in_impact_order() {
        let inputs = |doc: u32| DocInputs {
            dl: 10 + doc % 50,
            quality: (doc * 4 % 256) as u8,
            kind: DocKind::Page,
            app: None,
            ts: None,
            nsfw: false,
            media: None,
        };
        let display = |doc: u32| Display {
            link: format!("freenet:x/{doc}"),
            title: format!("t{doc}"),
            teaser: String::new(),
            llm_title: None,
        };
        let big: Vec<Posting> = (0..(TIER_CHUNK_POSTINGS as u32 + 1000))
            .map(|doc| Posting {
                doc,
                passage: 0,
                tf: 1 + (doc % 5) as u16,
            })
            .collect();
        let small: Vec<Posting> = (0..40)
            .map(|doc| Posting {
                doc,
                passage: 1,
                tf: 1,
            })
            .collect();
        let tiny = vec![Posting {
            doc: 7,
            passage: 0,
            tf: 3,
        }];
        let (head, tiers) = layout_bucket(
            vec![
                ("big".into(), big.clone()),
                ("small".into(), small),
                ("tiny".into(), tiny),
            ],
            &inputs,
            &display,
            0,
            &Weights::default(),
        );
        let e = &head.terms["big"];
        assert_eq!(e.df as usize, big.len());
        assert_eq!(e.top.len(), TIER_A);
        // Every posting once: tier A plus the pieces.
        let mut all: Vec<u32> = e.top.as_slice().iter().map(|p| p.doc).collect();
        for piece in &e.pieces {
            let p = &tiers[usize::from(piece.tier)].terms["big"];
            assert_eq!(p.len(), piece.count as usize);
            all.extend(p.as_slice().iter().map(|p| p.doc));
        }
        all.sort();
        assert_eq!(all, (0..big.len() as u32).collect::<Vec<_>>());
        // Tier A holds the best by impact, ahead of every later piece's bound.
        let w = Weights::default();
        let worst_a = e
            .top
            .as_slice()
            .iter()
            .map(|p| impact("big", p, &inputs(p.doc), 0, &w))
            .fold(f32::MAX, f32::min);
        for p in tiers.iter().flat_map(|t| t.terms["big"].as_slice()) {
            assert!(impact("big", p, &inputs(p.doc), 0, &w) <= worst_a);
        }
        assert_eq!(
            e.pieces.len(),
            2,
            "B and early C in chunk 0, the rest in chunk 1"
        );
        assert_eq!(head.terms["small"].pieces.len(), 1);
        assert_eq!(head.terms["small"].pieces[0].count, 8);
        assert!(head.terms["tiny"].pieces.is_empty());
        assert_eq!(head.display[&7].title, "t7");
        assert!(
            tiers
                .iter()
                .all(|t| t.terms.values().map(|p| p.len()).sum::<usize>() <= TIER_CHUNK_POSTINGS)
        );
    }
}

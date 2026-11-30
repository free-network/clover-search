//! Searching several publishers' indexes at once and merging the results
//! (DESIGN §6 "Several indexes").
//!
//! Each publisher's index runs the whole [`Engine`] pipeline on its own, in
//! parallel. Indexes are independent, so one that fails is reported next to
//! the results of the others instead of failing the search.
//!
//! **Paging.** Every index ranks every doc matching the query; the merged
//! list is then cut into pages of [`RESULTS`], and the total is the merged
//! count. With one index (or only one answering) nothing is merged, so only
//! the requested page's doc shards are fetched. With several, deduplicating
//! by link needs every hit's link, so the doc shards of all hits of every
//! index are fetched (once per session: they are cached).
//!
//! **Merge rule.** BM25 scores of different indexes are not comparable (their
//! `N`, `avgdl` and weights differ), so each index's scores are divided by
//! that index's top score: every index's best hit scores 1. Results of
//! *different* indexes are then deduplicated by link (the resolved target, so
//! `freenet:X` and `freenet://X/` are one; plus the title when an index has
//! several docs with that link, as the link alone doesn't name a doc then), keeping the best
//! normalized score and the metadata of the index that gave it, and recording
//! every index that found it. Hits of one index are never merged: they are
//! distinct docs, even when they share a link (every record of an app without
//! source links to the app's site root). Order: normalized score, then the number of indexes that found
//! the link, then the rank within the index that gave the score, then
//! trust-list order.
//!
//! **Types.** Each index filters `type:` with its own manifest's app table;
//! an index lacking a type just finds nothing for it. A type is reported as
//! unknown only when no index that answered knows it.

use std::cell::RefCell;
use std::collections::HashMap;

use clover_index::{DocMeta, known_types, page_count, page_range};
use futures::future::join_all;

use crate::engine::{Engine, Fetch, Hit, Outcome, Ranked, SearchError, Stage};
use crate::link;
use crate::trust::Publisher;

#[derive(Debug, Clone, PartialEq)]
pub struct IndexResult {
    pub publisher: Publisher,
    pub result: Result<Outcome, SearchError>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergedHit {
    /// The link the hit was deduplicated by.
    pub key: String,
    pub meta: DocMeta,
    /// Normalized score, in `[0, 1]`.
    pub score: f32,
    /// Positions in the trust list of the indexes that found it, ascending.
    pub found_by: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Search {
    /// The hits of the page shown.
    pub hits: Vec<MergedHit>,
    /// Every merged hit (all pages).
    pub total: usize,
    /// The page shown (the requested one, clamped to the last), 1-based.
    pub page: usize,
    /// Number of pages (at least 1).
    pub pages: usize,
    /// One per trust-list entry, in its order.
    pub indexes: Vec<IndexResult>,
}

impl Search {
    /// The errors, if every index failed.
    pub fn all_failed(&self) -> Option<Vec<(&Publisher, &SearchError)>> {
        self.indexes
            .iter()
            .map(|i| i.result.as_ref().err().map(|e| (&i.publisher, e)))
            .collect()
    }

    /// The query's `type:` values that no index that answered knows (empty if
    /// one does, or none answered), and every type those indexes know, in
    /// trust-list order without repeats: for the "unknown type" notice.
    pub fn unknown_types(&self) -> (Vec<String>, Vec<String>) {
        let answered: Vec<&Outcome> = self
            .indexes
            .iter()
            .filter_map(|i| i.result.as_ref().ok())
            .collect();
        let mut unknown: Vec<String> = match answered.first() {
            Some(o) => o.unknown_types.clone(),
            None => return (vec![], vec![]),
        };
        unknown.retain(|t| answered.iter().all(|o| o.unknown_types.contains(t)));
        let mut known: Vec<String> = vec![];
        for o in &answered {
            for t in known_types(&o.manifest) {
                if !known.contains(&t) {
                    known.push(t);
                }
            }
        }
        (unknown, known)
    }
}

/// Search every index in parallel and show page `page` (1-based, clamped to
/// the last) of the merged results. `progress(i, stage)` reports index `i`'s
/// round trips as [`Engine::search`] does.
pub async fn search_all<F: Fetch>(
    indexes: &[(Publisher, &Engine<F>)],
    query: &str,
    now_ms: u64,
    page: usize,
    progress: impl FnMut(usize, Stage),
) -> Search {
    let progress = RefCell::new(progress);
    let progress = &progress;
    let ranked: Vec<Result<Ranked, SearchError>> = join_all(indexes.iter().enumerate().map(
        |(i, (_, engine))| async move {
            engine
                .rank(query, now_ms, |s| (progress.borrow_mut())(i, s))
                .await
        },
    ))
    .await;
    // With one answering index nothing is merged: fetch the page's docs only.
    // With several, merging by link needs the links of all their hits.
    let single = ranked.iter().filter(|r| r.is_ok()).count() <= 1;
    let results: Vec<Result<Outcome, SearchError>> = join_all(
        indexes
            .iter()
            .zip(&ranked)
            .enumerate()
            .map(|(i, ((_, engine), r))| async move {
                let r = r.as_ref().map_err(Clone::clone)?;
                let range = if single {
                    page_range(r.hits.len(), page).0
                } else {
                    0..r.hits.len()
                };
                let (hits, stale) = engine
                    .docs(&r.manifest, &r.hits[range], |s| {
                        (progress.borrow_mut())(i, s)
                    })
                    .await?;
                Ok(Outcome {
                    hits,
                    total: r.hits.len(),
                    stale: r.stale || stale,
                    manifest: r.manifest.clone(),
                    unknown_types: r.unknown_types.clone(),
                })
            }),
    )
    .await;
    // Scores are normalized by each index's best hit over all pages.
    let per_index: Vec<(&[Hit], f32)> = results
        .iter()
        .zip(&ranked)
        .map(|(o, r)| match (o, r) {
            (Ok(o), Ok(r)) => (&o.hits[..], r.hits.first().map_or(0.0, |h| h.1)),
            _ => (&[][..], 0.0),
        })
        .collect();
    let merged = merge(&per_index);
    let (hits, total, page) = if single {
        let total = results.iter().flatten().map(|o| o.total).sum();
        (merged, total, page_range(total, page).1)
    } else {
        let total = merged.len();
        let (range, page) = page_range(total, page);
        (merged[range].to_vec(), total, page)
    };
    let indexes = indexes
        .iter()
        .zip(results)
        .map(|((publisher, _), result)| IndexResult {
            publisher: publisher.clone(),
            result,
        })
        .collect();
    Search {
        hits,
        total,
        page,
        pages: page_count(total),
        indexes,
    }
}

/// The merge rule of this module's docs, over each index's hits in trust-list
/// order (a failed index passes none) with that index's top score (of all its
/// hits, which may be more than those passed). Returns every merged hit.
pub fn merge(per_index: &[(&[Hit], f32)]) -> Vec<MergedHit> {
    struct Entry {
        hit: MergedHit,
        rank: usize,
    }
    let mut entries: Vec<Entry> = vec![];
    let mut by_key: HashMap<String, usize> = HashMap::new();
    // Links some index uses for several docs (every record of an app without
    // source links to the app's root) don't name a doc: the title joins the key,
    // in every index, so the same record still matches across indexes.
    let mut shared = std::collections::HashSet::new();
    for (hits, _) in per_index {
        let mut seen = std::collections::HashSet::new();
        for h in hits.iter() {
            let link = link_key(&h.meta.link);
            if !seen.insert(link.clone()) {
                shared.insert(link);
            }
        }
    }
    for (i, &(hits, top)) in per_index.iter().enumerate() {
        for (rank, h) in hits.iter().enumerate() {
            let score = if top > 0.0 && top.is_finite() {
                h.score / top
            } else {
                0.0
            };
            let link = link_key(&h.meta.link);
            let key = if shared.contains(&link) {
                format!("{link}\n{}", h.meta.title)
            } else {
                link
            };
            match by_key
                .get(&key)
                .filter(|&&e| !entries[e].hit.found_by.contains(&i))
            {
                Some(&e) => {
                    let e = &mut entries[e];
                    if !e.hit.found_by.contains(&i) {
                        e.hit.found_by.push(i);
                    }
                    if score > e.hit.score {
                        e.hit.score = score;
                        e.hit.meta = h.meta.clone();
                        e.rank = rank;
                    }
                }
                None => {
                    // A second hit of the same index with this key keeps its own entry
                    // (and a unique key for rendering); the key map points at the latest.
                    let unique = if by_key.contains_key(&key) {
                        format!("{key}\n{i}:{rank}")
                    } else {
                        key.clone()
                    };
                    by_key.insert(key, entries.len());
                    let hit = MergedHit {
                        key: unique,
                        meta: h.meta.clone(),
                        score,
                        found_by: vec![i],
                    };
                    entries.push(Entry { hit, rank });
                }
            }
        }
    }
    // Stable: equal entries keep trust-list order.
    entries.sort_by(|a, b| {
        b.hit
            .score
            .total_cmp(&a.hit.score)
            .then(b.hit.found_by.len().cmp(&a.hit.found_by.len()))
            .then(a.rank.cmp(&b.rank))
    });
    entries.into_iter().map(|e| e.hit).collect()
}

/// What two links must share to be one result: the URL the browser opens,
/// or the link itself if it doesn't resolve.
fn link_key(l: &str) -> String {
    match link::resolve(l) {
        Ok(t) => t.href().to_owned(),
        Err(_) => l.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use clover_index::DocKind;

    use super::*;

    const A: &str = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";
    const B: &str = "CaK7kGohya2cLhoXQTLgBsrjDVLZKszD6ktexjRSaXCf";

    fn hit(link: &str, title: &str, score: f32) -> Hit {
        Hit {
            doc_id: 0,
            score,
            meta: DocMeta {
                link: link.into(),
                title: title.into(),
                snippet: String::new(),
                kind: DocKind::Page,
                ts: None,
                author: None,
                source: None,
                aliases: vec![],
            },
        }
    }

    /// [`merge`] with each list's own best score as its index's top.
    fn mrg(lists: &[&[Hit]]) -> Vec<MergedHit> {
        let with_top: Vec<(&[Hit], f32)> = lists
            .iter()
            .map(|l| (*l, l.iter().map(|h| h.score).fold(0.0f32, f32::max)))
            .collect();
        merge(&with_top)
    }

    /// Paging applies to the merged list: the total is the merged count, and
    /// the pages together hold every merged hit once, in the merged order.
    #[test]
    fn pages_of_the_merged_list() {
        use futures::executor::block_on;

        use crate::engine::tests::{CODE, NOW, publish, sk};

        // 30 docs in one index, 25 in the other; 10 are the same doc (same
        // title and the shared test link) in both.
        let titles = |from: usize, to: usize| -> Vec<String> {
            (from..to).map(|i| format!("freenet doc{i}")).collect()
        };
        let a_titles = titles(0, 30);
        let b_titles = titles(20, 45);
        let a_docs: Vec<(&str, f32)> = a_titles.iter().map(|t| (t.as_str(), 0.0)).collect();
        let b_docs: Vec<(&str, f32)> = b_titles.iter().map(|t| (t.as_str(), 0.0)).collect();
        let a = publish(&a_docs, 1);
        let b = publish(&b_docs, 1);
        let e_a = Engine::new(&a, sk().verifying_key(), CODE);
        let e_b = Engine::new(&b, sk().verifying_key(), CODE);
        let p = |n: u8| Publisher {
            vk: [n; 32],
            label: None,
        };
        let both = [(p(0), &e_a), (p(1), &e_b)];
        let page = |n: usize| block_on(search_all(&both, "freenet", NOW, n, |_, _| {}));
        let first = page(1);
        assert_eq!((first.total, first.page, first.pages), (45, 1, 3));
        let mut seen = vec![];
        for n in 1..=3 {
            let s = page(n);
            assert_eq!((s.total, s.page), (45, n));
            assert_eq!(s.hits.len(), if n == 3 { 5 } else { 20 });
            seen.extend(s.hits.iter().map(|h| h.meta.title.clone()));
        }
        let mut sorted = seen.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 45, "every doc once: {seen:?}");
        // The shared docs were found by both indexes and merged.
        let all = merge(&[]);
        assert!(all.is_empty());
        assert!(
            (1..=3)
                .flat_map(|n| page(n).hits)
                .filter(|h| h.found_by == [0, 1])
                .count()
                == 10
        );
        assert_eq!(page(7).page, 3, "past the end: the last page");

        // One index: its own total, and only the page's doc shards are fetched.
        let one = [(p(0), &e_a)];
        let s = block_on(search_all(&one, "freenet", NOW, 2, |_, _| {}));
        assert_eq!((s.total, s.page, s.pages, s.hits.len()), (30, 2, 2, 10));
        let o = s.indexes[0].result.as_ref().unwrap();
        assert_eq!((o.total, o.hits.len()), (30, 10));
    }

    fn view(m: &[MergedHit]) -> Vec<(&str, f32, Vec<usize>)> {
        m.iter()
            .map(|h| (h.meta.title.as_str(), h.score, h.found_by.clone()))
            .collect()
    }

    #[test]
    fn hits_of_one_index_sharing_a_link_stay_separate() {
        // Records of an app without source all link to the app's site root.
        let root = format!("freenet:{A}/");
        let one = [
            hit(&root, "Post one", 3.0),
            hit(&root, "Post two", 2.0),
            hit(&root, "Post two", 1.0),
        ];
        let merged = mrg(&[&one]);
        assert_eq!(merged.len(), 3);
        let keys: std::collections::HashSet<_> = merged.iter().map(|m| m.key.clone()).collect();
        assert_eq!(keys.len(), 3, "render keys stay unique");
        // The same page in two indexes is still one result.
        let other = [hit(&root, "Post one", 1.0)];
        let merged = mrg(&[&one, &other]);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].found_by, vec![0, 1]);
    }

    #[test]
    fn one_index_keeps_its_order() {
        let a = [
            hit("https://a", "a", 8.0),
            hit("https://b", "b", 4.0),
            hit("https://c", "c", 4.0),
        ];
        let m = mrg(&[&a]);
        assert_eq!(
            view(&m),
            [
                ("a", 1.0, vec![0]),
                ("b", 0.5, vec![0]),
                ("c", 0.5, vec![0])
            ]
        );
    }

    #[test]
    fn scores_are_normalized_per_index() {
        // Index 1 scores on a ten times larger scale; its second hit (0.8 of
        // its best) still beats index 0's second (0.5).
        let i0 = [hit("https://a", "a", 2.0), hit("https://b", "b", 1.0)];
        let i1 = [hit("https://x", "x", 20.0), hit("https://y", "y", 16.0)];
        let m = mrg(&[&i0, &i1]);
        assert_eq!(
            view(&m),
            [
                ("a", 1.0, vec![0]),
                ("x", 1.0, vec![1]),
                ("y", 0.8, vec![1]),
                ("b", 0.5, vec![0])
            ]
        );
    }

    #[test]
    fn same_link_is_one_result_with_every_index() {
        let i0 = [
            hit("https://top", "top", 10.0),
            hit(&format!("freenet:{A}"), "a from 0", 5.0),
        ];
        let i1 = [
            hit(&format!("freenet://{A}/"), "a from 1", 9.0),
            hit("https://z", "z", 3.0),
        ];
        let i2 = [hit(&format!("/v1/contract/web/{A}/"), "a from 2", 1.0)];
        let m = mrg(&[&i0, &i1, &i2]);
        // "a" is index 1's best (1.0, its metadata), found by all three, so it
        // ranks above index 0's best, found by one.
        assert_eq!(
            view(&m),
            [
                ("a from 1", 1.0, vec![0, 1, 2]),
                ("top", 1.0, vec![0]),
                ("z", 1.0 / 3.0, vec![1]),
            ]
        );
        assert_eq!(m[0].key, format!("/v1/contract/web/{A}/"));
    }

    #[test]
    fn a_failing_index_does_not_fail_the_others() {
        use ed25519_dalek::SigningKey;
        use futures::executor::block_on;

        use crate::engine::tests::{CODE, NOW, publish, sk};

        let good = publish(&[("freenet search", 0.0), ("freenet node", 1.0)], 1);
        let other = publish(&[("freenet blog", 0.0)], 7);
        let e_good = Engine::new(&good, sk().verifying_key(), CODE);
        let e_other = Engine::new(&other, sk().verifying_key(), CODE);
        // Nothing is published under this key: its manifest GET fails.
        let stranger = SigningKey::from_bytes(&[5; 32]).verifying_key();
        let e_broken = Engine::new(&good, stranger, CODE);
        let p = |n: u8, label: &str| Publisher {
            vk: [n; 32],
            label: Some(label.into()),
        };
        let indexes = [
            (p(0, "good"), &e_good),
            (p(1, "broken"), &e_broken),
            (p(2, "other"), &e_other),
        ];

        let mut seen = vec![];
        let s = block_on(search_all(&indexes, "freenet", NOW, 1, |i, st| {
            seen.push((i, st))
        }));
        assert!(seen.contains(&(0, Stage::Manifest)) && seen.contains(&(1, Stage::Manifest)));
        assert!(seen.contains(&(2, Stage::Terms(1))));
        assert!(s.all_failed().is_none());
        assert_eq!(s.indexes.len(), 3);
        assert_eq!(s.indexes[1].publisher.name(), "broken");
        assert!(matches!(
            s.indexes[1].result,
            Err(SearchError::Fetch { .. })
        ));
        assert_eq!(s.indexes[2].result.as_ref().unwrap().manifest.generation, 7);
        // Every test doc links to the same page, but they are different docs (the
        // title tells them apart): two from the good index, one from the other.
        assert_eq!(s.hits.len(), 3);
        let mut found: Vec<_> = s.hits.iter().map(|h| h.found_by.clone()).collect();
        found.sort();
        assert_eq!(found, [vec![0], vec![0], vec![2]]);
        assert_eq!(s.hits[0].score, 1.0);

        let all_broken = [(p(1, "broken"), &e_broken)];
        let s = block_on(search_all(&all_broken, "freenet", NOW, 1, |_, _| {}));
        let errors = s.all_failed().unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0.name(), "broken");
        assert!(s.hits.is_empty());
    }

    #[test]
    fn each_index_expands_the_last_word_with_its_own_prefixes() {
        use futures::executor::block_on;

        use crate::engine::tests::{CODE, NOW, publish, sk};

        // Neither index has the term "fre"; each completes it differently and
        // neither has the other's completion.
        let a = publish(&[("freedom fighters", 0.0), ("cooking", 0.0)], 1);
        let b = publish(&[("freenet node", 0.0), ("baking", 0.0)], 2);
        let e_a = Engine::new(&a, sk().verifying_key(), CODE);
        let e_b = Engine::new(&b, sk().verifying_key(), CODE);
        let p = |n: u8, label: &str| Publisher {
            vk: [n; 32],
            label: Some(label.into()),
        };
        let indexes = [(p(0, "a"), &e_a), (p(1, "b"), &e_b)];

        let mut seen = vec![];
        let s = block_on(search_all(&indexes, "fre", NOW, 1, |i, st| {
            seen.push((i, st))
        }));
        assert!(seen.contains(&(0, Stage::Prefix)) && seen.contains(&(1, Stage::Prefix)));
        let titles = |i: usize| -> Vec<String> {
            let o = s.indexes[i].result.as_ref().unwrap();
            o.hits.iter().map(|h| h.meta.title.clone()).collect()
        };
        assert_eq!(titles(0), ["freedom fighters"]);
        assert_eq!(titles(1), ["freenet node"]);
        // Both docs link to the same page: one merged result, found by both,
        // with index 0's metadata (equal scores, earlier in the list).
        assert_eq!(view(&s.hits), [("freedom fighters", 1.0, vec![0, 1])]);

        // A finished word (trailing space) is not expanded in either index.
        let s = block_on(search_all(&indexes, "fre ", NOW, 1, |_, _| {}));
        assert!(s.all_failed().is_none());
        assert!(s.hits.is_empty());
    }

    #[test]
    fn failed_and_degenerate_indexes() {
        let i0 = [hit(&format!("freenet:{B}"), "b", 3.0)];
        let zero = [hit("https://z", "z", 0.0)];
        let m = mrg(&[&[], &i0, &zero]);
        assert_eq!(view(&m), [("b", 1.0, vec![1]), ("z", 0.0, vec![2])]);
        assert!(mrg(&[]).is_empty());
        // An unresolvable link is still a result, deduplicated by its text.
        let bad = [hit("gopher://x", "g", 1.0)];
        let m = mrg(&[&bad, &bad]);
        assert_eq!(view(&m), [("g", 1.0, vec![0, 1])]);
    }

    #[test]
    fn unknown_types_only_when_no_index_knows_them() {
        use futures::executor::block_on;

        use crate::engine::tests::{CODE, NOW, manifest_of, publish, sk};

        let mut a = publish(&[("freenet search", 0.0)], 1);
        let mut m = manifest_of(&a);
        m.apps.push("freefold".into());
        a.put(clover_index::MANIFEST_SHARD, &m);
        let b = publish(&[("freenet node", 0.0)], 2);
        let e_a = Engine::new(&a, sk().verifying_key(), CODE);
        let e_b = Engine::new(&b, sk().verifying_key(), CODE);
        let p = |n: u8, label: &str| Publisher {
            vk: [n; 32],
            label: Some(label.into()),
        };
        let indexes = [(p(0, "a"), &e_a), (p(1, "b"), &e_b)];

        let s = block_on(search_all(
            &indexes,
            "type:freefold type:nope freenet",
            NOW,
            1,
            |_, _| {},
        ));
        assert!(s.all_failed().is_none());
        let b_outcome = s.indexes[1].result.as_ref().unwrap();
        assert_eq!(b_outcome.unknown_types, ["freefold", "nope"]);
        let (unknown, known) = s.unknown_types();
        assert_eq!(unknown, ["nope"], "index a knows freefold");
        assert!(known.contains(&"freefold".to_string()) && known.contains(&"peep".to_string()));
        assert_eq!(known.iter().filter(|t| *t == "website").count(), 1);

        // The test docs are website pages: type:page and type:website find them,
        // type:peep finds nothing, in both indexes.
        let s = block_on(search_all(
            &indexes,
            "type:website freenet",
            NOW,
            1,
            |_, _| {},
        ));
        assert_eq!(s.hits[0].found_by, [0, 1]);
        let s = block_on(search_all(
            &indexes,
            "freenet -type:page",
            NOW,
            1,
            |_, _| {},
        ));
        assert!(s.hits.is_empty() && s.unknown_types().0.is_empty());
    }
}

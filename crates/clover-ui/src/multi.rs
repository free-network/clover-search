//! Searching several publishers' indexes at once and merging the results
//! (DESIGN §6 "Several indexes").
//!
//! Each publisher's index runs the whole [`Engine`] pipeline on its own, in
//! parallel. Indexes are independent, so one that fails is reported next to
//! the results of the others instead of failing the search.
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
//! trust-list order. The top [`RESULTS`] are kept.
//!
//! **Types.** Each index filters `type:` with its own manifest's app table;
//! an index lacking a type just finds nothing for it. A type is reported as
//! unknown only when no index that answered knows it.

use std::cell::RefCell;
use std::collections::HashMap;

use clover_index::{DocMeta, known_types};
use futures::future::join_all;

use crate::engine::{Engine, Fetch, Hit, Outcome, RESULTS, SearchError, Stage};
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
    pub hits: Vec<MergedHit>,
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

/// Search every index in parallel. `progress(i, stage)` reports index `i`'s
/// round trips as [`Engine::search`] does.
pub async fn search_all<F: Fetch>(
    indexes: &[(Publisher, &Engine<F>)],
    query: &str,
    now_ms: u64,
    progress: impl FnMut(usize, Stage),
) -> Search {
    let progress = RefCell::new(progress);
    let progress = &progress;
    let results = join_all(
        indexes
            .iter()
            .enumerate()
            .map(|(i, (_, engine))| async move {
                engine
                    .search(query, now_ms, |s| (progress.borrow_mut())(i, s))
                    .await
            }),
    )
    .await;
    let per_index: Vec<&[Hit]> = results
        .iter()
        .map(|r| r.as_ref().map_or(&[][..], |o| &o.hits[..]))
        .collect();
    let hits = merge(&per_index, RESULTS);
    let indexes = indexes
        .iter()
        .zip(results)
        .map(|((publisher, _), result)| IndexResult {
            publisher: publisher.clone(),
            result,
        })
        .collect();
    Search { hits, indexes }
}

/// The merge rule of this module's docs, over each index's hits in trust-list
/// order (a failed index passes none).
pub fn merge(per_index: &[&[Hit]], limit: usize) -> Vec<MergedHit> {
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
    for hits in per_index {
        let mut seen = std::collections::HashSet::new();
        for h in hits.iter() {
            let link = link_key(&h.meta.link);
            if !seen.insert(link.clone()) {
                shared.insert(link);
            }
        }
    }
    for (i, hits) in per_index.iter().enumerate() {
        let top = hits.iter().map(|h| h.score).fold(0.0f32, f32::max);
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
            match by_key.get(&key).filter(|&&e| !entries[e].hit.found_by.contains(&i)) {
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
    entries.into_iter().take(limit).map(|e| e.hit).collect()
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

    fn view(m: &[MergedHit]) -> Vec<(&str, f32, Vec<usize>)> {
        m.iter()
            .map(|h| (h.meta.title.as_str(), h.score, h.found_by.clone()))
            .collect()
    }

    #[test]
    fn hits_of_one_index_sharing_a_link_stay_separate() {
        // Records of an app without source all link to the app's site root.
        let root = format!("freenet:{A}/");
        let one = [hit(&root, "Post one", 3.0), hit(&root, "Post two", 2.0), hit(&root, "Post two", 1.0)];
        let merged = merge(&[&one], 10);
        assert_eq!(merged.len(), 3);
        let keys: std::collections::HashSet<_> = merged.iter().map(|m| m.key.clone()).collect();
        assert_eq!(keys.len(), 3, "render keys stay unique");
        // The same page in two indexes is still one result.
        let other = [hit(&root, "Post one", 1.0)];
        let merged = merge(&[&one, &other], 10);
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
        let m = merge(&[&a], 20);
        assert_eq!(
            view(&m),
            [
                ("a", 1.0, vec![0]),
                ("b", 0.5, vec![0]),
                ("c", 0.5, vec![0])
            ]
        );
        assert_eq!(merge(&[&a], 2).len(), 2);
    }

    #[test]
    fn scores_are_normalized_per_index() {
        // Index 1 scores on a ten times larger scale; its second hit (0.8 of
        // its best) still beats index 0's second (0.5).
        let i0 = [hit("https://a", "a", 2.0), hit("https://b", "b", 1.0)];
        let i1 = [hit("https://x", "x", 20.0), hit("https://y", "y", 16.0)];
        let m = merge(&[&i0, &i1], 20);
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
        let m = merge(&[&i0, &i1, &i2], 20);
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
        let s = block_on(search_all(&indexes, "freenet", NOW, |i, st| {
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
        let s = block_on(search_all(&all_broken, "freenet", NOW, |_, _| {}));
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
        let s = block_on(search_all(&indexes, "fre", NOW, |i, st| seen.push((i, st))));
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
        let s = block_on(search_all(&indexes, "fre ", NOW, |_, _| {}));
        assert!(s.all_failed().is_none());
        assert!(s.hits.is_empty());
    }

    #[test]
    fn failed_and_degenerate_indexes() {
        let i0 = [hit(&format!("freenet:{B}"), "b", 3.0)];
        let zero = [hit("https://z", "z", 0.0)];
        let m = merge(&[&[], &i0, &zero], 20);
        assert_eq!(view(&m), [("b", 1.0, vec![1]), ("z", 0.0, vec![2])]);
        assert!(merge(&[], 20).is_empty());
        // An unresolvable link is still a result, deduplicated by its text.
        let bad = [hit("gopher://x", "g", 1.0)];
        let m = merge(&[&bad, &bad], 20);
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
        let s = block_on(search_all(&indexes, "type:website freenet", NOW, |_, _| {}));
        assert_eq!(s.hits[0].found_by, [0, 1]);
        let s = block_on(search_all(&indexes, "freenet -type:page", NOW, |_, _| {}));
        assert!(s.hits.is_empty() && s.unknown_types().0.is_empty());
    }
}

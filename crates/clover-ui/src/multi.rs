//! Searching several publishers' indexes at once and merging the results
//! (DESIGN §6 "Several indexes").
//!
//! Each publisher's index runs the whole [`Engine`] pipeline on its own, in
//! parallel. Indexes are independent, so one that fails is reported next to
//! the results of the others instead of failing the search.
//!
//! **Paging.** With one index (or only one answering) nothing is merged: it
//! ranks as far as the [`Mode`] asks (tier A only, or until the page's order
//! is exact) and only the requested page's passage blocks are fetched. With
//! several, deduplicating by link needs every hit's link, so every index reads
//! all its tiers ([`Mode::Complete`]) and the passage blocks of all its hits
//! (once per session: they are cached), and the merged list is cut into pages
//! of [`RESULTS`]; the total is the merged count.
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
//! source links to the app's site root), except pages with the same link and title:
//! the clicked states of one rendered view (DESIGN §13) are one result, the
//! best-ranked. Order: normalized score, then the number of indexes that found
//! the link, then the rank within the index that gave the score, then
//! trust-list order.
//!
//! **Types.** Each index filters `type:` with its own manifest's app table;
//! an index lacking a type just finds nothing for it. A type is reported as
//! unknown only when no index that answered knows it.

use std::cell::RefCell;
use std::collections::HashMap;

use clover_index::{GraphNode, LinkGraph, TopSites, known_types, page_count, page_range};
use futures::future::join_all;

use crate::engine::{Engine, Fetch, Hit, Mode, Outcome, Ranked, SearchError, Stage};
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
    /// The row of the index that gave the score.
    pub hit: Hit,
    /// Normalized score, in `[0, 1]`.
    pub score: f32,
    /// Positions in the trust list of the indexes that found it, ascending.
    pub found_by: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Search {
    /// The hits of the page shown.
    pub hits: Vec<MergedHit>,
    /// Every merged hit (all pages); an upper bound unless `total_exact`.
    pub total: usize,
    pub total_exact: bool,
    /// The page's order is not proven exact yet.
    pub approximate: bool,
    /// The words to highlight in passages.
    pub words: Vec<String>,
    /// The unfinished last word and the most completions of it any index left out
    /// (for "Show all words starting with …").
    pub prefix: Option<String>,
    pub more_completions: usize,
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

/// One index's top sites list (the `#top` page). Each index's list is shown on its
/// own, under the index's name when there are several: the lists rank by each
/// index's own link graph, so they are not merged.
#[derive(Debug, Clone, PartialEq)]
pub struct TopList {
    pub publisher: Publisher,
    /// `Ok(None)`: the index was built before top sites existed.
    pub result: Result<Option<TopSites>, SearchError>,
}

/// Every index's top sites list, fetched in parallel, in trust-list order.
/// `progress(i, stage)` reports index `i`'s round trips.
pub async fn top_sites_all<F: Fetch>(
    indexes: &[(Publisher, &Engine<F>)],
    progress: impl FnMut(usize, Stage),
) -> Vec<TopList> {
    let progress = RefCell::new(progress);
    let progress = &progress;
    join_all(
        indexes
            .iter()
            .enumerate()
            .map(|(i, (publisher, engine))| async move {
                TopList {
                    publisher: publisher.clone(),
                    result: engine.top_sites(|s| (progress.borrow_mut())(i, s)).await,
                }
            }),
    )
    .await
}

/// The link graphs of every index, fetched in parallel and merged (DESIGN §6 "Link
/// graph"): one node per contract (the first index's title and kind, the highest rank),
/// every link any index has. `Ok(None)` when no index has a graph; an index that fails
/// is left out unless all fail.
pub async fn graph_all<F: Fetch>(
    indexes: &[(Publisher, &Engine<F>)],
    progress: impl FnMut(usize, Stage),
) -> Result<Option<LinkGraph>, SearchError> {
    let progress = RefCell::new(progress);
    let progress = &progress;
    let results = join_all(
        indexes
            .iter()
            .enumerate()
            .map(|(i, (_, engine))| engine.graph(move |s| (progress.borrow_mut())(i, s))),
    )
    .await;
    let mut graphs = Vec::new();
    let mut error = None;
    for r in results {
        match r {
            Ok(Some(g)) => graphs.push(g),
            Ok(None) => {}
            Err(e) => error = Some(e),
        }
    }
    match (graphs.len(), error) {
        (0, Some(e)) => Err(e),
        (0, None) => Ok(None),
        (1, _) => Ok(Some((*graphs[0]).clone())),
        _ => Ok(Some(merge_graphs(graphs.iter().map(|g| &**g)))),
    }
}

/// Every index's author names, fetched in parallel (DESIGN §6 "Author names"): author key →
/// name, the first index in trust order naming an author wins. An index that fails (its
/// error is returned) or has none adds nothing: its authors show as keys.
pub async fn names_all<F: Fetch>(
    indexes: &[(Publisher, &Engine<F>)],
) -> (HashMap<String, String>, Vec<SearchError>) {
    let results = join_all(indexes.iter().map(|(_, engine)| engine.names())).await;
    let mut out = HashMap::new();
    let mut errors = Vec::new();
    for r in results {
        match r {
            Ok(Some(n)) => {
                for (k, v) in &n.names {
                    out.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            Ok(None) => {}
            Err(e) => errors.push(e),
        }
    }
    (out, errors)
}

fn merge_graphs<'a>(graphs: impl Iterator<Item = &'a LinkGraph>) -> LinkGraph {
    let mut nodes: std::collections::BTreeMap<String, GraphNode> = Default::default();
    let mut links = std::collections::BTreeSet::new();
    for g in graphs {
        for n in &g.nodes {
            nodes
                .entry(n.id.clone())
                .and_modify(|m| m.rank = m.rank.max(n.rank))
                .or_insert_with(|| n.clone());
        }
        for &(a, b) in &g.edges {
            links.insert((
                g.nodes[a as usize].id.clone(),
                g.nodes[b as usize].id.clone(),
            ));
        }
    }
    let index: HashMap<&str, u32> = nodes
        .keys()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i as u32))
        .collect();
    let edges = links
        .iter()
        .map(|(a, b)| (index[a.as_str()], index[b.as_str()]))
        .collect();
    LinkGraph {
        nodes: nodes.into_values().collect(),
        edges,
    }
}

/// Search every index in parallel and show page `page` (1-based, clamped to
/// the last) of the merged results. With one index it ranks as `mode` says and
/// fetches the page's passage blocks when `blocks` is set; with several every
/// index ranks completely and every hit's block is fetched. `progress(i, stage)`
/// reports index `i`'s round trips.
#[allow(clippy::too_many_arguments)]
pub async fn search_all<F: Fetch>(
    indexes: &[(Publisher, &Engine<F>)],
    query: &str,
    now_ms: u64,
    page: usize,
    mode: Mode,
    blocks: bool,
    all_words: bool,
    progress: impl FnMut(usize, Stage),
) -> Search {
    let (mode, blocks) = if indexes.len() > 1 {
        (Mode::Complete, true)
    } else {
        (mode, blocks)
    };
    let progress = RefCell::new(progress);
    let progress = &progress;
    let ranked: Vec<Result<Ranked, SearchError>> = join_all(indexes.iter().enumerate().map(
        |(i, (_, engine))| async move {
            engine
                .rank(query, now_ms, page, mode, all_words, |s| {
                    (progress.borrow_mut())(i, s)
                })
                .await
        },
    ))
    .await;
    // With one answering index nothing is merged: fetch the page's rows only.
    let single = ranked.iter().filter(|r| r.is_ok()).count() <= 1;
    let results: Vec<Result<Outcome, SearchError>> = join_all(
        indexes
            .iter()
            .zip(&ranked)
            .enumerate()
            .map(|(i, ((_, engine), r))| async move {
                let r = r.as_ref().map_err(Clone::clone)?;
                let range = if single {
                    let (range, _) = page_range(r.total, page);
                    range.start.min(r.hits.len())..range.end.min(r.hits.len())
                } else {
                    0..r.hits.len()
                };
                let hits = engine
                    .docs(&r.manifest, &r.hits[range], blocks, |s| {
                        (progress.borrow_mut())(i, s)
                    })
                    .await?;
                Ok(Outcome {
                    hits,
                    total: r.total,
                    total_exact: r.complete,
                    approximate: !r.page_exact,
                    manifest: r.manifest.clone(),
                    unknown_types: r.unknown_types.clone(),
                    words: r.words.clone(),
                    prefix: r.prefix.clone(),
                    more_completions: r.more_completions,
                })
            }),
    )
    .await;
    // Scores are normalized by each index's best hit.
    let per_index: Vec<(&[Hit], f32)> = results
        .iter()
        .zip(&ranked)
        .map(|(o, r)| match (o, r) {
            (Ok(o), Ok(r)) => (&o.hits[..], r.hits.first().map_or(0.0, |h| h.score)),
            _ => (&[][..], 0.0),
        })
        .collect();
    let merged = merge(&per_index);
    let answered: Vec<&Outcome> = results.iter().flatten().collect();
    let approximate = answered.iter().any(|o| o.approximate);
    let prefix = answered.iter().find_map(|o| o.prefix.clone());
    let more_completions = answered
        .iter()
        .map(|o| o.more_completions)
        .max()
        .unwrap_or(0);
    let total_exact = answered.iter().all(|o| o.total_exact);
    let mut words: Vec<String> = vec![];
    for o in &answered {
        for w in &o.words {
            if !words.contains(w) {
                words.push(w.clone());
            }
        }
    }
    let (hits, total, page) = if single {
        let total = answered.iter().map(|o| o.total).sum();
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
        prefix,
        more_completions,
        hits,
        total,
        total_exact,
        approximate,
        words,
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
            if let Some(m) = &h.meta {
                let link = link_key(&m.link);
                if !seen.insert(link.clone()) {
                    shared.insert(link);
                }
            }
        }
    }
    for (i, &(hits, top)) in per_index.iter().enumerate() {
        let mut pages = std::collections::HashSet::new();
        for (rank, h) in hits.iter().enumerate() {
            if let Some(m) = h
                .meta
                .as_ref()
                .filter(|m| m.kind == clover_index::DocKind::Page)
                && !pages.insert((link_key(&m.link), m.title.clone()))
            {
                continue;
            }
            let score = if top > 0.0 && top.is_finite() {
                h.score / top
            } else {
                0.0
            };
            // A row without its block yet (one index, before wave 2) has no link:
            // it is only ever one index's, and its doc id keys it.
            let key = match &h.meta {
                Some(m) => {
                    let link = link_key(&m.link);
                    if shared.contains(&link) {
                        format!("{link}\n{}", m.title)
                    } else {
                        link
                    }
                }
                None => format!("doc {i}:{}", h.doc_id),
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
                        e.hit.hit = h.clone();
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
                        hit: h.clone(),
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
    use clover_index::{DocInputs, DocKind, DocMeta, RankedHit};
    use futures::executor::block_on;

    use super::*;
    use crate::engine::tests::{NOW, engine, manifest_of, publish};

    const A: &str = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";
    const B: &str = "CaK7kGohya2cLhoXQTLgBsrjDVLZKszD6ktexjRSaXCf";

    fn hit(link: &str, title: &str, score: f32) -> Hit {
        Hit {
            doc_id: 0,
            score,
            ranked: RankedHit {
                doc: 0,
                score,
                passage: 0,
                inputs: DocInputs {
                    dl: 1,
                    quality: 0,
                    kind: DocKind::Page,
                    app: None,
                    ts: None,
                    nsfw: false,
                    media: None,
                },
                display: None,
            },
            meta: Some(DocMeta {
                link: link.into(),
                title: title.into(),
                kind: DocKind::Page,
                ts: None,
                author: None,
                source: None,
                aliases: vec![],
                preview: None,
                read: None,
                llm: None,
            }),
            passage: None,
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

    fn view(m: &[MergedHit]) -> Vec<(&str, f32, Vec<usize>)> {
        m.iter()
            .map(|h| (h.hit.title(), h.score, h.found_by.clone()))
            .collect()
    }

    fn p(n: u8, label: &str) -> Publisher {
        Publisher {
            vk: [n; 32],
            label: Some(label.into()),
        }
    }

    /// Paging applies to the merged list: the total is the merged count, and
    /// the pages together hold every merged hit once, in the merged order.
    #[test]
    fn pages_of_the_merged_list() {
        let titles = |from: usize, to: usize| -> Vec<String> {
            (from..to).map(|i| format!("freenet doc{i}")).collect()
        };
        let a_titles = titles(0, 30);
        let b_titles = titles(20, 45);
        let a_docs: Vec<(&str, f32)> = a_titles.iter().map(|t| (t.as_str(), 0.0)).collect();
        let b_docs: Vec<(&str, f32)> = b_titles.iter().map(|t| (t.as_str(), 0.0)).collect();
        let a = publish(&a_docs);
        let b = publish(&b_docs);
        let (e_a, e_b) = (engine(&a), engine(&b));
        let both = [(p(0, "a"), &e_a), (p(1, "b"), &e_b)];
        let page = |n: usize| {
            block_on(search_all(
                &both,
                "freenet ",
                NOW,
                n,
                Mode::Exact,
                true,
                false,
                |_, _| {},
            ))
        };
        let first = page(1);
        assert_eq!((first.total, first.page, first.pages), (45, 1, 3));
        assert!(first.total_exact && !first.approximate);
        let mut seen = vec![];
        for n in 1..=3 {
            let s = page(n);
            assert_eq!((s.total, s.page), (45, n));
            assert_eq!(s.hits.len(), if n == 3 { 5 } else { 20 });
            seen.extend(s.hits.iter().map(|h| h.hit.title().to_owned()));
        }
        let mut sorted = seen.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 45, "every doc once: {seen:?}");
        assert_eq!(
            (1..=3)
                .flat_map(|n| page(n).hits)
                .filter(|h| h.found_by == [0, 1])
                .count(),
            10
        );
        assert_eq!(page(7).page, 3, "past the end: the last page");

        // One index: its own total, and only the page's rows.
        let one = [(p(0, "a"), &e_a)];
        let s = block_on(search_all(
            &one,
            "freenet ",
            NOW,
            2,
            Mode::Exact,
            true,
            false,
            |_, _| {},
        ));
        assert_eq!((s.total, s.page, s.pages, s.hits.len()), (30, 2, 2, 10));
        assert!(s.hits.iter().all(|h| h.hit.passage.is_some()));
        // Before wave 2: inline titles, no metadata yet.
        let s = block_on(search_all(
            &one,
            "freenet ",
            NOW,
            1,
            Mode::TierA,
            false,
            false,
            |_, _| {},
        ));
        assert!(
            s.hits
                .iter()
                .all(|h| h.hit.meta.is_none() && !h.hit.title().is_empty())
        );
    }

    #[test]
    fn hits_of_one_index_sharing_a_link_stay_separate() {
        let root = format!("freenet:{A}/");
        // App records (pages with the same link and title would be one result).
        let record = |title: &str, score: f32| {
            let mut h = hit(&root, title, score);
            h.meta.as_mut().unwrap().kind = DocKind::App;
            h
        };
        let one = [
            record("Post one", 3.0),
            record("Post two", 2.0),
            record("Post two", 1.0),
        ];
        let merged = mrg(&[&one]);
        assert_eq!(merged.len(), 3);
        let keys: std::collections::HashSet<_> = merged.iter().map(|m| m.key.clone()).collect();
        assert_eq!(keys.len(), 3, "render keys stay unique");
        let other = [record("Post one", 1.0)];
        let merged = mrg(&[&one, &other]);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].found_by, vec![0, 1]);
    }

    #[test]
    fn pages_of_one_index_with_the_same_link_and_title_are_one_result() {
        let root = format!("freenet:{A}/");
        let mut app = hit(&root, "Post", 0.5);
        app.meta.as_mut().unwrap().kind = DocKind::App;
        let one = [
            hit(&root, "BaroShare", 3.0),
            hit(&root, "BaroShare", 2.0),
            hit(&root, "Other view", 1.5),
            app.clone(),
            app,
        ];
        let merged = mrg(&[&one]);
        assert_eq!(
            view(&merged).iter().map(|v| (v.0, v.1)).collect::<Vec<_>>(),
            [
                ("BaroShare", 1.0),
                ("Other view", 0.5),
                ("Post", 0.5 / 3.0),
                ("Post", 0.5 / 3.0)
            ]
        );
    }

    #[test]
    fn scores_are_normalized_per_index() {
        let i0 = [hit("https://a", "a", 2.0), hit("https://b", "b", 1.0)];
        let i1 = [hit("https://x", "x", 20.0), hit("https://y", "y", 16.0)];
        assert_eq!(
            view(&mrg(&[&i0, &i1])),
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

    /// Each index answers with its own list, in trust-list order: an index built
    /// before top sites has none, and one failing doesn't fail the others.
    #[test]
    fn top_sites_of_every_index() {
        use ed25519_dalek::SigningKey;

        let mut with = publish(&[("freenet node", 1.0)]);
        let sites = crate::engine::tests::add_top_sites(&mut with, &["river", "delta"]);
        let old = publish(&[("freenet blog", 0.0)]);
        let e_with = engine(&with);
        let e_old = engine(&old);
        let stranger = SigningKey::from_bytes(&[5; 32]).verifying_key();
        let e_broken = Engine::new(
            &with,
            stranger,
            crate::engine::tests::SHARD_CODE,
            crate::engine::tests::CHUNK_CODE,
        );
        let indexes = [
            (p(0, "with"), &e_with),
            (p(1, "broken"), &e_broken),
            (p(2, "old"), &e_old),
        ];
        let mut seen = vec![];
        let lists = block_on(top_sites_all(&indexes, |i, st| seen.push((i, st))));
        assert_eq!(
            lists.iter().map(|l| l.publisher.name()).collect::<Vec<_>>(),
            ["with", "broken", "old"]
        );
        assert_eq!(lists[0].result, Ok(Some(sites)));
        assert!(matches!(lists[1].result, Err(SearchError::Fetch { .. })));
        assert_eq!(lists[2].result, Ok(None));
        assert!(seen.contains(&(0, Stage::TopSites)));
        assert!(!seen.iter().any(|&(i, st)| i != 0 && st == Stage::TopSites));
    }

    #[test]
    fn a_failing_index_does_not_fail_the_others() {
        use ed25519_dalek::SigningKey;

        let good = publish(&[("freenet search", 0.0), ("freenet node", 1.0)]);
        let other = publish(&[("freenet blog", 0.0)]);
        let e_good = engine(&good);
        let e_other = engine(&other);
        let stranger = SigningKey::from_bytes(&[5; 32]).verifying_key();
        let e_broken = Engine::new(
            &good,
            stranger,
            crate::engine::tests::SHARD_CODE,
            crate::engine::tests::CHUNK_CODE,
        );
        let indexes = [
            (p(0, "good"), &e_good),
            (p(1, "broken"), &e_broken),
            (p(2, "other"), &e_other),
        ];
        let mut seen = vec![];
        let s = block_on(search_all(
            &indexes,
            "freenet ",
            NOW,
            1,
            Mode::Exact,
            true,
            false,
            |i, st| seen.push((i, st)),
        ));
        assert!(seen.contains(&(0, Stage::Manifest)) && seen.contains(&(1, Stage::Manifest)));
        assert!(s.all_failed().is_none());
        assert!(matches!(
            s.indexes[1].result,
            Err(SearchError::Fetch { .. })
        ));
        assert_eq!(s.hits.len(), 3);
        let mut found: Vec<_> = s.hits.iter().map(|h| h.found_by.clone()).collect();
        found.sort();
        assert_eq!(found, [vec![0], vec![0], vec![2]]);
        assert_eq!(s.hits[0].score, 1.0);

        let all_broken = [(p(1, "broken"), &e_broken)];
        let s = block_on(search_all(
            &all_broken,
            "freenet",
            NOW,
            1,
            Mode::Exact,
            true,
            false,
            |_, _| {},
        ));
        let errors = s.all_failed().unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0.name(), "broken");
        assert!(s.hits.is_empty());
    }

    #[test]
    fn each_index_expands_the_last_word_with_its_own_ranges() {
        let a = publish(&[("freedom fighters", 0.0), ("cooking", 0.0)]);
        let b = publish(&[("freenet node", 0.0), ("baking", 0.0)]);
        let (e_a, e_b) = (engine(&a), engine(&b));
        let indexes = [(p(0, "a"), &e_a), (p(1, "b"), &e_b)];
        let s = block_on(search_all(
            &indexes,
            "fre",
            NOW,
            1,
            Mode::Exact,
            true,
            false,
            |_, _| {},
        ));
        let titles = |i: usize| -> Vec<String> {
            let o = s.indexes[i].result.as_ref().unwrap();
            o.hits.iter().map(|h| h.title().to_owned()).collect()
        };
        assert_eq!(titles(0), ["freedom fighters"]);
        assert_eq!(titles(1), ["freenet node"]);
        let s = block_on(search_all(
            &indexes,
            "fre ",
            NOW,
            1,
            Mode::Exact,
            true,
            false,
            |_, _| {},
        ));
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
        let bad = [hit("gopher://x", "g", 1.0)];
        assert_eq!(view(&mrg(&[&bad, &bad])), [("g", 1.0, vec![0, 1])]);
    }

    #[test]
    fn unknown_types_only_when_no_index_knows_them() {
        let mut a = publish(&[("freenet search", 0.0)]);
        let mut m = manifest_of(&a);
        m.apps.push("freefold".into());
        a.put_manifest(&m);
        let b = publish(&[("freenet node", 0.0)]);
        let (e_a, e_b) = (engine(&a), engine(&b));
        let indexes = [(p(0, "a"), &e_a), (p(1, "b"), &e_b)];
        let s = block_on(search_all(
            &indexes,
            "type:freefold type:nope freenet ",
            NOW,
            1,
            Mode::Exact,
            true,
            false,
            |_, _| {},
        ));
        let (unknown, known) = s.unknown_types();
        assert_eq!(unknown, ["nope"], "index a knows freefold");
        assert!(known.contains(&"freefold".to_string()) && known.contains(&"peep".to_string()));
        assert_eq!(known.iter().filter(|t| *t == "website").count(), 1);
    }

    #[test]
    fn graphs_merge_by_contract() {
        let node = |id: &str, rank: f32| GraphNode {
            id: id.into(),
            title: id.to_lowercase(),
            kind: "website".into(),
            rank,
        };
        let a = LinkGraph {
            nodes: vec![node("A", 0.1), node("B", 0.2)],
            edges: vec![(0, 1)],
        };
        let b = LinkGraph {
            nodes: vec![node("B", 0.5), node("C", 0.3)],
            edges: vec![(0, 1), (1, 0)],
        };
        let m = merge_graphs([&a, &b].into_iter());
        let ids: Vec<&str> = m.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["A", "B", "C"]);
        assert_eq!(m.nodes[1].rank, 0.5);
        assert_eq!(m.edges, [(0, 1), (1, 2), (2, 1)]);
    }
}

//! Build → local query over a tiny crawl.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use super::*;
use crate::extract::{self, Discovered, Doc};
use crate::store::{DocRow, ProcessedOutcome, Store};
use crate::text_index::TextIndex;

pub(crate) const NOW: u64 = 1_790_000_000_000;

/// The tables a newer crawler adds, with their documented columns.
pub(crate) fn add_crawler_tables(db: &Path) {
    Connection::open(db)
        .unwrap()
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS sources (contract_id TEXT, repo_url TEXT, method TEXT, confidence TEXT);
             CREATE TABLE IF NOT EXISTS aliases (target TEXT, name TEXT, source_contract TEXT);",
        )
        .unwrap();
}

fn doc(key: &str, title: &str, text: &str, author: Option<&str>) -> Doc {
    Doc {
        item_key: key.into(),
        kind: if author.is_some() {
            extract::DocKind::Peep
        } else {
            extract::DocKind::Page
        },
        title: title.into(),
        text: text.into(),
        link: format!("freenet:{key}"),
        author: author.map(Into::into),
        ts: author.map(|_| NOW),
        noindex: false,
    }
}

pub(crate) struct Crawl {
    pub dir: tempfile::TempDir,
}

impl Crawl {
    /// The processed database.
    pub fn db(&self) -> PathBuf {
        self.dir.path().join("processed.sqlite")
    }
    pub fn crawl_db(&self) -> PathBuf {
        self.dir.path().join("crawl.sqlite")
    }
    pub fn index(&self) -> PathBuf {
        self.dir.path().join("index")
    }
    pub fn out(&self) -> PathBuf {
        self.dir.path().join("build")
    }
}

/// Contracts A, B, C, D. B and D link to A. C is blocklisted, D's author too, and one
/// tantivy doc has no store row.
pub(crate) fn crawl() -> Crawl {
    let dir = tempfile::tempdir().unwrap();
    let c = Crawl { dir };
    let mut store = Store::open(&c.crawl_db(), &c.db()).unwrap();
    let index = TextIndex::open(&c.index()).unwrap();
    let mut w = index.writer().unwrap();
    let contracts: [(&str, Vec<Doc>, &[&str]); 4] = [
        (
            "A",
            vec![
                doc(
                    "A/search",
                    "Freenet search",
                    "freenet search freenet engine",
                    None,
                ),
                doc("A/cook", "Cooking", "recipes for soup", None),
            ],
            &[],
        ),
        (
            "B",
            vec![doc(
                "B/blog",
                "Blog",
                "a blog post that mentions freenet once among many other words",
                None,
            )],
            &["A"],
        ),
        (
            "C",
            vec![doc("C/spam", "Freenet", "freenet freenet freenet", None)],
            &[],
        ),
        (
            "D",
            vec![doc("D/peep", "", "freenet freenet spam", Some("spammer"))],
            &["A"],
        ),
    ];
    for (id, docs, links) in &contracts {
        store.add_seed(id).unwrap();
        let keys: Vec<String> = docs.iter().map(|d| d.item_key.clone()).collect();
        let ids = store.assign_doc_ids(id, &keys).unwrap();
        let rows: Vec<DocRow> = docs
            .iter()
            .zip(&ids)
            .map(|(d, doc_id)| DocRow {
                doc_id: *doc_id,
                item_key: d.item_key.clone(),
                kind: "page".into(),
                hash: "h".into(),
            })
            .collect();
        let discovered: Vec<Discovered> = links
            .iter()
            .map(|l| Discovered {
                id: l.to_string(),
                candidate: false,
            })
            .collect();
        store
            .enqueue_unlinked(id, &discovered, crate::store::Revive::OnLinks)
            .unwrap();
        store
            .record_processed(&ProcessedOutcome {
                id,
                kind: "website",
                state_hash: "s",
                now: 0,
                docs: &rows,
                links: &discovered,
                title: None,
                aliases: &[],
                code_links: &[],
                app_code: &[],
                versions: (1, 1),
            })
            .unwrap();
        for (doc_id, d) in ids.iter().zip(docs) {
            index.upsert(&w, *doc_id, id, d, &[], &[]).unwrap();
        }
    }
    // In tantivy, but the store has no row for it (like a noindex doc).
    index
        .upsert(
            &w,
            999,
            "A",
            &doc("A/hidden", "Freenet", "freenet", None),
            &[],
            &[],
        )
        .unwrap();
    w.commit().unwrap();
    drop(store);

    add_crawler_tables(&c.db());
    Connection::open(c.crawl_db())
        .unwrap()
        .execute_batch(
            "INSERT INTO blocklist (contract_id, reason) VALUES ('C', 'spam');
             INSERT INTO blocklist (author, reason) VALUES ('spammer', 'spam');",
        )
        .unwrap();
    let conn = Connection::open(c.db()).unwrap();
    conn.execute_batch(
        "INSERT INTO sources VALUES ('A', 'https://github.com/low/a', 'site-links', 'low');
         INSERT INTO sources VALUES ('A', 'https://github.com/high/a', 'known', 'high');
         INSERT INTO aliases VALUES ('A', 'bob/search', 'B');
         INSERT INTO aliases VALUES ('A', 'alice/search', 'B');
         INSERT INTO aliases VALUES ('A', 'alice/search', 'C');",
    )
    .unwrap();
    c
}

/// Re-index the doc `item_key` with `text` (same title, kind and link), then merge all
/// segments so tantivy's corpus statistics no longer count the replaced copy.
pub(crate) fn change_doc(c: &Crawl, item_key: &str, text: &str) {
    let (doc_id, contract): (i64, String) = Connection::open(c.db())
        .unwrap()
        .query_row(
            "SELECT doc_id, contract_id FROM docs WHERE item_key = ?1",
            [item_key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let index = TextIndex::open(&c.index()).unwrap();
    let mut w = index.writer().unwrap();
    let title = if item_key == "A/cook" { "Cooking" } else { "" };
    index
        .upsert(
            &w,
            doc_id as u64,
            &contract,
            &doc(item_key, title, text, None),
            &[],
            &[],
        )
        .unwrap();
    w.commit().unwrap();
    drop(w);
    let raw = tantivy::Index::open_in_dir(c.index()).unwrap();
    let mut w: tantivy::IndexWriter = raw.writer(50_000_000).unwrap();
    let segments = raw.searchable_segment_ids().unwrap();
    if segments.len() > 1 {
        w.merge(&segments).wait().unwrap();
    }
    w.commit().unwrap();
    w.wait_merging_threads().unwrap();
}

/// Add a new page `item_key` with `text` (no title) to `contract`.
pub(crate) fn add_doc(c: &Crawl, contract: &str, item_key: &str, text: &str) -> u32 {
    let mut store = Store::open(&c.crawl_db(), &c.db()).unwrap();
    let id = store.assign_doc_ids(contract, &[item_key.into()]).unwrap()[0];
    drop(store);
    Connection::open(c.db())
        .unwrap()
        .execute(
            "INSERT INTO docs VALUES (?1, ?2, ?3, 'page', 'h')",
            rusqlite::params![id as i64, contract, item_key],
        )
        .unwrap();
    let index = TextIndex::open(&c.index()).unwrap();
    let mut w = index.writer().unwrap();
    index
        .upsert(&w, id, contract, &doc(item_key, "", text, None), &[], &[])
        .unwrap();
    w.commit().unwrap();
    id as u32
}

/// Make the next build use at least these shard counts, as if a previous build
/// (generation `generation`, no recorded contents) had needed them.
pub(crate) fn force_counts(c: &Crawl, state: &BuildState, generation: u64, counts: Counts) {
    state
        .record_build(generation, NOW, counts, 3, &c.out(), &[])
        .unwrap();
}

/// Shard names whose generation in `r` is `r.generation`, manifest excluded.
pub(crate) fn changed_in(r: &Report) -> Vec<String> {
    r.shards
        .iter()
        .filter(|(name, s)| *name != MANIFEST_SHARD && s.generation == r.generation)
        .map(|(name, _)| name.clone())
        .collect()
}

pub(crate) fn run_build(c: &Crawl, state: &BuildState, now_ms: u64) -> Result<Report> {
    build(
        state,
        &Options {
            crawl_db: &c.crawl_db(),
            processed_db: &c.db(),
            index_dir: &c.index(),
            out: &c.out(),
            now_ms,
        },
    )
}

#[test]
fn build_then_query_locally() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    let report = run_build(&c, &state, NOW).unwrap();

    assert_eq!(report.generation, 1);
    assert_eq!(report.n_docs, 3, "A/search, A/cook, B/blog");
    assert_eq!(
        report.excluded,
        Excluded {
            blocked_contract: 1,
            blocked_author: 1,
            not_in_store: 1
        }
    );
    assert_eq!(
        (
            report.term_shards.count,
            report.factor_shards.count,
            report.doc_shards.count,
            report.prefix_shards.count
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(report.shards.len(), 5);
    for (name, s) in &report.shards {
        let bytes = std::fs::read(c.out().join(name)).unwrap();
        assert_eq!(payload_hash(&bytes), s.hash, "{name}");
    }
    assert!(c.out().join(REPORT_FILE).exists());

    let r = query_built(&c.out(), "Freenet", 1, NOW).unwrap();
    assert!(!r.stale);
    let links: Vec<&str> = r.hits.iter().map(|h| h.doc.link.as_str()).collect();
    assert_eq!(links, ["freenet:A/search", "freenet:B/blog"]);
    let top = &r.hits[0].doc;
    assert_eq!(top.title, "Freenet search");
    assert_eq!(top.snippet, "freenet search freenet engine");
    assert_eq!(top.source.as_deref(), Some("https://github.com/high/a"));
    assert_eq!(top.aliases, ["alice/search", "bob/search"]);
    // "Freenet" without a trailing space is also a prefix: the prefix shard is read.
    assert_eq!(r.shards_read, ["manifest", "p/0", "t/0", "f/0", "d/0"]);
    let r = query_built(&c.out(), "Freenet ", 1, NOW).unwrap();
    assert_eq!(r.shards_read, ["manifest", "t/0", "f/0", "d/0"]);

    // Title terms are indexed too, and stemming matches.
    let r = query_built(&c.out(), "cooking", 1, NOW).unwrap();
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].doc.link, "freenet:A/cook");
    assert!(
        query_built(&c.out(), "spammer spam", 1, NOW)
            .unwrap()
            .hits
            .is_empty()
    );
}

#[test]
fn generations_advance_and_counts_never_shrink() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    // Pretend the previous build needed more shards.
    state
        .record_build(
            7,
            NOW,
            Counts {
                term: 4,
                factor: 2,
                doc: 8,
                prefix: 2,
            },
            3,
            &c.out(),
            &[],
        )
        .unwrap();
    let r = run_build(&c, &state, NOW + 1).unwrap();
    assert_eq!(r.generation, 8);
    assert_eq!(
        (
            r.term_shards.count,
            r.factor_shards.count,
            r.doc_shards.count,
            r.prefix_shards.count
        ),
        (4, 2, 8, 2)
    );
    // Empty shards are written too, so stale published content gets overwritten.
    assert_eq!(r.shards.len(), 1 + 4 + 2 + 8 + 2);
    let hits = query_built(&c.out(), "freenet", 1, NOW).unwrap();
    assert_eq!(hits.hits[0].doc.link, "freenet:A/search");
}

#[test]
fn refuses_foreign_output_dir_and_missing_tables() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    std::fs::create_dir_all(c.out()).unwrap();
    std::fs::write(c.out().join("precious"), b"x").unwrap();
    assert!(run_build(&c, &state, NOW).is_err());
    assert_eq!(state.last_build().unwrap(), None);

    std::fs::remove_dir_all(c.out()).unwrap();
    Connection::open(c.db())
        .unwrap()
        .execute_batch("DROP TABLE aliases")
        .unwrap();
    let err = run_build(&c, &state, NOW).unwrap_err().to_string();
    assert!(err.contains("aliases"), "{err}");
}

#[test]
fn snippets() {
    assert_eq!(snippet("  a\n\tb  c "), "a b c");
    let long = "word ".repeat(100);
    let s = snippet(&long);
    assert!(s.chars().count() <= SNIPPET_CHARS && s.ends_with("word"));
    let one = "x".repeat(300);
    assert_eq!(snippet(&one).chars().count(), SNIPPET_CHARS);
}

#[test]
fn unchanged_shards_keep_generation_and_bytes() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    let counts = Counts {
        term: 8,
        factor: 2,
        doc: 4,
        prefix: 4,
    };
    force_counts(&c, &state, 1, counts);
    let first = run_build(&c, &state, NOW).unwrap();
    assert_eq!(first.generation, 2);
    assert_eq!(
        changed_in(&first).len(),
        8 + 2 + 4 + 4,
        "nothing recorded before"
    );

    // Same crawl: every shard keeps generation 2 and its bytes; the manifest moves on.
    let second = run_build(&c, &state, NOW + 1).unwrap();
    assert_eq!(second.generation, 3);
    assert!(changed_in(&second).is_empty());
    assert_eq!(
        (
            first.term_shards.changed,
            second.term_shards.changed
                + second.factor_shards.changed
                + second.doc_shards.changed
                + second.prefix_shards.changed
        ),
        (8, 0)
    );
    for (name, s) in &first.shards {
        if name != MANIFEST_SHARD {
            assert_eq!(second.shards[name], *s, "{name}");
        }
    }
    let m: Manifest =
        clover_index::decode(&std::fs::read(c.out().join(MANIFEST_SHARD)).unwrap()).unwrap();
    assert_eq!(m.generation, 3);
    assert_eq!(m.shard_generations.term, [2; 8]);
    assert_eq!(m.shard_generations.factor, [2; 2]);
    assert_eq!(m.shard_generations.doc, [2; 4]);
    assert_eq!(m.shard_generations.prefix, [2; 4]);
    let r = query_built(&c.out(), "freenet", 1, NOW).unwrap();
    assert!(
        !r.stale,
        "older shard generations that match the manifest are current"
    );

    // One doc changes a word for another of the same length and document frequency:
    // only the shards of those two terms, of their prefixes, and that doc's doc shard
    // change.
    change_doc(&c, "A/cook", "recipes for stew");
    let third = run_build(&c, &state, NOW + 2).unwrap();
    assert_eq!(third.avgdl, second.avgdl);
    let doc_id: i64 = Connection::open(c.db())
        .unwrap()
        .query_row(
            "SELECT doc_id FROM docs WHERE item_key = 'A/cook'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let mut expected: Vec<String> = ["soup", "stew"]
        .iter()
        .map(|w| term_shard_name(term_shard_of(&clover_index::tokenize(w)[0], 8)))
        .chain([doc_shard_name(doc_shard_of(doc_id as u32, 4))])
        .chain(
            ["so", "sou", "soup", "st", "ste", "stew"]
                .iter()
                .map(|p| prefix_shard_name(prefix_shard_of(p, 4))),
        )
        .collect();
    expected.sort();
    expected.dedup();
    assert_eq!(changed_in(&third), expected);
    let r = query_built(&c.out(), "stew", 1, NOW).unwrap();
    assert_eq!(r.hits[0].doc.link, "freenet:A/cook");
    assert!(!r.stale);
}

#[test]
fn missing_term_shard_file_is_stale() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    std::fs::remove_file(c.out().join("t/0")).unwrap();
    let r = query_built(&c.out(), "freenet", 1, NOW).unwrap();
    assert!(r.stale);
    assert!(r.hits.is_empty());
    // The manifest and doc shards stay required.
    std::fs::remove_file(c.out().join("manifest")).unwrap();
    assert!(query_built(&c.out(), "freenet", 1, NOW).is_err());
}

/// Postings hold no corpus-wide statistics: a new doc whose only term is new changes
/// that term's shard, the shards of its new prefixes, its own factor and doc shards
/// and the manifest (N and avgdl), and nothing else.
#[test]
fn new_doc_changes_only_its_terms_shards() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    let (n_term, n_factor, n_doc, n_prefix) = (8, 2, 4, 4);
    force_counts(
        &c,
        &state,
        1,
        Counts {
            term: n_term,
            factor: n_factor,
            doc: n_doc,
            prefix: n_prefix,
        },
    );
    let before = run_build(&c, &state, NOW).unwrap();

    let id = add_doc(&c, "A", "A/zebra", "zebra");
    let after = run_build(&c, &state, NOW + 1).unwrap();
    assert_eq!(after.n_docs, before.n_docs + 1);
    assert_ne!(after.avgdl, before.avgdl);
    let mut expected = vec![
        term_shard_name(term_shard_of("zebra", n_term)),
        factor_shard_name(factor_shard_of(id, n_factor)),
        doc_shard_name(doc_shard_of(id, n_doc)),
        // The new page is listed under its kind and its app.
        term_shard_name(term_shard_of(&clover_index::type_term("page"), n_term)),
        term_shard_name(term_shard_of(&clover_index::type_term("website"), n_term)),
    ];
    expected.extend(
        ["ze", "zeb", "zebr"]
            .iter()
            .map(|p| prefix_shard_name(prefix_shard_of(p, n_prefix))),
    );
    expected.sort();
    expected.dedup();
    assert_eq!(changed_in(&after), expected);
    for (name, s) in &before.shards {
        if name != MANIFEST_SHARD && !expected.contains(name) {
            assert_eq!(after.shards[name].hash, s.hash, "{name} changed");
        }
    }

    let r = query_built(&c.out(), "zebra", 1, NOW).unwrap();
    assert!(!r.stale);
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].doc.link, "freenet:A/zebra");
    // Older term shards are still read with the new manifest's N and avgdl.
    let r = query_built(&c.out(), "freenet", 1, NOW).unwrap();
    assert!(!r.stale);
    assert_eq!(r.hits[0].doc.link, "freenet:A/search");
}

/// Weighted term frequencies and lengths: a title occurrence counts twice, and the
/// factor shard holds the weighted length.
#[test]
fn field_weights_and_lengths() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    let id: i64 = Connection::open(c.db())
        .unwrap()
        .query_row(
            "SELECT doc_id FROM docs WHERE item_key = 'A/search'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let id = id as u32;
    let shard: TermShard =
        clover_index::decode(&std::fs::read(c.out().join("t/0")).unwrap()).unwrap();
    let freenet = &shard.terms["freenet"];
    assert_eq!(
        freenet.df, 2,
        "A/search and B/blog; blocked and hidden docs excluded"
    );
    let p = freenet
        .postings
        .as_slice()
        .iter()
        .find(|p| p.doc == id)
        .unwrap();
    // Title "Freenet search" (weight 2) + text "freenet search freenet engine" (1).
    assert_eq!(p.tf, 2 + 2);
    let factors: FactorShard =
        clover_index::decode(&std::fs::read(c.out().join("f/0")).unwrap()).unwrap();
    assert_eq!(factors.docs[&id].dl, 2 * 2 + 4);
    let m: Manifest =
        clover_index::decode(&std::fs::read(c.out().join(MANIFEST_SHARD)).unwrap()).unwrap();
    assert_eq!(m.format_version, clover_index::FORMAT_VERSION);
    let total: u32 = factors.docs.values().map(|f| f.dl).sum();
    assert_eq!(m.avgdl, total as f32 / 3.0);
}

#[test]
fn every_doc_kind_round_trips_through_the_index() {
    use crate::text_index::doc_kind_str;
    for kind in [
        DocKind::Page,
        DocKind::Peep,
        DocKind::Profile,
        DocKind::Room,
        DocKind::App,
    ] {
        assert_eq!(super::parse_kind(doc_kind_str(kind)).unwrap(), kind);
    }
}

/// Prefix shards: every 2–4 char prefix of the terms, completions ranked by df; a
/// query's unfinished last word is expanded with them, a finished one is not.
#[test]
fn prefix_shards_and_prefix_queries() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    let report = run_build(&c, &state, NOW).unwrap();
    let shard: PrefixShard =
        clover_index::decode(&std::fs::read(c.out().join("p/0")).unwrap()).unwrap();
    assert_eq!(report.n_prefixes, shard.prefixes.len() as u64);
    let terms: TermShard =
        clover_index::decode(&std::fs::read(c.out().join("t/0")).unwrap()).unwrap();
    let df = |t: &str| terms.terms[t].df;
    for (prefix, completions) in &shard.prefixes {
        assert!((2..=4).contains(&prefix.chars().count()), "{prefix}");
        assert!(completions.iter().all(|t| t.starts_with(prefix.as_str())));
        assert!(
            completions.windows(2).all(|w| df(&w[0]) >= df(&w[1])),
            "{prefix}: {completions:?} not ranked by df"
        );
    }
    // Every term of 2+ chars is under its prefixes; blocked docs' terms are not.
    assert_eq!(shard.prefixes["fr"], ["freenet"]);
    assert_eq!(shard.prefixes["se"], ["search"]);
    assert!(shard.prefixes["so"].contains(&"soup".to_string()));
    assert!(
        !shard.prefixes.contains_key("sp"),
        "spam is from blocked docs only"
    );

    // An unfinished word matches by prefix, a finished one does not.
    let links = |q: &str| -> Vec<String> {
        query_built(&c.out(), q, 1, NOW)
            .unwrap()
            .hits
            .into_iter()
            .map(|h| h.doc.link)
            .collect()
    };
    assert_eq!(links("freen"), ["freenet:A/search", "freenet:B/blog"]);
    assert!(links("freen ").is_empty());
    assert_eq!(links("soup rec"), ["freenet:A/cook"]);
    // A prefix match counts half a typed match.
    let full = query_built(&c.out(), "cook search", 1, NOW).unwrap();
    let pre = query_built(&c.out(), "cook sea", 1, NOW).unwrap();
    let score =
        |r: &BuiltResults, link: &str| r.hits.iter().find(|h| h.doc.link == link).unwrap().score;
    let (f, p) = (
        score(&full, "freenet:A/search"),
        score(&pre, "freenet:A/search"),
    );
    assert!((p - 0.5 * f).abs() < 1e-5, "{p} vs {f}");

    // A missing prefix shard marks the result stale; the typed terms still match.
    std::fs::remove_file(c.out().join("p/0")).unwrap();
    let r = query_built(&c.out(), "freenet", 1, NOW).unwrap();
    assert!(r.stale);
    assert_eq!(r.hits.len(), 2);
}

/// Add contract `id`, processed as `kind`, with `docs`.
fn add_contract(c: &Crawl, id: &str, kind: &str, docs: &[Doc]) -> Vec<u32> {
    let mut store = Store::open(&c.crawl_db(), &c.db()).unwrap();
    store.add_seed(id).unwrap();
    let keys: Vec<String> = docs.iter().map(|d| d.item_key.clone()).collect();
    let ids = store.assign_doc_ids(id, &keys).unwrap();
    let rows: Vec<DocRow> = docs
        .iter()
        .zip(&ids)
        .map(|(d, doc_id)| DocRow {
            doc_id: *doc_id,
            item_key: d.item_key.clone(),
            kind: "page".into(),
            hash: "h".into(),
        })
        .collect();
    store
        .record_processed(&ProcessedOutcome {
            id,
            kind,
            state_hash: "s",
            now: 0,
            docs: &rows,
            links: &[],
            title: None,
            aliases: &[],
            code_links: &[],
            app_code: &[],
            versions: (1, 1),
        })
        .unwrap();
    drop(store);
    let index = TextIndex::open(&c.index()).unwrap();
    let mut w = index.writer().unwrap();
    for (doc_id, d) in ids.iter().zip(docs) {
        index.upsert(&w, *doc_id, id, d, &[], &[]).unwrap();
    }
    w.commit().unwrap();
    ids.into_iter().map(|i| i as u32).collect()
}

/// `type:` search over a build: the app table, each doc's app in the factor shards,
/// the type terms, and `query --built` with and without words.
#[test]
fn types_app_table_and_type_queries() {
    let c = crawl();
    // A Freebird peep, an app-owned record of the app shipped by site A (aliases
    // "bob/search" and "alice/search": the shortest names it), and an app-owned
    // contract whose app is unknown.
    let mut peep = doc("E/peep", "", "freenet hello from freebird", Some("alice"));
    peep.kind = extract::DocKind::Peep;
    add_contract(&c, "E", "freebird-feed", &[peep]);
    let mut rec = doc("F/rec", "Record", "freenet app record", None);
    rec.kind = extract::DocKind::App;
    let f_ids = add_contract(&c, "F", "app-owned", &[rec.clone()]);
    let mut orphan = rec;
    orphan.item_key = "G/rec".into();
    orphan.link = "freenet:G/rec".into();
    let g_ids = add_contract(&c, "G", "app-owned", &[orphan]);
    Connection::open(c.crawl_db())
        .unwrap()
        .execute_batch(
            "UPDATE contracts SET code_hash = 'HF' WHERE id = 'F';
             UPDATE contracts SET code_hash = 'HG' WHERE id = 'G';",
        )
        .unwrap();
    Connection::open(c.db())
        .unwrap()
        .execute_batch("INSERT INTO app_code VALUES ('HF', 'A', 'app.wasm', 'high')")
        .unwrap();

    let state = BuildState::open_in_memory().unwrap();
    let report = run_build(&c, &state, NOW).unwrap();
    let mut apps: Vec<String> = BUILTIN_APPS.iter().map(|a| a.to_string()).collect();
    apps.push("bob-search".into());
    assert_eq!(report.apps, apps);
    assert_eq!(report.docs_without_app, 1);
    // Kinds page, peep, app; apps website, freebird, bob-search.
    assert_eq!(report.n_type_terms, 6);

    let read = |name: &str| std::fs::read(c.out().join(name)).unwrap();
    let m: Manifest = clover_index::decode_manifest(&read(MANIFEST_SHARD)).unwrap();
    assert_eq!(m.apps, apps);
    let factors: FactorShard = clover_index::decode(&read("f/0")).unwrap();
    assert_eq!(factors.docs[&f_ids[0]].app, Some(6));
    assert_eq!(factors.docs[&g_ids[0]].app, None);
    let terms: TermShard = clover_index::decode(&read("t/0")).unwrap();
    let website = &terms.terms[&clover_index::type_term("website")];
    assert_eq!(website.df, 3, "A/search, A/cook, B/blog");
    // Type terms are not completions.
    let prefixes: PrefixShard = clover_index::decode(&read("p/0")).unwrap();
    assert!(
        prefixes
            .prefixes
            .values()
            .flatten()
            .all(|t| !t.starts_with(TYPE_TERM_PREFIX))
    );

    let links = |q: &str| -> Vec<String> {
        let r = query_built(&c.out(), q, 1, NOW).unwrap();
        assert!(r.unknown_types.is_empty(), "{q}: {:?}", r.unknown_types);
        r.hits.into_iter().map(|h| h.doc.link).collect()
    };
    assert_eq!(links("type:peep"), ["freenet:E/peep"]);
    assert_eq!(links("type:freebird"), ["freenet:E/peep"]);
    let mut all_web = links("type:website");
    all_web.sort();
    assert_eq!(
        all_web,
        ["freenet:A/cook", "freenet:A/search", "freenet:B/blog"]
    );
    assert_eq!(
        links("type:website freenet"),
        ["freenet:A/search", "freenet:B/blog"]
    );
    assert_eq!(links("type:bob-search freenet"), ["freenet:F/rec"]);
    assert_eq!(links("type:app"), ["freenet:F/rec", "freenet:G/rec"]);
    assert_eq!(links("freenet -type:website -type:app"), ["freenet:E/peep"]);
    assert_eq!(links("type:peep type:bob-search freenet").len(), 2);
    assert!(links("type:river").is_empty(), "known, but no docs");

    let r = query_built(&c.out(), "type:nope freenet", 1, NOW).unwrap();
    assert!(r.hits.is_empty());
    assert_eq!(r.unknown_types, ["nope"]);
    assert!(r.known_types.contains(&"peep".to_string()));
    assert!(r.known_types.contains(&"bob-search".to_string()));
}

/// Nothing is cut: a word and a type with more docs than one chunk (and far more than
/// the old cut of 1000) list every doc across the pages of `query --built`, the chunk
/// shards are written, published and kept when unchanged.
#[test]
fn large_terms_are_chunked_and_fully_paged() {
    let c = crawl();
    let n = clover_index::CHUNK_POSTINGS + 50;
    let docs: Vec<Doc> = (0..n)
        .map(|i| doc(&format!("H/{i}"), "", &format!("bulk word{i}"), None))
        .collect();
    add_contract(&c, "H", "website", &docs);
    let state = BuildState::open_in_memory().unwrap();
    let report = run_build(&c, &state, NOW).unwrap();
    // "bulk", type:page and type:website.
    assert_eq!(report.n_chunked_terms, 3);
    assert_eq!(report.chunk_shards.count, 3);
    let chunks: Vec<String> = report
        .shards
        .keys()
        .filter(|s| s.starts_with("tc/"))
        .cloned()
        .collect();
    assert_eq!(chunks.len(), 3);
    let bulk = clover_index::chunk_shard_name("bulk", 1);
    let shard: ChunkShard =
        clover_index::decode(&std::fs::read(c.out().join(&bulk)).unwrap()).unwrap();
    assert_eq!(
        (shard.term.as_str(), shard.k, shard.postings.len()),
        ("bulk", 1, 50)
    );

    // Every "bulk" doc scores the same (tf 1, same length, same PageRank), so the exact
    // order is by doc id, i.e. H/0, H/1, …: page p must hold exactly docs
    // 20(p−1)..20p. (Reading every page takes minutes in a debug build; the index
    // crate's tests page through all of a large term.)
    let page = |q: &str, p: usize| query_built(&c.out(), q, p, NOW).unwrap();
    let pages = clover_index::page_count(n);
    for p in [1, 2, pages / 2, pages - 1, pages] {
        let r = page("bulk", p);
        assert!(!r.stale);
        assert_eq!((r.total, r.page, r.pages), (n, p, pages));
        let links: Vec<String> = r.hits.into_iter().map(|h| h.doc.link).collect();
        let first = (p - 1) * clover_index::PAGE_SIZE;
        let want: Vec<String> = (first..n.min(first + clover_index::PAGE_SIZE))
            .map(|i| format!("freenet:H/{i}"))
            .collect();
        assert_eq!(links, want, "page {p}");
    }
    // Past the last page: the last page.
    assert_eq!(page("bulk", 10_000).page, pages);
    // A type lists every doc of it.
    let r = page("type:website", 1);
    assert_eq!(r.total, n + 3, "H's docs and A/search, A/cook, B/blog");
    let last = page("type:website", r.pages);
    assert_eq!(
        last.hits.len(),
        (n + 3) - (r.pages - 1) * clover_index::PAGE_SIZE
    );

    // The publisher plans the chunk shards, before the term shards.
    let key = ed25519_dalek::SigningKey::from_bytes(&[1; 32]);
    let plan = crate::publish::plan(&state, &c.out(), &key.verifying_key(), None, NOW).unwrap();
    let names: Vec<&str> = plan.shards.iter().map(|s| s.name.as_str()).collect();
    let at = |n: &str| names.iter().position(|x| *x == n).unwrap();
    assert!(at(&bulk) < at("t/0"));
    assert_eq!(names.len(), report.shards.len());

    // A rebuild with nothing changed keeps every chunk's generation.
    let again = run_build(&c, &state, NOW + 1).unwrap();
    for name in &chunks {
        assert_eq!(again.shards[name].generation, 1, "{name}");
    }
}

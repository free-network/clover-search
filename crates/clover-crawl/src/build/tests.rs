//! Build → local query over a tiny crawl.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use super::*;
use crate::extract::{self, Discovered, Doc};
use crate::store::{FetchOutcome, Store};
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
    pub fn db(&self) -> PathBuf {
        self.dir.path().join("clover.sqlite")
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
    let mut store = Store::open(&c.db()).unwrap();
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
        let items: Vec<(String, String)> = docs
            .iter()
            .map(|d| (d.item_key.clone(), "page".to_string()))
            .collect();
        let ids = store.assign_doc_ids(id, &items).unwrap();
        let rows: Vec<(String, String, String)> = docs
            .iter()
            .map(|d| (d.item_key.clone(), "page".into(), "h".into()))
            .collect();
        let discovered: Vec<Discovered> = links
            .iter()
            .map(|l| Discovered {
                id: l.to_string(),
                candidate: false,
            })
            .collect();
        store
            .record_fetch(&FetchOutcome {
                id,
                code_hash: "code",
                kind: "website",
                state_hash: "s",
                now: 0,
                next_fetch: 1,
                docs: &rows,
                discovered: &discovered,
                title: None,
                aliases: &[],
                code_links: &[],
                app_code: &[],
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
    let conn = Connection::open(c.db()).unwrap();
    conn.execute_batch(
        "INSERT INTO blocklist (contract_id, reason) VALUES ('C', 'spam');
         INSERT INTO blocklist (author, reason) VALUES ('spammer', 'spam');
         INSERT INTO sources VALUES ('A', 'https://github.com/low/a', 'site-links', 'low');
         INSERT INTO sources VALUES ('A', 'https://github.com/high/a', 'known', 'high');
         INSERT INTO aliases VALUES ('A', 'bob/search', 'B');
         INSERT INTO aliases VALUES ('A', 'alice/search', 'B');
         INSERT INTO aliases VALUES ('A', 'alice/search', 'C');",
    )
    .unwrap();
    c
}

pub(crate) fn run_build(c: &Crawl, state: &BuildState, now_ms: u64) -> Result<Report> {
    build(
        state,
        &Options {
            db: &c.db(),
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
            report.doc_shards.count
        ),
        (1, 1, 1)
    );
    assert_eq!(report.shards.len(), 4);
    for (name, s) in &report.shards {
        let bytes = std::fs::read(c.out().join(name)).unwrap();
        assert_eq!(payload_hash(&bytes), s.hash, "{name}");
    }
    assert!(c.out().join(REPORT_FILE).exists());

    let r = query_built(&c.out(), "Freenet", 10, NOW).unwrap();
    assert!(!r.stale);
    let links: Vec<&str> = r.hits.iter().map(|h| h.doc.link.as_str()).collect();
    assert_eq!(links, ["freenet:A/search", "freenet:B/blog"]);
    let top = &r.hits[0].doc;
    assert_eq!(top.title, "Freenet search");
    assert_eq!(top.snippet, "freenet search freenet engine");
    assert_eq!(top.source.as_deref(), Some("https://github.com/high/a"));
    assert_eq!(top.aliases, ["alice/search", "bob/search"]);
    assert_eq!(r.shards_read, ["manifest", "t/0", "f/0", "d/0"]);

    // Title terms are indexed too, and stemming matches.
    let r = query_built(&c.out(), "cooking", 10, NOW).unwrap();
    assert_eq!(r.hits.len(), 1);
    assert_eq!(r.hits[0].doc.link, "freenet:A/cook");
    assert!(
        query_built(&c.out(), "spammer spam", 10, NOW)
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
            },
            3,
            &c.out(),
        )
        .unwrap();
    let r = run_build(&c, &state, NOW + 1).unwrap();
    assert_eq!(r.generation, 8);
    assert_eq!(
        (
            r.term_shards.count,
            r.factor_shards.count,
            r.doc_shards.count
        ),
        (4, 2, 8)
    );
    // Empty shards are written too, so stale published content gets overwritten.
    assert_eq!(r.shards.len(), 1 + 4 + 2 + 8);
    let hits = query_built(&c.out(), "freenet", 10, NOW).unwrap();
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

//! Build → local query over a tiny crawl.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use std::collections::BTreeSet;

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
        nsfw: false,
        preview: None,
        media: None,
        reply_to: None,
        repost_of: None,
        attachments: Vec::new(),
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
                nsfw: false,
                preview: None,
                media: None,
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
                names: &[],
                app_code: &[],
                app_reads: &[],
                render_blob: None,
                versions: (1, 1),
                media: None,
            })
            .unwrap();
        for (doc_id, d) in ids.iter().zip(docs) {
            index.upsert(&w, *doc_id, id, d, &[], &[], None).unwrap();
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
            None,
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
         INSERT INTO aliases VALUES ('A', 'alice/search', 'C');
         INSERT INTO author_names VALUES ('B', 'k1', 'Kay');
         INSERT INTO author_names VALUES ('D', 'k1', 'Other Kay');
         INSERT INTO author_names VALUES ('C', 'k2', 'From a blocked contract');
         INSERT INTO author_names VALUES ('A', 'spammer', 'Blocked author');",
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
            None,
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
            "INSERT INTO docs (doc_id, contract_id, item_key, kind, hash) VALUES (?1, ?2, ?3, 'page', 'h')",
            rusqlite::params![id as i64, contract, item_key],
        )
        .unwrap();
    let index = TextIndex::open(&c.index()).unwrap();
    let mut w = index.writer().unwrap();
    index
        .upsert(
            &w,
            id,
            contract,
            &doc(item_key, "", text, None),
            &[],
            &[],
            None,
        )
        .unwrap();
    w.commit().unwrap();
    id as u32
}

pub(crate) fn run_build(c: &Crawl, state: &BuildState, now_ms: u64) -> Result<Report> {
    run_build_full(c, state, now_ms, false)
}

pub(crate) fn run_build_full(
    c: &Crawl,
    state: &BuildState,
    now_ms: u64,
    full: bool,
) -> Result<Report> {
    build(
        state,
        &Options {
            crawl_db: &c.crawl_db(),
            processed_db: &c.db(),
            index_dir: &c.index(),
            out: &c.out(),
            now_ms,
            full,
        },
    )
}

pub(crate) fn manifest(c: &Crawl) -> Manifest {
    clover_index::decode_manifest(&std::fs::read(c.out().join(MANIFEST_SHARD)).unwrap()).unwrap()
}

/// Every chunk of the build in `c.out()`.
pub(crate) fn chunk_set(c: &Crawl) -> BTreeSet<ChunkHash> {
    manifest(c).chunks().into_iter().map(|c| c.0).collect()
}

fn chunk<T: serde::de::DeserializeOwned>(c: &Crawl, h: &ChunkHash) -> T {
    clover_index::decode(&std::fs::read(c.out().join(CHUNKS_DIR).join(h.hex())).unwrap()).unwrap()
}

/// The head chunk holding `term`.
fn head_of(c: &Crawl, term: &str) -> clover_index::HeadChunk {
    let m = manifest(c);
    let b = bucket_of(term, m.buckets.len() as u32);
    chunk(c, &m.buckets[b as usize].head)
}

fn links(c: &Crawl, q: &str) -> Vec<String> {
    query_built(&c.out(), q, 1, NOW)
        .unwrap()
        .hits
        .into_iter()
        .map(|h| h.doc.link)
        .collect()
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
            nsfw: d.nsfw,
            preview: d.preview.clone(),
            media: d.media.map(|m| m.name().to_owned()),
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
            names: &[],
            app_code: &[],
            app_reads: &[],
            render_blob: None,
            versions: (1, 1),
            media: None,
        })
        .unwrap();
    drop(store);
    let index = TextIndex::open(&c.index()).unwrap();
    let mut w = index.writer().unwrap();
    for (doc_id, d) in ids.iter().zip(docs) {
        index.upsert(&w, *doc_id, id, d, &[], &[], None).unwrap();
    }
    w.commit().unwrap();
    ids.into_iter().map(|i| i as u32).collect()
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
    assert_eq!(report.n_buckets, 1);
    assert!(report.dictionary_trained);
    for kind in [
        "head",
        "range",
        "passages",
        "dictionary",
        "top-sites",
        "graph",
        "names",
    ] {
        assert_eq!(report.chunks[kind].count, 1, "{kind}");
    }
    // Top sites: websites with enough indexed text, by PageRank. A ranks highest (B links
    // to it) but has 7 words, under the test floor of 8; C is blocked, D's only doc is
    // excluded.
    let top: clover_index::TopSites = chunk(&c, &manifest(&c).top_sites.unwrap());
    let sites: Vec<(&str, &str, u32)> = top
        .sites
        .iter()
        .map(|s| (s.id.as_str(), s.link.as_str(), s.pages))
        .collect();
    assert_eq!(sites, [("B", "freenet:B/", 1)]);
    // The link graph: every processed contract but the blocked C, and their links.
    let m = manifest(&c);
    assert!(m.graph.is_none());
    let g = clover_index::LinkGraph::join(
        m.graph_parts
            .iter()
            .map(|h| chunk::<clover_index::LinkGraph>(&c, h)),
    );
    let ids: Vec<&str> = g.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids, ["A", "B", "D"]);
    let named: Vec<(&str, &str)> = g
        .edges
        .iter()
        .map(|&(s, d)| (ids[s as usize], ids[d as usize]))
        .collect();
    assert_eq!(named, [("B", "A"), ("D", "A")]);
    assert!(g.nodes[0].rank > g.nodes[1].rank, "A is linked to");
    // Author names: the first contract's, none from blocked contracts or for blocked authors.
    let n: clover_index::AuthorNames = chunk(&c, &manifest(&c).names.unwrap());
    assert_eq!(n.names, [("k1".to_string(), "Kay".to_string())]);
    assert_eq!(report.chunks["tier"].count, 0);
    // Every chunk file is named by its content's hash.
    let m = manifest(&c);
    for (h, _) in m.chunks() {
        let bytes = std::fs::read(c.out().join(CHUNKS_DIR).join(h.hex())).unwrap();
        clover_index::verify_chunk(&h, &bytes).unwrap();
    }
    assert!(c.out().join(REPORT_FILE).exists());

    let r = query_built(&c.out(), "Freenet ", 1, NOW).unwrap();
    assert!(r.total_exact);
    let found: Vec<&str> = r.hits.iter().map(|h| h.doc.link.as_str()).collect();
    assert_eq!(found, ["freenet:A/search", "freenet:B/blog"]);
    let top = &r.hits[0];
    assert_eq!(top.doc.title, "Freenet search");
    assert_eq!(top.passage, "freenet search freenet engine");
    assert_eq!(top.highlighted[0], ("freenet".to_string(), true));
    assert_eq!(top.doc.source.as_deref(), Some("https://github.com/high/a"));
    assert_eq!(top.doc.aliases, ["alice/search", "bob/search"]);
    // Wave 1 (head and dictionary), wave 2 (the passage block).
    assert_eq!(r.waves, ["heads 1 + dictionary", "passages 1"]);
    assert_eq!(r.chunks_read, 3);
    // An unfinished last word reads the term ranges first.
    let r = query_built(&c.out(), "Freenet", 1, NOW).unwrap();
    assert_eq!(r.waves[0], "ranges 1");

    // Title terms are indexed too, and stemming matches.
    assert_eq!(links(&c, "cooking "), ["freenet:A/cook"]);
    assert!(links(&c, "spammer spam ").is_empty());
}

#[test]
fn bucket_count_never_shrinks() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    // Pretend the previous build needed more buckets.
    state
        .record_build(&state::Recorded {
            generation: 7,
            built_at: NOW,
            n_buckets: 8,
            n_docs: 3,
            out_dir: &c.out(),
            new_dictionary: None,
            passage_bounds: &[],
        })
        .unwrap();
    let r = run_build(&c, &state, NOW + 1).unwrap();
    assert_eq!((r.generation, r.n_buckets), (8, 8));
    assert_eq!(manifest(&c).buckets.len(), 8);
    assert_eq!(links(&c, "freenet ")[0], "freenet:A/search");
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

/// Content addressing: a rebuild of the same data writes the same chunks; one changed
/// doc changes only the chunks holding it (and the ranges, whose dfs changed); the
/// dictionary and the block boundaries are kept until a full build.
#[test]
fn unchanged_content_keeps_its_chunks() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    let before = chunk_set(&c);
    let dictionary = manifest(&c).dictionary;
    let second = run_build(&c, &state, NOW + 1).unwrap();
    assert!(!second.dictionary_trained);
    assert!(
        second.chunks.values().all(|k| k.new == 0),
        "{:?}",
        second.chunks
    );
    assert_eq!(chunk_set(&c), before);
    assert_eq!(manifest(&c).built_at, NOW + 1, "the manifest moves on");

    change_doc(&c, "A/cook", "recipes for stew");
    let third = run_build(&c, &state, NOW + 2).unwrap();
    assert!(!third.dictionary_trained);
    assert_eq!(manifest(&c).dictionary, dictionary);
    assert_eq!(third.chunks["passages"].new, 1);
    assert_eq!(third.chunks["head"].new, 1);
    assert_eq!(third.chunks["dictionary"].new, 0);
    assert_eq!(links(&c, "stew "), ["freenet:A/cook"]);
    assert!(links(&c, "soup ").is_empty());

    // A full build retrains the dictionary.
    let full = run_build_full(&c, &state, NOW + 3, true).unwrap();
    assert!(full.dictionary_trained);
    assert_eq!(links(&c, "stew "), ["freenet:A/cook"]);
}

/// Weighted term frequencies and lengths: a title occurrence counts twice; the head
/// carries each doc's weighted length inline.
#[test]
fn field_weights_and_inline_inputs() {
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
    let head = head_of(&c, "freenet");
    let freenet = &head.terms["freenet"];
    assert_eq!(
        freenet.df, 2,
        "A/search and B/blog; blocked and hidden docs excluded"
    );
    let p = freenet.top.as_slice().iter().find(|p| p.doc == id).unwrap();
    // Title "Freenet search" (weight 2) + text "freenet search freenet engine" (1).
    assert_eq!(p.tf, 2 + 2);
    assert_eq!(head.docs[&id].dl, 2 * 2 + 4);
    assert_eq!(head.display[&id].title, "Freenet search");
    assert_eq!(head.display[&id].teaser, "freenet search freenet engine");
    assert_eq!(manifest(&c).format_version, clover_index::FORMAT_VERSION);
}

#[test]
fn every_doc_kind_round_trips_through_the_index() {
    use crate::text_index::doc_kind_str;
    for kind in DocKind::ALL {
        assert_eq!(super::parse_kind(doc_kind_str(kind)).unwrap(), kind);
    }
}

/// Term ranges list every text term with its df; an unfinished last word matches by
/// prefix through them, a finished one does not.
#[test]
fn ranges_and_prefix_queries() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    let m = manifest(&c);
    let range: clover_index::RangeChunk = chunk(&c, &m.ranges[0].chunk);
    let terms: Vec<&str> = range.terms.iter().map(|(t, _)| t.as_str()).collect();
    assert!(terms.windows(2).all(|w| w[0] < w[1]));
    assert!(terms.contains(&"freenet") && terms.contains(&"soup"));
    assert!(!terms.contains(&"spam"), "spam is from blocked docs only");
    assert!(terms.iter().all(|t| !t.starts_with(TYPE_TERM_PREFIX)));

    assert_eq!(links(&c, "freen"), ["freenet:A/search", "freenet:B/blog"]);
    assert!(links(&c, "freen ").is_empty());
    assert_eq!(links(&c, "soup rec"), ["freenet:A/cook"]);
    // Two letters are not expanded.
    assert!(links(&c, "fr").is_empty());
    // A prefix match counts half a typed match.
    let full = query_built(&c.out(), "cook search ", 1, NOW).unwrap();
    let pre = query_built(&c.out(), "cook sea", 1, NOW).unwrap();
    let score =
        |r: &BuiltResults, link: &str| r.hits.iter().find(|h| h.doc.link == link).unwrap().score;
    let (f, p) = (
        score(&full, "freenet:A/search"),
        score(&pre, "freenet:A/search"),
    );
    assert!((p - 0.5 * f).abs() < 1e-5, "{p} vs {f}");
}

/// A chunk file whose content doesn't match its name fails the query: a hard error.
#[test]
fn hash_mismatch_is_an_error() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    let m = manifest(&c);
    let path = c.out().join(CHUNKS_DIR).join(m.buckets[0].head.hex());
    let mut bytes = std::fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&path, bytes).unwrap();
    let err = query_built(&c.out(), "freenet ", 1, NOW).unwrap_err();
    assert!(format!("{err:#}").contains("hashing to"), "{err:#}");
    std::fs::remove_file(&path).unwrap();
    assert!(query_built(&c.out(), "freenet ", 1, NOW).is_err());
}

/// `type:` search over a build: the app table, each doc's app inline, the type terms,
/// and `query --built` with and without words.
#[test]
fn types_app_table_and_type_queries() {
    let c = crawl();
    let mut peep = doc("E/peep", "", "freenet hello from freebird", Some("alice"));
    peep.kind = extract::DocKind::Peep;
    peep.nsfw = true;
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
    // Kinds page, peep, app; apps website, freebird, bob-search; nsfw.
    assert_eq!(report.n_type_terms, 7);
    assert_eq!(manifest(&c).apps, apps);
    let head = head_of(&c, "freenet");
    assert_eq!(head.docs[&f_ids[0]].app, Some(BUILTIN_APPS.len() as u16));
    assert_eq!(head.docs[&g_ids[0]].app, None);
    let website = clover_index::type_term("website");
    assert_eq!(head_of(&c, &website).terms[&website].df, 3);

    let typed = |q: &str| -> Vec<String> {
        let r = query_built(&c.out(), q, 1, NOW).unwrap();
        assert!(r.unknown_types.is_empty(), "{q}: {:?}", r.unknown_types);
        r.hits.into_iter().map(|h| h.doc.link).collect()
    };
    assert_eq!(typed("type:peep"), ["freenet:E/peep"]);
    assert_eq!(typed("type:freebird"), ["freenet:E/peep"]);
    let mut all_web = typed("type:website");
    all_web.sort();
    assert_eq!(
        all_web,
        ["freenet:A/cook", "freenet:A/search", "freenet:B/blog"]
    );
    assert_eq!(
        typed("type:website freenet "),
        ["freenet:A/search", "freenet:B/blog"]
    );
    assert_eq!(typed("type:bob-search freenet "), ["freenet:F/rec"]);
    assert_eq!(typed("type:app"), ["freenet:F/rec", "freenet:G/rec"]);
    assert_eq!(
        typed("freenet -type:website -type:app "),
        ["freenet:E/peep"]
    );
    assert_eq!(typed("type:peep type:bob-search freenet ").len(), 2);
    assert!(typed("type:river").is_empty(), "known, but no docs");
    assert!(!head.docs[&f_ids[0]].nsfw);
    assert_eq!(typed("type:nsfw"), ["freenet:E/peep"]);
    assert_eq!(
        typed("freenet -type:website -type:app -type:nsfw "),
        [""; 0]
    );

    let r = query_built(&c.out(), "type:nope freenet ", 1, NOW).unwrap();
    assert!(r.hits.is_empty());
    assert_eq!(r.unknown_types, ["nope"]);
    assert!(r.known_types.contains(&"bob-search".to_string()));
}

/// Nothing is cut: a word and a type with more docs than tiers A and B list every doc
/// across the pages of `query --built`, each page in its exact order, reading tier
/// chunks only for pages past tier A.
#[test]
fn large_terms_are_tiered_and_fully_paged() {
    let c = crawl();
    let n = clover_index::TIER_B_END + 150;
    let docs: Vec<Doc> = (0..n)
        .map(|i| {
            // The first 25 docs score highest, best first: page 1 is exact from tier A.
            let bulk = "bulk ".repeat(25usize.saturating_sub(i).max(1));
            doc(&format!("H/{i}"), "", &format!("{bulk}word{i}"), None)
        })
        .collect();
    add_contract(&c, "H", "website", &docs);
    let state = BuildState::open_in_memory().unwrap();
    let report = run_build(&c, &state, NOW).unwrap();
    // "bulk", type:page and type:website.
    assert_eq!(report.n_tiered_terms, 3);
    assert!(report.chunks["tier"].count >= 1);

    let page = |q: &str, p: usize| query_built(&c.out(), q, p, NOW).unwrap();
    let r = page("bulk ", 1);
    assert_eq!(
        r.waves,
        ["heads 1 + dictionary", "passages 1"],
        "page 1 from tier A"
    );
    let pages = clover_index::page_count(n);
    for p in [1, 2, pages / 2, pages - 1, pages] {
        let r = page("bulk ", p);
        assert_eq!((r.total, r.page, r.pages), (n, p, pages));
        let got: Vec<String> = r.hits.into_iter().map(|h| h.doc.link).collect();
        let first = (p - 1) * clover_index::PAGE_SIZE;
        // The first 25 by their tf, the others (equal scores) by doc id.
        let want: Vec<String> = (first..n.min(first + clover_index::PAGE_SIZE))
            .map(|i| format!("freenet:H/{i}"))
            .collect();
        assert_eq!(got, want, "page {p}");
    }
    let r = page("bulk ", 2);
    assert!(
        r.waves.iter().any(|w| w.starts_with("tiers")),
        "{:?}",
        r.waves
    );
    // Past the last page: the last page.
    let last = page("bulk ", 10_000);
    assert_eq!((last.page, last.total_exact), (pages, true));
    // A type lists every doc of it.
    let r = page("type:website", 1);
    assert_eq!(r.total, n + 3, "H's docs and A/search, A/cook, B/blog");
    let mut seen = std::collections::HashSet::new();
    for p in 1..=clover_index::page_count(n + 3) {
        for h in page("type:website", p).hits {
            assert!(seen.insert(h.doc.link), "on two pages");
        }
    }
    assert_eq!(seen.len(), n + 3);

    // A rebuild with nothing changed keeps every tier chunk.
    let before = chunk_set(&c);
    run_build(&c, &state, NOW + 1).unwrap();
    assert_eq!(chunk_set(&c), before);
}

/// A new doc (a higher id) lands in the last passage block; the other blocks keep
/// their bytes.
#[test]
fn new_doc_changes_only_the_last_block() {
    let c = crawl();
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    let before = manifest(&c);
    let id = add_doc(&c, "A", "A/zebra", "zebra");
    let after = run_build(&c, &state, NOW + 1).unwrap();
    assert_eq!(after.chunks["passages"].new, 1);
    let m = manifest(&c);
    assert_eq!(m.passages.len(), before.passages.len());
    assert_eq!(m.block_of(id, 0), Some(m.passages.len() - 1));
    assert_eq!(links(&c, "zebra "), ["freenet:A/zebra"]);
}

/// Real-data check (DESIGN §11 "No caps"): `CLOVER_BUILD_DIR=<a build output> cargo
/// test --release -p clover-crawl -- --ignored real_build` pages through every page of
/// `type:website` and `type:freefold-freenet` and checks each doc is listed once and
/// the count is the total, and prints the waves and snippets of sample queries.
#[test]
#[ignore = "needs CLOVER_BUILD_DIR, a build of real data"]
fn real_build_lists_everything() {
    let dir = PathBuf::from(std::env::var("CLOVER_BUILD_DIR").expect("CLOVER_BUILD_DIR"));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    for q in ["type:website", "type:freefold-freenet"] {
        let first = query_built(&dir, q, 1, now).unwrap();
        let mut seen = std::collections::HashSet::new();
        for p in 1..=first.pages {
            let r = query_built(&dir, q, p, now).unwrap();
            assert_eq!(r.page, p);
            for h in r.hits {
                assert!(seen.insert(h.doc_id), "{q}: doc {} twice", h.doc_id);
            }
        }
        let last = query_built(&dir, q, first.pages, now).unwrap();
        println!(
            "{q}: {} docs over {} pages (first page total {}, exact {}; last page total {}, exact {})",
            seen.len(),
            first.pages,
            first.total,
            first.total_exact,
            last.total,
            last.total_exact
        );
        assert_eq!(seen.len(), last.total);
    }
    let all = query_built_with(&dir, "freen", 1, now, true).unwrap();
    println!(
        "\"freen\" with every completion: total {} · waves: manifest, {} · {} chunks, {} bytes",
        all.total,
        all.waves.join(", "),
        all.chunks_read,
        all.bytes_read
    );
    for q in [
        "freenet ",
        "river chat ",
        "search engine ",
        "freen",
        "type:peep freenet ",
        "privacy ",
    ] {
        for p in [1, 2, 10] {
            let r = query_built(&dir, q, p, now).unwrap();
            println!(
                "{q:?} page {p}: total {}{} · waves: manifest, {} · {} chunks, {} bytes",
                if r.total_exact { "" } else { "≤" },
                r.total,
                r.waves.join(", "),
                r.chunks_read,
                r.bytes_read
            );
            if p == 1 {
                for h in r.hits.iter().take(3) {
                    let s: String = h
                        .snippet
                        .iter()
                        .map(|(t, hit)| if *hit { format!("[{t}]") } else { t.clone() })
                        .collect();
                    println!(
                        "    {:.3} {} — {}\n      {s}",
                        h.score, h.doc.title, h.doc.link
                    );
                }
            }
        }
    }
}

/// An unfinished word expands to its 8 most frequent completions; every one on
/// request. Nothing is unfindable: the full word finds its doc either way.
#[test]
fn unfinished_word_expands_to_top_completions() {
    let c = crawl();
    // zeta00..zeta11, zeta{i} in 12 - i docs: the most frequent are the first.
    let mut docs = vec![];
    for i in 0..12 {
        for k in 0..(12 - i) {
            docs.push(doc(
                &format!("Z/{i}/{k}"),
                "",
                &format!("zeta{i:02} filler"),
                None,
            ));
        }
    }
    add_contract(&c, "Z", "website", &docs);
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    let top = query_built(&c.out(), "zet", 1, NOW).unwrap();
    assert_eq!(top.more_completions, 4);
    assert_eq!(top.prefix.as_deref(), Some("zet"));
    // zeta00..zeta07: 12 + 11 + … + 5 docs.
    assert_eq!(top.total, (5..=12).sum::<usize>());
    let all = query_built_with(&c.out(), "zet", 1, NOW, true).unwrap();
    assert_eq!(all.more_completions, 0);
    assert_eq!(all.total, (1..=12).sum::<usize>());
    assert_eq!(links(&c, "zeta11 "), ["freenet:Z/11/0"]);
}

/// Every kind the crawler stores has an app (or none) for the build; app-owned
/// contracts get theirs from the app map (`load_apps`).
#[test]
fn every_kind_has_an_app_rule() {
    for k in crate::classify::KIND_NAMES {
        if k != crate::classify::APP_OWNED {
            builtin_app(k).unwrap();
        }
    }
}

/// A doc's preview: its media contract's type is the doc's `type:`, and the preview (with
/// the BlurHash) is in its metadata; a preview of a contract that is no media is left out.
#[test]
fn previews_reach_the_index() {
    let c = crawl();
    let mut post = doc("M/post", "Cat", "freenet cat picture", None);
    post.preview = Some("IMG".into());
    let mut other = doc("M/other", "Dog", "freenet dog picture", None);
    other.preview = Some("NOT_MEDIA".into());
    let ids = add_contract(&c, "M", "calliope-thread", &[post, other]);
    Connection::open(c.db())
        .unwrap()
        .execute(
            "INSERT INTO media VALUES ('IMG', 'image/png', 40, 20, 'LEHV6nWB2yk8pyo0adR*.7kCMdnj', NULL)",
            [],
        )
        .unwrap();
    let state = BuildState::open_in_memory().unwrap();
    run_build(&c, &state, NOW).unwrap();
    let head = head_of(&c, "picture");
    assert_eq!(head.docs[&ids[0]].media, Some(clover_index::Media::Image));
    assert_eq!(head.docs[&ids[1]].media, None);
    let r = query_built(&c.out(), "type:image", 1, NOW).unwrap();
    assert_eq!(r.hits.len(), 1);
    let p = r.hits[0].doc.preview.as_ref().unwrap();
    assert_eq!((p.contract.as_str(), p.width, p.height), ("IMG", 40, 20));
    assert_eq!(p.blurhash, "LEHV6nWB2yk8pyo0adR*.7kCMdnj");
}

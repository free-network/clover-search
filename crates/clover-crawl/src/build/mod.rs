//! `clover-search build`: turn the processed data (`processed.sqlite`, with
//! `crawl.sqlite` attached for contracts and the blocklist, and the tantivy index) into
//! the published shard payloads of DESIGN §5 — `manifest`, `t/<i>`, `tc/<hash>/<k>`,
//! `f/<k>`, `d/<j>`, `p/<i>` — plus a JSON build report.
//!
//! * Term shards are read straight from tantivy's term dictionaries and postings. A
//!   term's posting for a doc holds its weighted term frequency (the raw frequency in
//!   each clover-tokenized field times the field's [`FIELD_WEIGHTS`] entry, summed) and
//!   the doc-local `clover_index::proxy`. Nothing in a term shard depends on corpus-wide
//!   statistics: BM25 is computed at query time. Every posting is kept: a term's entry
//!   holds the first `clover_index::CHUNK_POSTINGS` (by doc id), and chunk shards
//!   `tc/<hash>/<k>` the rest.
//! * Prefix shards hold, for every 2- to 4-char prefix of the terms, every term
//!   starting with it, most frequent (by `df`) first (`clover_index::completion_table`).
//! * PageRank and the weighted doc length (the sum of all its weighted term
//!   frequencies, i.e. its token counts times the field weights) go into the factor
//!   shards; `n_docs` and `avgdl` over the indexed docs into the manifest.
//! * Every shard carries the generation in which its content last changed, and the
//!   manifest lists them all: a shard whose content (everything but the generation
//!   field) hashes the same as in the previous build keeps that build's generation, so
//!   its bytes are identical and `publish` skips it.
//! * Every doc gets two `type:` types: its kind and its source app (from the
//!   `processed` kind of its contract, or for an app-owned contract its app's label as
//!   a `clover_index::app_slug`). The manifest lists the apps, the factor shards each
//!   doc's app, and a synthetic term per type (`clover_index::type_term`) lists all the
//!   type's docs, with their PageRank and freshness at build time as the proxy.
//! * Docs are excluded when their contract or author is blocklisted, or when the store
//!   has no doc row for them (noindex docs never get one).

pub mod pagerank;
pub mod sizing;
pub mod state;

mod local_query;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use clover_index::{
    BUILTIN_APPS, ChunkShard, DocKind, DocMeta, DocShard, FORMAT_VERSION, FactorShard, Factors,
    MANIFEST_SHARD, Manifest, Posting, Postings, PrefixShard, ShardGenerations, TOKENIZER_VERSION,
    TYPE_TERM_PREFIX, TermEntry, TermShard, Weights, app_slug, chunk_shard_name, completion_table,
    dequantize_pagerank, doc_shard_name, doc_shard_of, encode, factor_shard_name, factor_shard_of,
    freshness, prefix_shard_name, prefix_shard_of, proxy, quantize_pagerank, quantize_proxy,
    split_term, term_shard_name, term_shard_of, type_term,
};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use tantivy::postings::Postings as _;
use tantivy::schema::{Field, FieldType, IndexRecordOption, Schema, Value};
use tantivy::{DocAddress, DocSet, Index, Searcher, TERMINATED, TantivyDocument};

pub use local_query::{BuiltHit, BuiltResults, query_built};
pub use state::{BuildState, Counts, ShardContent};

/// Name of the tokenizer `text_index` registers for full-text fields; fields indexed
/// with it are the ones turned into term shards.
const CLOVER_TOKENIZER: &str = "clover";

/// Weight of each clover-tokenized field: a term occurrence there counts this many
/// times towards the doc's term frequency and length. Fixed constants, so a posting
/// depends only on its own doc. A clover-tokenized field missing here fails the build.
pub const FIELD_WEIGHTS: [(&str, u32); 4] =
    [("title", 2), ("text", 1), ("aliases", 2), ("source", 1)];

/// Snippets are the start of the doc text, whitespace collapsed, at most this many chars.
pub const SNIPPET_CHARS: usize = 200;

/// Name of the build report in the output directory.
pub const REPORT_FILE: &str = "report.json";

pub struct Options<'a> {
    /// Crawl database (`crawl.sqlite`: contracts, blocklist).
    pub crawl_db: &'a Path,
    /// Processed database (`processed.sqlite`: docs, edges, sources, aliases).
    pub processed_db: &'a Path,
    /// Processed tantivy index.
    pub index_dir: &'a Path,
    /// Output directory; replaced if it holds a previous build.
    pub out: &'a Path,
    /// Unix milliseconds; the manifest's `built_at` and the publish version.
    pub now_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub generation: u64,
    pub built_at: u64,
    pub n_docs: u64,
    pub n_terms: u64,
    /// Synthetic type terms (one per kind and app with docs).
    pub n_type_terms: u64,
    /// Terms (text and type) with more postings than fit their entry, continued in
    /// chunk shards.
    pub n_chunked_terms: u64,
    /// The manifest's app table.
    pub apps: Vec<String>,
    /// Docs of app-owned contracts whose app is no longer known (no app, kind only).
    pub docs_without_app: u64,
    /// Prefix keys with completions.
    pub n_prefixes: u64,
    pub avgdl: f32,
    pub excluded: Excluded,
    pub term_shards: KindReport,
    /// Continuation chunks of large terms' postings (`tc/<hash>/<k>`).
    pub chunk_shards: KindReport,
    pub factor_shards: KindReport,
    pub doc_shards: KindReport,
    pub prefix_shards: KindReport,
    /// Every payload file by shard name, manifest included.
    pub shards: BTreeMap<String, ShardReport>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Excluded {
    pub blocked_contract: u64,
    pub blocked_author: u64,
    /// In tantivy but without a doc row in the store (noindex, or removed since).
    pub not_in_store: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindReport {
    pub count: u32,
    pub total_bytes: u64,
    pub p95_bytes: u64,
    pub max_bytes: u64,
    /// Shards whose content changed in this build (they carry its generation).
    pub changed: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardReport {
    pub bytes: u64,
    /// BLAKE3 of the payload file, hex.
    pub hash: String,
    /// Generation the payload carries: the build in which its content last changed
    /// (the manifest's is always the current build).
    pub generation: u64,
}

/// BLAKE3 hex of a shard payload, as recorded in the report and by the publisher.
pub fn payload_hash(payload: &[u8]) -> String {
    blake3::hash(payload).to_hex().to_string()
}

/// Everything the crawl store contributes.
struct StoreData {
    /// doc_id → contract id, for every doc with a doc row.
    docs: HashMap<u64, String>,
    blocked_contracts: HashSet<String>,
    blocked_authors: HashSet<String>,
    contracts: Vec<String>,
    edges: Vec<(String, String)>,
    /// contract id → best source repo URL.
    sources: HashMap<String, String>,
    /// contract id → alias names, sorted.
    aliases: HashMap<String, Vec<String>>,
    /// contract id → its source app's `type:` name, for every processed contract; `None`
    /// for contracts without one (an app-owned contract whose app is gone, or kinds
    /// that give no docs).
    apps: HashMap<String, Option<String>>,
}

const REQUIRED_TABLES: [&str; 8] = [
    "docs",
    "processed",
    "app_code",
    "contracts",
    "edges",
    "blocklist",
    "sources",
    "aliases",
];

/// Reads the processed database with the crawl database attached.
fn load_store(crawl_db: &Path, processed_db: &Path) -> Result<StoreData> {
    for path in [crawl_db, processed_db] {
        ensure!(path.exists(), "{} does not exist", path.display());
    }
    let path = processed_db;
    let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    let crawl_path = crawl_db
        .to_str()
        .with_context(|| format!("{} is not valid UTF-8", crawl_db.display()))?;
    conn.execute("ATTACH DATABASE ?1 AS crawl_db", [crawl_path])?;
    let missing: Vec<&str> = REQUIRED_TABLES
        .iter()
        .copied()
        .filter(|t| {
            conn.query_row(
                "SELECT 1 FROM pragma_table_list WHERE type = 'table' AND name = ?1",
                [t],
                |_| Ok(()),
            )
            .is_err()
        })
        .collect();
    if !missing.is_empty() {
        bail!(
            "{} (with {} attached) lacks table(s) {} — run a crawler that creates them",
            path.display(),
            crawl_db.display(),
            missing.join(", ")
        );
    }

    let mut stmt = conn.prepare("SELECT doc_id, contract_id FROM docs")?;
    let docs = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let strings = |sql: &str| -> Result<Vec<String>> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    let blocked_contracts =
        strings("SELECT contract_id FROM blocklist WHERE contract_id IS NOT NULL")?
            .into_iter()
            .collect();
    let blocked_authors = strings("SELECT author FROM blocklist WHERE author IS NOT NULL")?
        .into_iter()
        .collect();
    let contracts = strings("SELECT id FROM contracts ORDER BY id")?;
    let mut stmt = conn.prepare("SELECT src_contract, dst_contract FROM edges")?;
    let edges = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;

    // Best source per contract, as the crawler picks it (`Store::best_source`): highest
    // confidence, then method known > code-search > atlas > site-links, then the smallest
    // URL. The rows come best first; the first one per contract wins.
    let mut sources: HashMap<String, String> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT contract_id, repo_url, confidence, method FROM sources
         ORDER BY contract_id,
            CASE confidence WHEN 'high' THEN 0 WHEN 'medium' THEN 1 WHEN 'low' THEN 2 END,
            CASE method WHEN 'known' THEN 0 WHEN 'code-search' THEN 1
                        WHEN 'atlas' THEN 2 WHEN 'site-links' THEN 3 END,
            repo_url",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (contract, url, confidence, method) = row?;
        ensure!(
            ["high", "medium", "low"].contains(&confidence.as_str()),
            "sources: unknown confidence {confidence:?}"
        );
        ensure!(
            ["known", "code-search", "atlas", "site-links"].contains(&method.as_str()),
            "sources: unknown method {method:?}"
        );
        sources.entry(contract).or_insert(url);
    }

    let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
    let mut stmt =
        conn.prepare("SELECT DISTINCT target, name FROM aliases ORDER BY target, name")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?;
    for row in rows {
        let (target, name) = row?;
        aliases.entry(target).or_default().push(name);
    }

    let apps = load_apps(&conn)?;

    Ok(StoreData {
        apps,
        docs,
        blocked_contracts,
        blocked_authors,
        contracts,
        edges,
        sources,
        aliases,
    })
}

/// The source app of a contract classified as `kind` (`processed.kind`, the names in
/// `crate::classify`): `Ok(None)` for kinds that give no docs and are no app, an error
/// for a kind this builder doesn't know.
fn builtin_app(kind: &str) -> Result<Option<&'static str>> {
    use crate::classify as c;
    Ok(Some(match kind {
        c::WEBSITE => "website",
        c::FREEBIRD_DIRECTORY | c::FREEBIRD_FEED | c::FREEBIRD_INBOX => "freebird",
        c::RIVER_ROOM => "river",
        c::ASOCIAL_STORE => "asocial",
        c::DELTA_SITE => "delta",
        c::FREENAMES_REGISTRY | c::FREENAMES_ZONE => "freenames",
        c::UNKNOWN | c::ATLAS_INDEX | c::RIVER_POINTER | c::ATLAS_POINTER | c::DELTA_POINTER => {
            return Ok(None);
        }
        other => bail!("processed: unknown contract kind {other:?}"),
    }))
}

/// Every processed contract's app (see [`StoreData::apps`]). An app-owned contract's
/// app is found as the crawler finds it (`Store::app_for_code`): the site shipping its
/// code hash (high confidence first, then by id), labelled by its shortest alias, else
/// its title, else its first 8 id chars; the label's slug is the app's name, or
/// `app-<first 8 id chars, lowercased>` when the slug is empty.
fn load_apps(conn: &Connection) -> Result<HashMap<String, Option<String>>> {
    let mut stmt = conn.prepare(
        "SELECT p.contract_id, p.kind, c.code_hash FROM processed p
         LEFT JOIN contracts c ON c.id = p.contract_id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut site_of = conn.prepare(
        "SELECT site_id FROM app_code WHERE code_hash = ?1
         ORDER BY confidence = 'high' DESC, site_id LIMIT 1",
    )?;
    let mut alias_of = conn.prepare(
        "SELECT name FROM aliases WHERE target = ?1 ORDER BY length(name), name LIMIT 1",
    )?;
    let mut title_of = conn.prepare("SELECT title FROM processed WHERE contract_id = ?1")?;
    let mut apps = HashMap::new();
    for (contract, kind, code_hash) in rows {
        let app = if kind == crate::classify::APP_OWNED {
            let site: Option<String> = match &code_hash {
                Some(h) => site_of.query_row([h], |r| r.get(0)).optional()?,
                None => None,
            };
            match site {
                None => None,
                Some(site) => {
                    let alias: Option<String> =
                        alias_of.query_row([&site], |r| r.get(0)).optional()?;
                    let title: Option<String> = title_of
                        .query_row([&site], |r| r.get(0))
                        .optional()?
                        .flatten();
                    let short: String = site.chars().take(8).collect();
                    let label = alias
                        .or(title.filter(|t| !t.trim().is_empty()))
                        .unwrap_or_else(|| short.clone());
                    let slug = app_slug(&label);
                    Some(if slug.is_empty() {
                        format!("app-{}", short.to_ascii_lowercase())
                    } else {
                        slug
                    })
                }
            }
        } else {
            builtin_app(&kind)?.map(str::to_owned)
        };
        apps.insert(contract, app);
    }
    Ok(apps)
}

fn field(schema: &Schema, name: &str) -> Result<Field> {
    schema
        .get_field(name)
        .with_context(|| format!("tantivy index has no field {name:?}"))
}

/// Text fields indexed with the clover tokenizer, with their [`FIELD_WEIGHTS`]. Each must
/// have a weight and index term frequencies.
fn text_fields(schema: &Schema) -> Result<Vec<(Field, u32)>> {
    let mut out = Vec::new();
    for (f, entry) in schema.fields() {
        let FieldType::Str(opts) = entry.field_type() else {
            continue;
        };
        let Some(indexing) = opts.get_indexing_options() else {
            continue;
        };
        if indexing.tokenizer() != CLOVER_TOKENIZER {
            continue;
        }
        let name = entry.name();
        let weight = FIELD_WEIGHTS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|&(_, w)| w)
            .with_context(|| format!("text field {name:?} has no weight in FIELD_WEIGHTS"))?;
        ensure!(
            indexing.index_option().has_freq(),
            "text field {name:?} is indexed without term frequencies"
        );
        out.push((f, weight));
    }
    Ok(out)
}

fn parse_kind(s: &str) -> Result<DocKind> {
    Ok(match s {
        "page" => DocKind::Page,
        "peep" => DocKind::Peep,
        "profile" => DocKind::Profile,
        "room" => DocKind::Room,
        "app" => DocKind::App,
        other => bail!("unknown doc kind {other:?} in the tantivy index"),
    })
}

/// Start of `text`, whitespace collapsed, at most [`SNIPPET_CHARS`] chars.
pub fn snippet(text: &str) -> String {
    let mut out = String::new();
    let mut chars = 0;
    for word in text.split_whitespace() {
        let sep = usize::from(!out.is_empty());
        let len = word.chars().count();
        if chars + sep + len > SNIPPET_CHARS {
            if out.is_empty() {
                out.extend(word.chars().take(SNIPPET_CHARS));
            }
            break;
        }
        if sep == 1 {
            out.push(' ');
        }
        out.push_str(word);
        chars += sep + len;
    }
    out
}

struct Corpus {
    docs: BTreeMap<u32, (DocMeta, Factors)>,
    /// The manifest's app table.
    apps: Vec<String>,
    docs_without_app: u64,
    /// term → doc → weighted term frequency.
    tfs: HashMap<String, HashMap<u32, u32>>,
    avgdl: f32,
    excluded: Excluded,
}

fn read_corpus(searcher: &Searcher, schema: &Schema, store: &StoreData) -> Result<Corpus> {
    let f_doc_id = field(schema, "doc_id")?;
    let f_contract = field(schema, "contract_id")?;
    let f_title = field(schema, "title")?;
    let f_text = field(schema, "text")?;
    let f_link = field(schema, "link")?;
    let f_kind = field(schema, "kind")?;
    let f_ts = field(schema, "ts")?;
    let f_author = field(schema, "author")?;
    let fields = text_fields(schema)?;
    ensure!(
        !fields.is_empty(),
        "tantivy index has no field using the {CLOVER_TOKENIZER:?} tokenizer"
    );

    let pagerank = pagerank::pagerank(
        store.contracts.iter().map(String::as_str),
        store.edges.iter().map(|(s, d)| (s.as_str(), d.as_str())),
    );

    // Pass 1: stored fields → doc metadata, and each segment's local doc → our doc id.
    let mut excluded = Excluded::default();
    let mut docs: BTreeMap<u32, (DocMeta, Factors)> = BTreeMap::new();
    let mut seg_ids: Vec<Vec<Option<u32>>> = Vec::new();
    // doc id → its app's name.
    let mut doc_apps: HashMap<u32, String> = HashMap::new();
    for (seg_ord, seg) in searcher.segment_readers().iter().enumerate() {
        let mut ids = vec![None; seg.max_doc() as usize];
        for local in 0..seg.max_doc() {
            if seg.is_deleted(local) {
                continue;
            }
            let d: TantivyDocument = searcher.doc(DocAddress::new(seg_ord as u32, local))?;
            let text = |f| d.get_first(f).and_then(|v| v.as_str()).map(str::to_owned);
            let doc_id = d
                .get_first(f_doc_id)
                .and_then(|v| v.as_u64())
                .context("tantivy doc without doc_id")?;
            let contract = text(f_contract)
                .with_context(|| format!("tantivy doc {doc_id} without contract_id"))?;
            let author = text(f_author);
            let Some(store_contract) = store.docs.get(&doc_id) else {
                excluded.not_in_store += 1;
                continue;
            };
            ensure!(
                *store_contract == contract,
                "doc {doc_id}: tantivy says contract {contract}, the store says {store_contract}"
            );
            if store.blocked_contracts.contains(&contract) {
                excluded.blocked_contract += 1;
                continue;
            }
            if author
                .as_ref()
                .is_some_and(|a| store.blocked_authors.contains(a))
            {
                excluded.blocked_author += 1;
                continue;
            }
            let id = u32::try_from(doc_id)
                .with_context(|| format!("doc id {doc_id} does not fit the u32 format"))?;
            let kind =
                parse_kind(&text(f_kind).with_context(|| format!("doc {doc_id} without kind"))?)?;
            let ts = d.get_first(f_ts).and_then(|v| v.as_u64());
            let meta = DocMeta {
                link: text(f_link).with_context(|| format!("doc {doc_id} without link"))?,
                title: text(f_title).unwrap_or_default(),
                snippet: snippet(&text(f_text).unwrap_or_default()),
                kind,
                ts,
                author,
                source: store.sources.get(&contract).cloned(),
                aliases: store.aliases.get(&contract).cloned().unwrap_or_default(),
            };
            let app = store.apps.get(&contract).with_context(|| {
                format!("doc {doc_id}: its contract {contract} has no processed row")
            })?;
            if let Some(app) = app {
                doc_apps.insert(id, app.clone());
            }
            let factors = Factors {
                pagerank: quantize_pagerank(pagerank.get(&contract).copied().unwrap_or(0.0)),
                kind,
                ts,
                dl: 0,     // set from the postings below
                app: None, // set from the app table below
            };
            ensure!(
                docs.insert(id, (meta, factors)).is_none(),
                "doc id {id} is indexed twice in tantivy"
            );
            ids[local as usize] = Some(id);
        }
        seg_ids.push(ids);
    }

    // Pass 2: every posting of every clover-tokenized field: raw term frequencies times
    // the field weight, summed per term and doc. Every token is one occurrence of some
    // term, so the same sums per doc are its weighted length. Deleted docs (replaced
    // copies not merged away yet) have no id and are skipped.
    let mut tfs: HashMap<String, HashMap<u32, u32>> = HashMap::new();
    let mut dls: HashMap<u32, u64> = HashMap::new();
    for &(field, weight) in &fields {
        for (seg, ids) in searcher.segment_readers().iter().zip(&seg_ids) {
            let inverted = seg.inverted_index(field)?;
            let mut terms = inverted.terms().stream()?;
            while terms.advance() {
                let term =
                    std::str::from_utf8(terms.key()).context("non-UTF-8 term in a text field")?;
                let mut postings = inverted
                    .read_postings_from_terminfo(terms.value(), IndexRecordOption::WithFreqs)?;
                let mut local = postings.doc();
                while local != TERMINATED {
                    if let Some(id) = ids[local as usize] {
                        let tf = postings.term_freq() * weight;
                        let per_doc = match tfs.get_mut(term) {
                            Some(m) => m,
                            None => tfs.entry(term.to_owned()).or_default(),
                        };
                        let e = per_doc.entry(id).or_default();
                        *e = e.saturating_add(tf);
                        *dls.entry(id).or_default() += u64::from(tf);
                    }
                    local = postings.advance();
                }
            }
        }
    }
    // The app table: the built-in apps in their fixed order (so their indexes never
    // move), then the other apps with docs, sorted.
    let mut apps: Vec<String> = BUILTIN_APPS.iter().map(|a| a.to_string()).collect();
    let mut extra: Vec<&String> = doc_apps.values().filter(|a| !apps.contains(a)).collect();
    extra.sort();
    extra.dedup();
    let extra: Vec<String> = extra.into_iter().cloned().collect();
    apps.extend(extra);
    ensure!(
        apps.len() <= usize::from(u16::MAX) + 1,
        "{} apps do not fit the u16 app index",
        apps.len()
    );
    let app_index: HashMap<&str, u16> = apps
        .iter()
        .enumerate()
        .map(|(i, a)| (a.as_str(), i as u16))
        .collect();
    let mut docs_without_app = 0;
    for (id, (_, f)) in docs.iter_mut() {
        f.app = doc_apps.get(id).map(|a| app_index[a.as_str()]);
        docs_without_app += u64::from(f.app.is_none());
    }

    let mut total_dl = 0u64;
    for (&id, (_, f)) in docs.iter_mut() {
        let dl = dls.get(&id).copied().unwrap_or(0);
        f.dl = u32::try_from(dl).with_context(|| format!("doc {id}: length {dl} overflows u32"))?;
        total_dl += dl;
    }
    let avgdl = if docs.is_empty() {
        0.0
    } else {
        (total_dl as f64 / docs.len() as f64) as f32
    };
    Ok(Corpus {
        docs,
        apps,
        docs_without_app,
        tfs,
        avgdl,
        excluded,
    })
}

/// A shard payload type: content plus the generation in which it last changed.
trait Generational: Serialize {
    fn set_generation(&mut self, generation: u64);
}

impl Generational for TermShard {
    fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
    }
}

impl Generational for ChunkShard {
    fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
    }
}

impl Generational for FactorShard {
    fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
    }
}

impl Generational for DocShard {
    fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
    }
}

impl Generational for PrefixShard {
    fn set_generation(&mut self, generation: u64) {
        self.generation = generation;
    }
}

/// One encoded shard.
struct Encoded {
    payload: Vec<u8>,
    content: ShardContent,
}

impl AsRef<[u8]> for Encoded {
    fn as_ref(&self) -> &[u8] {
        &self.payload
    }
}

/// Give each of `shards` (named `name(i)`) the generation `prev` records for the same
/// name when its content hash is unchanged, else `generation`, and encode it.
fn encode_shards<T: Generational>(
    shards: Vec<T>,
    name: fn(u32) -> String,
    prev: &HashMap<String, ShardContent>,
    generation: u64,
) -> Result<Vec<Encoded>> {
    let named = shards
        .into_iter()
        .enumerate()
        .map(|(i, s)| (name(i as u32), s));
    encode_named(named, prev, generation)
}

/// [`encode_shards`] for shards with their names.
fn encode_named<T: Generational>(
    shards: impl IntoIterator<Item = (String, T)>,
    prev: &HashMap<String, ShardContent>,
    generation: u64,
) -> Result<Vec<Encoded>> {
    shards
        .into_iter()
        .map(|(name, mut shard)| {
            // Hash the CBOR with the generation zeroed: the content alone.
            shard.set_generation(0);
            let mut cbor = Vec::new();
            ciborium::into_writer(&shard, &mut cbor).context("CBOR of a shard")?;
            let content_hash = payload_hash(&cbor);
            let g = match prev.get(&name) {
                Some(p) if p.content_hash == content_hash => p.generation,
                _ => generation,
            };
            shard.set_generation(g);
            Ok(Encoded {
                payload: encode(&shard),
                content: ShardContent {
                    content_hash,
                    generation: g,
                },
            })
        })
        .collect()
}

fn kind_report(shards: &[Encoded], generation: u64) -> KindReport {
    kind_report_of(shards, generation)
}

fn kind_report_of<'a>(
    shards: impl IntoIterator<Item = &'a Encoded>,
    generation: u64,
) -> KindReport {
    let shards: Vec<&Encoded> = shards.into_iter().collect();
    let sizes: Vec<usize> = shards.iter().map(|s| s.payload.len()).collect();
    KindReport {
        count: shards.len() as u32,
        total_bytes: sizes.iter().sum::<usize>() as u64,
        p95_bytes: sizing::p95(&sizes) as u64,
        max_bytes: sizes.iter().copied().max().unwrap_or(0) as u64,
        changed: shards
            .iter()
            .filter(|s| s.content.generation == generation)
            .count() as u32,
    }
}

/// Run a build: read the crawl, write the shards to `opts.out`, record the generation in
/// `state`. Returns the report (also written to `<out>/report.json`).
pub fn build(state: &BuildState, opts: &Options) -> Result<Report> {
    let store = load_store(opts.crawl_db, opts.processed_db)?;
    ensure!(
        opts.index_dir.join("meta.json").exists(),
        "no tantivy index in {}",
        opts.index_dir.display()
    );
    let index = Index::open_in_dir(opts.index_dir)
        .with_context(|| format!("opening tantivy index in {}", opts.index_dir.display()))?;
    let searcher = index.reader()?.searcher();
    let corpus = read_corpus(&searcher, &index.schema(), &store)?;

    let last = state.last_build()?;
    let generation = last.map_or(1, |l| l.generation + 1);
    let prev = last.map(|l| l.counts).unwrap_or_default();
    let prev_contents = state.shard_contents()?;

    let postings: BTreeMap<String, Postings> = corpus
        .tfs
        .into_iter()
        .map(|(term, docs)| {
            let p = docs
                .into_iter()
                .map(|(doc, tf)| {
                    let tf = u16::try_from(tf).unwrap_or(u16::MAX);
                    let dl = corpus.docs[&doc].1.dl;
                    Posting {
                        doc,
                        tf,
                        proxy: quantize_proxy(proxy(tf, dl)),
                    }
                })
                .collect();
            (term, Postings::new(p))
        })
        .collect();

    let n_text_terms = postings.len() as u64;
    let type_terms = type_terms(&corpus.docs, &corpus.apps, opts.now_ms);
    let n_type_terms = type_terms.len() as u64;
    let mut postings = postings;
    for (term, p) in type_terms {
        ensure!(
            !postings.contains_key(&term),
            "type term {term:?} collides with a text term"
        );
        postings.insert(term, p);
    }

    // Every posting is kept: a term's entry holds the first CHUNK_POSTINGS, chunk shards
    // the rest. Each chunk keeps its previous generation if its content is unchanged, and
    // the entry records the generation of each of its chunks.
    let mut terms: BTreeMap<String, TermEntry> = BTreeMap::new();
    let mut chunks: Vec<(String, ChunkShard)> = Vec::new();
    for (term, p) in postings {
        let (entry, more) = split_term(&term, p, generation);
        chunks.extend(more.into_iter().map(|c| (term.clone(), c)));
        terms.insert(term, entry);
    }
    let mut chunk_names: HashMap<String, &str> = HashMap::new();
    for (term, c) in &chunks {
        if let Some(other) = chunk_names.insert(chunk_shard_name(term, c.k), term) {
            bail!("terms {other:?} and {term:?} hash to the same chunk shard names");
        }
    }
    let n_chunked_terms = terms.values().filter(|e| !e.chunks.is_empty()).count() as u64;
    let chunk_terms: Vec<(String, u32)> = chunks.iter().map(|(t, c)| (t.clone(), c.k)).collect();
    let chunk_shards = encode_named(
        chunks
            .into_iter()
            .map(|(term, c)| (chunk_shard_name(&term, c.k), c)),
        &prev_contents,
        generation,
    )?;
    let mut chunk_files: Vec<(String, Encoded)> = Vec::with_capacity(chunk_shards.len());
    for ((term, k), e) in chunk_terms.into_iter().zip(chunk_shards) {
        ensure!(
            e.payload.len() <= sizing::MAX_SHARD_BYTES,
            "chunk {k} of term {term:?} is {} bytes, more than {}",
            e.payload.len(),
            sizing::MAX_SHARD_BYTES
        );
        terms.get_mut(&term).expect("chunks come from terms").chunks[k as usize - 1] =
            e.content.generation;
        chunk_files.push((chunk_shard_name(&term, k), e));
    }

    let (n_term, term_shards) = sizing::choose_count(prev.term, sizing::P95_LIMIT, |n| {
        let mut shards: Vec<TermShard> = (0..n)
            .map(|_| TermShard {
                generation,
                terms: BTreeMap::new(),
            })
            .collect();
        for (term, p) in &terms {
            shards[term_shard_of(term, n) as usize]
                .terms
                .insert(term.clone(), p.clone());
        }
        encode_shards(shards, term_shard_name, &prev_contents, generation)
    })?;
    let (n_factor, factor_shards) = sizing::choose_count(prev.factor, sizing::P95_LIMIT, |n| {
        let mut shards: Vec<FactorShard> = (0..n)
            .map(|_| FactorShard {
                generation,
                docs: BTreeMap::new(),
            })
            .collect();
        for (&id, (_, f)) in &corpus.docs {
            shards[factor_shard_of(id, n) as usize].docs.insert(id, *f);
        }
        encode_shards(shards, factor_shard_name, &prev_contents, generation)
    })?;
    let (n_doc, doc_shards) = sizing::choose_count(prev.doc, sizing::P95_LIMIT, |n| {
        let mut shards: Vec<DocShard> = (0..n)
            .map(|_| DocShard {
                generation,
                docs: BTreeMap::new(),
            })
            .collect();
        for (&id, (m, _)) in &corpus.docs {
            shards[doc_shard_of(id, n) as usize]
                .docs
                .insert(id, m.clone());
        }
        encode_shards(shards, doc_shard_name, &prev_contents, generation)
    })?;
    let prefixes = completion_table(
        terms
            .iter()
            .filter(|(t, _)| !t.starts_with(TYPE_TERM_PREFIX))
            .map(|(t, e)| (t.as_str(), e.df)),
    );
    let (n_prefix, prefix_shards) = sizing::choose_count(prev.prefix, sizing::P95_LIMIT, |n| {
        let mut shards: Vec<PrefixShard> = (0..n)
            .map(|_| PrefixShard {
                generation,
                prefixes: BTreeMap::new(),
            })
            .collect();
        for (prefix, completions) in &prefixes {
            shards[prefix_shard_of(prefix, n) as usize]
                .prefixes
                .insert(prefix.clone(), completions.clone());
        }
        encode_shards(shards, prefix_shard_name, &prev_contents, generation)
    })?;

    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        generation,
        tokenizer_version: TOKENIZER_VERSION,
        n_term_shards: n_term,
        n_doc_shards: n_doc,
        n_factor_shards: n_factor,
        n_prefix_shards: n_prefix,
        n_docs: corpus.docs.len() as u64,
        avgdl: corpus.avgdl,
        weights: Weights::default(),
        built_at: opts.now_ms,
        shard_generations: ShardGenerations {
            term: term_shards.iter().map(|s| s.content.generation).collect(),
            factor: factor_shards.iter().map(|s| s.content.generation).collect(),
            doc: doc_shards.iter().map(|s| s.content.generation).collect(),
            prefix: prefix_shards.iter().map(|s| s.content.generation).collect(),
        },
        apps: corpus.apps.clone(),
    };
    manifest
        .check()
        .map_err(|e| anyhow::anyhow!("built an invalid manifest: {e}"))?;

    // (name, payload, generation), manifest first.
    let mut files: Vec<(String, Vec<u8>, u64)> = Vec::new();
    let report = Report {
        generation,
        built_at: opts.now_ms,
        n_docs: manifest.n_docs,
        n_terms: n_text_terms,
        n_type_terms,
        n_chunked_terms,
        apps: corpus.apps,
        docs_without_app: corpus.docs_without_app,
        n_prefixes: prefixes.len() as u64,
        avgdl: manifest.avgdl,
        excluded: corpus.excluded,
        term_shards: kind_report(&term_shards, generation),
        chunk_shards: kind_report_of(chunk_files.iter().map(|(_, e)| e), generation),
        factor_shards: kind_report(&factor_shards, generation),
        doc_shards: kind_report(&doc_shards, generation),
        prefix_shards: kind_report(&prefix_shards, generation),
        shards: BTreeMap::new(),
    };
    files.push((MANIFEST_SHARD.to_string(), encode(&manifest), generation));
    let mut contents: Vec<(String, ShardContent)> = Vec::new();
    for (name, s) in chunk_files {
        files.push((name.clone(), s.payload, s.content.generation));
        contents.push((name, s.content));
    }
    for (shards, name) in [
        (term_shards, term_shard_name as fn(u32) -> String),
        (factor_shards, factor_shard_name),
        (doc_shards, doc_shard_name),
        (prefix_shards, prefix_shard_name),
    ] {
        for (i, s) in shards.into_iter().enumerate() {
            let name = name(i as u32);
            files.push((name.clone(), s.payload, s.content.generation));
            contents.push((name, s.content));
        }
    }
    let report = Report {
        shards: files
            .iter()
            .map(|(name, p, g)| {
                (
                    name.clone(),
                    ShardReport {
                        bytes: p.len() as u64,
                        hash: payload_hash(p),
                        generation: *g,
                    },
                )
            })
            .collect(),
        ..report
    };

    write_output(opts.out, &files, &report)?;
    state.record_build(
        generation,
        opts.now_ms,
        Counts {
            term: n_term,
            factor: n_factor,
            doc: n_doc,
            prefix: n_prefix,
        },
        manifest.n_docs,
        opts.out,
        &contents,
    )?;
    Ok(report)
}

/// The postings of the synthetic type terms (`clover_index::type_term`): for each kind
/// and app with docs, every doc of that type with `tf` 0 and `(1 + α·pagerank) ·
/// freshness` at `now_ms`, scaled by `1/(1 + α)`, as the proxy. A kind and an app of the
/// same name are one type.
fn type_terms(
    docs: &BTreeMap<u32, (DocMeta, Factors)>,
    apps: &[String],
    now_ms: u64,
) -> BTreeMap<String, Postings> {
    let w = Weights::default();
    let mut by_type: BTreeMap<&str, BTreeMap<u32, u16>> = BTreeMap::new();
    for (&id, (_, f)) in docs {
        let quality = (1.0 + w.alpha * dequantize_pagerank(f.pagerank))
            * freshness(f.kind, f.ts, now_ms, &w)
            / (1.0 + w.alpha);
        let q = quantize_proxy(quality);
        let app = f.app.map(|i| apps[usize::from(i)].as_str());
        for ty in [Some(f.kind.name()), app].into_iter().flatten() {
            by_type.entry(ty).or_default().insert(id, q);
        }
    }
    by_type
        .into_iter()
        .map(|(ty, docs)| {
            let postings = docs
                .into_iter()
                .map(|(doc, proxy)| Posting { doc, tf: 0, proxy })
                .collect();
            (type_term(ty), Postings::new(postings))
        })
        .collect()
}

/// Write into `<out>.partial`, then swap it in place of `out`. An existing `out` is only
/// replaced if it is empty or holds a previous build (has a report).
fn write_output(out: &Path, files: &[(String, Vec<u8>, u64)], report: &Report) -> Result<()> {
    if out.exists() {
        let empty = std::fs::read_dir(out)
            .with_context(|| format!("reading {}", out.display()))?
            .next()
            .is_none();
        ensure!(
            empty || out.join(REPORT_FILE).exists(),
            "{} exists and is not a build output; refusing to replace it",
            out.display()
        );
    }
    let mut partial = out.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    if partial.exists() {
        std::fs::remove_dir_all(&partial)
            .with_context(|| format!("removing {}", partial.display()))?;
    }
    for (name, payload, _) in files {
        let path = partial.join(name);
        std::fs::create_dir_all(path.parent().expect("shard path has a parent"))?;
        std::fs::write(&path, payload).with_context(|| format!("writing {}", path.display()))?;
    }
    std::fs::write(
        partial.join(REPORT_FILE),
        serde_json::to_vec_pretty(report)?,
    )?;
    if out.exists() {
        std::fs::remove_dir_all(out).with_context(|| format!("removing {}", out.display()))?;
    }
    std::fs::rename(&partial, out)
        .with_context(|| format!("renaming {} to {}", partial.display(), out.display()))?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;

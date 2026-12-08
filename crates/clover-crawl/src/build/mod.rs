//! `clover-search build`: turn the processed data (`processed.sqlite`, with
//! `crawl.sqlite` attached for contracts and the blocklist, and the tantivy index) into
//! an index snapshot of format v6 (DESIGN §5, §12): content-addressed chunks in
//! `<out>/chunks/<blake3 hex>`, the manifest listing them in `<out>/manifest`, and a
//! JSON build report.
//!
//! * Postings are read straight from tantivy's term dictionaries: a term's posting for
//!   a doc holds its weighted term frequency (the raw frequency in each clover-tokenized
//!   field times the field's [`FIELD_WEIGHTS`] entry, summed) and the doc's passage
//!   where the term occurs most. Every doc has two synthetic type terms
//!   (`clover_index::type_term`), its kind and its source app.
//! * Terms are hashed into buckets; each bucket is laid out by
//!   `clover_index::layout_bucket` into a head chunk (tier A, with the docs' inputs,
//!   titles and teasers) and tier chunks (tiers B and C with their docs' inputs). The
//!   bucket count is a power of two that never shrinks, chosen so head chunks stay
//!   within [`P95_LIMIT`] (p95) and [`MAX_CHUNK_BYTES`].
//! * Every text term with its `df` goes into ordered range chunks (prefix completion).
//! * Every doc's text is split into passages (`clover_index::split_passages`), packed
//!   with the doc's display metadata into passage blocks compressed with a zstd
//!   dictionary. The dictionary is trained on the corpus at a full build (`--full`, or
//!   when none is stored) and kept in `build.sqlite` otherwise; so are the block
//!   boundaries, so an unchanged block keeps its bytes and address.
//! * Docs are excluded when their contract or author is blocklisted, or when the store
//!   has no doc row for them (noindex docs never get one).

pub mod pagerank;
pub mod sizing;
pub mod state;

mod local_query;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use clover_index::{
    AuthorNames, BUILTIN_APPS, BlockDoc, BlockRef, BucketRef, ChunkHash, ChunkKind, Display,
    DocInputs, DocKind, DocMeta, FORMAT_VERSION, GraphNode, LinkGraph, MANIFEST_SHARD, Manifest,
    Media, NSFW, PassageBlock, Posting, Preview, RangeRef, ReadRef, Summary, TOKENIZER_VERSION,
    TYPE_TERM_PREFIX, TopSite, TopSites, Weights, app_slug, bucket_of, cut_ranges, cut_words,
    encode, encode_with_dict, layout_bucket, quantize_quality, split_passages, teaser, to_cbor,
    tokenize, train_dictionary, type_term,
};
use rayon::prelude::*;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use tantivy::postings::Postings as _;
use tantivy::schema::{Field, FieldType, IndexRecordOption, Schema, Value};
use tantivy::{DocAddress, DocSet, Index, Searcher, TERMINATED, TantivyDocument};

pub use local_query::{BuiltHit, BuiltResults, query_built, query_built_with};
pub use sizing::{MAX_CHUNK_BYTES, P95_LIMIT};
pub use state::BuildState;

/// Name of the tokenizer `text_index` registers for full-text fields; fields indexed
/// with it are the ones turned into postings.
const CLOVER_TOKENIZER: &str = "clover";

/// Weight of each clover-tokenized field: a term occurrence there counts this many
/// times towards the doc's term frequency and length. A clover-tokenized field missing
/// here fails the build.
pub const FIELD_WEIGHTS: [(&str, u32); 5] = [
    ("title", 2),
    ("text", 1),
    ("aliases", 2),
    ("source", 1),
    ("tags", 2),
];

/// Share of a doc's static quality from its LLM relevancy; the rest is its contract's
/// PageRank percentile (DESIGN §4, user decision 2026-12-06).
pub const LLM_SHARE: f32 = 0.5;
/// LLM relevancy of a doc not judged yet: the middle of the scale.
const UNJUDGED: f32 = 0.5;

/// Inline titles (tier A) are cut to this many chars; the passage blocks hold all of it.
pub const TITLE_CHARS: usize = 120;

/// Passage blocks are filled to about this many bytes of CBOR (before compression)…
pub const BLOCK_RAW_TARGET: usize = 256 * 1024;
/// …and a block kept from the last build is split when it grows past this.
pub const BLOCK_RAW_MAX: usize = 512 * 1024;
/// Range chunks hold about this many bytes of terms.
pub const RANGE_RAW_TARGET: usize = 256 * 1024;
/// At most this many bytes of docs (CBOR) train the dictionary.
pub const DICT_SAMPLE_BYTES: usize = 32 << 20;

/// Name of the build report in the output directory.
pub const REPORT_FILE: &str = "report.json";
/// Directory of the chunk files in the output directory.
pub const CHUNKS_DIR: &str = "chunks";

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
    /// Full rebuild: retrain the passage dictionary and re-cut every passage block.
    pub full: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub generation: u64,
    pub built_at: u64,
    pub n_docs: u64,
    pub n_terms: u64,
    /// Synthetic type terms (one per kind and app with docs).
    pub n_type_terms: u64,
    /// Terms with postings beyond tier A (in tier chunks).
    pub n_tiered_terms: u64,
    pub n_buckets: u32,
    pub n_passages: u64,
    /// The manifest's app table.
    pub apps: Vec<String>,
    /// Docs of app-owned contracts whose app is no longer known (no app, kind only).
    pub docs_without_app: u64,
    pub avgdl: f32,
    pub excluded: Excluded,
    /// The passage dictionary was (re)trained by this build.
    pub dictionary_trained: bool,
    pub manifest_bytes: u64,
    /// Per chunk kind (`head`, `tier`, `range`, `passages`, `dictionary`).
    pub chunks: BTreeMap<String, KindReport>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Excluded {
    pub blocked_contract: u64,
    pub blocked_author: u64,
    /// In tantivy but without a doc row in the store (noindex, or removed since).
    pub not_in_store: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindReport {
    pub count: u32,
    pub total_bytes: u64,
    pub p95_bytes: u64,
    pub max_bytes: u64,
    /// Chunks the previous build in the output directory did not have.
    pub new: u32,
}

/// BLAKE3 hex of a payload, as recorded for the published manifest.
pub fn payload_hash(payload: &[u8]) -> String {
    blake3::hash(payload).to_hex().to_string()
}

/// Everything the crawl store contributes.
struct StoreData {
    /// doc_id → contract id, for every doc with a doc row.
    docs: HashMap<u64, String>,
    /// doc_id → its key within its contract.
    items: HashMap<u64, String>,
    /// contract id → its kind (`processed.kind`).
    kinds: HashMap<String, String>,
    /// contract id → its main doc's title (`processed.title`), where it has one.
    titles: HashMap<String, String>,
    /// Docs flagged not safe for work.
    nsfw: HashSet<u64>,
    /// Doc → the contract holding the media file it previews.
    previews: HashMap<u64, String>,
    /// Doc → what it is, when no previewed file says it (`Doc::media`).
    doc_media: HashMap<u64, Media>,
    /// Contract → the media file its state is.
    media: HashMap<String, Preview>,
    blocked_contracts: HashSet<String>,
    blocked_authors: HashSet<String>,
    contracts: Vec<String>,
    edges: Vec<(String, String)>,
    /// contract id → best source repo URL.
    sources: HashMap<String, String>,
    /// contract id → alias names, sorted.
    aliases: HashMap<String, Vec<String>>,
    /// Authors' display names.
    names: AuthorNames,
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

    let mut docs = HashMap::new();
    let mut items = HashMap::new();
    let mut stmt = conn.prepare("SELECT doc_id, contract_id, item_key FROM docs")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)? as u64,
            r.get::<_, String>(1)?,
            r.get(2)?,
        ))
    })?;
    for row in rows {
        let (doc, contract, item) = row?;
        docs.insert(doc, contract);
        items.insert(doc, item);
    }
    let kinds = conn
        .prepare("SELECT contract_id, kind FROM processed")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let titles = conn
        .prepare("SELECT contract_id, title FROM processed WHERE title <> ''")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let nsfw = conn
        .prepare("SELECT doc_id FROM docs WHERE nsfw")?
        .query_map([], |r| Ok(r.get::<_, i64>(0)? as u64))?
        .collect::<rusqlite::Result<_>>()?;
    let previews = conn
        .prepare("SELECT doc_id, preview FROM docs WHERE preview IS NOT NULL")?
        .query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let doc_media = conn
        .prepare("SELECT doc_id, media FROM docs WHERE media IS NOT NULL")?
        .query_map([], |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?))
        })?
        .filter_map(|r| match r {
            Ok((id, name)) => Media::ALL
                .into_iter()
                .find(|m| m.name() == name)
                .map(|m| Ok((id, m))),
            Err(e) => Some(Err(e)),
        })
        .collect::<rusqlite::Result<_>>()?;
    let media = conn
        .prepare("SELECT contract_id, mime, width, height, blurhash, file FROM media")?
        .query_map([], |r| {
            let contract: String = r.get(0)?;
            Ok((
                contract.clone(),
                Preview {
                    contract,
                    mime: r.get(1)?,
                    width: r.get(2)?,
                    height: r.get(3)?,
                    blurhash: r.get(4)?,
                    file: r.get(5)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let strings = |sql: &str| -> Result<Vec<String>> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    let blocked_contracts: HashSet<String> =
        // Contracts blacklisted by accepted reports (DESIGN.md §14) too: their docs are
        // left out at processing, and this keeps them out as previews and links.
        strings(
            "SELECT contract_id FROM blocklist WHERE contract_id IS NOT NULL
             UNION SELECT contract_id FROM report_state WHERE item_key IS NULL AND blacklisted",
        )?
            .into_iter()
            .collect();
    let blocked_authors: HashSet<String> =
        strings("SELECT author FROM blocklist WHERE author IS NOT NULL")?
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

    // An author several contracts name gets the first contract's name; none from blocked
    // contracts or for blocked authors.
    let mut names: Vec<(String, String)> = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT author, name, contract_id FROM author_names ORDER BY author, contract_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (author, name, contract) = row?;
        if blocked_contracts.contains(&contract)
            || blocked_authors.contains(&author)
            || names.last().is_some_and(|(a, _)| *a == author)
        {
            continue;
        }
        let name: String = name.chars().take(MAX_NAME_CHARS).collect();
        names.push((author, name));
    }

    let apps = load_apps(&conn)?;

    Ok(StoreData {
        apps,
        docs,
        items,
        kinds,
        titles,
        nsfw,
        previews,
        doc_media,
        media,
        blocked_contracts,
        blocked_authors,
        contracts,
        edges,
        sources,
        aliases,
        names: AuthorNames { names },
    })
}

/// Longer names are cut: a name labels, it does not hold text.
const MAX_NAME_CHARS: usize = 64;

/// The source app of a contract classified as `kind` (`processed.kind`, the names in
/// `crate::classify`): `Ok(None)` for kinds that give no docs and are no app, an error
/// for a kind this builder doesn't know.
fn builtin_app(kind: &str) -> Result<Option<&'static str>> {
    use crate::classify as c;
    Ok(Some(match kind {
        c::WEBSITE => "website",
        c::FREEBIRD_DIRECTORY | c::FREEBIRD_FEED | c::FREEBIRD_INBOX => "freebird",
        c::RIVER_ROOM => "river",
        c::RADICA_FEED | c::RADICA_LOG | c::RADICA_MEDIA => "radica",
        c::CALLIOPE_BOARD | c::CALLIOPE_THREAD | c::CALLIOPE_BLOB => "calliope",
        c::PIXIE_IMAGE | c::PIXIE_SEALED | c::PIXIE_ALBUM => "pixie",
        c::ASOCIAL_STORE => "asocial",
        c::DELTA_SITE => "delta",
        c::FEED => "feed",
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

/// One indexed doc.
struct DocData {
    meta: DocMeta,
    inputs: DocInputs,
    passages: Vec<String>,
    teaser: String,
}

struct Corpus {
    docs: BTreeMap<u32, DocData>,
    /// The manifest's app table.
    apps: Vec<String>,
    docs_without_app: u64,
    /// Every term's postings (type terms included), unsorted.
    postings: HashMap<String, Vec<Posting>>,
    n_text_terms: u64,
    n_type_terms: u64,
    avgdl: f32,
    excluded: Excluded,
    top_sites: Vec<TopSite>,
    graph: LinkGraph,
    names: AuthorNames,
}

/// Each contract's PageRank as a percentile in `[0, 1]`: the share of contracts ranked
/// strictly lower, so ties share one.
fn percentiles(pagerank: &HashMap<String, f32>) -> HashMap<String, f32> {
    let mut sorted: Vec<f32> = pagerank.values().copied().collect();
    sorted.sort_by(f32::total_cmp);
    let top = (sorted.len().max(2) - 1) as f32;
    pagerank
        .iter()
        .map(|(c, &p)| (c.clone(), sorted.partition_point(|&x| x < p) as f32 / top))
        .collect()
}

/// The link graph in as few chunks as fit (none when it is empty).
fn graph_chunks(g: &LinkGraph) -> Result<Vec<Chunk>> {
    if g.nodes.is_empty() {
        return Ok(vec![]);
    }
    for n in 1..=g.nodes.len() {
        let parts: Vec<Chunk> = g
            .split(n)
            .iter()
            .map(|p| Chunk::new(ChunkKind::Graph, encode(p)))
            .collect();
        if parts.iter().all(|c| c.state.len() <= MAX_CHUNK_BYTES) {
            return Ok(parts);
        }
    }
    bail!("a single contract's links are more than {MAX_CHUNK_BYTES} bytes")
}

/// Every processed contract that is not blocked, and the links between them.
fn link_graph(store: &StoreData, pagerank: &HashMap<String, f32>) -> LinkGraph {
    let mut ids: Vec<&String> = store
        .kinds
        .keys()
        .filter(|c| !store.blocked_contracts.contains(*c))
        .collect();
    ids.sort();
    let index: HashMap<&str, u32> = ids
        .iter()
        .enumerate()
        .map(|(i, c)| (&c[..], i as u32))
        .collect();
    let mut edges: Vec<(u32, u32)> = store
        .edges
        .iter()
        .filter_map(|(s, d)| Some((*index.get(s.as_str())?, *index.get(d.as_str())?)))
        .filter(|(s, d)| s != d)
        .collect();
    edges.sort_unstable();
    edges.dedup();
    LinkGraph {
        nodes: ids
            .into_iter()
            .map(|c| GraphNode {
                id: c.clone(),
                title: store.titles.get(c).cloned().unwrap_or_default(),
                kind: store.kinds[c].clone(),
                rank: pagerank.get(c).copied().unwrap_or(0.0),
            })
            .collect(),
        edges,
    }
}

/// How many sites the top sites list holds.
const TOP_SITES: usize = 100;
/// Words of indexed text a site needs to be a top site: drops shared assets (a nav
/// script every page of a series includes) whose inbound links lift their PageRank.
// ponytail: word floor, tell `<script src>` from `<a href>` links if it misfires.
#[cfg(not(test))]
const TOP_SITE_MIN_WORDS: usize = 30;
#[cfg(test)]
const TOP_SITE_MIN_WORDS: usize = 8;

/// The [`TOP_SITES`] websites with indexed docs ranked highest by link-graph PageRank
/// (then more docs, then id). Each is described by its `index.html` doc, else its first.
fn top_sites(
    docs: &BTreeMap<u32, DocData>,
    store: &StoreData,
    pagerank: &HashMap<String, f32>,
) -> Vec<TopSite> {
    let mut sites: HashMap<&str, (u32, usize, &DocData)> = HashMap::new();
    for (id, d) in docs {
        let Some(contract) = store.docs.get(&u64::from(*id)) else {
            continue;
        };
        if store.apps.get(contract).and_then(Option::as_deref) != Some("website") {
            continue;
        }
        let main = format!("freenet:{contract}/index.html");
        let e = sites.entry(contract).or_insert((0, 0, d));
        e.0 += 1;
        e.1 += d
            .passages
            .iter()
            .map(|p| p.split_whitespace().count())
            .sum::<usize>();
        if d.meta.link == main {
            e.2 = d;
        }
    }
    let rank = |c: &str| pagerank.get(c).copied().unwrap_or(0.0);
    let mut ranked: Vec<_> = sites
        .into_iter()
        .filter(|(_, (_, words, _))| *words >= TOP_SITE_MIN_WORDS)
        .map(|(c, (pages, _, d))| (c, (pages, d)))
        .collect();
    ranked.sort_by(|(a, (na, _)), (b, (nb, _))| {
        rank(b).total_cmp(&rank(a)).then(nb.cmp(na)).then(a.cmp(b))
    });
    ranked
        .into_iter()
        .take(TOP_SITES)
        .map(|(c, (pages, d))| TopSite {
            id: c.to_owned(),
            title: d.meta.title.clone(),
            description: d.teaser.clone(),
            link: format!("freenet:{c}/"),
            aliases: d.meta.aliases.clone(),
            source: d.meta.source.clone(),
            pages,
        })
        .collect()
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
    // Optional: indexes built before LLM judgments have none.
    let f_llm = schema.get_field("llm").ok();
    let fields = text_fields(schema)?;
    ensure!(
        !fields.is_empty(),
        "tantivy index has no field using the {CLOVER_TOKENIZER:?} tokenizer"
    );

    let pagerank = pagerank::pagerank(
        store.contracts.iter().map(String::as_str),
        store.edges.iter().map(|(s, d)| (s.as_str(), d.as_str())),
    );
    let percentile = percentiles(&pagerank);

    // Pass 1: stored fields → doc metadata and passages, and each segment's local doc →
    // our doc id.
    let mut excluded = Excluded::default();
    let mut docs: BTreeMap<u32, DocData> = BTreeMap::new();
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
            let body = text(f_text).unwrap_or_default();
            let judgment = f_llm
                .and_then(|f| d.get_first(f))
                .and_then(|v| v.as_str())
                .and_then(crate::llm::Judgment::parse);
            // A preview whose contract was not found to be media (not crawled yet, or
            // not a file) is left out.
            let preview = store
                .previews
                .get(&doc_id)
                .and_then(|c| store.media.get(c))
                .cloned();
            let media = preview
                .as_ref()
                .and_then(|p| Media::of_mime(&p.mime))
                .or_else(|| store.doc_media.get(&doc_id).copied());
            let meta = DocMeta {
                link: text(f_link).with_context(|| format!("doc {doc_id} without link"))?,
                title: text(f_title).unwrap_or_default(),
                kind,
                ts,
                author,
                source: store.sources.get(&contract).cloned(),
                aliases: store.aliases.get(&contract).cloned().unwrap_or_default(),
                preview,
                read: store.kinds.get(&contract).map(|kind| ReadRef {
                    contract: contract.clone(),
                    kind: kind.clone(),
                    item: store.items.get(&doc_id).cloned().unwrap_or_default(),
                }),
                llm: judgment.as_ref().map(|j| Summary {
                    title: j.title.clone(),
                    description: j.description.clone(),
                    tags: j.tags.clone(),
                }),
            };
            let app = store.apps.get(&contract).with_context(|| {
                format!("doc {doc_id}: its contract {contract} has no processed row")
            })?;
            if let Some(app) = app {
                doc_apps.insert(id, app.clone());
            }
            let inputs = DocInputs {
                dl: 0, // set from the postings below
                quality: quantize_quality(
                    (1.0 - LLM_SHARE) * percentile.get(&contract).copied().unwrap_or(0.0)
                        + LLM_SHARE
                            * judgment
                                .as_ref()
                                .map_or(UNJUDGED, |j| f32::from(j.score()) / 100.0),
                ),
                kind,
                app: None, // set from the app table below
                ts,
                nsfw: store.nsfw.contains(&doc_id) || judgment.as_ref().is_some_and(|j| j.nsfw),
                media,
            };
            let data = DocData {
                meta,
                inputs,
                teaser: teaser(&body),
                passages: split_passages(&body),
            };
            ensure!(
                docs.insert(id, data).is_none(),
                "doc id {id} is indexed twice in tantivy"
            );
            ids[local as usize] = Some(id);
        }
        seg_ids.push(ids);
    }

    // Pass 2: every posting of every clover-tokenized field: raw term frequencies times
    // the field weight, per doc. Deleted docs (replaced copies not merged away yet) have
    // no id and are skipped.
    let mut terms: Vec<String> = vec![];
    let mut term_ids: HashMap<String, u32> = HashMap::new();
    let mut by_doc: HashMap<u32, Vec<(u32, u32)>> = HashMap::new();
    for &(field, weight) in &fields {
        for (seg, ids) in searcher.segment_readers().iter().zip(&seg_ids) {
            let inverted = seg.inverted_index(field)?;
            let mut stream = inverted.terms().stream()?;
            while stream.advance() {
                let term =
                    std::str::from_utf8(stream.key()).context("non-UTF-8 term in a text field")?;
                let mut postings = inverted
                    .read_postings_from_terminfo(stream.value(), IndexRecordOption::WithFreqs)?;
                let mut tid = None;
                let mut local = postings.doc();
                while local != TERMINATED {
                    if let Some(id) = ids[local as usize] {
                        let t = *tid.get_or_insert_with(|| match term_ids.get(term) {
                            Some(&t) => t,
                            None => {
                                let t = terms.len() as u32;
                                terms.push(term.to_owned());
                                term_ids.insert(term.to_owned(), t);
                                t
                            }
                        });
                        by_doc
                            .entry(id)
                            .or_default()
                            .push((t, postings.term_freq() * weight));
                    }
                    local = postings.advance();
                }
            }
        }
    }

    // Per doc: merge the fields, its length, and each term's best passage.
    let per_doc: Vec<DocPostings> = by_doc
        .into_par_iter()
        .map(|(doc, mut tfs)| {
            tfs.sort_unstable_by_key(|t| t.0);
            let mut merged: Vec<(u32, u32)> = Vec::with_capacity(tfs.len());
            for (t, tf) in tfs {
                match merged.last_mut() {
                    Some(last) if last.0 == t => last.1 = last.1.saturating_add(tf),
                    _ => merged.push((t, tf)),
                }
            }
            let dl: u32 = merged.iter().fold(0u32, |a, t| a.saturating_add(t.1));
            // term → (passage, occurrences there), the first passage with the most.
            let mut best: HashMap<&str, (u32, u32)> = HashMap::new();
            let passages = &docs[&doc].passages;
            for (pi, p) in passages.iter().enumerate() {
                let mut here: HashMap<String, u32> = HashMap::new();
                for t in tokenize(p) {
                    *here.entry(t).or_default() += 1;
                }
                for (t, n) in here {
                    if let Some(&tid) = term_ids.get(&t) {
                        let e = best
                            .entry(terms[tid as usize].as_str())
                            .or_insert((pi as u32, 0));
                        if n > e.1 {
                            *e = (pi as u32, n);
                        }
                    }
                }
            }
            let postings = merged
                .into_iter()
                .map(|(t, tf)| {
                    let passage = best.get(terms[t as usize].as_str()).map_or(0, |b| b.0);
                    (
                        t,
                        Posting {
                            doc,
                            passage,
                            tf: u16::try_from(tf).unwrap_or(u16::MAX),
                        },
                    )
                })
                .collect();
            (doc, dl, postings)
        })
        .collect();
    let mut postings: Vec<Vec<Posting>> = vec![vec![]; terms.len()];
    for (doc, dl, ps) in per_doc {
        docs.get_mut(&doc)
            .expect("postings come from docs")
            .inputs
            .dl = dl;
        for (t, p) in ps {
            postings[t as usize].push(p);
        }
    }
    let mut postings: HashMap<String, Vec<Posting>> = terms.into_iter().zip(postings).collect();
    let n_text_terms = postings.len() as u64;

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
    let mut total_dl = 0u64;
    let mut type_postings: BTreeMap<String, Vec<Posting>> = BTreeMap::new();
    for (&id, d) in docs.iter_mut() {
        d.inputs.app = doc_apps.get(&id).map(|a| app_index[a.as_str()]);
        docs_without_app += u64::from(d.inputs.app.is_none());
        total_dl += u64::from(d.inputs.dl);
        // Its type terms: its kind, its app (a kind and an app of the same name are
        // one type) and nsfw if flagged.
        let mut types = vec![d.inputs.kind.name()];
        if let Some(a) = d.inputs.app {
            let a = apps[usize::from(a)].as_str();
            if !types.contains(&a) {
                types.push(a);
            }
        }
        if d.inputs.nsfw && !types.contains(&NSFW) {
            types.push(NSFW);
        }
        if let Some(m) = d.inputs.media
            && !types.contains(&m.name())
        {
            types.push(m.name());
        }
        for ty in types {
            type_postings
                .entry(type_term(ty))
                .or_default()
                .push(Posting {
                    doc: id,
                    passage: 0,
                    tf: 0,
                });
        }
    }
    let n_type_terms = type_postings.len() as u64;
    for (term, p) in type_postings {
        ensure!(
            postings.insert(term.clone(), p).is_none(),
            "type term {term:?} collides with a text term"
        );
    }
    let avgdl = if docs.is_empty() {
        0.0
    } else {
        (total_dl as f64 / docs.len() as f64) as f32
    };
    let top_sites = top_sites(&docs, store, &pagerank);
    let graph = link_graph(store, &pagerank);
    Ok(Corpus {
        docs,
        apps,
        docs_without_app,
        postings,
        n_text_terms,
        n_type_terms,
        avgdl,
        excluded,
        top_sites,
        graph,
        names: store.names.clone(),
    })
}

/// A doc's id, length and postings (by term id).
type DocPostings = (u32, u32, Vec<(u32, Posting)>);

/// A bucket's head chunk and tier chunks.
type Bucket = (Chunk, Vec<Chunk>);

/// A chunk of the snapshot.
struct Chunk {
    kind: ChunkKind,
    state: Vec<u8>,
    hash: ChunkHash,
}

impl Chunk {
    fn new(kind: ChunkKind, state: Vec<u8>) -> Self {
        Self {
            kind,
            hash: ChunkHash::of(&state),
            state,
        }
    }
}

/// The bucket count and its laid-out, encoded buckets: `(head, tiers)` per bucket.
fn buckets(corpus: &Corpus, prev: u32, built_at: u64) -> Result<(u32, Vec<Bucket>)> {
    let w = Weights::default();
    let input = |d: u32| corpus.docs[&d].inputs;
    let display = |d: u32| {
        let doc = &corpus.docs[&d];
        Display {
            link: doc.meta.link.clone(),
            title: cut_words(&doc.meta.title, TITLE_CHARS),
            teaser: doc.teaser.clone(),
            llm_title: doc.meta.llm.as_ref().map(|s| s.title.clone()),
        }
    };
    let layout = |n: u32| -> Result<Vec<Bucket>> {
        let mut by_bucket: Vec<Vec<(String, Vec<Posting>)>> = vec![vec![]; n as usize];
        for (t, p) in &corpus.postings {
            by_bucket[bucket_of(t, n) as usize].push((t.clone(), p.clone()));
        }
        by_bucket
            .into_par_iter()
            .map(|terms| {
                let (head, tiers) = layout_bucket(terms, &input, &display, built_at, &w);
                let tiers: Vec<Chunk> = tiers
                    .iter()
                    .map(|t| Chunk::new(ChunkKind::Tier, encode(t)))
                    .collect();
                for t in &tiers {
                    ensure!(
                        t.state.len() <= MAX_CHUNK_BYTES,
                        "a tier chunk is {} bytes, more than {MAX_CHUNK_BYTES}",
                        t.state.len()
                    );
                }
                Ok((Chunk::new(ChunkKind::Head, encode(&head)), tiers))
            })
            .collect()
    };
    // Start from an estimate: the uncompressed head of one bucket holding everything,
    // at a compression ratio of 3, per P95_LIMIT.
    let estimate = {
        let all: Vec<(String, Vec<Posting>)> = corpus
            .postings
            .iter()
            .map(|(t, p)| (t.clone(), p.clone()))
            .collect();
        let (head, _) = layout_bucket(all, &input, &display, built_at, &w);
        let raw = to_cbor(&head).len();
        (raw / (3 * P95_LIMIT)).max(1).next_power_of_two() as u32
    };
    sizing::choose_count(prev.max(estimate), P95_LIMIT, layout, |(head, _)| {
        head.state.len()
    })
}

/// One passage or a doc without passages, in block order.
struct Item {
    doc: u32,
    /// The passage number (0 for a doc without passages).
    passage: u32,
    /// The passage text, `None` for a doc without passages.
    text: Option<usize>,
}

/// Cut the docs' passages into blocks of `(doc, passage)` items: a block of the last
/// build (`prev`, its first keys) is kept as it is unless it grows past
/// [`BLOCK_RAW_MAX`]; after the last of them blocks fill to [`BLOCK_RAW_TARGET`].
fn plan_blocks(docs: &BTreeMap<u32, DocData>, prev: &[(u32, u32)]) -> Vec<Vec<Item>> {
    let mut blocks: Vec<Vec<Item>> = vec![];
    let mut cur: Vec<Item> = vec![];
    let mut raw = 0usize;
    let mut next = 0usize; // first boundary of `prev` after the current block's start
    for (&doc, d) in docs {
        let meta_size = 64 + d.meta.link.len() + d.meta.title.len();
        let items: Vec<Item> = if d.passages.is_empty() {
            vec![Item {
                doc,
                passage: 0,
                text: None,
            }]
        } else {
            (0..d.passages.len())
                .map(|i| Item {
                    doc,
                    passage: i as u32,
                    text: Some(i),
                })
                .collect()
        };
        for item in items {
            let key = (item.doc, item.passage);
            let size = item.text.map_or(0, |i| d.passages[i].len() + 8)
                + if cur.last().is_none_or(|l: &Item| l.doc != doc) {
                    meta_size
                } else {
                    0
                };
            let at_boundary = next < prev.len() && key >= prev[next];
            let limit = if next < prev.len() {
                BLOCK_RAW_MAX
            } else {
                BLOCK_RAW_TARGET
            };
            if !cur.is_empty() && (at_boundary || raw + size > limit) {
                blocks.push(std::mem::take(&mut cur));
                raw = 0;
            }
            while next < prev.len() && key >= prev[next] {
                next += 1;
            }
            let size = item.text.map_or(0, |i| d.passages[i].len() + 8)
                + if cur.last().is_none_or(|l: &Item| l.doc != doc) {
                    meta_size
                } else {
                    0
                };
            raw += size;
            cur.push(item);
        }
    }
    if !cur.is_empty() {
        blocks.push(cur);
    }
    blocks
}

/// The passage block of `items`.
fn block_of(docs: &BTreeMap<u32, DocData>, items: &[Item]) -> PassageBlock {
    let mut out: Vec<BlockDoc> = vec![];
    for item in items {
        let d = &docs[&item.doc];
        if out.last().is_none_or(|b| b.doc != item.doc) {
            out.push(BlockDoc {
                doc: item.doc,
                meta: d.meta.clone(),
                first: item.passage,
                passages: vec![],
            });
        }
        if let Some(i) = item.text {
            out.last_mut()
                .expect("pushed above")
                .passages
                .push(d.passages[i].clone());
        }
    }
    PassageBlock { docs: out }
}

/// Training samples for the dictionary: docs as they go into blocks, evenly spread
/// over the corpus, at most [`DICT_SAMPLE_BYTES`].
fn dictionary_samples(docs: &BTreeMap<u32, DocData>) -> Vec<Vec<u8>> {
    let all: Vec<Vec<u8>> = docs
        .par_iter()
        .map(|(&doc, d)| {
            to_cbor(&BlockDoc {
                doc,
                meta: d.meta.clone(),
                first: 0,
                passages: d.passages.clone(),
            })
        })
        .collect();
    let total: usize = all.iter().map(Vec::len).sum();
    let stride = total.div_ceil(DICT_SAMPLE_BYTES).max(1);
    all.into_iter()
        .step_by(stride)
        // zstd rejects samples over 128 KiB; the start of a long doc stands for it.
        .map(|mut s| {
            s.truncate(128 * 1024);
            s
        })
        .collect()
}

fn kind_report(chunks: &[&Chunk], previous: &HashSet<ChunkHash>) -> KindReport {
    let sizes: Vec<usize> = chunks.iter().map(|c| c.state.len()).collect();
    KindReport {
        count: chunks.len() as u32,
        total_bytes: sizes.iter().sum::<usize>() as u64,
        p95_bytes: sizing::p95(&sizes) as u64,
        max_bytes: sizes.iter().copied().max().unwrap_or(0) as u64,
        new: chunks
            .iter()
            .filter(|c| !previous.contains(&c.hash))
            .count() as u32,
    }
}

/// The chunks of the v6 manifest in `out`, if it holds one (for the report).
fn previous_chunks(out: &Path) -> HashSet<ChunkHash> {
    std::fs::read(out.join(MANIFEST_SHARD))
        .ok()
        .and_then(|b| clover_index::decode_manifest(&b).ok())
        .map(|m| m.chunks().into_iter().map(|c| c.0).collect())
        .unwrap_or_default()
}

/// Run a build: read the processed data, write the snapshot to `opts.out`, record the
/// build in `state`. Returns the report (also written to `<out>/report.json`).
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
    let previous = previous_chunks(opts.out);

    // The dictionary: kept, unless this is a full build or none is stored.
    let stored = if opts.full { None } else { state.dictionary()? };
    let trained = stored.is_none();
    let dict = match stored {
        Some(d) => d,
        None => train_dictionary(&dictionary_samples(&corpus.docs))
            .context("training the passage dictionary")?,
    };
    let prev_bounds = if trained {
        vec![]
    } else {
        state.passage_bounds()?
    };
    let plan = plan_blocks(&corpus.docs, &prev_bounds);
    let blocks: Vec<((u32, u32), Chunk)> = plan
        .par_iter()
        .map(|items| {
            let state = encode_with_dict(&block_of(&corpus.docs, items), &dict);
            (
                (items[0].doc, items[0].passage),
                Chunk::new(ChunkKind::Passages, state),
            )
        })
        .collect();
    for (first, c) in &blocks {
        ensure!(
            c.state.len() <= MAX_CHUNK_BYTES,
            "the passage block from doc {} passage {} is {} bytes, more than {MAX_CHUNK_BYTES}",
            first.0,
            first.1,
            c.state.len()
        );
    }
    let dictionary = Chunk::new(ChunkKind::Dictionary, dict.clone());
    let top_sites = (!corpus.top_sites.is_empty()).then(|| {
        Chunk::new(
            ChunkKind::TopSites,
            encode(&TopSites {
                sites: corpus.top_sites.clone(),
            }),
        )
    });

    let graph = graph_chunks(&corpus.graph)?;
    let names = (!corpus.names.names.is_empty())
        .then(|| Chunk::new(ChunkKind::Names, encode(&corpus.names)));
    if let Some(n) = &names {
        ensure!(
            n.state.len() <= MAX_CHUNK_BYTES,
            "the author names are {} bytes, more than {MAX_CHUNK_BYTES}",
            n.state.len()
        );
    }

    let mut dfs: Vec<(String, u32)> = corpus
        .postings
        .iter()
        .filter(|(t, _)| !t.starts_with(TYPE_TERM_PREFIX))
        .map(|(t, p)| (t.clone(), p.len() as u32))
        .collect();
    dfs.sort_unstable();
    let ranges: Vec<(String, Chunk)> = cut_ranges(&dfs, RANGE_RAW_TARGET)
        .into_par_iter()
        .map(|(first, c)| (first, Chunk::new(ChunkKind::Range, encode(&c))))
        .collect();
    for (first, c) in &ranges {
        ensure!(
            c.state.len() <= MAX_CHUNK_BYTES,
            "the term range from {first:?} is {} bytes, more than {MAX_CHUNK_BYTES}",
            c.state.len()
        );
    }

    let (n_buckets, buckets) = buckets(&corpus, last.map_or(0, |l| l.n_buckets), opts.now_ms)?;
    let n_tiered_terms = corpus
        .postings
        .values()
        .filter(|p| p.len() > clover_index::TIER_A)
        .count() as u64;

    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        generation,
        tokenizer_version: TOKENIZER_VERSION,
        n_docs: corpus.docs.len() as u64,
        avgdl: corpus.avgdl,
        weights: Weights::default(),
        built_at: opts.now_ms,
        apps: corpus.apps.clone(),
        buckets: buckets
            .iter()
            .map(|(head, tiers)| BucketRef {
                head: head.hash,
                tiers: tiers.iter().map(|t| t.hash).collect(),
            })
            .collect(),
        ranges: ranges
            .iter()
            .map(|(first, c)| RangeRef {
                first: first.clone(),
                chunk: c.hash,
            })
            .collect(),
        passages: blocks
            .iter()
            .map(|(first, c)| BlockRef {
                first: *first,
                chunk: c.hash,
            })
            .collect(),
        dictionary: dictionary.hash,
        top_sites: top_sites.as_ref().map(|c| c.hash),
        graph: None,
        graph_parts: graph.iter().map(|c| c.hash).collect(),
        names: names.as_ref().map(|c| c.hash),
    };
    manifest
        .check()
        .map_err(|e| anyhow::anyhow!("built an invalid manifest: {e}"))?;
    let manifest_bytes = encode(&manifest);
    ensure!(
        manifest_bytes.len() <= MAX_CHUNK_BYTES,
        "the manifest is {} bytes, more than {MAX_CHUNK_BYTES}",
        manifest_bytes.len()
    );

    let mut all: Vec<&Chunk> = vec![&dictionary];
    all.extend(&top_sites);
    all.extend(&graph);
    all.extend(&names);
    for (head, tiers) in &buckets {
        all.push(head);
        all.extend(tiers);
    }
    all.extend(ranges.iter().map(|(_, c)| c));
    all.extend(blocks.iter().map(|(_, c)| c));
    let mut chunks = BTreeMap::new();
    for kind in ChunkKind::ALL {
        let of_kind: Vec<&Chunk> = all.iter().copied().filter(|c| c.kind == kind).collect();
        chunks.insert(kind.name().to_owned(), kind_report(&of_kind, &previous));
    }
    let report = Report {
        generation,
        built_at: opts.now_ms,
        n_docs: manifest.n_docs,
        n_terms: corpus.n_text_terms,
        n_type_terms: corpus.n_type_terms,
        n_tiered_terms,
        n_buckets,
        n_passages: corpus.docs.values().map(|d| d.passages.len() as u64).sum(),
        apps: corpus.apps.clone(),
        docs_without_app: corpus.docs_without_app,
        avgdl: corpus.avgdl,
        excluded: corpus.excluded.clone(),
        dictionary_trained: trained,
        manifest_bytes: manifest_bytes.len() as u64,
        chunks,
    };

    write_output(opts.out, &manifest_bytes, &all, &report)?;
    let bounds: Vec<(u32, u32)> = blocks.iter().map(|(first, _)| *first).collect();
    state.record_build(&state::Recorded {
        generation,
        built_at: opts.now_ms,
        n_buckets,
        n_docs: manifest.n_docs,
        out_dir: opts.out,
        new_dictionary: trained.then_some(dict.as_slice()),
        passage_bounds: &bounds,
    })?;
    Ok(report)
}

/// Write into `<out>.partial`, then swap it in place of `out`. An existing `out` is only
/// replaced if it is empty or holds a previous build (has a report).
fn write_output(out: &Path, manifest: &[u8], chunks: &[&Chunk], report: &Report) -> Result<()> {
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
    let dir = partial.join(CHUNKS_DIR);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut written = BTreeSet::new();
    for c in chunks {
        if written.insert(c.hash) {
            let path = dir.join(c.hash.hex());
            std::fs::write(&path, &c.state)
                .with_context(|| format!("writing {}", path.display()))?;
        }
    }
    std::fs::write(partial.join(MANIFEST_SHARD), manifest)?;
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

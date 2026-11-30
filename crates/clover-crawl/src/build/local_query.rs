//! `clover-search query --built <dir>`: the UI's query (DESIGN §6) over the shard files of
//! a build output, reading only the shards each step asks for. Like the UI, an
//! unfinished last word (no trailing space) is also matched as a prefix, `type:` /
//! `-type:` filter by doc kind or source app (a query of only `type:` filters lists
//! every doc of those types), every matching doc is ranked, and the results come a
//! page of `clover_index::PAGE_SIZE` at a time.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use clover_index::{
    ChunkShard, DocMeta, DocShard, FactorShard, MANIFEST_SHARD, Manifest, PrefixShard,
    TOKENIZER_VERSION, TermShard, candidates_weighted, chunk_shards, decode, decode_manifest,
    doc_shard_name, doc_shard_of, doc_shards, expand, factor_shard_name, factor_shards,
    known_types, page_count, page_range, parse_query, prefix_shard, prefix_shard_name,
    expansion_prefix, rerank_filtered, term_shard_name, term_shards, tokenize_query, type_candidates,
    type_shards,
};
use serde::de::DeserializeOwned;

#[derive(Debug, Clone, PartialEq)]
pub struct BuiltHit {
    pub doc_id: u32,
    pub score: f32,
    pub doc: DocMeta,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BuiltResults {
    /// The requested page's hits.
    pub hits: Vec<BuiltHit>,
    /// Every matching doc (all pages).
    pub total: usize,
    /// The page shown (the requested one, clamped to the last), 1-based.
    pub page: usize,
    /// Number of pages (at least 1).
    pub pages: usize,
    /// A shard carries another generation than the manifest lists for it, or a prefix,
    /// term, chunk or factor shard file is missing ("index updating").
    pub stale: bool,
    /// Shard files read, in order (manifest first).
    pub shards_read: Vec<String>,
    /// `type:` values the index doesn't know; [`Self::known_types`] lists the valid ones.
    pub unknown_types: Vec<String>,
    /// Every type the index knows (`clover_index::known_types`).
    pub known_types: Vec<String>,
}

/// Search the build in `dir` for `query` at time `now_ms`, returning page `page`
/// (1-based, clamped to the last).
///
/// A missing prefix, term, chunk or factor shard file is left out and marks the result
/// stale, as `clover_index::candidates` / `rerank` do for shards absent from their maps
/// (a partially copied directory). The manifest and doc shards are required: any other
/// read or decode failure is an error.
pub fn query_built(dir: &Path, query: &str, page: usize, now_ms: u64) -> Result<BuiltResults> {
    let mut read = Vec::new();
    let mut load_opt = |name: String| -> Result<Option<Vec<u8>>> {
        let path = dir.join(&name);
        match std::fs::read(&path) {
            Ok(bytes) => {
                read.push(name);
                Ok(Some(bytes))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    };
    fn required(dir: &Path, name: &str, bytes: Option<Vec<u8>>) -> Result<Vec<u8>> {
        bytes.with_context(|| format!("{} does not exist", dir.join(name).display()))
    }
    fn parse<T: DeserializeOwned>(name: &str, bytes: &[u8]) -> Result<T> {
        decode(bytes).with_context(|| format!("decoding shard {name}"))
    }

    let manifest: Manifest = decode_manifest(&required(
        dir,
        MANIFEST_SHARD,
        load_opt(MANIFEST_SHARD.into())?,
    )?)
    .with_context(|| format!("reading {}", dir.join(MANIFEST_SHARD).display()))?;
    ensure!(
        manifest.tokenizer_version == TOKENIZER_VERSION,
        "index built with tokenizer v{}, this binary has v{TOKENIZER_VERSION}",
        manifest.tokenizer_version
    );
    manifest
        .check()
        .map_err(|e| anyhow::anyhow!("invalid manifest: {e}"))?;
    let parsed = parse_query(query);
    let filter = parsed.filter();
    let typed = tokenize_query(&parsed.text);
    let prefix = expansion_prefix(&parsed.text);

    let mut ps: HashMap<u32, PrefixShard> = HashMap::new();
    if let Some(i) = prefix.as_deref().and_then(|p| prefix_shard(&manifest, p)) {
        let name = prefix_shard_name(i);
        if let Some(bytes) = load_opt(name.clone())? {
            ps.insert(i, parse(&name, &bytes)?);
        }
    }
    let expanded = expand(&manifest, &typed, prefix.as_deref(), &ps);

    // Without words, the included types' type terms give the candidates.
    let type_only = expanded.terms.is_empty();
    let names = if type_only {
        filter.type_terms()
    } else {
        expanded.names()
    };
    let wanted = if type_only {
        type_shards(&manifest, &filter)
    } else {
        term_shards(&manifest, &names)
    };
    let mut ts: HashMap<u32, TermShard> = HashMap::new();
    for i in wanted {
        let name = term_shard_name(i);
        if let Some(bytes) = load_opt(name.clone())? {
            ts.insert(i, parse(&name, &bytes)?);
        }
    }
    let mut cs: HashMap<String, ChunkShard> = HashMap::new();
    for name in chunk_shards(&manifest, &names, &ts) {
        if let Some(bytes) = load_opt(name.clone())? {
            cs.insert(name.clone(), parse(&name, &bytes)?);
        }
    }
    let mut c = if type_only {
        type_candidates(&manifest, &filter, &ts, &cs)
    } else {
        candidates_weighted(&manifest, &expanded.terms, &ts, &cs)
    };
    c.stale |= expanded.stale;

    let mut fs: HashMap<u32, FactorShard> = HashMap::new();
    for i in factor_shards(&manifest, &c) {
        let name = factor_shard_name(i);
        if let Some(bytes) = load_opt(name.clone())? {
            fs.insert(i, parse(&name, &bytes)?);
        }
    }
    let ranked = rerank_filtered(&manifest, c, &fs, now_ms, &filter);
    let total = ranked.hits.len();
    let (range, page) = page_range(total, page);
    let shown = &ranked.hits[range];

    let mut ds: HashMap<u32, DocShard> = HashMap::new();
    for j in doc_shards(&manifest, shown) {
        let name = doc_shard_name(j);
        let bytes = required(dir, &name, load_opt(name.clone())?)?;
        ds.insert(j, parse(&name, &bytes)?);
    }
    let mut stale = ranked.stale;
    let mut hits = Vec::with_capacity(shown.len());
    for &(doc_id, score) in shown {
        let j = doc_shard_of(doc_id, manifest.n_doc_shards);
        let shard = &ds[&j];
        stale |= !manifest.doc_current(j, shard.generation);
        let doc = shard
            .docs
            .get(&doc_id)
            .with_context(|| format!("doc {doc_id} is ranked but missing from its doc shard"))?
            .clone();
        hits.push(BuiltHit { doc_id, score, doc });
    }
    Ok(BuiltResults {
        hits,
        total,
        page,
        pages: page_count(total),
        stale,
        shards_read: read,
        unknown_types: parsed.unknown_types(&manifest),
        known_types: known_types(&manifest),
    })
}

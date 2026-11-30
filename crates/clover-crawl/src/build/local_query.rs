//! `clover-search query --built <dir>`: the UI's query (DESIGN §6) over the chunk files of
//! a build output, reading only the chunks each wave asks for. Like the UI, an
//! unfinished last word (no trailing space, 3+ chars) is also matched as a prefix,
//! `type:` / `-type:` filter by doc kind or source app (a query of only `type:` filters
//! lists every doc of those types), and the page asked for is ranked exactly: tier
//! chunks are read until no unread posting can change its order. The snippets are the
//! hits' passages from the passage blocks.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, anyhow, ensure};
use clover_index::{
    ChunkHash, DocMeta, EXPAND_TOP, HeadChunk, MANIFEST_SHARD, Manifest, PassageBlock, Query,
    RangeChunk, SNIPPET_CHARS, TOKENIZER_VERSION, TierChunk, decode, decode_manifest,
    decode_with_dict, expand, expansion_prefix, highlight, known_types, page_count, page_range,
    parse_query, range_chunks, rank, tokenize_query, verify_chunk,
};
use serde::de::DeserializeOwned;

use super::CHUNKS_DIR;

#[derive(Debug, Clone, PartialEq)]
pub struct BuiltHit {
    pub doc_id: u32,
    pub score: f32,
    pub doc: DocMeta,
    /// The passage shown as the snippet (empty for a doc without text).
    pub passage: String,
    /// The passage cut into runs, `true` for a query word.
    pub highlighted: Vec<(String, bool)>,
    /// The snippet: about [`SNIPPET_CHARS`] of the passage around its best match.
    pub snippet: Vec<(String, bool)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BuiltResults {
    /// The requested page's hits.
    pub hits: Vec<BuiltHit>,
    /// Matching docs: exact when [`Self::total_exact`], else an upper bound.
    pub total: usize,
    pub total_exact: bool,
    /// The page shown (the requested one, clamped to the last), 1-based.
    pub page: usize,
    pub pages: usize,
    /// The network waves the query took, after the manifest, e.g. `heads 2 + dictionary`.
    pub waves: Vec<String>,
    /// Chunk files read and their bytes.
    pub chunks_read: usize,
    pub bytes_read: u64,
    /// `type:` values the index doesn't know; [`Self::known_types`] lists the valid ones.
    pub unknown_types: Vec<String>,
    pub known_types: Vec<String>,
    /// Completions of the unfinished last word left out of the search (only the
    /// [`EXPAND_TOP`] most frequent are used unless every one was asked for).
    pub more_completions: usize,
    /// That unfinished last word, when it was expanded.
    pub prefix: Option<String>,
}

struct Dir<'a> {
    dir: &'a Path,
    read: usize,
    bytes: u64,
}

impl Dir<'_> {
    /// The verified state of chunk `h`: a missing file or one whose content doesn't
    /// hash to its name is an error.
    fn chunk(&mut self, h: &ChunkHash) -> Result<Vec<u8>> {
        let path = self.dir.join(CHUNKS_DIR).join(h.hex());
        let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        verify_chunk(h, &bytes).with_context(|| format!("verifying {}", path.display()))?;
        self.read += 1;
        self.bytes += bytes.len() as u64;
        Ok(bytes)
    }

    fn decoded<T: DeserializeOwned>(&mut self, h: &ChunkHash) -> Result<T> {
        let bytes = self.chunk(h)?;
        decode(&bytes).with_context(|| format!("decoding chunk {h}"))
    }
}

/// Search the build in `dir` for `query` at time `now_ms`, returning page `page`
/// (1-based, clamped to the last).
pub fn query_built(dir: &Path, query: &str, page: usize, now_ms: u64) -> Result<BuiltResults> {
    query_built_with(dir, query, page, now_ms, false)
}

/// [`query_built`], expanding an unfinished last word into every completion
/// (`all_completions`) instead of the [`EXPAND_TOP`] most frequent.
pub fn query_built_with(
    dir: &Path,
    query: &str,
    page: usize,
    now_ms: u64,
    all_completions: bool,
) -> Result<BuiltResults> {
    let mut d = Dir {
        dir,
        read: 0,
        bytes: 0,
    };
    let path = dir.join(MANIFEST_SHARD);
    let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let manifest: Manifest =
        decode_manifest(&bytes).with_context(|| format!("reading {}", path.display()))?;
    ensure!(
        manifest.tokenizer_version == TOKENIZER_VERSION,
        "index built with tokenizer v{}, this binary has v{TOKENIZER_VERSION}",
        manifest.tokenizer_version
    );
    manifest
        .check()
        .map_err(|e| anyhow!("invalid manifest: {e}"))?;
    let mut waves = vec![];

    let parsed = parse_query(query);
    let prefix = expansion_prefix(&parsed.text);
    let mut ranges: HashMap<ChunkHash, RangeChunk> = HashMap::new();
    if let Some(p) = &prefix {
        let wanted = range_chunks(&manifest, p);
        if !wanted.is_empty() {
            waves.push(format!("ranges {}", wanted.len()));
        }
        for h in wanted {
            ranges.insert(h, d.decoded(&h)?);
        }
    }
    let terms = expand(
        &manifest,
        &tokenize_query(&parsed.text),
        prefix.as_deref(),
        &ranges,
        (!all_completions).then_some(EXPAND_TOP),
    )
    .map_err(|h| anyhow!("range chunk {h} was not read"))?;
    let more_completions = terms.left_out;
    let q = Query::new(terms.terms, parsed.filter());

    // Wave 1: the heads, and the dictionary the passage blocks need.
    let mut heads: HashMap<ChunkHash, HeadChunk> = HashMap::new();
    let wanted = q.heads(&manifest);
    waves.push(format!("heads {} + dictionary", wanted.len()));
    for h in wanted {
        heads.insert(h, d.decoded(&h)?);
    }
    let dict = d.chunk(&manifest.dictionary)?;

    // Tier waves until the page's order is exact.
    let mut tiers: HashMap<ChunkHash, TierChunk> = HashMap::new();
    let mut page = page.max(1);
    let r = loop {
        let r = rank(&manifest, &q, &heads, &tiers, now_ms, page)?;
        if r.page_exact {
            // A page past the end: the last page (complete, so exact).
            let last = page_count(r.total());
            if r.complete && page > last {
                page = last;
                continue;
            }
            break r;
        }
        waves.push(format!("tiers {}", r.want.len()));
        for h in &r.want {
            tiers.insert(*h, d.decoded(h)?);
        }
    };
    let total = r.total();
    let (range, page) = page_range(if r.complete { r.hits.len() } else { total }, page);
    let shown = &r.hits[range.start.min(r.hits.len())..range.end.min(r.hits.len())];

    // Wave 2: the passage blocks of the page's hits.
    let mut blocks: HashMap<ChunkHash, PassageBlock> = HashMap::new();
    let mut wanted: Vec<ChunkHash> = vec![];
    for h in shown {
        let b = manifest
            .block_of(h.doc, h.passage)
            .with_context(|| format!("no passage block for doc {}", h.doc))?;
        let c = manifest.passages[b].chunk;
        if !wanted.contains(&c) {
            wanted.push(c);
        }
    }
    if !wanted.is_empty() {
        waves.push(format!("passages {}", wanted.len()));
    }
    for c in wanted {
        let bytes = d.chunk(&c)?;
        let block: PassageBlock =
            decode_with_dict(&bytes, &dict).with_context(|| format!("decoding block {c}"))?;
        blocks.insert(c, block);
    }
    let words = q.highlight_terms();
    let mut hits = vec![];
    for h in shown {
        let c = manifest.passages[manifest.block_of(h.doc, h.passage).expect("found above")].chunk;
        let (meta, text) = blocks[&c].find(h.doc, h.passage).with_context(|| {
            format!("doc {} is ranked but missing from its passage block", h.doc)
        })?;
        let passage = text.unwrap_or_default().to_owned();
        hits.push(BuiltHit {
            doc_id: h.doc,
            score: h.score,
            doc: meta.clone(),
            snippet: clover_index::snippet_window(&highlight(&passage, &words), SNIPPET_CHARS).0,
            highlighted: highlight(&passage, &words),
            passage,
        });
    }
    Ok(BuiltResults {
        hits,
        total,
        total_exact: r.complete,
        page,
        pages: page_count(total),
        waves,
        chunks_read: d.read,
        bytes_read: d.bytes,
        unknown_types: parsed.unknown_types(&manifest),
        known_types: known_types(&manifest),
        more_completions,
        prefix,
    })
}

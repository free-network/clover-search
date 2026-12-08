//! The query path of DESIGN §6 and §12, over any contract transport.
//!
//! manifest (signed; fetched once per session, the snapshot every query of the session
//! reads) → term ranges (only to expand an unfinished last word) → **wave 1**: the head
//! chunks of the query's term buckets, with every doc's ranking inputs, titles and
//! teasers, plus the passage dictionary → exact `bm25 · (1 + α·pagerank) · freshness` of
//! every doc seen ([`clover_index::rank`]) → tier chunks while the requested page's
//! order is not exact yet (unless only tier A is asked for) → **wave 2**: the passage
//! blocks of the page's hits, whose metadata and best passage render the rows.
//!
//! Every chunk is checked against its content hash before it is decoded, and a chunk
//! that can't be fetched or verified fails the search ([`SearchError`]). Chunks are
//! content-addressed, so they are cached by hash for the session (passage blocks in an
//! LRU of [`PASSAGE_CACHE_BYTES`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;

use clover_index::{
    AuthorNames, ChunkHash, ChunkKind, DocMeta, EXPAND_TOP, FORMAT_VERSION, HeadChunk, LinkGraph,
    MANIFEST_SHARD, MAX_COMPLETIONS, Manifest, ManifestError, PAGE_SIZE, PassageBlock, Query,
    RangeChunk, RankedHit, TOKENIZER_VERSION, TierChunk, TopSites, completions, decode,
    decode_manifest, decode_with_dict, expand, expansion_prefix, known_types, parse_query,
    query_prefix, range_chunks, rank, tokenize_query, verify_chunk,
};
use ed25519_dalek::VerifyingKey;
use freenet_stdlib::prelude::ContractInstanceId;
use futures::future::try_join_all;
use serde::de::DeserializeOwned;

use crate::shard;

/// Results shown per page.
pub const RESULTS: usize = PAGE_SIZE;

/// Byte budget of the decoded passage blocks kept for the session.
pub const PASSAGE_CACHE_BYTES: usize = 32 << 20;

/// Fetches a contract's current state.
pub trait Fetch {
    /// The state of contract `id`, named `name` in messages. Errors are shown to the
    /// user as they are, after the name.
    fn get(
        &self,
        name: &str,
        id: ContractInstanceId,
    ) -> impl Future<Output = Result<Vec<u8>, String>>;
}

/// A shared transport fetches as the transport does (each app implements
/// [`Fetch`] for its own node client and hands the engine an `Rc` of it).
impl<T: Fetch> Fetch for Rc<T> {
    fn get(&self, name: &str, id: ContractInstanceId) -> impl Future<Output = Result<Vec<u8>, String>> {
        (**self).get(name, id)
    }
}

/// The round trip a search is waiting on, with the number of chunks in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Manifest,
    /// The term ranges of the unfinished last word.
    Ranges(usize),
    /// Wave 1: the term buckets' heads and, the first time, the passage dictionary
    /// (counted in).
    Heads(usize),
    /// More postings, for an exact order.
    Tiers(usize),
    /// Wave 2: titles and passages of the page.
    Passages(usize),
    /// The top sites list (one chunk).
    TopSites,
    /// The link graph (one chunk).
    Graph,
    /// One GET of the round trip last announced has completed (for progress bars).
    Fetched,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SearchError {
    /// The GET for a contract failed.
    Fetch { shard: String, reason: String },
    /// A contract arrived but is not acceptable (signature, hash, encoding, contents).
    Invalid { shard: String, reason: String },
    /// The index was tokenized differently from this UI.
    Tokenizer { index: u32, ui: u32 },
    /// The index has a format this UI can't read.
    Format { index: u32, ui: u32 },
}

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fetch { shard, reason } => write!(f, "Could not fetch {shard}: {reason}"),
            Self::Invalid { shard, reason } => write!(f, "{shard} is invalid: {reason}"),
            Self::Tokenizer { index, ui } => write!(
                f,
                "The index uses tokenizer v{index}, this UI v{ui}; a matching UI has to be published"
            ),
            Self::Format { index, ui } => write!(
                f,
                "The index has format v{index}, this UI reads v{ui}; a matching UI has to be published"
            ),
        }
    }
}

/// How far a ranking goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Wave 1 only: rank what the heads hold (the order may be approximate).
    TierA,
    /// Read tier chunks until the requested page's order is exact.
    Exact,
    /// Read every tier chunk: every matching doc, the total exact.
    Complete,
}

/// One result row.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub doc_id: u32,
    pub score: f32,
    pub ranked: RankedHit,
    /// From the passage block (wave 2); `None` before it is read.
    pub meta: Option<DocMeta>,
    /// The hit's best passage, `None` before wave 2 or for a doc without text.
    pub passage: Option<String>,
}

impl Hit {
    /// The title to show: the block's, else the inline one.
    pub fn title(&self) -> &str {
        match (&self.meta, &self.ranked.display) {
            (Some(m), _) => &m.title,
            (None, Some(d)) => &d.title,
            (None, None) => "",
        }
    }

    /// The link: the block's, else the inline one (tier A carries it).
    pub fn link(&self) -> Option<&str> {
        match (&self.meta, &self.ranked.display) {
            (Some(m), _) => Some(&m.link),
            (None, Some(d)) => Some(&d.link),
            (None, None) => None,
        }
    }
}

/// Every doc of a query found so far, ranked, before any passage block is fetched.
#[derive(Debug, Clone, PartialEq)]
pub struct Ranked {
    pub hits: Vec<RankedHit>,
    /// Every tier is read: the list and its total are exact.
    pub complete: bool,
    /// The requested page's order is exact.
    pub page_exact: bool,
    /// Matching docs: exact when `complete`, else an upper bound.
    pub total: usize,
    pub manifest: Manifest,
    /// The query's `type:` values this index doesn't know.
    pub unknown_types: Vec<String>,
    /// The words to highlight in passages.
    pub words: Vec<String>,
    /// The unfinished last word, when it was expanded, and how many of its
    /// completions were left out (only the most frequent are searched).
    pub prefix: Option<String>,
    pub more_completions: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// The hits of the page (with several indexes, which merge by link: all of them).
    pub hits: Vec<Hit>,
    pub total: usize,
    pub total_exact: bool,
    /// The page's order is not proven exact yet (more postings may reorder it).
    pub approximate: bool,
    pub manifest: Manifest,
    pub unknown_types: Vec<String>,
    pub words: Vec<String>,
    pub prefix: Option<String>,
    pub more_completions: usize,
}

/// Decoded passage blocks, least recently used dropped first past the byte budget.
struct Lru {
    budget: usize,
    total: usize,
    tick: u64,
    blocks: HashMap<ChunkHash, (Rc<PassageBlock>, usize, u64)>,
}

impl Lru {
    fn new(budget: usize) -> Self {
        Self {
            budget,
            total: 0,
            tick: 0,
            blocks: HashMap::new(),
        }
    }

    fn get(&mut self, h: &ChunkHash) -> Option<Rc<PassageBlock>> {
        self.tick += 1;
        let tick = self.tick;
        self.blocks.get_mut(h).map(|e| {
            e.2 = tick;
            e.0.clone()
        })
    }

    fn insert(&mut self, h: ChunkHash, block: Rc<PassageBlock>) {
        self.tick += 1;
        let weight = block.weight();
        if let Some(old) = self.blocks.insert(h, (block, weight, self.tick)) {
            self.total -= old.1;
        }
        self.total += weight;
        while self.total > self.budget && self.blocks.len() > 1 {
            let (&oldest, _) = self
                .blocks
                .iter()
                .filter(|(k, _)| **k != h)
                .min_by_key(|(_, e)| e.2)
                .expect("more than one block");
            let (_, w, _) = self.blocks.remove(&oldest).expect("present");
            self.total -= w;
        }
    }
}

struct Cache {
    manifest: Option<Manifest>,
    heads: HashMap<ChunkHash, HeadChunk>,
    tiers: HashMap<ChunkHash, TierChunk>,
    ranges: HashMap<ChunkHash, RangeChunk>,
    dictionary: HashMap<ChunkHash, Rc<Vec<u8>>>,
    passages: Lru,
    top_sites: HashMap<ChunkHash, TopSites>,
    /// By its chunks.
    graph: HashMap<Vec<ChunkHash>, Rc<LinkGraph>>,
    names: HashMap<ChunkHash, Rc<AuthorNames>>,
}

pub struct Engine<F> {
    fetch: F,
    vk: VerifyingKey,
    shard_code: [u8; 32],
    chunk_code: [u8; 32],
    cache: RefCell<Cache>,
}

impl<F: Fetch> Engine<F> {
    pub fn new(fetch: F, vk: VerifyingKey, shard_code: [u8; 32], chunk_code: [u8; 32]) -> Self {
        Self::with_budget(fetch, vk, shard_code, chunk_code, PASSAGE_CACHE_BYTES)
    }

    pub fn with_budget(
        fetch: F,
        vk: VerifyingKey,
        shard_code: [u8; 32],
        chunk_code: [u8; 32],
        passage_budget: usize,
    ) -> Self {
        Self {
            fetch,
            vk,
            shard_code,
            chunk_code,
            cache: RefCell::new(Cache {
                manifest: None,
                heads: HashMap::new(),
                tiers: HashMap::new(),
                ranges: HashMap::new(),
                dictionary: HashMap::new(),
                passages: Lru::new(passage_budget),
                top_sites: HashMap::new(),
                graph: HashMap::new(),
                names: HashMap::new(),
            }),
        }
    }

    /// The manifest, if one has been fetched this session.
    pub fn manifest(&self) -> Option<Manifest> {
        self.cache.borrow().manifest.clone()
    }

    /// Rank `query` and fetch page `page` (1-based, clamped to the last) with its
    /// passages. For tests; the app goes through [`crate::multi::search_all`].
    #[cfg(test)]
    pub async fn search(
        &self,
        query: &str,
        now_ms: u64,
        page: usize,
        mode: Mode,
        mut progress: impl FnMut(Stage),
    ) -> Result<Outcome, SearchError> {
        let r = self
            .rank(query, now_ms, page, mode, false, &mut progress)
            .await?;
        let (range, _) = clover_index::page_range(r.total, page);
        let shown = &r.hits[range.start.min(r.hits.len())..range.end.min(r.hits.len())];
        let hits = self.docs(&r.manifest, shown, true, &mut progress).await?;
        Ok(Outcome {
            hits,
            total: r.total,
            total_exact: r.complete,
            approximate: !r.page_exact,
            manifest: r.manifest,
            unknown_types: r.unknown_types,
            words: r.words,
            prefix: r.prefix,
            more_completions: r.more_completions,
        })
    }

    /// Rank every doc matching `query` that `mode` reads, for page `page`. An
    /// unfinished last word is expanded into its [`EXPAND_TOP`] most frequent
    /// completions, or every one with `all_words`.
    pub async fn rank(
        &self,
        query: &str,
        now_ms: u64,
        page: usize,
        mode: Mode,
        all_words: bool,
        progress: impl FnMut(Stage),
    ) -> Result<Ranked, SearchError> {
        // Shared by the GETs of a wave, each reporting its completion.
        let progress = RefCell::new(progress);
        let report = |s: Stage| (progress.borrow_mut())(s);
        let manifest = self.manifest_or_load(&mut |s| report(s)).await?;
        let parsed = parse_query(query);
        let prefix = expansion_prefix(&parsed.text);
        if let Some(p) = &prefix {
            self.load_ranges(&manifest, p, &mut |s| report(s)).await?;
        }
        let terms = {
            let cache = self.cache.borrow();
            expand(
                &manifest,
                &tokenize_query(&parsed.text),
                prefix.as_deref(),
                &cache.ranges,
                (!all_words).then_some(EXPAND_TOP),
            )
            .map_err(|h| missing(ChunkKind::Range, h))?
        };
        let more_completions = terms.left_out;
        let q = Query::new(terms.terms, parsed.filter());

        // Wave 1: the heads, and the dictionary wave 2 needs.
        let heads: Vec<ChunkHash> = {
            let cache = self.cache.borrow();
            q.heads(&manifest)
                .into_iter()
                .filter(|h| !cache.heads.contains_key(h))
                .collect()
        };
        let dict = (!self
            .cache
            .borrow()
            .dictionary
            .contains_key(&manifest.dictionary))
        .then_some(manifest.dictionary);
        if !heads.is_empty() || dict.is_some() {
            report(Stage::Heads(heads.len() + usize::from(dict.is_some())));
            let (loaded, d) = futures::future::try_join(
                try_join_all(heads.iter().map(|h| async {
                    let r = self.load::<HeadChunk>(*h, ChunkKind::Head).await;
                    report(Stage::Fetched);
                    r
                })),
                async {
                    match dict {
                        Some(h) => {
                            let r = self.chunk(h, ChunkKind::Dictionary).await.map(Some);
                            report(Stage::Fetched);
                            r
                        }
                        None => Ok(None),
                    }
                },
            )
            .await?;
            let mut cache = self.cache.borrow_mut();
            cache.heads.extend(heads.into_iter().zip(loaded));
            if let (Some(h), Some(d)) = (dict, d) {
                cache.dictionary.insert(h, Rc::new(d));
            }
        }

        loop {
            let r = {
                let cache = self.cache.borrow();
                rank(&manifest, &q, &cache.heads, &cache.tiers, now_ms, page).map_err(|e| {
                    SearchError::Invalid {
                        shard: "the index".into(),
                        reason: e.to_string(),
                    }
                })?
            };
            let want = match mode {
                Mode::TierA => vec![],
                Mode::Exact if r.page_exact => vec![],
                Mode::Exact => r.want.clone(),
                Mode::Complete => r.unloaded.clone(),
            };
            if want.is_empty() {
                return Ok(Ranked {
                    page_exact: r.page_exact,
                    complete: r.complete,
                    total: r.total(),
                    hits: r.hits,
                    unknown_types: parsed.unknown_types(&manifest),
                    manifest,
                    words: q.highlight_terms(),
                    prefix,
                    more_completions,
                });
            }
            report(Stage::Tiers(want.len()));
            let loaded = try_join_all(want.iter().map(|h| async {
                let r = self.load::<TierChunk>(*h, ChunkKind::Tier).await;
                report(Stage::Fetched);
                r
            }))
            .await?;
            self.cache
                .borrow_mut()
                .tiers
                .extend(want.into_iter().zip(loaded));
        }
    }

    /// The rows of `hits` (from [`Self::rank`] of the index with `manifest`), in order;
    /// with `blocks` their passage blocks are fetched (wave 2) for metadata and
    /// passages, else they carry only what the heads had.
    pub async fn docs(
        &self,
        manifest: &Manifest,
        hits: &[RankedHit],
        blocks: bool,
        progress: impl FnMut(Stage),
    ) -> Result<Vec<Hit>, SearchError> {
        let progress = RefCell::new(progress);
        let report = |s: Stage| (progress.borrow_mut())(s);
        if !blocks {
            return Ok(hits.iter().map(|r| row(r, None)).collect());
        }
        let mut wanted: Vec<ChunkHash> = vec![];
        for h in hits {
            let b = manifest
                .block_of(h.doc, h.passage)
                .ok_or_else(|| SearchError::Invalid {
                    shard: MANIFEST_SHARD.into(),
                    reason: format!("no passage block for doc {}", h.doc),
                })?;
            let c = manifest.passages[b].chunk;
            if !wanted.contains(&c) {
                wanted.push(c);
            }
        }
        let mut have: HashMap<ChunkHash, Rc<PassageBlock>> = HashMap::new();
        let mut missing_blocks = vec![];
        for c in wanted {
            match self.cache.borrow_mut().passages.get(&c) {
                Some(b) => {
                    have.insert(c, b);
                }
                None => missing_blocks.push(c),
            }
        }
        if !missing_blocks.is_empty() {
            report(Stage::Passages(missing_blocks.len()));
            let dict = self
                .cache
                .borrow()
                .dictionary
                .get(&manifest.dictionary)
                .cloned()
                .ok_or_else(|| missing(ChunkKind::Dictionary, manifest.dictionary))?;
            let states = try_join_all(missing_blocks.iter().map(|c| async {
                let r = self.chunk(*c, ChunkKind::Passages).await;
                report(Stage::Fetched);
                r
            }))
            .await?;
            for (c, state) in missing_blocks.into_iter().zip(states) {
                let block: PassageBlock =
                    decode_with_dict(&state, &dict).map_err(|e| SearchError::Invalid {
                        shard: chunk_name(ChunkKind::Passages, &c),
                        reason: e.to_string(),
                    })?;
                let block = Rc::new(block);
                self.cache.borrow_mut().passages.insert(c, block.clone());
                have.insert(c, block);
            }
        }
        let mut out = Vec::with_capacity(hits.len());
        for h in hits {
            let c = manifest.passages[manifest.block_of(h.doc, h.passage).expect("checked")].chunk;
            let (meta, passage) =
                have[&c]
                    .find(h.doc, h.passage)
                    .ok_or_else(|| SearchError::Invalid {
                        shard: chunk_name(ChunkKind::Passages, &c),
                        reason: format!("doc {} is ranked but missing from its block", h.doc),
                    })?;
            let mut hit = row(h, Some(meta.clone()));
            hit.passage = passage.map(str::to_owned);
            out.push(hit);
        }
        Ok(out)
    }

    /// The index's most linked-to websites, best first (DESIGN §6 "Top sites"); `None`
    /// if the index was built before the list existed.
    pub async fn top_sites(
        &self,
        mut progress: impl FnMut(Stage),
    ) -> Result<Option<TopSites>, SearchError> {
        let manifest = self.manifest_or_load(&mut progress).await?;
        let Some(h) = manifest.top_sites else {
            return Ok(None);
        };
        if let Some(t) = self.cache.borrow().top_sites.get(&h) {
            return Ok(Some(t.clone()));
        }
        progress(Stage::TopSites);
        let loaded = self.load::<TopSites>(h, ChunkKind::TopSites).await;
        progress(Stage::Fetched);
        let t = loaded?;
        self.cache.borrow_mut().top_sites.insert(h, t.clone());
        Ok(Some(t))
    }

    /// The index's link graph (DESIGN §6 "Link graph"); `None` if the index was built
    /// before it existed.
    pub async fn graph(
        &self,
        mut progress: impl FnMut(Stage),
    ) -> Result<Option<Rc<LinkGraph>>, SearchError> {
        let manifest = self.manifest_or_load(&mut progress).await?;
        // Older builds wrote it in one chunk.
        let hashes: Vec<ChunkHash> = manifest
            .graph
            .into_iter()
            .chain(manifest.graph_parts)
            .collect();
        if hashes.is_empty() {
            return Ok(None);
        }
        if let Some(g) = self.cache.borrow().graph.get(&hashes) {
            return Ok(Some(g.clone()));
        }
        progress(Stage::Graph);
        let loaded = try_join_all(
            hashes
                .iter()
                .map(|&h| self.load::<LinkGraph>(h, ChunkKind::Graph)),
        )
        .await;
        progress(Stage::Fetched);
        let g = Rc::new(LinkGraph::join(loaded?));
        self.cache.borrow_mut().graph.insert(hashes, g.clone());
        Ok(Some(g))
    }

    /// The index's author names (DESIGN §6 "Author names"); `None` if the index was built
    /// before they existed.
    pub async fn names(&self) -> Result<Option<Rc<AuthorNames>>, SearchError> {
        let manifest = self.manifest_or_load(&mut |_| {}).await?;
        let Some(h) = manifest.names else {
            return Ok(None);
        };
        if let Some(n) = self.cache.borrow().names.get(&h) {
            return Ok(Some(n.clone()));
        }
        let n = Rc::new(self.load::<AuthorNames>(h, ChunkKind::Names).await?);
        self.cache.borrow_mut().names.insert(h, n.clone());
        Ok(Some(n))
    }

    /// Every type the index knows (kinds, then its apps), for `type:` autocomplete.
    pub async fn types(&self) -> Result<Vec<String>, SearchError> {
        Ok(known_types(&self.manifest_or_load(&mut |_| {}).await?))
    }

    /// The [`MAX_COMPLETIONS`] most frequent completions of `query`'s unfinished last
    /// word (none after a trailing space), from the term ranges. `type:` filters are
    /// not words: they are left out first.
    pub async fn complete(&self, query: &str) -> Result<Vec<String>, SearchError> {
        let Some(prefix) = query_prefix(&parse_query(query).text) else {
            return Ok(vec![]);
        };
        let manifest = self.manifest_or_load(&mut |_| {}).await?;
        self.load_ranges(&manifest, &prefix, &mut |_| {}).await?;
        let mut terms = completions(&manifest, &prefix, &self.cache.borrow().ranges)
            .map_err(|h| missing(ChunkKind::Range, h))?;
        terms.truncate(MAX_COMPLETIONS);
        Ok(terms)
    }

    async fn load_ranges(
        &self,
        manifest: &Manifest,
        prefix: &str,
        progress: &mut impl FnMut(Stage),
    ) -> Result<(), SearchError> {
        let wanted: Vec<ChunkHash> = {
            let cache = self.cache.borrow();
            range_chunks(manifest, prefix)
                .into_iter()
                .filter(|h| !cache.ranges.contains_key(h))
                .collect()
        };
        if wanted.is_empty() {
            return Ok(());
        }
        progress(Stage::Ranges(wanted.len()));
        let mut loaded = Vec::with_capacity(wanted.len());
        for r in futures::future::join_all(
            wanted
                .iter()
                .map(|h| self.load::<RangeChunk>(*h, ChunkKind::Range)),
        )
        .await
        {
            progress(Stage::Fetched);
            loaded.push(r?);
        }
        self.cache
            .borrow_mut()
            .ranges
            .extend(wanted.into_iter().zip(loaded));
        Ok(())
    }

    async fn manifest_or_load(
        &self,
        progress: &mut impl FnMut(Stage),
    ) -> Result<Manifest, SearchError> {
        if let Some(m) = self.manifest() {
            return Ok(m);
        }
        progress(Stage::Manifest);
        let id = shard::instance_id(&self.shard_code, &self.vk, MANIFEST_SHARD);
        let state =
            self.fetch
                .get(MANIFEST_SHARD, id)
                .await
                .map_err(|reason| SearchError::Fetch {
                    shard: MANIFEST_SHARD.into(),
                    reason,
                })?;
        progress(Stage::Fetched);
        let verified =
            shard::verify(&self.vk, MANIFEST_SHARD, &state).map_err(|e| SearchError::Invalid {
                shard: MANIFEST_SHARD.into(),
                reason: e.to_string(),
            })?;
        let m = decode_manifest(verified.payload).map_err(|e| match e {
            ManifestError::Format { index } => SearchError::Format {
                index,
                ui: FORMAT_VERSION,
            },
            ManifestError::Decode(e) => SearchError::Invalid {
                shard: MANIFEST_SHARD.into(),
                reason: e.to_string(),
            },
        })?;
        if m.tokenizer_version != TOKENIZER_VERSION {
            return Err(SearchError::Tokenizer {
                index: m.tokenizer_version,
                ui: TOKENIZER_VERSION,
            });
        }
        m.check().map_err(|reason| SearchError::Invalid {
            shard: MANIFEST_SHARD.into(),
            reason,
        })?;
        self.cache.borrow_mut().manifest = Some(m.clone());
        Ok(m)
    }

    /// The verified state of a chunk.
    async fn chunk(&self, hash: ChunkHash, kind: ChunkKind) -> Result<Vec<u8>, SearchError> {
        let name = chunk_name(kind, &hash);
        let id = shard::chunk_instance_id(&self.chunk_code, &hash, kind);
        let state = self
            .fetch
            .get(&name, id)
            .await
            .map_err(|reason| SearchError::Fetch {
                shard: name.clone(),
                reason,
            })?;
        verify_chunk(&hash, &state).map_err(|e| SearchError::Invalid {
            shard: name,
            reason: e.to_string(),
        })?;
        Ok(state)
    }

    async fn load<T: DeserializeOwned>(
        &self,
        hash: ChunkHash,
        kind: ChunkKind,
    ) -> Result<T, SearchError> {
        let state = self.chunk(hash, kind).await?;
        decode(&state).map_err(|e| SearchError::Invalid {
            shard: chunk_name(kind, &hash),
            reason: e.to_string(),
        })
    }
}

fn row(r: &RankedHit, meta: Option<DocMeta>) -> Hit {
    Hit {
        doc_id: r.doc,
        score: r.score,
        ranked: r.clone(),
        meta,
        passage: None,
    }
}

/// How a chunk is named in messages: its kind and the start of its hash.
pub fn chunk_name(kind: ChunkKind, hash: &ChunkHash) -> String {
    format!("{} chunk {hash:?}", kind.name())
}

fn missing(kind: ChunkKind, hash: ChunkHash) -> SearchError {
    SearchError::Invalid {
        shard: chunk_name(kind, &hash),
        reason: "needed but not loaded".into(),
    }
}

#[cfg(test)]
pub(crate) mod tests;

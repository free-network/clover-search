//! Published index format v6 (DESIGN §5, §12): one signed snapshot manifest and
//! content-addressed, immutable chunks it lists by role. Payloads are CBOR compressed
//! with zstd (C `zstd` to encode, behind feature `build`; pure-Rust `ruzstd` to
//! decode); passage blocks use a zstd dictionary trained on the corpus, itself a chunk.
//!
//! * **Term buckets** (hashed: `xxh3(term) mod buckets.len()`): each bucket is a head
//!   chunk ([`HeadChunk`]: every term's entry with its tier-A postings, the query-time
//!   inputs of their docs, their titles and teasers) and tier chunks ([`TierChunk`]:
//!   every other posting of the bucket's terms, with their docs' inputs), listed in
//!   [`BucketRef`].
//! * **Term ranges** ([`RangeChunk`], [`RangeRef`]): every term with its `df`, cut into
//!   ordered ranges; prefix completion reads the ranges a prefix falls into.
//! * **Passage blocks** ([`PassageBlock`], [`BlockRef`]): every doc's display metadata
//!   and its text split into passages, in `(doc, passage)` order.
//! * **Dictionary**: the zstd dictionary passage blocks are compressed with.

use std::collections::BTreeMap;
use std::io::Read;

use ruzstd::decoding::errors::FrameDecoderError;
use ruzstd::decoding::{FrameDecoder, StreamingDecoder};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

/// Decompressed payloads larger than this are rejected. Chunks are far smaller: the
/// builder keeps every compressed chunk under its hard maximum (512 KiB).
pub const MAX_DECODED: u64 = 64 << 20;

/// Name of the manifest's `signed-shard-contract` instance.
pub const MANIFEST_SHARD: &str = "manifest";

/// Version of the index format and of the ranking it encodes. Readers reject any other
/// version. 1: BM25 scores in the postings. 2: query-time BM25 from `tf` and a proxy.
/// 3: prefix shards. 4: the app table and type terms. 5: every posting kept, chunked
/// term lists, every completion. 6: a snapshot manifest listing content-addressed
/// chunks; term buckets with impact tiers whose postings carry the ranking inputs
/// inline (no factor shards), tier A with titles and teasers; ordered term ranges for
/// completion (no prefix shards); passage blocks compressed with a trained dictionary
/// (no doc shards).
pub const FORMAT_VERSION: u32 = 7;

/// Format version of a manifest that predates the `format_version` field.
fn format_version_1() -> u32 {
    1
}

/// BLAKE3 of a chunk's state: its address (with its [`ChunkKind`]) and its check.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChunkHash(pub [u8; 32]);

impl ChunkHash {
    pub fn of(state: &[u8]) -> Self {
        Self(*blake3::hash(state).as_bytes())
    }

    pub fn hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn from_hex(s: &str) -> Option<Self> {
        if s.len() != 64 || !s.is_ascii() {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, o) in out.iter_mut().enumerate() {
            *o = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
        }
        Some(Self(out))
    }
}

impl std::fmt::Debug for ChunkHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", &self.hex()[..16])
    }
}

impl std::fmt::Display for ChunkHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.hex())
    }
}

impl Serialize for ChunkHash {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        serde_bytes::Bytes::new(&self.0).serialize(s)
    }
}

impl<'de> Deserialize<'de> for ChunkHash {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let b = serde_bytes::ByteBuf::deserialize(d)?;
        let a: [u8; 32] = b
            .into_vec()
            .try_into()
            .map_err(|_| serde::de::Error::custom("a chunk hash is 32 bytes"))?;
        Ok(Self(a))
    }
}

/// What a chunk holds: the `kind` byte of its contract parameters (chunk-contract:
/// `content_hash ‖ kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ChunkKind {
    /// A bucket's [`HeadChunk`].
    Head = 1,
    /// A bucket's [`TierChunk`].
    Tier = 2,
    /// A [`PassageBlock`] (dictionary-compressed).
    Passages = 3,
    /// A [`RangeChunk`].
    Range = 4,
    /// The zstd dictionary of the passage blocks (raw dictionary bytes).
    Dictionary = 5,
    /// The [`TopSites`] list.
    TopSites = 6,
    /// The [`LinkGraph`].
    Graph = 7,
    /// The [`AuthorNames`].
    Names = 8,
}

impl ChunkKind {
    pub const ALL: [ChunkKind; 8] = [
        ChunkKind::Head,
        ChunkKind::Tier,
        ChunkKind::Passages,
        ChunkKind::Range,
        ChunkKind::Dictionary,
        ChunkKind::TopSites,
        ChunkKind::Graph,
        ChunkKind::Names,
    ];

    pub fn byte(self) -> u8 {
        self as u8
    }

    pub fn from_byte(b: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.byte() == b)
    }

    pub fn name(self) -> &'static str {
        match self {
            ChunkKind::Head => "head",
            ChunkKind::Tier => "tier",
            ChunkKind::Passages => "passages",
            ChunkKind::Range => "range",
            ChunkKind::Dictionary => "dictionary",
            ChunkKind::TopSites => "top-sites",
            ChunkKind::Graph => "graph",
            ChunkKind::Names => "names",
        }
    }
}

/// The bucket holding `term`. `n` is the number of buckets (non-zero).
pub fn bucket_of(term: &str, n: u32) -> u32 {
    (xxh3_64(term.as_bytes()) % u64::from(n)) as u32
}

/// The signed snapshot root: everything a query reads, by content hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// [`FORMAT_VERSION`] of the build. Readers check it before anything else.
    #[serde(default = "format_version_1")]
    pub format_version: u32,
    /// The build that wrote this manifest.
    pub generation: u64,
    pub tokenizer_version: u32,
    /// Corpus stats for query-time BM25: the number of indexed docs and their mean
    /// weighted length ([`DocInputs::dl`]).
    pub n_docs: u64,
    pub avgdl: f32,
    /// Query-time ranking weights.
    pub weights: Weights,
    /// Unix milliseconds.
    pub built_at: u64,
    /// Source apps of the docs, the targets of [`DocInputs::app`]: the built-in apps
    /// ([`crate::BUILTIN_APPS`]) in their fixed order, then the other apps' slugs, sorted.
    pub apps: Vec<String>,
    /// Term buckets, by [`bucket_of`].
    pub buckets: Vec<BucketRef>,
    /// Ordered term ranges, ascending by first term; the first starts at "".
    pub ranges: Vec<RangeRef>,
    /// Passage blocks, ascending by first `(doc, passage)`.
    pub passages: Vec<BlockRef>,
    /// The zstd dictionary of the passage blocks.
    pub dictionary: ChunkHash,
    /// The [`TopSites`] chunk; absent in older builds (readers that predate it ignore
    /// the field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_sites: Option<ChunkHash>,
    /// The [`LinkGraph`] in one chunk, as builds before [`Manifest::graph_parts`] wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph: Option<ChunkHash>,
    /// The [`LinkGraph`] cut into chunks ([`LinkGraph::split`]), in order; empty in older
    /// builds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub graph_parts: Vec<ChunkHash>,
    /// The [`AuthorNames`] chunk; absent in older builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<ChunkHash>,
}

/// Authors' display names (DESIGN.md §6 "Author names"), as the crawled contracts give
/// them: results and the reader show these instead of keys.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AuthorNames {
    /// `(author key, name)`, sorted by key, each key once.
    pub names: Vec<(String, String)>,
}

impl AuthorNames {
    /// `author`'s name.
    pub fn get(&self, author: &str) -> Option<&str> {
        self.names
            .binary_search_by(|(k, _)| k.as_str().cmp(author))
            .ok()
            .map(|i| self.names[i].1.as_str())
    }
}

/// Which crawled contract links to which (DESIGN.md §6 "Link graph"): every processed
/// contract, and the links between them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkGraph {
    /// Sorted by id.
    pub nodes: Vec<GraphNode>,
    /// `(from, to)` indexes into `nodes`, sorted.
    pub edges: Vec<(u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphNode {
    /// Contract id (base58).
    pub id: String,
    /// Its main doc's title; empty when it has none.
    pub title: String,
    /// The crawler's kind (`website`, `river-room`, …).
    pub kind: String,
    /// Link-graph PageRank.
    pub rank: f32,
}

impl LinkGraph {
    /// The graph cut into `n` parts (at least one) of consecutive nodes, each with the
    /// links from its nodes; edges keep the whole graph's node indexes, so [`Self::join`]
    /// puts the parts back together.
    pub fn split(&self, n: usize) -> Vec<LinkGraph> {
        let per = self.nodes.len().div_ceil(n.max(1)).max(1);
        let mut edges = self.edges.as_slice();
        let mut parts: Vec<LinkGraph> = self
            .nodes
            .chunks(per)
            .enumerate()
            .map(|(i, nodes)| {
                let end = ((i + 1) * per) as u32;
                let cut = edges.partition_point(|e| e.0 < end);
                let (mine, rest) = edges.split_at(cut);
                edges = rest;
                LinkGraph {
                    nodes: nodes.to_vec(),
                    edges: mine.to_vec(),
                }
            })
            .collect();
        if parts.is_empty() {
            parts.push(self.clone());
        }
        parts
    }

    /// The parts of [`Self::split`], in order, as one graph.
    pub fn join(parts: impl IntoIterator<Item = LinkGraph>) -> LinkGraph {
        let mut out = LinkGraph::default();
        for p in parts {
            out.nodes.extend(p.nodes);
            out.edges.extend(p.edges);
        }
        out
    }

    /// The node with contract id `id`.
    pub fn find(&self, id: &str) -> Option<u32> {
        self.nodes
            .binary_search_by(|n| n.id.as_str().cmp(id))
            .ok()
            .map(|i| i as u32)
    }

    /// The nodes `n` links to, and those linking to it.
    pub fn neighbours(&self, n: u32) -> (Vec<u32>, Vec<u32>) {
        let out = self
            .edges
            .iter()
            .filter(|e| e.0 == n)
            .map(|e| e.1)
            .collect();
        let into = self
            .edges
            .iter()
            .filter(|e| e.1 == n)
            .map(|e| e.0)
            .collect();
        (out, into)
    }
}

/// The most linked-to websites (DESIGN.md §6 "Top sites"), best first.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TopSites {
    pub sites: Vec<TopSite>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopSite {
    /// Contract id (base58).
    pub id: String,
    /// The site's main page title.
    pub title: String,
    /// Opening text of the main page.
    pub description: String,
    /// `freenet:<id>/`.
    pub link: String,
    /// FreeNames names pointing at the site.
    pub aliases: Vec<String>,
    /// Source repository URL.
    pub source: Option<String>,
    /// Indexed docs (pages and rendered views).
    pub pages: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BucketRef {
    pub head: ChunkHash,
    /// The bucket's tier chunks; [`Piece::tier`] indexes this list.
    pub tiers: Vec<ChunkHash>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RangeRef {
    /// The range's first term; it holds every term from here to the next range's first.
    pub first: String,
    pub chunk: ChunkHash,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockRef {
    /// `(doc, passage)` of the block's first passage.
    pub first: (u32, u32),
    pub chunk: ChunkHash,
}

impl Manifest {
    /// Structural checks a reader runs before using the manifest.
    pub fn check(&self) -> Result<(), String> {
        let mut apps: Vec<&String> = self.apps.iter().collect();
        apps.sort();
        apps.dedup();
        if apps.len() != self.apps.len() {
            return Err("the app table lists an app twice".into());
        }
        if self.apps.iter().any(|a| a.is_empty()) {
            return Err("the app table has an empty name".into());
        }
        if self.apps.len() > usize::from(u16::MAX) + 1 {
            return Err(format!("{} apps do not fit u16 indexes", self.apps.len()));
        }
        if self.buckets.is_empty() {
            return Err("no term buckets".into());
        }
        if self.buckets.len() > u32::MAX as usize {
            return Err("too many buckets".into());
        }
        if self
            .buckets
            .iter()
            .any(|b| b.tiers.len() > usize::from(u16::MAX))
        {
            return Err("a bucket has more tier chunks than u16 indexes".into());
        }
        match self.ranges.first() {
            Some(r) if r.first.is_empty() => {}
            _ => return Err("the first term range must start at the empty term".into()),
        }
        if !self.ranges.windows(2).all(|w| w[0].first < w[1].first) {
            return Err("term ranges are not ascending".into());
        }
        if !self.passages.windows(2).all(|w| w[0].first < w[1].first) {
            return Err("passage blocks are not ascending".into());
        }
        Ok(())
    }

    /// Every chunk of the snapshot with its kind, each once.
    pub fn chunks(&self) -> Vec<(ChunkHash, ChunkKind)> {
        let mut out: Vec<(ChunkHash, ChunkKind)> = Vec::new();
        out.push((self.dictionary, ChunkKind::Dictionary));
        out.extend(self.top_sites.map(|h| (h, ChunkKind::TopSites)));
        out.extend(self.graph.map(|h| (h, ChunkKind::Graph)));
        out.extend(self.graph_parts.iter().map(|&h| (h, ChunkKind::Graph)));
        out.extend(self.names.map(|h| (h, ChunkKind::Names)));
        for b in &self.buckets {
            out.push((b.head, ChunkKind::Head));
            out.extend(b.tiers.iter().map(|&t| (t, ChunkKind::Tier)));
        }
        out.extend(self.ranges.iter().map(|r| (r.chunk, ChunkKind::Range)));
        out.extend(self.passages.iter().map(|p| (p.chunk, ChunkKind::Passages)));
        let mut seen = std::collections::HashSet::new();
        out.retain(|c| seen.insert(*c));
        out
    }

    /// Index of the passage block holding passage `passage` of `doc`, if any.
    pub fn block_of(&self, doc: u32, passage: u32) -> Option<usize> {
        let i = self.passages.partition_point(|b| b.first <= (doc, passage));
        i.checked_sub(1)
    }
}

/// Ranking weights for `bm25 · (1 + alpha·quality) · freshness(kind, ts)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Weights {
    pub alpha: f32,
    /// Peep scores halve every this many milliseconds of age.
    pub peep_half_life_ms: u64,
}

impl Default for Weights {
    fn default() -> Self {
        Self {
            alpha: 1.0,
            peep_half_life_ms: 30 * 24 * 3600 * 1000,
        }
    }
}

/// The query-time inputs of one doc's score, carried inline in every chunk with a
/// posting of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocInputs {
    /// Weighted doc length: the length BM25 normalizes `tf` by.
    pub dl: u32,
    /// Static quality: PageRank percentile and LLM relevancy ([`quantize_quality`]).
    pub quality: u8,
    pub kind: DocKind,
    /// The doc's source app: an index into [`Manifest::apps`].
    pub app: Option<u16>,
    /// Unix milliseconds.
    pub ts: Option<u64>,
    /// Flagged not safe for work by its source (type `nsfw`, DESIGN §6 "NSFW").
    pub nsfw: bool,
    /// The kind of media the doc is or shows (its `type:`, DESIGN §6 "Media").
    pub media: Option<Media>,
}

/// What kind of file a contract's state is, by its magic bytes (DESIGN §6 "Media").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Media {
    Image,
    Video,
    Audio,
    Pdf,
}

impl Media {
    pub const ALL: [Media; 4] = [Media::Image, Media::Video, Media::Audio, Media::Pdf];

    /// Lowercase name: the `type:` value.
    pub fn name(self) -> &'static str {
        match self {
            Media::Image => "image",
            Media::Video => "video",
            Media::Audio => "audio",
            Media::Pdf => "pdf",
        }
    }

    /// The class of a MIME type, if it is one.
    pub fn of_mime(mime: &str) -> Option<Media> {
        let top = mime.split('/').next().unwrap_or_default();
        match top {
            "image" => Some(Media::Image),
            "video" => Some(Media::Video),
            "audio" => Some(Media::Audio),
            _ if mime == "application/pdf" => Some(Media::Pdf),
            _ => None,
        }
    }
}

/// A media file to preview with a doc: a contract whose state is the file. The UI draws
/// `blurhash` and fetches the contract from the user's node only when it is clicked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preview {
    /// Base58 instance id of the contract holding the file.
    pub contract: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    /// BlurHash of the image (empty for other media).
    pub blurhash: String,
    /// The file inside the contract's web container (served by the node at
    /// `/v1/contract/web/<contract>/<file>`), when the state is not the file itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// One doc containing a term.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Posting {
    pub doc: u32,
    /// The doc's passage where the term occurs most (the first such); 0 when it occurs
    /// in no passage (title, alias or source only).
    pub passage: u32,
    /// Weighted term frequency (saturating); 0 in type terms.
    pub tf: u16,
}

/// Postings sorted by doc id. On the wire: doc-id deltas, passages and tfs as CBOR
/// integer arrays.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "PostingsWire", into = "PostingsWire")]
pub struct Postings(Vec<Posting>);

impl Postings {
    pub fn new(mut postings: Vec<Posting>) -> Self {
        postings.sort_unstable_by_key(|p| p.doc);
        Self(postings)
    }

    pub fn as_slice(&self) -> &[Posting] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Serialize, Deserialize)]
struct PostingsWire {
    docs: Vec<u32>,
    passages: Vec<u32>,
    tfs: Vec<u16>,
}

impl From<Postings> for PostingsWire {
    fn from(p: Postings) -> Self {
        let mut prev = 0u32;
        Self {
            docs: p
                .0
                .iter()
                .map(|q| {
                    let d = q.doc - prev;
                    prev = q.doc;
                    d
                })
                .collect(),
            passages: p.0.iter().map(|q| q.passage).collect(),
            tfs: p.0.iter().map(|q| q.tf).collect(),
        }
    }
}

impl TryFrom<PostingsWire> for Postings {
    type Error = &'static str;

    fn try_from(w: PostingsWire) -> Result<Self, Self::Error> {
        if w.passages.len() != w.docs.len() || w.tfs.len() != w.docs.len() {
            return Err("postings: one passage and one tf per doc");
        }
        let mut prev = 0u32;
        let mut out = Vec::with_capacity(w.docs.len());
        for (i, d) in w.docs.into_iter().enumerate() {
            if i > 0 && d == 0 {
                return Err("postings: doc ids must ascend");
            }
            prev = prev.checked_add(d).ok_or("postings: doc id out of range")?;
            out.push(Posting {
                doc: prev,
                passage: w.passages[i],
                tf: w.tfs[i],
            });
        }
        Ok(Self(out))
    }
}

/// An upper bound on the postings of one [`Piece`], for deciding at query time
/// whether the piece can still change a page's order.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Bound {
    pub max_tf: u16,
    pub min_dl: u32,
    /// Largest [`quantize_proxy`]`(`[`proxy`]`(tf, dl))` of the piece.
    pub max_proxy: u16,
    pub max_quality: u8,
    /// The newest `ts` when every doc of the piece is a peep with a timestamp (its
    /// freshness bounds theirs); `None` otherwise (freshness bound 1).
    pub fresh_ts: Option<u64>,
    /// Largest [`crate::impact`] of the piece (at the build time and default weights).
    pub max_impact: f32,
}

impl Bound {
    /// The bound of a set of postings with their docs' inputs and impacts.
    pub fn of<'a>(postings: impl IntoIterator<Item = (&'a Posting, &'a DocInputs, f32)>) -> Self {
        let mut b = Bound {
            max_tf: 0,
            min_dl: u32::MAX,
            max_proxy: 0,
            max_quality: 0,
            fresh_ts: Some(0),
            max_impact: 0.0,
        };
        for (p, d, impact) in postings {
            b.max_impact = b.max_impact.max(impact);
            b.max_tf = b.max_tf.max(p.tf);
            b.min_dl = b.min_dl.min(d.dl);
            b.max_proxy = b.max_proxy.max(quantize_proxy(proxy(p.tf, d.dl)));
            b.max_quality = b.max_quality.max(d.quality);
            b.fresh_ts = match (b.fresh_ts, d.kind, d.ts) {
                (Some(m), DocKind::Peep, Some(ts)) => Some(m.max(ts)),
                _ => None,
            };
        }
        b
    }

    /// An upper bound on [`bm25_tf`] of any posting of the piece at corpus mean length
    /// `avgdl`; with `dl`, for a doc of that length.
    pub fn tf_part(&self, avgdl: f32, dl: Option<u32>) -> f32 {
        let tf = f32::from(self.max_tf);
        let by_tf = bm25_tf(tf, dl.unwrap_or(self.min_dl) as f32, avgdl);
        // The proxy is the saturation h/(h + k1) at the reference length; for another
        // average length h scales by at most max(1, avgdl / reference).
        let p = (f32::from(self.max_proxy.saturating_add(1)) / f32::from(u16::MAX)).min(1.0);
        let by_proxy = if p >= 1.0 {
            BM25_K1 + 1.0
        } else {
            let h = BM25_K1 * p / (1.0 - p) * (avgdl / PROXY_REF_DL).max(1.0);
            (BM25_K1 + 1.0) * h / (h + BM25_K1)
        };
        by_tf.min(by_proxy)
    }

    /// An upper bound on what any posting of the piece adds to a doc's score at
    /// `now_ms`: `iw` is the term's weight times idf (unused for a type term,
    /// `type_term`). `by_impact` says whether [`Self::max_impact`] applies: the
    /// manifest has the default weights the impacts were computed with, and `now_ms`
    /// is not before the build (freshness only decays).
    pub fn score(
        &self,
        iw: f32,
        type_term: bool,
        avgdl: f32,
        w: &Weights,
        now_ms: u64,
        by_impact: bool,
    ) -> f32 {
        let quality = self.quality(w, now_ms);
        let generic = if type_term {
            quality
        } else {
            iw * self.tf_part(avgdl, None) * quality
        };
        if !by_impact {
            return generic;
        }
        // bm25_tf at avgdl ≤ (k1+1)·max(1, avgdl/128)·proxy (see `tf_part`); a slack
        // of 1e-4 covers f32 rounding.
        let impact = if type_term {
            self.max_impact
        } else {
            iw * (BM25_K1 + 1.0) * (avgdl / PROXY_REF_DL).max(1.0) * self.max_impact
        };
        generic.min(impact * 1.0001)
    }

    /// An upper bound on `(1 + α·quality) · freshness` of the piece's docs at `now_ms`.
    pub fn quality(&self, w: &Weights, now_ms: u64) -> f32 {
        let fresh = match self.fresh_ts {
            Some(ts) => freshness(DocKind::Peep, Some(ts), now_ms, w),
            None => 1.0,
        };
        (1.0 + w.alpha * dequantize_quality(self.max_quality)) * fresh
    }
}

/// Part of a term's postings beyond tier A, in one tier chunk of its bucket. A term's
/// pieces come in impact order (tier B, then C).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Piece {
    /// Index into the bucket's [`BucketRef::tiers`].
    pub tier: u16,
    pub count: u32,
    pub bound: Bound,
}

/// One term's entry in its bucket's head chunk.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TermEntry {
    /// Number of indexed docs with the term.
    pub df: u32,
    /// Tier A: the term's best postings by a doc-local impact (see the builder).
    pub top: Postings,
    /// The rest, in impact order.
    pub pieces: Vec<Piece>,
}

/// Link, title and teaser of a doc, inline in head chunks so the first page renders
/// (clickable) after wave 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Display {
    pub link: String,
    pub title: String,
    pub teaser: String,
    /// The LLM's title (DESIGN §6 "LLM summaries").
    pub llm_title: Option<String>,
}

/// A bucket's head chunk.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HeadChunk {
    pub terms: BTreeMap<String, TermEntry>,
    /// Inputs of every doc in a tier-A posting here.
    #[serde(with = "doc_table")]
    pub docs: BTreeMap<u32, DocInputs>,
    /// Title and teaser of every doc in a tier-A posting here.
    #[serde(with = "display_table")]
    pub display: BTreeMap<u32, Display>,
}

/// A bucket's tier chunk: pieces of several of its terms.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TierChunk {
    /// One piece per term.
    pub terms: BTreeMap<String, Postings>,
    /// Inputs of every doc in a posting here.
    #[serde(with = "doc_table")]
    pub docs: BTreeMap<u32, DocInputs>,
}

/// Doc tables on the wire: columns (doc-id deltas, lengths, PageRanks, kinds, apps as
/// index + 1 or 0, timestamps or 0), which compress far better than a map of structs.
mod doc_table {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{DocInputs, DocKind, Media};

    #[derive(Serialize, Deserialize)]
    struct Wire {
        docs: Vec<u32>,
        dl: Vec<u32>,
        #[serde(with = "serde_bytes")]
        quality: Vec<u8>,
        #[serde(with = "serde_bytes")]
        kind: Vec<u8>,
        app: Vec<u32>,
        ts: Vec<u64>,
        /// Positions (into `docs`) of the NSFW docs, ascending. Optional: readers that
        /// predate it ignore it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        nsfw: Vec<u32>,
        /// Positions of the docs with media, ascending, and each one's [`Media`] (index
        /// into `Media::ALL`). Optional like `nsfw`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        media_docs: Vec<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty", with = "serde_bytes")]
        media: Vec<u8>,
    }

    pub fn serialize<S: Serializer>(t: &BTreeMap<u32, DocInputs>, s: S) -> Result<S::Ok, S::Error> {
        let mut prev = 0;
        Wire {
            docs: t
                .keys()
                .map(|&d| {
                    let x = d - prev;
                    prev = d;
                    x
                })
                .collect(),
            dl: t.values().map(|d| d.dl).collect(),
            quality: t.values().map(|d| d.quality).collect(),
            kind: t
                .values()
                .map(|d| {
                    DocKind::ALL
                        .iter()
                        .position(|k| *k == d.kind)
                        .expect("a kind") as u8
                })
                .collect(),
            app: t
                .values()
                .map(|d| d.app.map_or(0, |a| u32::from(a) + 1))
                .collect(),
            ts: t.values().map(|d| d.ts.unwrap_or(0)).collect(),
            nsfw: t
                .values()
                .enumerate()
                .filter(|(_, d)| d.nsfw)
                .map(|(i, _)| i as u32)
                .collect(),
            media_docs: t
                .values()
                .enumerate()
                .filter(|(_, d)| d.media.is_some())
                .map(|(i, _)| i as u32)
                .collect(),
            media: t
                .values()
                .filter_map(|d| d.media)
                .map(|m| Media::ALL.iter().position(|x| *x == m).expect("a media") as u8)
                .collect(),
        }
        .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<u32, DocInputs>, D::Error> {
        use serde::de::Error;
        let w = Wire::deserialize(d)?;
        let n = w.docs.len();
        if [
            w.dl.len(),
            w.quality.len(),
            w.kind.len(),
            w.app.len(),
            w.ts.len(),
        ]
        .iter()
        .any(|&l| l != n)
        {
            return Err(D::Error::custom("doc table columns differ in length"));
        }
        if w.nsfw.iter().any(|&i| i as usize >= n) {
            return Err(D::Error::custom("nsfw doc position out of range"));
        }
        let nsfw: std::collections::HashSet<u32> = w.nsfw.into_iter().collect();
        if w.media_docs.len() != w.media.len() || w.media_docs.iter().any(|&i| i as usize >= n) {
            return Err(D::Error::custom("bad media column"));
        }
        let mut media = std::collections::HashMap::new();
        for (&i, &m) in w.media_docs.iter().zip(&w.media) {
            let m = *Media::ALL
                .get(usize::from(m))
                .ok_or_else(|| D::Error::custom("unknown media"))?;
            media.insert(i, m);
        }
        let mut out = BTreeMap::new();
        let mut doc = 0u32;
        for i in 0..n {
            if i > 0 && w.docs[i] == 0 {
                return Err(D::Error::custom("doc table ids must ascend"));
            }
            doc = doc
                .checked_add(w.docs[i])
                .ok_or_else(|| D::Error::custom("doc id out of range"))?;
            let kind = *DocKind::ALL
                .get(usize::from(w.kind[i]))
                .ok_or_else(|| D::Error::custom("unknown doc kind"))?;
            let app = match w.app[i] {
                0 => None,
                a => Some(u16::try_from(a - 1).map_err(|_| D::Error::custom("app out of range"))?),
            };
            out.insert(
                doc,
                DocInputs {
                    dl: w.dl[i],
                    quality: w.quality[i],
                    kind,
                    app,
                    ts: (w.ts[i] != 0).then_some(w.ts[i]),
                    nsfw: nsfw.contains(&(i as u32)),
                    media: media.get(&(i as u32)).copied(),
                },
            );
        }
        Ok(out)
    }
}

/// Display tables on the wire: doc ids, links, titles, teasers as columns.
mod display_table {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Display;

    #[derive(Serialize, Deserialize)]
    struct Wire {
        docs: Vec<u32>,
        links: Vec<String>,
        titles: Vec<String>,
        teasers: Vec<String>,
        /// LLM titles, "" for none; empty when no doc has one.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        llm_titles: Vec<String>,
    }

    pub fn serialize<S: Serializer>(t: &BTreeMap<u32, Display>, s: S) -> Result<S::Ok, S::Error> {
        Wire {
            docs: t.keys().copied().collect(),
            links: t.values().map(|d| d.link.clone()).collect(),
            titles: t.values().map(|d| d.title.clone()).collect(),
            teasers: t.values().map(|d| d.teaser.clone()).collect(),
            llm_titles: if t.values().any(|d| d.llm_title.is_some()) {
                t.values()
                    .map(|d| d.llm_title.clone().unwrap_or_default())
                    .collect()
            } else {
                Vec::new()
            },
        }
        .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<u32, Display>, D::Error> {
        let w = Wire::deserialize(d)?;
        let n = w.docs.len();
        if w.links.len() != n
            || w.titles.len() != n
            || w.teasers.len() != n
            || !(w.llm_titles.is_empty() || w.llm_titles.len() == n)
        {
            return Err(serde::de::Error::custom(
                "display table columns differ in length",
            ));
        }
        let mut llm = w.llm_titles.into_iter();
        Ok(w.docs
            .into_iter()
            .zip(w.links)
            .zip(w.titles.into_iter().zip(w.teasers))
            .map(|((d, link), (title, teaser))| {
                let llm_title = llm.next().filter(|t| !t.is_empty());
                (
                    d,
                    Display {
                        link,
                        title,
                        teaser,
                        llm_title,
                    },
                )
            })
            .collect())
    }
}

/// An ordered range of terms with their `df`, for prefix completion.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RangeChunk {
    /// Ascending by term.
    pub terms: Vec<(String, u32)>,
}

/// Display metadata of a doc.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocMeta {
    pub link: String,
    pub title: String,
    pub kind: DocKind,
    /// Unix milliseconds.
    pub ts: Option<u64>,
    pub author: Option<String>,
    /// Source repository URL, shown as a badge.
    pub source: Option<String>,
    /// FreeNames names pointing at this doc's contract.
    pub aliases: Vec<String>,
    /// A media file to preview with the doc. Optional: readers that predate it ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Preview>,
    /// Where the doc's text lives, for reading it live from the node (DESIGN §6
    /// "Reader"). Optional: readers that predate it ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<ReadRef>,
    /// The LLM's summary of the doc (DESIGN §6 "LLM summaries").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm: Option<Summary>,
}

/// An LLM's summary of a doc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    /// At most 120 chars.
    pub title: String,
    /// At most 1200 chars.
    pub description: String,
    /// At most 10, each at most 20 chars, lowercase.
    pub tags: Vec<String>,
}

/// The contract a doc was extracted from, how to extract it and which item it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRef {
    pub contract: String,
    /// The crawler's name for the contract's kind (`clover_extract::read`).
    pub kind: String,
    /// The doc's key within its contract.
    pub item: String,
}

/// Some docs' passages, in `(doc, passage)` order, each doc with its metadata.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PassageBlock {
    pub docs: Vec<BlockDoc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockDoc {
    pub doc: u32,
    pub meta: DocMeta,
    /// Number of the first passage here.
    pub first: u32,
    pub passages: Vec<String>,
}

impl PassageBlock {
    /// The metadata of `doc` and its passage `passage`, if this block holds the doc
    /// (the passage is `None` when the block holds the doc but not that passage, e.g.
    /// a doc without text).
    pub fn find(&self, doc: u32, passage: u32) -> Option<(&DocMeta, Option<&str>)> {
        let i = self
            .docs
            .partition_point(|d| (d.doc, d.first) <= (doc, passage));
        let d = match i.checked_sub(1).map(|i| &self.docs[i]) {
            Some(d) if d.doc == doc => d,
            // The passage is before this block's part of the doc: any part has the meta.
            _ => self.docs.iter().find(|d| d.doc == doc)?,
        };
        let text = passage
            .checked_sub(d.first)
            .and_then(|k| d.passages.get(k as usize))
            .map(String::as_str);
        Some((&d.meta, text))
    }

    /// Bytes the decoded block holds (for cache budgets).
    pub fn weight(&self) -> usize {
        self.docs
            .iter()
            .map(|d| {
                64 + d.meta.link.len()
                    + d.meta.title.len()
                    + d.passages.iter().map(|p| p.len() + 24).sum::<usize>()
            })
            .sum()
    }
}

/// Linear quantization of a doc's static quality in `[0, 1]` (DESIGN §4: half
/// PageRank percentile, half LLM relevancy) to 256 levels.
pub fn quantize_quality(q: f32) -> u8 {
    if q.is_nan() {
        return 0;
    }
    (q.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Inverse of [`quantize_quality`].
pub fn dequantize_quality(q: u8) -> f32 {
    f32::from(q) / 255.0
}

/// Freshness factor: peeps decay with half-life `w.peep_half_life_ms` from `now_ms`;
/// every other kind and a peep without a timestamp gets 1.
pub fn freshness(kind: DocKind, ts: Option<u64>, now_ms: u64, w: &Weights) -> f32 {
    match (kind, ts) {
        (DocKind::Peep, Some(ts)) => {
            let age = now_ms.saturating_sub(ts) as f64;
            0.5f64.powf(age / w.peep_half_life_ms.max(1) as f64) as f32
        }
        _ => 1.0,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DocKind {
    Page,
    Peep,
    Profile,
    Room,
    /// A record from an app-owned contract's state (generic extractor). Not decayed.
    App,
}

impl DocKind {
    pub const ALL: [DocKind; 5] = [
        DocKind::Page,
        DocKind::Peep,
        DocKind::Profile,
        DocKind::Room,
        DocKind::App,
    ];

    /// Lowercase name: the `type:` value and the result badge.
    pub fn name(self) -> &'static str {
        match self {
            DocKind::Page => "page",
            DocKind::Peep => "peep",
            DocKind::Profile => "profile",
            DocKind::Room => "room",
            DocKind::App => "app",
        }
    }
}

/// BM25 parameters. Fixed, because the stored proxies are computed with them.
pub const BM25_K1: f32 = 1.2;
pub const BM25_B: f32 = 0.75;

/// Fixed reference doc length for [`proxy`], in place of the corpus `avgdl`.
pub const PROXY_REF_DL: f32 = 128.0;

/// BM25 inverse document frequency (the Lucene/tantivy form, never negative).
pub fn idf(n_docs: u64, df: u32) -> f32 {
    let (n, df) = (n_docs as f32, df as f32);
    (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
}

/// BM25's term-frequency part, `(k1+1)·tf / (tf + k1·(1 − b + b·dl/avgdl))`.
pub fn bm25_tf(tf: f32, dl: f32, avgdl: f32) -> f32 {
    let norm = 1.0 - BM25_B + BM25_B * dl / avgdl.max(f32::MIN_POSITIVE);
    (BM25_K1 + 1.0) * tf / (tf + BM25_K1 * norm)
}

/// Doc-local stand-in for [`bm25_tf`]: BM25 saturation with [`PROXY_REF_DL`] as the
/// average length, scaled to `[0, 1)`.
pub fn proxy(tf: u16, dl: u32) -> f32 {
    bm25_tf(f32::from(tf), dl as f32, PROXY_REF_DL) / (BM25_K1 + 1.0)
}

/// Map a proxy in `[0, 1]` linearly to a `u16` (out-of-range clamps).
pub fn quantize_proxy(p: f32) -> u16 {
    (p.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16
}

/// Inverse of [`quantize_proxy`].
pub fn dequantize_proxy(q: u16) -> f32 {
    f32::from(q) / f32::from(u16::MAX)
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("zstd frame: {0}")]
    Frame(#[from] FrameDecoderError),
    #[error("zstd dictionary: {0}")]
    Dictionary(String),
    #[error("zstd: {0}")]
    Zstd(#[from] std::io::Error),
    #[error("decompressed payload exceeds {MAX_DECODED} bytes")]
    TooLarge,
    #[error("cbor: {0}")]
    Cbor(#[from] ciborium::de::Error<std::io::Error>),
}

/// zstd level used by [`encode`]. Chunks are written once per build.
#[cfg(feature = "build")]
pub const ZSTD_LEVEL: i32 = 19;

fn cbor<T: Serialize>(payload: &T) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::into_writer(payload, &mut out).expect("CBOR into a Vec cannot fail for index types");
    out
}

/// Serialize a payload with the native C zstd at [`ZSTD_LEVEL`] (feature `build`).
#[cfg(feature = "build")]
pub fn encode<T: Serialize>(payload: &T) -> Vec<u8> {
    zstd::bulk::compress(&cbor(payload), ZSTD_LEVEL)
        .expect("zstd compression of an in-memory buffer failed")
}

/// [`encode`] with a zstd dictionary (passage blocks).
#[cfg(feature = "build")]
pub fn encode_with_dict<T: Serialize>(payload: &T, dict: &[u8]) -> Vec<u8> {
    zstd::bulk::Compressor::with_dictionary(ZSTD_LEVEL, dict)
        .and_then(|mut c| c.compress(&cbor(payload)))
        .expect("zstd dictionary compression of an in-memory buffer failed")
}

/// The CBOR of a payload, uncompressed (dictionary training samples, size estimates).
pub fn to_cbor<T: Serialize>(payload: &T) -> Vec<u8> {
    cbor(payload)
}

fn decode_frame<T: DeserializeOwned>(
    bytes: &[u8],
    decoder: FrameDecoder,
) -> Result<T, DecodeError> {
    let mut out = Vec::new();
    StreamingDecoder::new_with_decoder(bytes, decoder)?
        .take(MAX_DECODED + 1)
        .read_to_end(&mut out)?;
    if out.len() as u64 > MAX_DECODED {
        return Err(DecodeError::TooLarge);
    }
    Ok(ciborium::from_reader(out.as_slice())?)
}

/// Inverse of `encode` (pure Rust, builds for wasm).
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, DecodeError> {
    decode_frame(bytes, FrameDecoder::new())
}

/// Inverse of `encode_with_dict`, given the raw dictionary.
pub fn decode_with_dict<T: DeserializeOwned>(bytes: &[u8], dict: &[u8]) -> Result<T, DecodeError> {
    let dict = ruzstd::decoding::Dictionary::decode_dict(dict)
        .map_err(|e| DecodeError::Dictionary(e.to_string()))?;
    let mut decoder = FrameDecoder::new();
    decoder.add_dict(dict)?;
    decode_frame(bytes, decoder)
}

/// A manifest that can't be used: see [`decode_manifest`].
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("the index has format v{index}, this reader supports v{FORMAT_VERSION}")]
    Format { index: u32 },
    #[error(transparent)]
    Decode(#[from] DecodeError),
}

/// Decode a manifest, rejecting any format other than [`FORMAT_VERSION`] before the
/// rest of it is interpreted.
pub fn decode_manifest(bytes: &[u8]) -> Result<Manifest, ManifestError> {
    #[derive(Deserialize)]
    struct Probe {
        #[serde(default = "format_version_1")]
        format_version: u32,
    }
    let probe: Probe = decode(bytes)?;
    if probe.format_version != FORMAT_VERSION {
        return Err(ManifestError::Format {
            index: probe.format_version,
        });
    }
    Ok(decode(bytes)?)
}

/// A fetched chunk whose content does not match its address.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("chunk {expected} holds content hashing to {got}")]
pub struct HashMismatch {
    pub expected: ChunkHash,
    pub got: ChunkHash,
}

/// Check that `state` is the chunk `hash` names.
pub fn verify_chunk(hash: &ChunkHash, state: &[u8]) -> Result<(), HashMismatch> {
    let got = ChunkHash::of(state);
    if got == *hash {
        Ok(())
    } else {
        Err(HashMismatch {
            expected: *hash,
            got,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn h(n: u8) -> ChunkHash {
        ChunkHash([n; 32])
    }

    pub(crate) fn manifest() -> Manifest {
        Manifest {
            format_version: FORMAT_VERSION,
            generation: 7,
            tokenizer_version: crate::TOKENIZER_VERSION,
            n_docs: 12345,
            avgdl: 321.5,
            weights: Weights::default(),
            built_at: 1_790_000_000_000,
            apps: vec!["website".into(), "freefold".into()],
            buckets: vec![
                BucketRef {
                    head: h(1),
                    tiers: vec![h(2), h(3)],
                },
                BucketRef {
                    head: h(4),
                    tiers: vec![],
                },
            ],
            ranges: vec![
                RangeRef {
                    first: String::new(),
                    chunk: h(5),
                },
                RangeRef {
                    first: "m".into(),
                    chunk: h(6),
                },
            ],
            passages: vec![
                BlockRef {
                    first: (0, 0),
                    chunk: h(7),
                },
                BlockRef {
                    first: (9, 3),
                    chunk: h(8),
                },
            ],
            dictionary: h(9),
            top_sites: None,
            graph: None,
            graph_parts: Vec::new(),
            names: None,
        }
    }

    #[cfg(feature = "build")]
    #[test]
    fn manifest_roundtrip_and_checks() {
        let m = manifest();
        assert_eq!(decode_manifest(&encode(&m)).unwrap(), m);
        m.check().unwrap();
        assert_eq!(m.chunks().len(), 9);
        assert_eq!(m.chunks()[0], (h(9), ChunkKind::Dictionary));
        assert_eq!(m.block_of(0, 0), Some(0));
        assert_eq!(m.block_of(9, 2), Some(0));
        assert_eq!(m.block_of(9, 3), Some(1));
        assert_eq!(m.block_of(100, 0), Some(1));

        // The top sites chunk is optional: listed when present, and a manifest with it
        // still decodes for a reader without the field (unknown fields are ignored).
        let mut with = m.clone();
        with.top_sites = Some(h(10));
        let bytes = encode(&with);
        assert_eq!(decode_manifest(&bytes).unwrap(), with);
        assert_eq!(with.chunks()[1], (h(10), ChunkKind::TopSites));
        with.graph = Some(h(11));
        assert_eq!(decode_manifest(&encode(&with)).unwrap(), with);
        assert_eq!(with.chunks()[2], (h(11), ChunkKind::Graph));
        with.names = Some(h(12));
        assert_eq!(decode_manifest(&encode(&with)).unwrap(), with);
        assert_eq!(with.chunks()[3], (h(12), ChunkKind::Names));
        let names = AuthorNames {
            names: vec![("a1".into(), "Alice".into()), ("b2".into(), "Bob".into())],
        };
        assert_eq!(names.get("b2"), Some("Bob"));
        assert_eq!(names.get("c3"), None);
        #[derive(Deserialize)]
        struct Older {
            generation: u64,
            dictionary: ChunkHash,
        }
        let older: Older = decode(&bytes).unwrap();
        assert_eq!((older.generation, older.dictionary), (7, h(9)));

        let mut bad = m.clone();
        bad.ranges[0].first = "a".into();
        assert!(bad.check().is_err());
        let mut bad = m.clone();
        bad.passages.swap(0, 1);
        assert!(bad.check().is_err());
        let mut bad = m.clone();
        bad.apps.push("website".into());
        assert!(bad.check().unwrap_err().contains("twice"));
        let mut bad = m;
        bad.buckets.clear();
        assert!(bad.check().is_err());
    }

    #[cfg(feature = "build")]
    #[test]
    fn other_format_versions_are_rejected() {
        #[derive(Serialize)]
        struct V1 {
            generation: u64,
        }
        let err = decode_manifest(&encode(&V1 { generation: 3 })).unwrap_err();
        assert!(matches!(err, ManifestError::Format { index: 1 }), "{err}");
        #[derive(Serialize)]
        struct V5 {
            format_version: u32,
            n_term_shards: u32,
        }
        let err = decode_manifest(&encode(&V5 {
            format_version: 5,
            n_term_shards: 32,
        }))
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "the index has format v5, this reader supports v7"
        );
        assert!(matches!(
            decode_manifest(b"garbage"),
            Err(ManifestError::Decode(_))
        ));
    }

    #[cfg(feature = "build")]
    #[test]
    fn chunks_roundtrip() {
        let inputs = DocInputs {
            dl: 10,
            quality: quantize_quality(0.5),
            kind: DocKind::Peep,
            app: Some(1),
            ts: Some(5),
            nsfw: false,
            media: None,
        };
        let postings = Postings::new(vec![
            Posting {
                doc: 900,
                passage: 3,
                tf: 2,
            },
            Posting {
                doc: 4,
                passage: 0,
                tf: u16::MAX,
            },
        ]);
        assert_eq!(postings.as_slice()[0].doc, 4);
        let head = HeadChunk {
            terms: BTreeMap::from([(
                "freenet".into(),
                TermEntry {
                    df: 3000,
                    top: postings.clone(),
                    pieces: vec![Piece {
                        tier: 1,
                        count: 2998,
                        bound: Bound::of(postings.as_slice().iter().map(|p| (p, &inputs, 0.5))),
                    }],
                },
            )]),
            docs: BTreeMap::from([
                (
                    4,
                    DocInputs {
                        media: Some(Media::Pdf),
                        ..inputs
                    },
                ),
                (
                    900,
                    DocInputs {
                        nsfw: true,
                        media: Some(Media::Image),
                        ..inputs
                    },
                ),
            ]),
            display: BTreeMap::from([
                (
                    4,
                    Display {
                        link: "freenet:x/".into(),
                        title: "T".into(),
                        teaser: "自由".into(),
                        llm_title: Some("Freedom".into()),
                    },
                ),
                (
                    9,
                    Display {
                        link: "freenet:y/".into(),
                        title: "U".into(),
                        teaser: String::new(),
                        llm_title: None,
                    },
                ),
            ]),
        };
        assert_eq!(decode::<HeadChunk>(&encode(&head)).unwrap(), head);
        let tier = TierChunk {
            terms: BTreeMap::from([("freenet".into(), postings)]),
            docs: BTreeMap::from([(4, inputs)]),
        };
        assert_eq!(decode::<TierChunk>(&encode(&tier)).unwrap(), tier);
    }

    /// Passage blocks round-trip through a dictionary trained by the C zstd and are
    /// decoded by ruzstd (the UI's decoder).
    #[cfg(feature = "build")]
    #[test]
    fn dictionary_roundtrip_with_ruzstd() {
        let block = |i: u32| PassageBlock {
            docs: vec![BlockDoc {
                doc: i,
                meta: DocMeta {
                    link: format!("freenet:site{i}/index.html"),
                    title: format!("Page number {i}"),
                    kind: DocKind::Page,
                    ts: None,
                    author: None,
                    source: Some("https://github.com/freenet/freenet-core".into()),
                    aliases: vec![],
                    preview: (i == 3).then(|| Preview {
                        contract: "C".into(),
                        mime: "image/png".into(),
                        width: 8,
                        height: 6,
                        blurhash: "LEHV6nWB2yk8pyo0adR*.7kCMdnj".into(),
                        file: None,
                    }),
                    read: (i == 2).then(|| ReadRef {
                        contract: "C".into(),
                        kind: "radica-feed".into(),
                        item: "post/1".into(),
                    }),
                    llm: (i == 4).then(|| Summary {
                        title: "Freenet contracts".into(),
                        description: "About contracts and delegates.".into(),
                        tags: vec!["freenet".into(), "contracts".into()],
                    }),
                },
                first: 0,
                passages: vec![format!(
                    "Freenet is a peer-to-peer platform for censorship-resistant \
                     communication and publishing; page {i} talks about contracts, \
                     delegates and the web container number {}.",
                    i * 7
                )],
            }],
        };
        let samples: Vec<Vec<u8>> = (0..400).map(|i| to_cbor(&block(i))).collect();
        let dict = zstd::dict::from_samples(&samples, 4096).unwrap();
        let b = block(1234);
        let summarized = block(4);
        assert_eq!(
            decode_with_dict::<PassageBlock>(&encode_with_dict(&summarized, &dict), &dict).unwrap(),
            summarized
        );
        let with = encode_with_dict(&b, &dict);
        let without = encode(&b);
        assert!(
            with.len() < without.len(),
            "{} vs {}",
            with.len(),
            without.len()
        );
        assert_eq!(decode_with_dict::<PassageBlock>(&with, &dict).unwrap(), b);
        // Without the dictionary the frame can't be read.
        assert!(decode::<PassageBlock>(&with).is_err());
        assert_eq!(
            b.find(1234, 0).unwrap().1,
            Some(b.docs[0].passages[0].as_str())
        );
        assert_eq!(b.find(1234, 1).unwrap().1, None);
        assert!(b.find(1, 0).is_none());
    }

    #[test]
    fn hashes() {
        let x = ChunkHash::of(b"abc");
        assert_eq!(ChunkHash::from_hex(&x.hex()), Some(x));
        assert!(ChunkHash::from_hex("zz").is_none());
        verify_chunk(&x, b"abc").unwrap();
        let e = verify_chunk(&x, b"abd").unwrap_err();
        assert_eq!(e.expected, x);
        for k in ChunkKind::ALL {
            assert_eq!(ChunkKind::from_byte(k.byte()), Some(k));
        }
        assert_eq!(ChunkKind::from_byte(0), None);
    }

    #[test]
    fn quality_is_linear() {
        assert_eq!(quantize_quality(-1.0), 0);
        assert_eq!(quantize_quality(f32::NAN), 0);
        assert_eq!(quantize_quality(2.0), 255);
        assert_eq!(dequantize_quality(255), 1.0);
        for q in [0.0f32, 0.1, 0.5, 0.73, 1.0] {
            assert!((dequantize_quality(quantize_quality(q)) - q).abs() <= 0.5 / 255.0 + 1e-6);
        }
    }

    #[test]
    fn bounds_hold() {
        let w = Weights::default();
        let docs: Vec<(Posting, DocInputs)> = (0..50u32)
            .map(|i| {
                (
                    Posting {
                        doc: i,
                        passage: 0,
                        tf: (i % 7) as u16 + 1,
                    },
                    DocInputs {
                        dl: 5 + i * 13,
                        quality: (i * 4 % 256) as u8,
                        kind: if i % 2 == 0 {
                            DocKind::Peep
                        } else {
                            DocKind::Page
                        },
                        app: None,
                        ts: Some(1_000_000 + u64::from(i)),
                        nsfw: false,
                        media: None,
                    },
                )
            })
            .collect();
        let built = 1_500_000;
        let impacts: Vec<f32> = docs
            .iter()
            .map(|(p, d)| crate::impact("t", p, d, built, &w))
            .collect();
        let b = Bound::of(docs.iter().zip(&impacts).map(|((p, d), i)| (p, d, *i)));
        assert_eq!(b.fresh_ts, None, "pages are not decayed");
        for avgdl in [20.0f32, 128.0, 134.0, 900.0] {
            let ub = b.tf_part(avgdl, None);
            for (p, d) in &docs {
                let s = bm25_tf(f32::from(p.tf), d.dl as f32, avgdl);
                assert!(s <= ub + 1e-5, "{s} > {ub} at {avgdl}");
                assert!(s <= b.tf_part(avgdl, Some(d.dl)) + 1e-5);
                let q = (1.0 + dequantize_quality(d.quality))
                    * freshness(d.kind, d.ts, 2_000_000, &w);
                assert!(q <= b.quality(&w, 2_000_000) + 1e-6);
                // The whole contribution, with the impact bound (now after the build).
                let iw = 1.7;
                assert!(iw * s * q <= b.score(iw, false, avgdl, &w, 2_000_000, true));
            }
        }
        // The impact bound is the tighter one here.
        assert!(
            b.score(1.0, false, 134.0, &w, 2_000_000, true)
                < b.score(1.0, false, 134.0, &w, 2_000_000, false)
        );
        let peeps: Vec<&(Posting, DocInputs)> = docs
            .iter()
            .filter(|(_, d)| d.kind == DocKind::Peep)
            .collect();
        let b = Bound::of(peeps.iter().map(|(p, d)| (p, d, 1.0)));
        assert_eq!(b.fresh_ts, Some(1_000_048));
    }

    #[cfg(feature = "build")]
    #[test]
    fn postings_wire_rejects_bad_input() {
        #[derive(Serialize)]
        struct Wire {
            docs: Vec<u32>,
            passages: Vec<u32>,
            tfs: Vec<u16>,
        }
        let bad = Wire {
            docs: vec![1, 2],
            passages: vec![0],
            tfs: vec![1, 1],
        };
        assert!(decode::<Postings>(&encode(&bad)).is_err());
        let dup = Wire {
            docs: vec![1, 0],
            passages: vec![0, 0],
            tfs: vec![1, 1],
        };
        assert!(decode::<Postings>(&encode(&dup)).is_err());
    }

    #[test]
    fn bm25_parts() {
        assert!(idf(1000, 1) > idf(1000, 10));
        assert!(idf(10, 10) > 0.0);
        assert!(bm25_tf(2.0, 100.0, 100.0) > bm25_tf(1.0, 100.0, 100.0));
        assert!(bm25_tf(1000.0, 100.0, 100.0) < BM25_K1 + 1.0);
        assert!(proxy(1, 10) > proxy(1, 1000));
    }

    #[test]
    fn graph_splits_and_joins() {
        let node = |id: &str| GraphNode {
            id: id.into(),
            title: String::new(),
            kind: "website".into(),
            rank: 0.0,
        };
        let g = LinkGraph {
            nodes: ["a", "b", "c", "d", "e"].map(node).to_vec(),
            edges: vec![(0, 4), (1, 0), (2, 3), (3, 1), (4, 2)],
        };
        for n in 1..=6 {
            let parts = g.split(n);
            assert!(parts.len() <= n.max(1), "{n}");
            assert_eq!(LinkGraph::join(parts), g, "{n}");
        }
        let parts = g.split(2);
        assert_eq!(parts[1].nodes.len(), 2);
        assert_eq!(parts[1].edges, [(3, 1), (4, 2)]);
        assert_eq!(LinkGraph::default().split(3), [LinkGraph::default()]);
    }

    #[test]
    fn graph_neighbours() {
        let node = |id: &str| GraphNode {
            id: id.into(),
            title: String::new(),
            kind: "website".into(),
            rank: 0.0,
        };
        let g = LinkGraph {
            nodes: vec![node("A"), node("B"), node("C")],
            edges: vec![(0, 1), (0, 2), (2, 0)],
        };
        assert_eq!(g.find("C"), Some(2));
        assert_eq!(g.find("D"), None);
        assert_eq!(g.neighbours(0), (vec![1, 2], vec![2]));
        assert_eq!(g.neighbours(1), (vec![], vec![0]));
    }
}

//! Published shard payloads (DESIGN §5): CBOR, compressed with zstd (C `zstd`
//! to encode, behind feature `build`; pure-Rust `ruzstd` to decode).

use std::collections::BTreeMap;
use std::io::Read;

use ruzstd::decoding::StreamingDecoder;
use ruzstd::decoding::errors::FrameDecoderError;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

/// Postings per piece of a term's list (DESIGN §5): a term entry in its term shard
/// holds the first this many, and each continuation chunk shard
/// ([`chunk_shard_name`]) the next this many. Every posting is kept; a term with no
/// more than this many postings is answered by its term shard alone.
pub const CHUNK_POSTINGS: usize = 8192;

/// Decompressed payloads larger than this are rejected (state cap is 50 MiB). Shards
/// are far smaller: the builder keeps every compressed shard under its hard maximum,
/// and a term's postings beyond [`CHUNK_POSTINGS`] go to chunk shards.
pub const MAX_DECODED: u64 = 64 << 20;

pub const MANIFEST_SHARD: &str = "manifest";

/// Version of the shard format and of the ranking it encodes. Readers reject any other
/// version. 1 (implied by a manifest without `format_version`): postings carried BM25
/// scores quantized against `score_max`. 2: postings carry weighted term frequencies
/// and a doc-local proxy, and BM25 is computed at query time (DESIGN §4). 3: adds the
/// prefix shards `p/<i>` (completions for prefix search) and their manifest entries. 4:
/// adds the source-app table [`Manifest::apps`], each doc's app ([`Factors::app`]) and
/// the synthetic type terms ([`crate::type_term`]) for `type:` searches. 5: every
/// posting is kept (no cut to the best 1000), postings are in doc-id order, a term's
/// list beyond [`CHUNK_POSTINGS`] continues in chunk shards `tc/<hash>/<k>`
/// ([`ChunkShard`], [`TermEntry::chunks`]), and prefix shards list every completion.
pub const FORMAT_VERSION: u32 = 5;

/// Format version of a manifest that predates the `format_version` field.
fn format_version_1() -> u32 {
    1
}

pub fn term_shard_name(i: u32) -> String {
    format!("t/{i}")
}

pub fn doc_shard_name(j: u32) -> String {
    format!("d/{j}")
}

pub fn factor_shard_name(k: u32) -> String {
    format!("f/{k}")
}

pub fn prefix_shard_name(i: u32) -> String {
    format!("p/{i}")
}

/// Continuation chunk `k` (1-based) of `term`'s postings: `tc/<xxh3(term), 16 hex
/// digits>/<k>`. Its generation is [`TermEntry::chunks`]`[k - 1]`.
pub fn chunk_shard_name(term: &str, k: u32) -> String {
    format!("tc/{:016x}/{k}", xxh3_64(term.as_bytes()))
}

/// Term shard holding `term`. `n` is `Manifest::n_term_shards` (non-zero).
pub fn term_shard_of(term: &str, n: u32) -> u32 {
    (xxh3_64(term.as_bytes()) % u64::from(n)) as u32
}

/// Prefix shard holding `prefix` (a key from [`crate::prefix_key`]). `n` is
/// `Manifest::n_prefix_shards` (non-zero).
pub fn prefix_shard_of(prefix: &str, n: u32) -> u32 {
    (xxh3_64(prefix.as_bytes()) % u64::from(n)) as u32
}

/// Doc shard holding `doc_id`. `n` is `Manifest::n_doc_shards` (non-zero).
pub fn doc_shard_of(doc_id: u32, n: u32) -> u32 {
    doc_id % n
}

/// Factor shard holding `doc_id`. `n` is `Manifest::n_factor_shards` (non-zero).
pub fn factor_shard_of(doc_id: u32, n: u32) -> u32 {
    doc_id % n
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// [`FORMAT_VERSION`] of the build. Readers check it before anything else.
    #[serde(default = "format_version_1")]
    pub format_version: u32,
    /// The build that wrote this manifest.
    pub generation: u64,
    pub tokenizer_version: u32,
    pub n_term_shards: u32,
    pub n_doc_shards: u32,
    pub n_factor_shards: u32,
    pub n_prefix_shards: u32,
    /// Corpus stats for query-time BM25: the number of indexed docs and their mean
    /// weighted length ([`Factors::dl`]).
    pub n_docs: u64,
    pub avgdl: f32,
    /// Query-time ranking weights; see [`crate::rerank`].
    pub weights: Weights,
    /// Unix milliseconds.
    pub built_at: u64,
    /// The generation every shard is expected to carry.
    pub shard_generations: ShardGenerations,
    /// Source apps of the docs, the targets of [`Factors::app`]: the built-in apps
    /// ([`crate::BUILTIN_APPS`]) in their fixed order, then the slugs
    /// ([`crate::app_slug`]) of the app-owned contracts' apps that have docs, sorted.
    pub apps: Vec<String>,
}

/// For each shard kind, indexed by shard number, the generation in which that shard's
/// content last changed (DESIGN §5). A build keeps an unchanged shard's generation, so
/// its bytes stay identical and the publisher skips it. Plain CBOR integers: generations
/// are small, so most entries take one to three bytes before compression.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardGenerations {
    pub term: Vec<u64>,
    pub factor: Vec<u64>,
    pub doc: Vec<u64>,
    pub prefix: Vec<u64>,
}

impl Manifest {
    /// Structural checks a reader must run before using the manifest: non-zero shard
    /// counts, one generation per shard, and none newer than the manifest.
    pub fn check(&self) -> Result<(), String> {
        let kinds = [
            ("term", self.n_term_shards, &self.shard_generations.term),
            (
                "factor",
                self.n_factor_shards,
                &self.shard_generations.factor,
            ),
            ("doc", self.n_doc_shards, &self.shard_generations.doc),
            (
                "prefix",
                self.n_prefix_shards,
                &self.shard_generations.prefix,
            ),
        ];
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
        for (kind, n, gens) in kinds {
            if n == 0 {
                return Err(format!("{kind} shard count is zero"));
            }
            if gens.len() != n as usize {
                return Err(format!(
                    "{} {kind} shard generations for {n} {kind} shards",
                    gens.len()
                ));
            }
            if let Some(g) = gens.iter().find(|&&g| g > self.generation) {
                return Err(format!(
                    "a {kind} shard generation {g} is newer than the manifest's {}",
                    self.generation
                ));
            }
        }
        Ok(())
    }

    /// A fetched term shard `i` carrying `generation` is the one this manifest lists.
    pub fn term_current(&self, i: u32, generation: u64) -> bool {
        self.shard_generations.term.get(i as usize) == Some(&generation)
    }

    /// See [`Self::term_current`].
    pub fn factor_current(&self, k: u32, generation: u64) -> bool {
        self.shard_generations.factor.get(k as usize) == Some(&generation)
    }

    /// See [`Self::term_current`].
    pub fn doc_current(&self, j: u32, generation: u64) -> bool {
        self.shard_generations.doc.get(j as usize) == Some(&generation)
    }

    /// See [`Self::term_current`].
    pub fn prefix_current(&self, i: u32, generation: u64) -> bool {
        self.shard_generations.prefix.get(i as usize) == Some(&generation)
    }
}

/// Ranking weights for `bm25 · (1 + alpha·pagerank) · freshness(kind, ts)`.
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TermShard {
    /// Generation in which this shard's content last changed.
    pub generation: u64,
    pub terms: BTreeMap<String, TermEntry>,
}

/// One term's entry. Everything in it depends only on the docs containing the term,
/// not on corpus-wide statistics, so it changes only when one of those docs does.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TermEntry {
    /// Number of indexed docs containing the term: the postings here plus those of its
    /// chunks.
    pub df: u32,
    /// The first [`CHUNK_POSTINGS`] postings (all of them for most terms).
    pub postings: Postings,
    /// One entry per continuation chunk shard ([`chunk_shard_name`]`(term, k)` for
    /// `k = 1..=chunks.len()`): the generation that chunk carries. Empty when the
    /// postings above are all of them.
    pub chunks: Vec<u64>,
}

/// A term's entry and its continuation chunks for all its `postings`: the first
/// [`CHUNK_POSTINGS`] in the entry, the rest in chunks `1..`, every generation (the
/// chunks' and the entry's record of them) set to `generation`. `df` is the number of
/// postings.
pub fn split_term(term: &str, postings: Postings, generation: u64) -> (TermEntry, Vec<ChunkShard>) {
    let df = u32::try_from(postings.len()).expect("doc ids are u32, so a term's df fits");
    let mut pieces = postings.into_chunks().into_iter();
    let first = pieces.next().expect("into_chunks gives at least one piece");
    let chunks: Vec<ChunkShard> = pieces
        .zip(1..)
        .map(|(postings, k)| ChunkShard {
            generation,
            term: term.to_owned(),
            k,
            postings,
        })
        .collect();
    let entry = TermEntry {
        df,
        postings: first,
        chunks: vec![generation; chunks.len()],
    };
    (entry, chunks)
}

/// A continuation of one term's postings (DESIGN §5), `tc/<hash>/<k>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChunkShard {
    /// Generation in which this shard's content last changed.
    pub generation: u64,
    /// The term, so a reader can check the shard is the one it asked for.
    pub term: String,
    /// Its number `k`, 1-based.
    pub k: u32,
    /// Postings `k·CHUNK_POSTINGS ..` of the term's doc-id-ordered list.
    pub postings: Postings,
}

/// One doc containing a term.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Posting {
    pub doc: u32,
    /// Weighted term frequency: the sum over fields of the term's frequency times the
    /// field's weight, saturating at `u16::MAX`.
    pub tf: u16,
    /// [`proxy`] of `tf` and the doc's length, quantized with [`quantize_proxy`].
    pub proxy: u16,
}

/// Postings sorted by doc id ascending. On the wire doc ids are deltas from the previous
/// entry (signed; a writer only produces positive ones), and `tf`s and proxies are byte
/// strings of big-endian `u16`s; CBOR's integer encoding makes the small deltas
/// varint-sized.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "PostingsWire", into = "PostingsWire")]
pub struct Postings(Vec<Posting>);

impl Postings {
    /// Sorts into posting order (doc id). Every posting is kept.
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

    /// Split into the pieces of [`CHUNK_POSTINGS`] a term is stored in: the first for
    /// its [`TermEntry`], the rest for its chunk shards. At least one (empty if there
    /// are no postings).
    pub fn into_chunks(self) -> Vec<Postings> {
        if self.0.is_empty() {
            return vec![Postings::default()];
        }
        self.0
            .chunks(CHUNK_POSTINGS)
            .map(|c| Postings(c.to_vec()))
            .collect()
    }
}

#[derive(Serialize, Deserialize)]
struct PostingsWire {
    doc_deltas: Vec<i64>,
    #[serde(with = "serde_bytes")]
    tfs: Vec<u8>,
    #[serde(with = "serde_bytes")]
    proxies: Vec<u8>,
}

impl From<Postings> for PostingsWire {
    fn from(p: Postings) -> Self {
        let mut prev = 0i64;
        let doc_deltas =
            p.0.iter()
                .map(|q| {
                    let delta = i64::from(q.doc) - prev;
                    prev = i64::from(q.doc);
                    delta
                })
                .collect();
        Self {
            doc_deltas,
            tfs: p.0.iter().flat_map(|q| q.tf.to_be_bytes()).collect(),
            proxies: p.0.iter().flat_map(|q| q.proxy.to_be_bytes()).collect(),
        }
    }
}

impl TryFrom<PostingsWire> for Postings {
    type Error = &'static str;

    fn try_from(w: PostingsWire) -> Result<Self, Self::Error> {
        let n = w.doc_deltas.len();
        if w.tfs.len() != 2 * n || w.proxies.len() != 2 * n {
            return Err("postings: tfs and proxies must hold one u16 per doc delta");
        }
        let u16s = |b: &[u8]| -> Vec<u16> {
            b.chunks_exact(2)
                .map(|b| u16::from_be_bytes([b[0], b[1]]))
                .collect()
        };
        let mut prev = 0i64;
        w.doc_deltas
            .into_iter()
            .zip(u16s(&w.tfs))
            .zip(u16s(&w.proxies))
            .map(|((delta, tf), proxy)| {
                prev = prev.checked_add(delta).ok_or("postings: delta overflow")?;
                let doc = u32::try_from(prev).map_err(|_| "postings: doc id out of range")?;
                Ok(Posting { doc, tf, proxy })
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }
}

/// Completions for prefix search (DESIGN §5): each prefix key ([`crate::prefix_key`])
/// → every index term starting with it, most frequent (highest `df`) first, ties by
/// term. Built by [`crate::completion_table`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrefixShard {
    /// Generation in which this shard's content last changed.
    pub generation: u64,
    pub prefixes: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocShard {
    /// Generation in which this shard's content last changed.
    pub generation: u64,
    pub docs: BTreeMap<u32, DocMeta>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DocMeta {
    pub link: String,
    pub title: String,
    /// At most 200 chars.
    pub snippet: String,
    pub kind: DocKind,
    /// Unix milliseconds.
    pub ts: Option<u64>,
    pub author: Option<String>,
    /// Source repository URL, shown as a badge.
    pub source: Option<String>,
    /// FreeNames names pointing at this doc's contract.
    pub aliases: Vec<String>,
}

/// Per-doc ranking factors applied at query time (DESIGN §4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FactorShard {
    /// Generation in which this shard's content last changed.
    pub generation: u64,
    pub docs: BTreeMap<u32, Factors>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Factors {
    /// PageRank normalized to `[0, 1]` (divided by the corpus maximum), see
    /// [`quantize_pagerank`].
    pub pagerank: u8,
    pub kind: DocKind,
    /// Unix milliseconds.
    pub ts: Option<u64>,
    /// Weighted doc length: the sum over fields of the field's token count times its
    /// weight, the length BM25 normalizes `tf` by.
    pub dl: u32,
    /// The doc's source app: an index into [`Manifest::apps`]. `None` for a doc of an
    /// app-owned contract whose app is no longer known.
    pub app: Option<u16>,
}

/// Map a normalized PageRank in `[0, 1]` linearly to a byte (out-of-range clamps).
pub fn quantize_pagerank(p: f32) -> u8 {
    (p.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Inverse of [`quantize_pagerank`].
pub fn dequantize_pagerank(q: u8) -> f32 {
    f32::from(q) / 255.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

/// BM25 parameters. Fixed, because the postings' proxy is computed with them.
pub const BM25_K1: f32 = 1.2;
pub const BM25_B: f32 = 0.75;

/// Fixed reference doc length for [`proxy`], in place of the corpus `avgdl` (which
/// changes with every build). Only the order of postings and the candidate selection
/// use it; final scores use the manifest's `avgdl`.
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

/// Doc-local stand-in for [`bm25_tf`] that does not depend on corpus statistics:
/// BM25 saturation with [`PROXY_REF_DL`] as the average length, scaled to `[0, 1)`.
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
    #[error("zstd: {0}")]
    Zstd(#[from] std::io::Error),
    #[error("decompressed payload exceeds {MAX_DECODED} bytes")]
    TooLarge,
    #[error("cbor: {0}")]
    Cbor(#[from] ciborium::de::Error<std::io::Error>),
}

/// zstd level used by [`encode`]. Shards are small and written once per build,
/// so a slow, high level is affordable.
#[cfg(feature = "build")]
pub const ZSTD_LEVEL: i32 = 19;

/// Serialize a shard payload ([`Manifest`], [`TermShard`], [`ChunkShard`],
/// [`FactorShard`], [`DocShard`] or [`PrefixShard`]) with the native C zstd at [`ZSTD_LEVEL`]. Builder only
/// (feature `build`); [`decode`] reads it with pure-Rust ruzstd.
#[cfg(feature = "build")]
pub fn encode<T: Serialize>(payload: &T) -> Vec<u8> {
    let mut cbor = Vec::new();
    ciborium::into_writer(payload, &mut cbor).expect("CBOR into a Vec cannot fail for shard types");
    zstd::bulk::compress(&cbor, ZSTD_LEVEL).expect("zstd compression of an in-memory buffer failed")
}

/// Inverse of `encode` (pure Rust, builds for wasm).
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, DecodeError> {
    let mut cbor = Vec::new();
    StreamingDecoder::new(bytes)?
        .take(MAX_DECODED + 1)
        .read_to_end(&mut cbor)?;
    if cbor.len() as u64 > MAX_DECODED {
        return Err(DecodeError::TooLarge);
    }
    Ok(ciborium::from_reader(cbor.as_slice())?)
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
/// rest of it is interpreted (another version may not even decode as a [`Manifest`]).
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "build")]
    #[test]
    fn manifest_roundtrip() {
        let m = Manifest {
            format_version: FORMAT_VERSION,
            generation: 7,
            tokenizer_version: crate::TOKENIZER_VERSION,
            n_term_shards: 64,
            n_doc_shards: 16,
            n_factor_shards: 4,
            n_prefix_shards: 2,
            n_docs: 12345,
            avgdl: 321.5,
            weights: Weights::default(),
            built_at: 1_790_000_000_000,
            shard_generations: ShardGenerations {
                term: (1..=64).map(|i| i % 8).collect(),
                factor: vec![7, 3, 1, 7],
                doc: vec![2; 16],
                prefix: vec![5, 6],
            },
            apps: vec!["website".into(), "freefold".into()],
        };
        assert_eq!(decode::<Manifest>(&encode(&m)).unwrap(), m);
        assert_eq!(decode_manifest(&encode(&m)).unwrap(), m);
        m.check().unwrap();
        assert!(m.term_current(2, 3) && !m.term_current(2, 7) && !m.term_current(64, 0));
        assert!(m.factor_current(1, 3) && m.doc_current(15, 2) && !m.doc_current(16, 2));
        assert!(m.prefix_current(1, 6) && !m.prefix_current(0, 6) && !m.prefix_current(2, 6));

        let mut bad = m.clone();
        bad.shard_generations.doc.pop();
        assert!(
            bad.check()
                .unwrap_err()
                .contains("15 doc shard generations")
        );
        let mut bad = m.clone();
        bad.shard_generations.factor[0] = 8;
        assert!(bad.check().is_err());
        let mut bad = m.clone();
        bad.shard_generations.prefix.push(1);
        assert!(
            bad.check()
                .unwrap_err()
                .contains("3 prefix shard generations for 2")
        );
        let mut bad = m.clone();
        bad.apps.push("website".into());
        assert!(bad.check().unwrap_err().contains("twice"));
        let mut bad = m;
        bad.n_term_shards = 0;
        assert!(bad.check().is_err());
    }

    /// Other format versions, including a v1 manifest without the field, are rejected
    /// by version before anything else is read.
    #[cfg(feature = "build")]
    #[test]
    fn manifest_format_versions() {
        #[derive(Serialize)]
        struct V1 {
            generation: u64,
            score_max: f32,
        }
        let v1 = encode(&V1 {
            generation: 3,
            score_max: 9.0,
        });
        let err = decode_manifest(&v1).unwrap_err();
        assert!(matches!(err, ManifestError::Format { index: 1 }), "{err}");
        assert_eq!(
            err.to_string(),
            format!("the index has format v1, this reader supports v{FORMAT_VERSION}")
        );

        #[derive(Serialize)]
        struct Future {
            format_version: u32,
            something_else: String,
        }
        let v99 = encode(&Future {
            format_version: 99,
            something_else: "x".into(),
        });
        assert!(matches!(
            decode_manifest(&v99),
            Err(ManifestError::Format { index: 99 })
        ));
        assert!(matches!(
            decode_manifest(b"garbage"),
            Err(ManifestError::Decode(_))
        ));
    }

    fn posting(doc: u32, tf: u16, proxy: u16) -> Posting {
        Posting { doc, tf, proxy }
    }

    #[cfg(feature = "build")]
    #[test]
    fn term_shard_roundtrip() {
        let postings = Postings::new(vec![
            posting(5, 1, 10),
            posting(900, 3, 60_000),
            posting(3, 2, 60_000),
            posting(4_000_000_000, 1, 10),
            posting(0, u16::MAX, 1),
            posting(7, 4, 300),
        ]);
        assert_eq!(
            postings.as_slice(),
            [
                posting(0, u16::MAX, 1),
                posting(3, 2, 60_000),
                posting(5, 1, 10),
                posting(7, 4, 300),
                posting(900, 3, 60_000),
                posting(4_000_000_000, 1, 10),
            ]
        );
        let shard = TermShard {
            generation: 7,
            terms: BTreeMap::from([
                (
                    "freenet".into(),
                    TermEntry {
                        df: 1234,
                        postings: postings.clone(),
                        chunks: vec![3, 7],
                    },
                ),
                ("empty".into(), TermEntry::default()),
            ]),
        };
        assert_eq!(decode::<TermShard>(&encode(&shard)).unwrap(), shard);
        let chunk = ChunkShard {
            generation: 3,
            term: "freenet".into(),
            k: 1,
            postings,
        };
        assert_eq!(decode::<ChunkShard>(&encode(&chunk)).unwrap(), chunk);
    }

    /// Every posting is kept, however many; split into chunks they reassemble exactly.
    #[test]
    fn postings_keep_all_and_chunk_exactly() {
        let n = 2 * CHUNK_POSTINGS + 5;
        let all: Vec<Posting> = (0..n as u32)
            .rev()
            .map(|d| posting(d * 3, 1, (d % 1200) as u16))
            .collect();
        let p = Postings::new(all.clone());
        assert_eq!(p.len(), n);
        let chunks = p.clone().into_chunks();
        assert_eq!(
            chunks.iter().map(Postings::len).collect::<Vec<_>>(),
            [CHUNK_POSTINGS, CHUNK_POSTINGS, 5]
        );
        let joined: Vec<Posting> = chunks
            .iter()
            .flat_map(|c| c.as_slice().iter().copied())
            .collect();
        assert_eq!(joined, p.as_slice());
        let mut sorted = all;
        sorted.sort_by_key(|q| q.doc);
        assert_eq!(joined, sorted);
        assert_eq!(Postings::default().into_chunks(), [Postings::default()]);
        let one = Postings::new(vec![posting(1, 1, 1)]);
        assert_eq!(one.clone().into_chunks(), [one]);
    }

    #[cfg(feature = "build")]
    #[test]
    fn prefix_shard_roundtrip() {
        let shard = PrefixShard {
            generation: 4,
            prefixes: BTreeMap::from([
                ("fr".into(), vec!["freenet".into(), "free".into()]),
                ("сво".into(), vec!["свобода".into()]),
            ]),
        };
        assert_eq!(decode::<PrefixShard>(&encode(&shard)).unwrap(), shard);
    }

    #[cfg(feature = "build")]
    #[test]
    fn doc_shard_roundtrip() {
        let shard = DocShard {
            generation: 7,
            docs: BTreeMap::from([
                (
                    3,
                    DocMeta {
                        link: "freenet:E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ/index.html"
                            .into(),
                        title: "Freenet".into(),
                        snippet: "Decentralized, censorship-resistant".into(),
                        kind: DocKind::Page,
                        ts: None,
                        author: None,
                        source: Some("https://github.com/freenet/freenet-core".into()),
                        aliases: vec!["freenet".into(), "home".into()],
                    },
                ),
                (
                    19,
                    DocMeta {
                        link: "freenet:x/peep".into(),
                        title: String::new(),
                        snippet: "hello 自由".into(),
                        kind: DocKind::Peep,
                        ts: Some(1_790_000_000_000),
                        author: Some("alice".into()),
                        source: None,
                        aliases: vec![],
                    },
                ),
            ]),
        };
        assert_eq!(decode::<DocShard>(&encode(&shard)).unwrap(), shard);
    }

    #[cfg(feature = "build")]
    #[test]
    fn factor_shard_roundtrip() {
        let shard = FactorShard {
            generation: 7,
            docs: BTreeMap::from([
                (
                    0,
                    Factors {
                        pagerank: quantize_pagerank(1.0),
                        kind: DocKind::Page,
                        ts: None,
                        dl: 0,
                        app: Some(3),
                    },
                ),
                (
                    4_000_000_000,
                    Factors {
                        pagerank: 0,
                        kind: DocKind::Peep,
                        ts: Some(1_790_000_000_000),
                        dl: u32::MAX,
                        app: None,
                    },
                ),
            ]),
        };
        assert_eq!(decode::<FactorShard>(&encode(&shard)).unwrap(), shard);
    }

    #[test]
    fn pagerank_quantization() {
        assert_eq!(quantize_pagerank(0.0), 0);
        assert_eq!(quantize_pagerank(1.0), 255);
        assert_eq!(quantize_pagerank(-1.0), 0);
        assert_eq!(quantize_pagerank(2.0), 255);
        assert_eq!(dequantize_pagerank(255), 1.0);
        assert!((dequantize_pagerank(quantize_pagerank(0.3)) - 0.3).abs() < 0.5 / 255.0);
    }

    #[cfg(feature = "build")]
    #[test]
    fn decode_rejects_garbage() {
        assert!(decode::<Manifest>(b"not zstd").is_err());
        assert!(decode::<Manifest>(&encode(&"a string")).is_err());
    }

    #[test]
    fn bm25_parts() {
        // Rarer terms weigh more; idf is never negative.
        assert!(idf(1000, 1) > idf(1000, 10));
        assert!(idf(1000, 10) > idf(1000, 900));
        assert!(idf(10, 10) > 0.0);
        // More occurrences score higher, with saturation; longer docs score lower.
        assert!(bm25_tf(2.0, 100.0, 100.0) > bm25_tf(1.0, 100.0, 100.0));
        assert!(bm25_tf(1000.0, 100.0, 100.0) < BM25_K1 + 1.0);
        assert!(bm25_tf(1.0, 50.0, 100.0) > bm25_tf(1.0, 200.0, 100.0));
        // At the reference length the proxy is BM25's tf part, scaled to [0, 1).
        let p = proxy(3, PROXY_REF_DL as u32);
        assert!((p * (BM25_K1 + 1.0) - bm25_tf(3.0, PROXY_REF_DL, PROXY_REF_DL)).abs() < 1e-6);
        assert!(proxy(1, 10) > proxy(1, 1000));
        assert!(proxy(u16::MAX, 0) < 1.0);
    }

    #[test]
    fn proxy_quantization() {
        assert_eq!(quantize_proxy(0.0), 0);
        assert_eq!(quantize_proxy(1.0), u16::MAX);
        assert_eq!(quantize_proxy(-1.0), 0);
        assert_eq!(quantize_proxy(2.0), u16::MAX);
        for p in [0.001f32, 0.3, 0.5, 0.999] {
            assert!((dequantize_proxy(quantize_proxy(p)) - p).abs() <= 0.5 / 65535.0 + 1e-7);
        }
        // Close proxies stay apart.
        assert!(quantize_proxy(proxy(1, 300)) > quantize_proxy(proxy(1, 301)));
    }

    #[cfg(feature = "build")]
    #[test]
    fn postings_wire_rejects_bad_lengths() {
        #[derive(Serialize)]
        struct Wire {
            doc_deltas: Vec<i64>,
            #[serde(with = "serde_bytes")]
            tfs: Vec<u8>,
            #[serde(with = "serde_bytes")]
            proxies: Vec<u8>,
        }
        let bad = Wire {
            doc_deltas: vec![1, 2],
            tfs: vec![0, 1, 0, 1],
            proxies: vec![0, 1, 2],
        };
        assert!(decode::<Postings>(&encode(&bad)).is_err());
        let bad = Wire {
            doc_deltas: vec![1],
            tfs: vec![],
            proxies: vec![0, 1],
        };
        assert!(decode::<Postings>(&encode(&bad)).is_err());
        let good = Wire {
            doc_deltas: vec![4, -1],
            tfs: vec![0, 3, 1, 0],
            proxies: vec![1, 0, 0, 2],
        };
        assert_eq!(
            decode::<Postings>(&encode(&good)).unwrap().as_slice(),
            [posting(4, 3, 256), posting(3, 256, 2)]
        );
    }

    #[test]
    fn shard_routing() {
        assert_eq!(term_shard_of("freenet", 64), term_shard_of("freenet", 64));
        assert!((0..1000).all(|i| term_shard_of(&i.to_string(), 8) < 8));
        assert_eq!(doc_shard_of(37, 16), 5);
        assert_eq!(term_shard_name(3), "t/3");
        assert_eq!(doc_shard_name(5), "d/5");
        assert_eq!(factor_shard_of(37, 4), 1);
        assert_eq!(factor_shard_name(1), "f/1");
        assert_eq!(prefix_shard_name(2), "p/2");
        let c = chunk_shard_name("freenet", 2);
        assert!(c.starts_with("tc/") && c.ends_with("/2") && c.len() == 3 + 16 + 2);
        assert_ne!(c, chunk_shard_name("freenets", 2));
        assert_ne!(c, chunk_shard_name("freenet", 1));
        assert!((0..1000).all(|i| prefix_shard_of(&i.to_string(), 4) < 4));
    }
}

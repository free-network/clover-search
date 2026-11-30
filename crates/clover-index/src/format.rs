//! Published shard payloads (DESIGN §5): CBOR, compressed with zstd (C `zstd`
//! to encode, behind feature `build`; pure-Rust `ruzstd` to decode).

use std::collections::BTreeMap;
use std::io::Read;

use ruzstd::decoding::StreamingDecoder;
use ruzstd::decoding::errors::FrameDecoderError;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

/// At most this many postings are kept per term (K in DESIGN §5).
pub const MAX_POSTINGS: usize = 1000;

/// Decompressed payloads larger than this are rejected (state cap is 50 MiB).
pub const MAX_DECODED: u64 = 64 << 20;

pub const MANIFEST_SHARD: &str = "manifest";

pub fn term_shard_name(i: u32) -> String {
    format!("t/{i}")
}

pub fn doc_shard_name(j: u32) -> String {
    format!("d/{j}")
}

pub fn factor_shard_name(k: u32) -> String {
    format!("f/{k}")
}

/// Term shard holding `term`. `n` is `Manifest::n_term_shards` (non-zero).
pub fn term_shard_of(term: &str, n: u32) -> u32 {
    (xxh3_64(term.as_bytes()) % u64::from(n)) as u32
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
    /// The build that wrote this manifest.
    pub generation: u64,
    pub tokenizer_version: u32,
    pub n_term_shards: u32,
    pub n_doc_shards: u32,
    pub n_factor_shards: u32,
    /// Corpus stats (N, avgdl) the BM25 scores were computed with.
    pub n_docs: u64,
    pub avgdl: f32,
    /// Top of the posting-score quantization range; see [`quantize_score`].
    pub score_max: f32,
    /// Query-time ranking weights; see [`crate::rerank`].
    pub weights: Weights,
    /// Unix milliseconds.
    pub built_at: u64,
    /// The generation every shard is expected to carry.
    pub shard_generations: ShardGenerations,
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
        ];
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
    pub terms: BTreeMap<String, Postings>,
}

/// `(doc_id, quantized score)` sorted by score descending, then doc id ascending,
/// at most [`MAX_POSTINGS`]. On the wire doc ids are deltas from the previous
/// entry (signed, since ids restart at each score step) and scores a byte
/// string of big-endian `u16`s; CBOR's integer encoding makes the small deltas
/// varint-sized.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "PostingsWire", into = "PostingsWire")]
pub struct Postings(Vec<(u32, u16)>);

impl Postings {
    /// Sorts into posting order and keeps the best [`MAX_POSTINGS`].
    pub fn new(mut postings: Vec<(u32, u16)>) -> Self {
        postings.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        postings.truncate(MAX_POSTINGS);
        Self(postings)
    }

    pub fn as_slice(&self) -> &[(u32, u16)] {
        &self.0
    }
}

#[derive(Serialize, Deserialize)]
struct PostingsWire {
    doc_deltas: Vec<i64>,
    #[serde(with = "serde_bytes")]
    scores: Vec<u8>,
}

impl From<Postings> for PostingsWire {
    fn from(p: Postings) -> Self {
        let mut prev = 0i64;
        let doc_deltas =
            p.0.iter()
                .map(|&(doc, _)| {
                    let delta = i64::from(doc) - prev;
                    prev = i64::from(doc);
                    delta
                })
                .collect();
        Self {
            doc_deltas,
            scores: p.0.into_iter().flat_map(|(_, s)| s.to_be_bytes()).collect(),
        }
    }
}

impl TryFrom<PostingsWire> for Postings {
    type Error = &'static str;

    fn try_from(w: PostingsWire) -> Result<Self, Self::Error> {
        if w.scores.len() != 2 * w.doc_deltas.len() {
            return Err("postings: scores must hold one u16 per doc delta");
        }
        let mut prev = 0i64;
        w.doc_deltas
            .into_iter()
            .zip(
                w.scores
                    .chunks_exact(2)
                    .map(|b| u16::from_be_bytes([b[0], b[1]])),
            )
            .map(|(delta, score)| {
                prev = prev.checked_add(delta).ok_or("postings: delta overflow")?;
                let doc = u32::try_from(prev).map_err(|_| "postings: doc id out of range")?;
                Ok((doc, score))
            })
            .collect::<Result<_, _>>()
            .map(Self)
    }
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

/// Largest quantized score.
const Q_MAX: f32 = u16::MAX as f32;

/// Map a non-negative posting score to a `u16` on a log scale shared by all terms:
/// `q = round(65535 · ln(1+s) / ln(1+score_max))`. Every step is the same relative
/// change (~0.007% for `score_max` = 100), and because the scale is global, scores
/// of different terms stay comparable when summed. (Linear per-term-max scaling
/// was rejected: it erases the IDF difference between a rare and a common term.)
pub fn quantize_score(s: f32, score_max: f32) -> u16 {
    let q = Q_MAX * s.max(0.0).ln_1p() / score_max.ln_1p();
    q.round().clamp(0.0, Q_MAX) as u16
}

/// Inverse of [`quantize_score`].
pub fn dequantize_score(q: u16, score_max: f32) -> f32 {
    (f32::from(q) / Q_MAX * score_max.ln_1p()).exp_m1()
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

/// Serialize a shard payload ([`Manifest`], [`TermShard`], [`FactorShard`] or
/// [`DocShard`]) with the native C zstd at [`ZSTD_LEVEL`]. Builder only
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "build")]
    #[test]
    fn manifest_roundtrip() {
        let m = Manifest {
            generation: 7,
            tokenizer_version: crate::TOKENIZER_VERSION,
            n_term_shards: 64,
            n_doc_shards: 16,
            n_factor_shards: 4,
            n_docs: 12345,
            avgdl: 321.5,
            score_max: 42.0,
            weights: Weights::default(),
            built_at: 1_790_000_000_000,
            shard_generations: ShardGenerations {
                term: (1..=64).map(|i| i % 8).collect(),
                factor: vec![7, 3, 1, 7],
                doc: vec![2; 16],
            },
        };
        assert_eq!(decode::<Manifest>(&encode(&m)).unwrap(), m);
        m.check().unwrap();
        assert!(m.term_current(2, 3) && !m.term_current(2, 7) && !m.term_current(64, 0));
        assert!(m.factor_current(1, 3) && m.doc_current(15, 2) && !m.doc_current(16, 2));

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
        let mut bad = m;
        bad.n_term_shards = 0;
        assert!(bad.check().is_err());
    }

    #[cfg(feature = "build")]
    #[test]
    fn term_shard_roundtrip() {
        let postings = Postings::new(vec![
            (5, 10),
            (900, 60_000),
            (3, 60_000),
            (4_000_000_000, 10),
            (0, 1),
            (7, 300),
        ]);
        assert_eq!(
            postings.as_slice(),
            [
                (3, 60_000),
                (900, 60_000),
                (7, 300),
                (5, 10),
                (4_000_000_000, 10),
                (0, 1)
            ]
        );
        let shard = TermShard {
            generation: 7,
            terms: BTreeMap::from([
                ("freenet".into(), postings),
                ("empty".into(), Postings::default()),
            ]),
        };
        assert_eq!(decode::<TermShard>(&encode(&shard)).unwrap(), shard);
    }

    #[test]
    fn postings_truncate_to_k() {
        let p = Postings::new((0..1500).map(|d| (d, (d % 1200) as u16)).collect());
        assert_eq!(p.as_slice().len(), MAX_POSTINGS);
        assert_eq!(p.as_slice()[0], (1199, 1199));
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
                    },
                ),
                (
                    4_000_000_000,
                    Factors {
                        pagerank: 0,
                        kind: DocKind::Peep,
                        ts: Some(1_790_000_000_000),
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
    fn quantization() {
        let max = 50.0;
        assert_eq!(quantize_score(0.0, max), 0);
        assert_eq!(quantize_score(max, max), u16::MAX);
        assert_eq!(quantize_score(max * 2.0, max), u16::MAX);
        assert_eq!(quantize_score(-1.0, max), 0);
        for s in [0.01f32, 0.3, 1.0, 7.5, 49.0] {
            let back = dequantize_score(quantize_score(s, max), max);
            // Half a step: ln(1+max)/65535/2 in ln(1+s), i.e. ~3e-5 relative to 1+s.
            assert!((back - s).abs() / (1.0 + s) < 5e-5, "{s} -> {back}");
        }
    }

    /// Close scores stay apart (with one byte, 0.256 and 0.264 both became 13 at
    /// `score_max` = 100), so near-ties are not broken by doc id alone.
    #[test]
    fn close_scores_do_not_tie() {
        for max in [1.0f32, 10.0, 100.0] {
            let (a, b) = (quantize_score(0.256, max), quantize_score(0.264, max));
            assert!(a < b, "max {max}: {a} vs {b}");
            assert!(dequantize_score(a, max) < dequantize_score(b, max));
        }
        assert!(quantize_score(10.0, 100.0) < quantize_score(10.01, 100.0));
    }

    #[cfg(feature = "build")]
    #[test]
    fn postings_wire_rejects_odd_scores() {
        #[derive(Serialize)]
        struct Wire {
            doc_deltas: Vec<i64>,
            #[serde(with = "serde_bytes")]
            scores: Vec<u8>,
        }
        let bad = Wire {
            doc_deltas: vec![1, 2],
            scores: vec![0, 1, 2],
        };
        assert!(decode::<Postings>(&encode(&bad)).is_err());
        let good = Wire {
            doc_deltas: vec![4, -1],
            scores: vec![1, 0, 0, 2],
        };
        assert_eq!(
            decode::<Postings>(&encode(&good)).unwrap().as_slice(),
            [(4, 256), (3, 2)]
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
    }
}

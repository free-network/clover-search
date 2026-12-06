//! Dictionary training for the builder, and a small in-memory builder of a complete
//! v6 index (real chunks and manifest) for tests of the readers (this crate, the UI).

use std::collections::{BTreeMap, HashMap};

use crate::format::{
    BlockDoc, BlockRef, BucketRef, ChunkHash, ChunkKind, Display, DocInputs, DocKind, DocMeta,
    FORMAT_VERSION, HeadChunk, Manifest, PassageBlock, Posting, RangeChunk, RangeRef, TierChunk,
    Weights, bucket_of, encode, encode_with_dict, quantize_quality, to_cbor,
};
use crate::layout::layout_bucket;
use crate::passage::{split_passages, teaser};
use crate::prefix::cut_ranges;
use crate::types::{BUILTIN_APPS, type_term};

/// Size of a trained dictionary (zstd's default).
pub const DICT_BYTES: usize = 112 * 1024;

/// Train the passage dictionary on `samples` (CBOR of the docs as they go into
/// blocks). A tiny corpus is repeated so zstd has enough to train on.
pub fn train_dictionary(samples: &[Vec<u8>]) -> std::io::Result<Vec<u8>> {
    let mut samples: Vec<&[u8]> = samples.iter().map(Vec::as_slice).collect();
    const SEED: &[u8] = b"clover-search passage block: freenet document text";
    if samples.len() < 10 {
        samples.push(SEED);
        let n = samples.len() * 20;
        samples = samples.into_iter().cycle().take(n).collect();
    }
    zstd::dict::from_samples(&samples, DICT_BYTES)
}

/// A doc of a test index.
#[derive(Debug, Clone)]
pub struct MiniDoc {
    pub title: String,
    pub text: String,
    /// Static quality in `[0, 1]`.
    pub quality: f32,
    pub kind: DocKind,
    pub ts: Option<u64>,
    /// Index into [`BUILTIN_APPS`].
    pub app: Option<u16>,
    pub link: String,
}

impl MiniDoc {
    pub fn page(text: &str, quality: f32) -> Self {
        Self {
            title: String::new(),
            text: text.to_owned(),
            quality,
            kind: DocKind::Page,
            ts: None,
            app: Some(0),
            link: "freenet:E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ/".into(),
        }
    }
}

/// A built test index: the manifest and every chunk's state by hash.
pub struct MiniIndex {
    pub manifest: Manifest,
    pub chunks: HashMap<ChunkHash, (ChunkKind, Vec<u8>)>,
}

/// Build an index of `docs` (doc ids are their positions) the way the builder does,
/// with one field (title tokens count twice), `n_buckets` buckets and passage blocks
/// of `block_docs` docs.
pub fn mini_build(docs: &[MiniDoc], n_buckets: u32, block_docs: usize, built_at: u64) -> MiniIndex {
    let w = Weights::default();
    let mut postings: BTreeMap<String, Vec<Posting>> = BTreeMap::new();
    let mut inputs: Vec<DocInputs> = vec![];
    let mut passages: Vec<Vec<String>> = vec![];
    let mut total_dl = 0u64;
    for (id, d) in docs.iter().enumerate() {
        let id = id as u32;
        let ps = split_passages(&d.text);
        let mut tfs: BTreeMap<String, (u32, u32, u32)> = BTreeMap::new(); // tf, best passage, its count
        for t in crate::tokenize(&d.title) {
            tfs.entry(t).or_default().0 += 2;
        }
        for (pi, p) in ps.iter().enumerate() {
            let mut here: BTreeMap<String, u32> = BTreeMap::new();
            for t in crate::tokenize(p) {
                *here.entry(t).or_default() += 1;
            }
            for (t, n) in here {
                let e = tfs.entry(t).or_default();
                e.0 += n;
                if n > e.2 {
                    e.1 = pi as u32;
                    e.2 = n;
                }
            }
        }
        let dl: u32 = tfs.values().map(|v| v.0).sum();
        total_dl += u64::from(dl);
        for (t, (tf, passage, _)) in tfs {
            postings.entry(t).or_default().push(Posting {
                doc: id,
                passage,
                tf: tf.min(u32::from(u16::MAX)) as u16,
            });
        }
        let di = DocInputs {
            dl,
            quality: quantize_quality(d.quality),
            kind: d.kind,
            app: d.app,
            ts: d.ts,
            nsfw: false,
            media: None,
        };
        let mut types = vec![d.kind.name().to_owned()];
        if let Some(a) = d.app {
            types.push(BUILTIN_APPS[usize::from(a)].to_owned());
        }
        for ty in types {
            postings.entry(type_term(&ty)).or_default().push(Posting {
                doc: id,
                passage: 0,
                tf: 0,
            });
        }
        inputs.push(di);
        passages.push(ps);
    }

    let mut chunks: HashMap<ChunkHash, (ChunkKind, Vec<u8>)> = HashMap::new();
    let mut put = |kind: ChunkKind, state: Vec<u8>| {
        let h = ChunkHash::of(&state);
        chunks.insert(h, (kind, state));
        h
    };

    // Passages and the dictionary.
    let block_docs_of = |ids: &[usize]| PassageBlock {
        docs: ids
            .iter()
            .map(|&i| BlockDoc {
                doc: i as u32,
                meta: DocMeta {
                    link: docs[i].link.clone(),
                    title: docs[i].title.clone(),
                    kind: docs[i].kind,
                    ts: docs[i].ts,
                    author: None,
                    source: None,
                    aliases: vec![],
                    preview: None,
                    read: None,
                    llm: None,
                },
                first: 0,
                passages: passages[i].clone(),
            })
            .collect(),
    };
    let samples: Vec<Vec<u8>> = (0..docs.len())
        .map(|i| to_cbor(&block_docs_of(&[i])))
        .collect();
    let dict = train_dictionary(&samples).expect("training a dictionary");
    let dictionary = put(ChunkKind::Dictionary, dict.clone());
    let mut blocks = vec![];
    let ids: Vec<usize> = (0..docs.len()).collect();
    for group in ids.chunks(block_docs.max(1)) {
        let block = block_docs_of(group);
        let h = put(ChunkKind::Passages, encode_with_dict(&block, &dict));
        blocks.push(BlockRef {
            first: (group[0] as u32, 0),
            chunk: h,
        });
    }
    if blocks.is_empty() {
        let h = put(
            ChunkKind::Passages,
            encode_with_dict(&PassageBlock::default(), &dict),
        );
        blocks.push(BlockRef {
            first: (0, 0),
            chunk: h,
        });
    }

    // Ranges.
    let dfs: Vec<(String, u32)> = postings
        .iter()
        .filter(|(t, _)| !t.starts_with(crate::TYPE_TERM_PREFIX))
        .map(|(t, p)| (t.clone(), p.len() as u32))
        .collect();
    let ranges: Vec<RangeRef> = cut_ranges(&dfs, 64)
        .into_iter()
        .map(|(first, c): (String, RangeChunk)| RangeRef {
            first,
            chunk: put(ChunkKind::Range, encode(&c)),
        })
        .collect();

    // Buckets.
    let mut by_bucket: BTreeMap<u32, Vec<(String, Vec<Posting>)>> =
        (0..n_buckets).map(|b| (b, vec![])).collect();
    for (t, p) in postings {
        by_bucket
            .get_mut(&bucket_of(&t, n_buckets))
            .unwrap()
            .push((t, p));
    }
    let input = |d: u32| inputs[d as usize];
    let display = |d: u32| Display {
        link: docs[d as usize].link.clone(),
        title: docs[d as usize].title.clone(),
        teaser: teaser(&docs[d as usize].text),
        llm_title: None,
    };
    let buckets: Vec<BucketRef> = by_bucket
        .into_values()
        .map(|terms| {
            let (head, tiers): (HeadChunk, Vec<TierChunk>) =
                layout_bucket(terms, &input, &display, built_at, &w);
            BucketRef {
                head: put(ChunkKind::Head, encode(&head)),
                tiers: tiers
                    .iter()
                    .map(|t| put(ChunkKind::Tier, encode(t)))
                    .collect(),
            }
        })
        .collect();

    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        generation: 1,
        tokenizer_version: crate::TOKENIZER_VERSION,
        n_docs: docs.len() as u64,
        avgdl: if docs.is_empty() {
            0.0
        } else {
            total_dl as f32 / docs.len() as f32
        },
        weights: w,
        built_at,
        apps: BUILTIN_APPS.iter().map(|a| a.to_string()).collect(),
        buckets,
        ranges,
        passages: blocks,
        dictionary,
        top_sites: None,
        graph: None,
        graph_parts: Vec::new(),
        names: None,
    };
    manifest.check().expect("mini manifest");
    MiniIndex { manifest, chunks }
}

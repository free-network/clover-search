//! Index format, tokenizer, query and ranking. Shared by builder, CLI and UI (wasm).

mod format;
mod layout;
#[cfg(feature = "build")]
pub mod mini;
mod passage;
mod prefix;
mod query;
pub mod report;
mod tokenize;
mod types;

pub use format::{
    AuthorNames, BM25_B, BM25_K1, BlockDoc, BlockRef, Bound, BucketRef, ChunkHash, ChunkKind,
    DecodeError, Display, DocInputs, DocKind, DocMeta, FORMAT_VERSION, GraphNode, HashMismatch,
    HeadChunk, LinkGraph, MANIFEST_SHARD, MAX_DECODED, Manifest, ManifestError, Media,
    PROXY_REF_DL, PassageBlock, Piece, Posting, Postings, Preview, RangeChunk, RangeRef, ReadRef,
    Summary, TermEntry, TierChunk, TopSite, TopSites, Weights, bm25_tf, bucket_of, decode,
    decode_manifest, decode_with_dict, dequantize_proxy, dequantize_quality, freshness, idf, proxy,
    quantize_proxy, quantize_quality, to_cbor, verify_chunk,
};
#[cfg(feature = "build")]
pub use format::{ZSTD_LEVEL, encode, encode_with_dict};
pub use layout::{TIER_A, TIER_B_END, TIER_CHUNK_POSTINGS, impact, layout_bucket};
#[cfg(feature = "build")]
pub use mini::{DICT_BYTES, train_dictionary};
pub use passage::{
    PASSAGE_MAX_WORDS, PASSAGE_MIN_WORDS, SNIPPET_CHARS, TEASER_CHARS, cut_words, highlight,
    snippet_window, split_passages, teaser,
};
pub use prefix::{
    EXPAND_MIN_CHARS, EXPAND_TOP, Expansion, MAX_COMPLETIONS, PREFIX_MIN_CHARS, PREFIX_WEIGHT,
    completions, cut_ranges, expand, range_chunks, range_indexes,
};
pub use query::{PAGE_SIZE, Query, RankError, RankedHit, Ranking, page_count, page_range, rank};
pub use tokenize::{TOKENIZER_VERSION, expansion_prefix, query_prefix, tokenize, tokenize_query};
pub use types::{
    BUILTIN_APPS, NSFW, ParsedQuery, TYPE_TERM_PREFIX, TypeFilter, app_slug, complete_type,
    known_types, parse_query, remove_type, type_prefix, type_term,
};

//! Index format, tokenizer, query and ranking. Shared by builder, CLI and UI (wasm).

mod format;
mod prefix;
mod query;
mod tokenize;
mod types;

pub use format::{
    BM25_B, BM25_K1, CHUNK_POSTINGS, ChunkShard, DecodeError, DocKind, DocMeta, DocShard,
    FORMAT_VERSION, FactorShard, Factors, MANIFEST_SHARD, MAX_DECODED, Manifest, ManifestError,
    PROXY_REF_DL, Posting, Postings, PrefixShard, ShardGenerations, TermEntry, TermShard, Weights,
    bm25_tf, chunk_shard_name, decode, decode_manifest, dequantize_pagerank, dequantize_proxy,
    doc_shard_name, doc_shard_of, factor_shard_name, factor_shard_of, idf, prefix_shard_name,
    prefix_shard_of, proxy, quantize_pagerank, quantize_proxy, split_term, term_shard_name,
    term_shard_of,
};
#[cfg(feature = "build")]
pub use format::{ZSTD_LEVEL, encode};
pub use prefix::{
    Completions, EXPAND_MIN_CHARS, Expanded, MAX_COMPLETIONS, PREFIX_MAX_CHARS, PREFIX_MIN_CHARS, PREFIX_WEIGHT,
    completion_table, completions, expand, prefix_key, prefix_shard,
};
pub use query::{
    Candidate, Candidates, Hits, PAGE_SIZE, candidates, candidates_weighted, chunk_shards,
    doc_shards, factor_shards, freshness, page_count, page_range, rerank, rerank_filtered,
    term_shards,
};
pub use tokenize::{TOKENIZER_VERSION, expansion_prefix, query_prefix, tokenize, tokenize_query};
pub use types::{
    BUILTIN_APPS, ParsedQuery, TYPE_TERM_PREFIX, TypeFilter, app_slug, complete_type, known_types,
    parse_query, remove_type, type_candidates, type_prefix, type_shards, type_term,
};

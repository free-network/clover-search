//! `clover-search query --built <dir>`: the UI's two-stage query (DESIGN §6) over the shard
//! files of a build output, reading only the shards each step asks for.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use clover_index::{
    DocMeta, DocShard, FactorShard, MANIFEST_SHARD, Manifest, N_CANDIDATES, TOKENIZER_VERSION,
    TermShard, candidates, decode, doc_shard_name, doc_shard_of, doc_shards, factor_shard_name,
    factor_shards, rerank, term_shard_name, term_shards, tokenize_query,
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
    pub hits: Vec<BuiltHit>,
    /// A shard came from another generation than the manifest ("index updating").
    pub stale: bool,
    /// Shard files read, in order (manifest first).
    pub shards_read: Vec<String>,
}

/// Search the build in `dir` for `query`, returning the top `k` at time `now_ms`.
pub fn query_built(dir: &Path, query: &str, k: usize, now_ms: u64) -> Result<BuiltResults> {
    let mut read = Vec::new();
    let mut load = |name: String| -> Result<Vec<u8>> {
        let path = dir.join(&name);
        let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        read.push(name);
        Ok(bytes)
    };
    fn parse<T: DeserializeOwned>(name: &str, bytes: &[u8]) -> Result<T> {
        decode(bytes).with_context(|| format!("decoding shard {name}"))
    }

    let manifest: Manifest = parse(MANIFEST_SHARD, &load(MANIFEST_SHARD.into())?)?;
    ensure!(
        manifest.tokenizer_version == TOKENIZER_VERSION,
        "index built with tokenizer v{}, this binary has v{TOKENIZER_VERSION}",
        manifest.tokenizer_version
    );
    let terms = tokenize_query(query);

    let mut ts: HashMap<u32, TermShard> = HashMap::new();
    for i in term_shards(&manifest, &terms) {
        let name = term_shard_name(i);
        ts.insert(i, parse(&name, &load(name.clone())?)?);
    }
    let c = candidates(&manifest, &terms, &ts, N_CANDIDATES);

    let mut fs: HashMap<u32, FactorShard> = HashMap::new();
    for i in factor_shards(&manifest, &c) {
        let name = factor_shard_name(i);
        fs.insert(i, parse(&name, &load(name.clone())?)?);
    }
    let ranked = rerank(&manifest, c, &fs, now_ms, k);

    let mut ds: HashMap<u32, DocShard> = HashMap::new();
    for j in doc_shards(&manifest, &ranked) {
        let name = doc_shard_name(j);
        ds.insert(j, parse(&name, &load(name.clone())?)?);
    }
    let mut stale = ranked.stale;
    let mut hits = Vec::with_capacity(ranked.hits.len());
    for (doc_id, score) in ranked.hits {
        let shard = &ds[&doc_shard_of(doc_id, manifest.n_doc_shards)];
        stale |= shard.generation != manifest.generation;
        let doc = shard
            .docs
            .get(&doc_id)
            .with_context(|| format!("doc {doc_id} is ranked but missing from its doc shard"))?
            .clone();
        hits.push(BuiltHit { doc_id, score, doc });
    }
    Ok(BuiltResults {
        hits,
        stale,
        shards_read: read,
    })
}

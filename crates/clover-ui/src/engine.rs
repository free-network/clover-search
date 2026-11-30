//! The query path of DESIGN §6, over any shard transport.
//!
//! manifest → prefix shard (every completion of an unfinished last word, OR-ed
//! in at a lower weight) → term shards → chunk shards (the rest of the
//! postings of terms in more than [`clover_index::CHUNK_POSTINGS`] docs) →
//! every matching doc is a candidate → factor shards (doc lengths, PageRank,
//! freshness) → exact BM25 and rerank of all candidates ([`Engine::rank`]) →
//! doc shards for the hits of one page ([`Engine::docs`]). `type:` /
//! `-type:` filters are applied at the rerank; a query of only `type:`
//! filters takes its candidates from the types' synthetic terms instead of
//! words. Every shard is verified against the publisher key before it is
//! decoded, and kept for the session, so turning a page fetches only the doc
//! shards the new page needs.
//!
//! Two kinds of trouble, handled differently:
//! * A shard that can't be fetched or verified fails the whole search
//!   ([`SearchError`]): results built without it would be silently incomplete.
//! * A shard whose generation differs from the manifest's entry for it (it is
//!   mid-update) is used, and the outcome is marked stale ("index updating").
//!
//! `clover_index::candidates` / `rerank` also mark a result stale when a shard
//! is absent from the map they get. That covers library callers reading a
//! partial set of shards; here every requested shard is in the cache or the
//! search has already failed.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;

use clover_index::{
    ChunkShard, DocMeta, DocShard, Expanded, FORMAT_VERSION, FactorShard, MANIFEST_SHARD,
    MAX_COMPLETIONS, Manifest, ManifestError, PAGE_SIZE, PrefixShard, TOKENIZER_VERSION, TermShard,
    candidates_weighted, chunk_shards, completions, decode, decode_manifest, doc_shard_name,
    doc_shard_of, doc_shards, expand, factor_shard_name, factor_shards, known_types, parse_query,
    expansion_prefix, prefix_shard, prefix_shard_name, query_prefix, rerank_filtered, term_shard_name, term_shards,
    tokenize_query, type_candidates, type_shards,
};
use ed25519_dalek::VerifyingKey;
use freenet_stdlib::prelude::ContractInstanceId;
use futures::future::try_join_all;
use serde::de::DeserializeOwned;

use crate::shard;

/// Results shown per page.
pub const RESULTS: usize = PAGE_SIZE;

/// Fetches a contract's current state.
pub trait Fetch {
    /// The state of contract `id`, the shard called `name`. Errors are shown
    /// to the user as they are, after the shard name.
    fn get(
        &self,
        name: &str,
        id: ContractInstanceId,
    ) -> impl Future<Output = Result<Vec<u8>, String>>;
}

/// The round trip a search is waiting on, with the number of shards in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Manifest,
    /// The completions of the unfinished last word.
    Prefix,
    Terms(usize),
    /// The rest of the postings of terms in many docs.
    Chunks(usize),
    Factors(usize),
    Docs(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SearchError {
    /// The GET for a shard failed.
    Fetch { shard: String, reason: String },
    /// A shard arrived but is not acceptable (signature, encoding, contents).
    Invalid { shard: String, reason: String },
    /// The index was tokenized differently from this UI.
    Tokenizer { index: u32, ui: u32 },
    /// The index has a shard format this UI can't read.
    Format { index: u32, ui: u32 },
}

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fetch { shard, reason } => write!(f, "Could not fetch shard {shard}: {reason}"),
            Self::Invalid { shard, reason } => write!(f, "Shard {shard} is invalid: {reason}"),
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

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub doc_id: u32,
    pub score: f32,
    pub meta: DocMeta,
}

/// Every doc matching a query, ranked, before any doc shard is fetched.
#[derive(Debug, Clone, PartialEq)]
pub struct Ranked {
    /// `(doc_id, score)`, best first: all of them.
    pub hits: Vec<(u32, f32)>,
    /// Some shard carries another generation than expected, or a candidate's
    /// ranking factors were missing.
    pub stale: bool,
    pub manifest: Manifest,
    /// The query's `type:` values this index doesn't know.
    pub unknown_types: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// The hits whose docs were fetched: one page, or with several indexes
    /// (which merge by link) all of them.
    pub hits: Vec<Hit>,
    /// Every doc matching the query (all pages).
    pub total: usize,
    /// Some shard carries another generation than the manifest lists for it,
    /// or a hit's ranking factors or metadata were missing: show "index
    /// updating".
    pub stale: bool,
    pub manifest: Manifest,
    /// The query's `type:` values this index doesn't know.
    pub unknown_types: Vec<String>,
}

#[derive(Default)]
struct Cache {
    manifest: Option<Manifest>,
    terms: HashMap<u32, TermShard>,
    chunks: HashMap<String, ChunkShard>,
    factors: HashMap<u32, FactorShard>,
    docs: HashMap<u32, DocShard>,
    prefixes: HashMap<u32, PrefixShard>,
}

pub struct Engine<F> {
    fetch: F,
    vk: VerifyingKey,
    code_hash: [u8; 32],
    cache: RefCell<Cache>,
}

impl<F: Fetch> Engine<F> {
    pub fn new(fetch: F, vk: VerifyingKey, code_hash: [u8; 32]) -> Self {
        Self {
            fetch,
            vk,
            code_hash,
            cache: RefCell::default(),
        }
    }

    /// The manifest, if one has been fetched this session.
    pub fn manifest(&self) -> Option<Manifest> {
        self.cache.borrow().manifest.clone()
    }

    /// Run `query` and fetch the docs of page `page` (1-based, clamped to the
    /// last). `progress` is told about each round trip before it starts; one
    /// answered from the session cache is not reported. (The app goes through
    /// [`crate::multi::search_all`], which runs [`Self::rank`] and
    /// [`Self::docs`] itself.)
    #[cfg(test)]
    pub async fn search(
        &self,
        query: &str,
        now_ms: u64,
        page: usize,
        mut progress: impl FnMut(Stage),
    ) -> Result<Outcome, SearchError> {
        let r = self.rank(query, now_ms, &mut progress).await?;
        let (range, _) = clover_index::page_range(r.hits.len(), page);
        let (hits, stale) = self
            .docs(&r.manifest, &r.hits[range], &mut progress)
            .await?;
        Ok(Outcome {
            hits,
            total: r.hits.len(),
            stale: r.stale || stale,
            manifest: r.manifest,
            unknown_types: r.unknown_types,
        })
    }

    /// Rank every doc matching `query` (no doc shards yet).
    pub async fn rank(
        &self,
        query: &str,
        now_ms: u64,
        mut progress: impl FnMut(Stage),
    ) -> Result<Ranked, SearchError> {
        let manifest = match self.manifest() {
            Some(m) => m,
            None => {
                progress(Stage::Manifest);
                let m = self.load_manifest().await?;
                self.cache.borrow_mut().manifest = Some(m.clone());
                m
            }
        };

        let parsed = parse_query(query);
        let filter = parsed.filter();
        let unknown_types = parsed.unknown_types(&manifest);
        let expanded = self
            .expand_query(&manifest, &parsed.text, &mut progress)
            .await?;
        // Without words, the included types' type terms give the candidates.
        let type_only = expanded.terms.is_empty();
        let (names, ids) = if type_only {
            (filter.type_terms(), type_shards(&manifest, &filter))
        } else {
            let names = expanded.names();
            let ids = term_shards(&manifest, &names);
            (names, ids)
        };
        self.load_all(
            ids,
            |&i| term_shard_name(i),
            |c| &mut c.terms,
            Stage::Terms,
            &mut progress,
        )
        .await?;
        let chunks = chunk_shards(&manifest, &names, &self.cache.borrow().terms);
        self.load_all(
            chunks,
            String::clone,
            |c| &mut c.chunks,
            Stage::Chunks,
            &mut progress,
        )
        .await?;
        let mut cands = {
            let cache = self.cache.borrow();
            if type_only {
                type_candidates(&manifest, &filter, &cache.terms, &cache.chunks)
            } else {
                candidates_weighted(&manifest, &expanded.terms, &cache.terms, &cache.chunks)
            }
        };
        cands.stale |= expanded.stale;

        let ids = factor_shards(&manifest, &cands);
        self.load_all(
            ids,
            |&i| factor_shard_name(i),
            |c| &mut c.factors,
            Stage::Factors,
            &mut progress,
        )
        .await?;
        let ranked = rerank_filtered(
            &manifest,
            cands,
            &self.cache.borrow().factors,
            now_ms,
            &filter,
        );
        Ok(Ranked {
            hits: ranked.hits,
            stale: ranked.stale,
            manifest,
            unknown_types,
        })
    }

    /// The docs of `hits` (from [`Self::rank`] of the index with `manifest`),
    /// in order, fetching the doc shards they need. A hit missing from its
    /// doc shard (from another build than its postings) is left out, and the
    /// result (`.1`) marked stale, as is a doc shard of another generation.
    pub async fn docs(
        &self,
        manifest: &Manifest,
        hits: &[(u32, f32)],
        mut progress: impl FnMut(Stage),
    ) -> Result<(Vec<Hit>, bool), SearchError> {
        let ids = doc_shards(manifest, hits);
        self.load_all(
            ids,
            |&j| doc_shard_name(j),
            |c| &mut c.docs,
            Stage::Docs,
            &mut progress,
        )
        .await?;

        let cache = self.cache.borrow();
        let mut stale = false;
        let mut out = Vec::with_capacity(hits.len());
        for &(doc_id, score) in hits {
            let j = doc_shard_of(doc_id, manifest.n_doc_shards);
            let shard = &cache.docs[&j];
            stale |= !manifest.doc_current(j, shard.generation);
            match shard.docs.get(&doc_id) {
                Some(meta) => out.push(Hit {
                    doc_id,
                    score,
                    meta: meta.clone(),
                }),
                // Its doc shard is from another build than its postings.
                None => stale = true,
            }
        }
        Ok((out, stale))
    }

    /// The manifest, fetched unless cached.
    async fn manifest_or_load(&self) -> Result<Manifest, SearchError> {
        if let Some(m) = self.manifest() {
            return Ok(m);
        }
        let m = self.load_manifest().await?;
        self.cache.borrow_mut().manifest = Some(m.clone());
        Ok(m)
    }

    /// Every type the index knows (kinds, then its apps), for `type:`
    /// autocomplete. Fetches the manifest unless cached.
    pub async fn types(&self) -> Result<Vec<String>, SearchError> {
        Ok(known_types(&self.manifest_or_load().await?))
    }

    /// The [`MAX_COMPLETIONS`] most frequent completions of `query`'s
    /// unfinished last word (none after a trailing space), for the
    /// autocomplete list. Fetches the manifest and one prefix shard unless
    /// cached. `type:` filters are not words: they are left out first.
    pub async fn complete(&self, query: &str) -> Result<Vec<String>, SearchError> {
        let Some(prefix) = query_prefix(&parse_query(query).text) else {
            return Ok(vec![]);
        };
        let manifest = self.manifest_or_load().await?;
        self.load_prefix(&manifest, &prefix, &mut |_| {}).await?;
        let mut terms = completions(&manifest, &prefix, &self.cache.borrow().prefixes).terms;
        terms.truncate(MAX_COMPLETIONS);
        Ok(terms)
    }

    /// `query`'s terms, plus every completion of its unfinished last word.
    async fn expand_query(
        &self,
        manifest: &Manifest,
        query: &str,
        progress: &mut impl FnMut(Stage),
    ) -> Result<Expanded, SearchError> {
        let prefix = expansion_prefix(query);
        if let Some(p) = &prefix {
            self.load_prefix(manifest, p, progress).await?;
        }
        let cache = self.cache.borrow();
        Ok(expand(
            manifest,
            &tokenize_query(query),
            prefix.as_deref(),
            &cache.prefixes,
        ))
    }

    /// Fetch the prefix shard holding `prefix`, if it is long enough to have one.
    async fn load_prefix(
        &self,
        manifest: &Manifest,
        prefix: &str,
        progress: &mut impl FnMut(Stage),
    ) -> Result<(), SearchError> {
        let ids = prefix_shard(manifest, prefix).into_iter().collect();
        self.load_all(
            ids,
            |&i| prefix_shard_name(i),
            |c| &mut c.prefixes,
            |_| Stage::Prefix,
            progress,
        )
        .await
    }

    /// Fetch, in parallel, the shards among `ids` not cached yet.
    async fn load_all<K: Eq + Hash + Clone, T: DeserializeOwned>(
        &self,
        ids: Vec<K>,
        name: impl Fn(&K) -> String,
        slot: fn(&mut Cache) -> &mut HashMap<K, T>,
        stage: fn(usize) -> Stage,
        progress: &mut impl FnMut(Stage),
    ) -> Result<(), SearchError> {
        let missing: Vec<K> = {
            let mut cache = self.cache.borrow_mut();
            let have = slot(&mut cache);
            ids.into_iter().filter(|i| !have.contains_key(i)).collect()
        };
        if missing.is_empty() {
            return Ok(());
        }
        progress(stage(missing.len()));
        let loaded = try_join_all(missing.iter().map(|i| self.load::<T>(name(i)))).await?;
        slot(&mut self.cache.borrow_mut()).extend(missing.into_iter().zip(loaded));
        Ok(())
    }

    async fn load<T: DeserializeOwned>(&self, name: String) -> Result<T, SearchError> {
        let payload = self.load_payload(&name).await?;
        decode(&payload).map_err(|e| SearchError::Invalid {
            shard: name,
            reason: e.to_string(),
        })
    }

    /// The manifest, its format version checked before anything else in it is read.
    async fn load_manifest(&self) -> Result<Manifest, SearchError> {
        let payload = self.load_payload(MANIFEST_SHARD).await?;
        let m = decode_manifest(&payload).map_err(|e| match e {
            ManifestError::Format { index } => SearchError::Format {
                index,
                ui: FORMAT_VERSION,
            },
            ManifestError::Decode(e) => SearchError::Invalid {
                shard: MANIFEST_SHARD.into(),
                reason: e.to_string(),
            },
        })?;
        check_manifest(&m)?;
        Ok(m)
    }

    /// The verified payload of shard `name`.
    async fn load_payload(&self, name: &str) -> Result<Vec<u8>, SearchError> {
        let id = shard::instance_id(&self.code_hash, &self.vk, name);
        let state = self
            .fetch
            .get(name, id)
            .await
            .map_err(|reason| SearchError::Fetch {
                shard: name.to_owned(),
                reason,
            })?;
        let verified = shard::verify(&self.vk, name, &state).map_err(|e| SearchError::Invalid {
            shard: name.to_owned(),
            reason: e.to_string(),
        })?;
        Ok(verified.payload.to_vec())
    }
}

fn check_manifest(m: &Manifest) -> Result<(), SearchError> {
    if m.tokenizer_version != TOKENIZER_VERSION {
        return Err(SearchError::Tokenizer {
            index: m.tokenizer_version,
            ui: TOKENIZER_VERSION,
        });
    }
    m.check().map_err(|reason| SearchError::Invalid {
        shard: MANIFEST_SHARD.into(),
        reason,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use clover_index::{
        CHUNK_POSTINGS, DocKind, Factors, Posting, Postings, ShardGenerations, Weights,
        chunk_shard_name, completion_table, encode, factor_shard_of, prefix_shard_of, proxy,
        quantize_pagerank, quantize_proxy, split_term, term_shard_of, tokenize,
    };
    use ed25519_dalek::SigningKey;
    use futures::executor::block_on;

    use super::*;

    pub(crate) const NOW: u64 = 1_790_000_000_000;
    pub(crate) const CODE: [u8; 32] = [9; 32];

    /// The network: signed states by instance id, and a log of GETs.
    #[derive(Default)]
    pub(crate) struct Mem {
        states: HashMap<ContractInstanceId, Vec<u8>>,
        gets: RefCell<Vec<String>>,
    }

    impl Fetch for &Mem {
        async fn get(&self, name: &str, id: ContractInstanceId) -> Result<Vec<u8>, String> {
            self.gets.borrow_mut().push(name.to_owned());
            self.states
                .get(&id)
                .cloned()
                .ok_or_else(|| "not found on the network".into())
        }
    }

    pub(crate) fn sk() -> SigningKey {
        SigningKey::from_bytes(&[3; 32])
    }

    impl Mem {
        pub(crate) fn put<T: serde::Serialize>(&mut self, name: &str, payload: &T) {
            let state = shard::sign(&sk(), name, NOW, &encode(payload));
            self.states.insert(
                shard::instance_id(&CODE, &sk().verifying_key(), name),
                state,
            );
        }
    }

    fn meta(title: &str, kind: DocKind) -> DocMeta {
        DocMeta {
            link: "freenet:E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ/".into(),
            title: title.into(),
            snippet: format!("about {title}"),
            kind,
            ts: None,
            author: None,
            source: None,
            aliases: vec![],
        }
    }

    /// A tiny published index: (text, pagerank).
    pub(crate) fn publish(docs: &[(&str, f32)], generation: u64) -> Mem {
        let total: usize = docs.iter().map(|(t, _)| tokenize(t).len()).sum();
        let m = Manifest {
            format_version: FORMAT_VERSION,
            generation,
            tokenizer_version: TOKENIZER_VERSION,
            n_term_shards: 4,
            n_doc_shards: 2,
            n_factor_shards: 2,
            n_prefix_shards: 2,
            n_docs: docs.len() as u64,
            avgdl: total as f32 / docs.len() as f32,
            weights: Weights::default(),
            built_at: NOW,
            shard_generations: ShardGenerations {
                term: vec![generation; 4],
                factor: vec![generation; 2],
                doc: vec![generation; 2],
                prefix: vec![generation; 2],
            },
            apps: clover_index::BUILTIN_APPS
                .iter()
                .map(|a| a.to_string())
                .collect(),
        };
        let mut mem = Mem::default();
        let mut terms: BTreeMap<String, Vec<Posting>> = BTreeMap::new();
        let mut factors: BTreeMap<u32, FactorShard> = BTreeMap::new();
        let mut metas: BTreeMap<u32, DocShard> = BTreeMap::new();
        for (id, (text, pr)) in docs.iter().enumerate() {
            let id = id as u32;
            let toks = tokenize(text);
            let mut seen = toks.clone();
            seen.sort();
            seen.dedup();
            let dl = toks.len() as u32;
            for t in seen {
                let tf = toks.iter().filter(|x| **x == t).count() as u16;
                let proxy = quantize_proxy(proxy(tf, dl));
                terms
                    .entry(t)
                    .or_default()
                    .push(Posting { doc: id, tf, proxy });
            }
            let f = Factors {
                pagerank: quantize_pagerank(*pr),
                kind: DocKind::Page,
                ts: None,
                dl,
                app: Some(0),
            };
            factors
                .entry(factor_shard_of(id, 2))
                .or_insert_with(|| FactorShard {
                    generation,
                    docs: BTreeMap::new(),
                })
                .docs
                .insert(id, f);
            metas
                .entry(doc_shard_of(id, 2))
                .or_insert_with(|| DocShard {
                    generation,
                    docs: BTreeMap::new(),
                })
                .docs
                .insert(id, meta(text, DocKind::Page));
        }
        let mut shards: BTreeMap<u32, TermShard> = (0..4)
            .map(|i| {
                (
                    i,
                    TermShard {
                        generation,
                        terms: BTreeMap::new(),
                    },
                )
            })
            .collect();
        let dfs: Vec<(String, u32)> = terms
            .iter()
            .map(|(t, p)| (t.clone(), p.len() as u32))
            .collect();
        let mut prefixes: BTreeMap<u32, PrefixShard> = (0..2)
            .map(|i| {
                (
                    i,
                    PrefixShard {
                        generation,
                        prefixes: BTreeMap::new(),
                    },
                )
            })
            .collect();
        for (k, v) in completion_table(dfs.iter().map(|(t, df)| (t.as_str(), *df))) {
            prefixes
                .get_mut(&prefix_shard_of(&k, 2))
                .unwrap()
                .prefixes
                .insert(k, v);
        }
        for (i, s) in prefixes {
            mem.put(&prefix_shard_name(i), &s);
        }
        for (t, p) in terms {
            let (entry, chunks) = split_term(&t, Postings::new(p), generation);
            for c in chunks {
                mem.put(&chunk_shard_name(&t, c.k), &c);
            }
            shards
                .get_mut(&term_shard_of(&t, 4))
                .unwrap()
                .terms
                .insert(t, entry);
        }
        for (i, s) in shards {
            mem.put(&term_shard_name(i), &s);
        }
        for (k, s) in factors {
            mem.put(&factor_shard_name(k), &s);
        }
        for (j, s) in metas {
            mem.put(&doc_shard_name(j), &s);
        }
        mem.put(MANIFEST_SHARD, &m);
        mem
    }

    fn titles(o: &Outcome) -> Vec<&str> {
        o.hits.iter().map(|h| h.meta.title.as_str()).collect()
    }

    #[test]
    fn searches_and_caches() {
        let mem = publish(
            &[
                ("freenet search", 0.0),
                ("cooking recipes", 0.0),
                ("freenet freenet blog", 0.0),
                ("freenet node", 1.0),
            ],
            1,
        );
        let engine = Engine::new(&mem, sk().verifying_key(), CODE);
        let mut stages = vec![];
        let o = block_on(engine.search("Freenet ", NOW, 1, |s| stages.push(s))).unwrap();
        // BM25 (avgdl 2.25): tf 1 in 2 tokens doubled by pagerank 1 beats tf 2 in 3,
        // which beats tf 1 in 2.
        assert_eq!(
            titles(&o),
            ["freenet node", "freenet freenet blog", "freenet search"]
        );
        assert!(!o.stale);
        assert_eq!(o.manifest.generation, 1);
        assert_eq!(stages[..2], [Stage::Manifest, Stage::Terms(1)]);
        assert!(matches!(stages[2], Stage::Factors(1..=2)));
        assert!(matches!(stages[3], Stage::Docs(1..=2)));

        // Same query again: everything from the session cache.
        let before = mem.gets.borrow().len();
        let mut stages = vec![];
        let again = block_on(engine.search("freenet ", NOW, 1, |s| stages.push(s))).unwrap();
        assert_eq!(again, o);
        assert!(stages.is_empty());
        assert_eq!(mem.gets.borrow().len(), before);

        let none = block_on(engine.search("absent", NOW, 1, |_| {})).unwrap();
        assert!(none.hits.is_empty());
        let none = block_on(engine.search("!!!", NOW, 1, |_| {})).unwrap();
        assert!(none.hits.is_empty());
    }

    pub(crate) fn manifest_of(mem: &Mem) -> Manifest {
        let vk = sk().verifying_key();
        let state = &mem.states[&shard::instance_id(&CODE, &vk, MANIFEST_SHARD)];
        decode(shard::verify(&vk, MANIFEST_SHARD, state).unwrap().payload).unwrap()
    }

    #[test]
    fn stale_generation_is_flagged() {
        let search = |mem: &Mem| {
            block_on(Engine::new(mem, sk().verifying_key(), CODE).search("freenet", NOW, 1, |_| {}))
        };
        let mut mem = publish(&[("freenet", 0.0)], 1);

        // A newer build that left every shard alone: not stale.
        let mut m = manifest_of(&mem);
        m.generation = 2;
        mem.put(MANIFEST_SHARD, &m);
        let o = search(&mem).unwrap();
        assert!(!o.stale);
        assert_eq!(titles(&o), ["freenet"]);

        // The manifest expects a newer term shard than the network has yet.
        let i = term_shard_of("freenet", 4) as usize;
        m.shard_generations.term[i] = 2;
        mem.put(MANIFEST_SHARD, &m);
        let o = search(&mem).unwrap();
        assert!(o.stale);
        assert_eq!(titles(&o), ["freenet"]);

        // Same for the doc shard, and only the shard's own entry counts.
        m.shard_generations.term[i] = 1;
        m.shard_generations.term[(i + 1) % 4] = 2;
        m.shard_generations.doc[0] = 2;
        mem.put(MANIFEST_SHARD, &m);
        assert!(search(&mem).unwrap().stale);
        m.shard_generations.doc[0] = 1;
        mem.put(MANIFEST_SHARD, &m);
        assert!(!search(&mem).unwrap().stale);

        // A manifest without a generation per shard is rejected.
        m.shard_generations.doc.pop();
        mem.put(MANIFEST_SHARD, &m);
        assert!(matches!(search(&mem), Err(SearchError::Invalid { .. })));
    }

    #[test]
    fn other_format_versions_are_rejected() {
        let search = |mem: &Mem| {
            block_on(Engine::new(mem, sk().verifying_key(), CODE).search("freenet", NOW, 1, |_| {}))
        };
        let mut mem = publish(&[("freenet", 0.0)], 1);
        let mut m = manifest_of(&mem);
        m.format_version = FORMAT_VERSION + 1;
        mem.put(MANIFEST_SHARD, &m);
        let err = search(&mem).unwrap_err();
        assert_eq!(
            err,
            SearchError::Format {
                index: FORMAT_VERSION + 1,
                ui: FORMAT_VERSION
            }
        );
        assert!(
            err.to_string()
                .contains("a matching UI has to be published"),
            "{err}"
        );

        // A v1 manifest (no format_version; postings scored against score_max).
        #[derive(serde::Serialize)]
        struct V1 {
            generation: u64,
            score_max: f32,
        }
        mem.put(
            MANIFEST_SHARD,
            &V1 {
                generation: 1,
                score_max: 3.0,
            },
        );
        assert_eq!(
            search(&mem).unwrap_err(),
            SearchError::Format {
                index: 1,
                ui: FORMAT_VERSION
            }
        );
    }

    #[test]
    fn failures_are_reported() {
        let mut mem = publish(&[("freenet", 0.0)], 1);
        let t = term_shard_name(term_shard_of("freenet", 4));
        mem.states
            .remove(&shard::instance_id(&CODE, &sk().verifying_key(), &t));
        let engine = Engine::new(&mem, sk().verifying_key(), CODE);
        let err = block_on(engine.search("freenet", NOW, 1, |_| {})).unwrap_err();
        assert_eq!(
            err,
            SearchError::Fetch {
                shard: t.clone(),
                reason: "not found on the network".into()
            }
        );
        assert_eq!(
            err.to_string(),
            format!("Could not fetch shard {t}: not found on the network")
        );

        // Signed by someone else.
        let mem = publish(&[("freenet", 0.0)], 1);
        let other = SigningKey::from_bytes(&[4; 32]).verifying_key();
        let engine = Engine::new(&mem, other, CODE);
        // Different key, different addresses: nothing is found under it.
        assert!(matches!(
            block_on(engine.search("x", NOW, 1, |_| {})),
            Err(SearchError::Fetch { .. })
        ));

        // The right address, but a state signed by another key.
        let mut mem = publish(&[("freenet", 0.0)], 1);
        let id = shard::instance_id(&CODE, &sk().verifying_key(), MANIFEST_SHARD);
        let forged = shard::sign(&SigningKey::from_bytes(&[4; 32]), MANIFEST_SHARD, NOW, b"x");
        mem.states.insert(id, forged);
        let engine = Engine::new(&mem, sk().verifying_key(), CODE);
        let err = block_on(engine.search("x", NOW, 1, |_| {})).unwrap_err();
        assert!(matches!(err, SearchError::Invalid { .. }), "{err}");
    }

    #[test]
    fn completes_and_expands_the_last_word() {
        let mem = publish(
            &[
                ("freenet search", 0.0),
                ("freedom fighters", 0.0),
                ("freenet node", 0.0),
                ("cooking", 0.0),
            ],
            1,
        );
        let engine = Engine::new(&mem, sk().verifying_key(), CODE);

        // Autocomplete: by df, filtered by the whole prefix; nothing after a space.
        assert_eq!(
            block_on(engine.complete("fre")).unwrap(),
            ["freenet", "freedom"]
        );
        assert_eq!(
            block_on(engine.complete("search freen")).unwrap(),
            ["freenet"]
        );
        assert!(block_on(engine.complete("fre ")).unwrap().is_empty());
        assert!(block_on(engine.complete("f")).unwrap().is_empty());
        let mut expected = vec![
            MANIFEST_SHARD.to_string(),
            prefix_shard_name(prefix_shard_of("fre", 2)),
        ];
        let free = prefix_shard_name(prefix_shard_of("free", 2));
        if !expected.contains(&free) {
            expected.push(free);
        }
        assert_eq!(*mem.gets.borrow(), expected, "each shard fetched once");

        // The search reuses the cached prefix shard; the completions are OR-ed in.
        let mut stages = vec![];
        let o = block_on(engine.search("fre", NOW, 1, |s| stages.push(s))).unwrap();
        assert!(!stages.contains(&Stage::Prefix));
        let mut found = titles(&o);
        found.sort();
        assert_eq!(
            found,
            ["freedom fighters", "freenet node", "freenet search"]
        );

        // With a trailing space the word is complete: no prefix matches.
        assert!(
            block_on(engine.search("fre ", NOW, 1, |_| {}))
                .unwrap()
                .hits
                .is_empty()
        );

        // A typed word outranks a completion of the same df.
        let o = block_on(engine.search("fighters freen", NOW, 1, |_| {})).unwrap();
        assert_eq!(titles(&o)[0], "freedom fighters");

        // A fresh engine reports the prefix round trip.
        let engine = Engine::new(&mem, sk().verifying_key(), CODE);
        let mut stages = vec![];
        block_on(engine.search("cook", NOW, 1, |s| stages.push(s))).unwrap();
        assert_eq!(
            stages[..3],
            [Stage::Manifest, Stage::Prefix, Stage::Terms(1)]
        );
    }

    #[test]
    fn prefix_shard_failures_and_staleness() {
        let mut mem = publish(&[("freenet", 0.0)], 1);
        let p = prefix_shard_name(prefix_shard_of("fre", 2));
        let mut m = manifest_of(&mem);
        m.shard_generations.prefix[prefix_shard_of("fre", 2) as usize] = 0;
        mem.put(MANIFEST_SHARD, &m);
        let engine = Engine::new(&mem, sk().verifying_key(), CODE);
        let o = block_on(engine.search("fre", NOW, 1, |_| {})).unwrap();
        assert!(o.stale, "prefix shard of another generation");
        assert_eq!(titles(&o), ["freenet"]);

        mem.states
            .remove(&shard::instance_id(&CODE, &sk().verifying_key(), &p));
        let engine = Engine::new(&mem, sk().verifying_key(), CODE);
        let fetch_err = SearchError::Fetch {
            shard: p,
            reason: "not found on the network".into(),
        };
        assert_eq!(block_on(engine.complete("fre")).unwrap_err(), fetch_err);
        assert_eq!(
            block_on(engine.search("fre", NOW, 1, |_| {})).unwrap_err(),
            fetch_err
        );
        // A finished word needs no prefix shard.
        assert_eq!(
            titles(&block_on(engine.search("freenet ", NOW, 1, |_| {})).unwrap()),
            ["freenet"]
        );
    }

    /// A term in more docs than fit its entry: its chunk shards are fetched,
    /// every doc is ranked, and each page fetches only its doc shards.
    #[test]
    fn chunked_terms_and_pages() {
        let n = CHUNK_POSTINGS + 18; // 10 on the last page
        let texts: Vec<String> = (0..n).map(|i| format!("bulk doc{i}")).collect();
        let docs: Vec<(&str, f32)> = texts.iter().map(|t| (t.as_str(), 0.0)).collect();
        let mem = publish(&docs, 1);
        let engine = Engine::new(&mem, sk().verifying_key(), CODE);
        let mut stages = vec![];
        let o = block_on(engine.search("bulk ", NOW, 1, |s| stages.push(s))).unwrap();
        assert!(!o.stale);
        assert_eq!((o.total, o.hits.len()), (n, RESULTS));
        assert!(stages.contains(&Stage::Chunks(1)), "{stages:?}");
        assert!(mem.gets.borrow().contains(&chunk_shard_name("bulk", 1)));
        // Same scores: doc id order, so the last page holds the last docs.
        let last = clover_index::page_count(n);
        let mut stages = vec![];
        let o = block_on(engine.search("bulk ", NOW, last, |s| stages.push(s))).unwrap();
        assert_eq!(o.hits.len(), 10);
        assert_eq!(o.hits[9].meta.title, format!("bulk doc{}", n - 1));
        assert!(stages.is_empty(), "all from the session cache: {stages:?}");
        // A missing chunk fails the search, naming it.
        let mut mem = mem;
        mem.states.remove(&shard::instance_id(
            &CODE,
            &sk().verifying_key(),
            &chunk_shard_name("bulk", 1),
        ));
        let engine = Engine::new(&mem, sk().verifying_key(), CODE);
        let err = block_on(engine.search("bulk ", NOW, 1, |_| {})).unwrap_err();
        assert!(matches!(err, SearchError::Fetch { ref shard, .. } if shard.starts_with("tc/")));
    }

    #[test]
    fn type_filters() {
        let mem = publish(
            &[
                ("freenet search", 0.0),
                ("freenet node", 1.0),
                ("cooking", 0.0),
            ],
            1,
        );
        let engine = Engine::new(&mem, sk().verifying_key(), CODE);
        let search = |q: &str| block_on(engine.search(q, NOW, 1, |_| {})).unwrap();
        assert_eq!(
            titles(&search("type:page freenet")),
            ["freenet node", "freenet search"]
        );
        assert_eq!(
            titles(&search("type:website freenet")),
            ["freenet node", "freenet search"]
        );
        assert!(titles(&search("type:peep freenet")).is_empty());
        assert!(titles(&search("-type:website freenet")).is_empty());
        let o = search("type:Nope freenet");
        assert!(o.hits.is_empty());
        assert_eq!(o.unknown_types, ["nope"]);
        assert!(search("type:page freenet").unknown_types.is_empty());
        // Words are still prefix-matched after a filter; the filter isn't a word.
        assert_eq!(titles(&search("type:page cook")), ["cooking"]);
        assert!(block_on(engine.complete("type:pa")).unwrap().is_empty());
        assert_eq!(
            block_on(engine.complete("type:page coo")).unwrap(),
            ["cook"]
        );
        assert!(
            block_on(engine.types())
                .unwrap()
                .contains(&"freenames".to_string())
        );
    }
}

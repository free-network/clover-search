//! The query path of DESIGN §6, over any shard transport.
//!
//! manifest → term shards → top [`N_CANDIDATES`] by BM25 → factor shards →
//! rerank → doc shards for the top [`RESULTS`]. Every shard is verified
//! against the publisher key before it is decoded, and kept for the session.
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

use clover_index::{
    DocMeta, DocShard, FactorShard, MANIFEST_SHARD, Manifest, N_CANDIDATES, TOKENIZER_VERSION,
    TermShard, candidates, decode, doc_shard_name, doc_shard_of, doc_shards, factor_shard_name,
    factor_shards, rerank, term_shard_name, term_shards, tokenize_query,
};
use ed25519_dalek::VerifyingKey;
use freenet_stdlib::prelude::ContractInstanceId;
use futures::future::try_join_all;
use serde::de::DeserializeOwned;

use crate::shard;

/// Results shown per query.
pub const RESULTS: usize = 20;

/// Fetches a contract's current state.
pub trait Fetch {
    /// The state of contract `id`, the shard called `name`. Errors are shown
    /// to the user as they are, after the shard name.
    fn get(&self, name: &str, id: ContractInstanceId) -> impl Future<Output = Result<Vec<u8>, String>>;
}

/// The round trip a search is waiting on, with the number of shards in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Manifest,
    Terms(usize),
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
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub doc_id: u32,
    pub score: f32,
    pub meta: DocMeta,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub hits: Vec<Hit>,
    /// Some shard carries another generation than the manifest lists for it,
    /// or a hit's ranking factors or metadata were missing: show "index
    /// updating".
    pub stale: bool,
    pub manifest: Manifest,
}

#[derive(Default)]
struct Cache {
    manifest: Option<Manifest>,
    terms: HashMap<u32, TermShard>,
    factors: HashMap<u32, FactorShard>,
    docs: HashMap<u32, DocShard>,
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

    /// Run `query`. `progress` is told about each round trip before it starts;
    /// one answered from the session cache is not reported.
    pub async fn search(
        &self,
        query: &str,
        now_ms: u64,
        mut progress: impl FnMut(Stage),
    ) -> Result<Outcome, SearchError> {
        let manifest = match self.manifest() {
            Some(m) => m,
            None => {
                progress(Stage::Manifest);
                let m: Manifest = self.load(MANIFEST_SHARD.to_owned()).await?;
                check_manifest(&m)?;
                self.cache.borrow_mut().manifest = Some(m.clone());
                m
            }
        };

        let terms = tokenize_query(query);
        let ids = term_shards(&manifest, &terms);
        self.load_all(ids, term_shard_name, |c| &mut c.terms, Stage::Terms, &mut progress)
            .await?;
        let cands = candidates(&manifest, &terms, &self.cache.borrow().terms, N_CANDIDATES);

        let ids = factor_shards(&manifest, &cands);
        self.load_all(ids, factor_shard_name, |c| &mut c.factors, Stage::Factors, &mut progress)
            .await?;
        let ranked = rerank(&manifest, cands, &self.cache.borrow().factors, now_ms, RESULTS);

        let ids = doc_shards(&manifest, &ranked);
        self.load_all(ids, doc_shard_name, |c| &mut c.docs, Stage::Docs, &mut progress)
            .await?;

        let cache = self.cache.borrow();
        let mut stale = ranked.stale;
        let mut hits = Vec::with_capacity(ranked.hits.len());
        for (doc_id, score) in ranked.hits {
            let j = doc_shard_of(doc_id, manifest.n_doc_shards);
            let shard = &cache.docs[&j];
            stale |= !manifest.doc_current(j, shard.generation);
            match shard.docs.get(&doc_id) {
                Some(meta) => hits.push(Hit { doc_id, score, meta: meta.clone() }),
                // Its doc shard is from another build than its postings.
                None => stale = true,
            }
        }
        Ok(Outcome { hits, stale, manifest })
    }

    /// Fetch, in parallel, the shards among `ids` not cached yet.
    async fn load_all<T: DeserializeOwned>(
        &self,
        ids: Vec<u32>,
        name: fn(u32) -> String,
        slot: fn(&mut Cache) -> &mut HashMap<u32, T>,
        stage: fn(usize) -> Stage,
        progress: &mut impl FnMut(Stage),
    ) -> Result<(), SearchError> {
        let missing: Vec<u32> = {
            let mut cache = self.cache.borrow_mut();
            let have = slot(&mut cache);
            ids.into_iter().filter(|i| !have.contains_key(i)).collect()
        };
        if missing.is_empty() {
            return Ok(());
        }
        progress(stage(missing.len()));
        let loaded = try_join_all(missing.iter().map(|&i| self.load::<T>(name(i)))).await?;
        slot(&mut self.cache.borrow_mut()).extend(missing.into_iter().zip(loaded));
        Ok(())
    }

    async fn load<T: DeserializeOwned>(&self, name: String) -> Result<T, SearchError> {
        let id = shard::instance_id(&self.code_hash, &self.vk, &name);
        let state = self
            .fetch
            .get(&name, id)
            .await
            .map_err(|reason| SearchError::Fetch { shard: name.clone(), reason })?;
        let invalid = |reason: String| SearchError::Invalid { shard: name.clone(), reason };
        let verified = shard::verify(&self.vk, &name, &state).map_err(|e| invalid(e.to_string()))?;
        decode(verified.payload).map_err(|e| invalid(e.to_string()))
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
mod tests {
    use std::collections::BTreeMap;

    use clover_index::{
        DocKind, Factors, Postings, ShardGenerations, Weights, encode, factor_shard_of,
        quantize_pagerank, quantize_score, term_shard_of, tokenize,
    };
    use ed25519_dalek::SigningKey;
    use futures::executor::block_on;

    use super::*;

    const NOW: u64 = 1_790_000_000_000;
    const CODE: [u8; 32] = [9; 32];

    /// The network: signed states by instance id, and a log of GETs.
    #[derive(Default)]
    struct Mem {
        states: HashMap<ContractInstanceId, Vec<u8>>,
        gets: RefCell<Vec<String>>,
    }

    impl Fetch for &Mem {
        async fn get(&self, name: &str, id: ContractInstanceId) -> Result<Vec<u8>, String> {
            self.gets.borrow_mut().push(name.to_owned());
            self.states.get(&id).cloned().ok_or_else(|| "not found on the network".into())
        }
    }

    fn sk() -> SigningKey {
        SigningKey::from_bytes(&[3; 32])
    }

    impl Mem {
        fn put<T: serde::Serialize>(&mut self, name: &str, payload: &T) {
            let state = shard::sign(&sk(), name, NOW, &encode(payload));
            self.states.insert(shard::instance_id(&CODE, &sk().verifying_key(), name), state);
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
    fn publish(docs: &[(&str, f32)], generation: u64) -> Mem {
        let m = Manifest {
            generation,
            tokenizer_version: TOKENIZER_VERSION,
            n_term_shards: 4,
            n_doc_shards: 2,
            n_factor_shards: 2,
            n_docs: docs.len() as u64,
            avgdl: 3.0,
            score_max: 1.0,
            weights: Weights::default(),
            built_at: NOW,
            shard_generations: ShardGenerations {
                term: vec![generation; 4],
                factor: vec![generation; 2],
                doc: vec![generation; 2],
            },
        };
        let mut mem = Mem::default();
        let mut terms: BTreeMap<String, Vec<(u32, u16)>> = BTreeMap::new();
        let mut factors: BTreeMap<u32, FactorShard> = BTreeMap::new();
        let mut metas: BTreeMap<u32, DocShard> = BTreeMap::new();
        for (id, (text, pr)) in docs.iter().enumerate() {
            let id = id as u32;
            let toks = tokenize(text);
            let mut seen = toks.clone();
            seen.sort();
            seen.dedup();
            for t in seen {
                let tf = toks.iter().filter(|x| **x == t).count() as f32 / toks.len() as f32;
                terms.entry(t).or_default().push((id, quantize_score(tf, 1.0)));
            }
            let f = Factors { pagerank: quantize_pagerank(*pr), kind: DocKind::Page, ts: None };
            factors
                .entry(factor_shard_of(id, 2))
                .or_insert_with(|| FactorShard { generation, docs: BTreeMap::new() })
                .docs
                .insert(id, f);
            metas
                .entry(doc_shard_of(id, 2))
                .or_insert_with(|| DocShard { generation, docs: BTreeMap::new() })
                .docs
                .insert(id, meta(text, DocKind::Page));
        }
        let mut shards: BTreeMap<u32, TermShard> = (0..4)
            .map(|i| (i, TermShard { generation, terms: BTreeMap::new() }))
            .collect();
        for (t, p) in terms {
            shards.get_mut(&term_shard_of(&t, 4)).unwrap().terms.insert(t, Postings::new(p));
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
        let o = block_on(engine.search("Freenet", NOW, |s| stages.push(s))).unwrap();
        // tf 1/2 doubled by pagerank 1 beats tf 2/3, which beats tf 1/2.
        assert_eq!(titles(&o), ["freenet node", "freenet freenet blog", "freenet search"]);
        assert!(!o.stale);
        assert_eq!(o.manifest.generation, 1);
        assert_eq!(stages[..2], [Stage::Manifest, Stage::Terms(1)]);
        assert!(matches!(stages[2], Stage::Factors(1..=2)));
        assert!(matches!(stages[3], Stage::Docs(1..=2)));

        // Same query again: everything from the session cache.
        let before = mem.gets.borrow().len();
        let mut stages = vec![];
        let again = block_on(engine.search("freenet", NOW, |s| stages.push(s))).unwrap();
        assert_eq!(again, o);
        assert!(stages.is_empty());
        assert_eq!(mem.gets.borrow().len(), before);

        let none = block_on(engine.search("absent", NOW, |_| {})).unwrap();
        assert!(none.hits.is_empty());
        let none = block_on(engine.search("!!!", NOW, |_| {})).unwrap();
        assert!(none.hits.is_empty());
    }

    fn manifest_of(mem: &Mem) -> Manifest {
        let vk = sk().verifying_key();
        let state = &mem.states[&shard::instance_id(&CODE, &vk, MANIFEST_SHARD)];
        decode(shard::verify(&vk, MANIFEST_SHARD, state).unwrap().payload).unwrap()
    }

    #[test]
    fn stale_generation_is_flagged() {
        let search = |mem: &Mem| {
            block_on(Engine::new(mem, sk().verifying_key(), CODE).search("freenet", NOW, |_| {}))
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
    fn failures_are_reported() {
        let mut mem = publish(&[("freenet", 0.0)], 1);
        let t = term_shard_name(term_shard_of("freenet", 4));
        mem.states.remove(&shard::instance_id(&CODE, &sk().verifying_key(), &t));
        let engine = Engine::new(&mem, sk().verifying_key(), CODE);
        let err = block_on(engine.search("freenet", NOW, |_| {})).unwrap_err();
        assert_eq!(
            err,
            SearchError::Fetch { shard: t.clone(), reason: "not found on the network".into() }
        );
        assert_eq!(err.to_string(), format!("Could not fetch shard {t}: not found on the network"));

        // Signed by someone else.
        let mem = publish(&[("freenet", 0.0)], 1);
        let other = SigningKey::from_bytes(&[4; 32]).verifying_key();
        let engine = Engine::new(&mem, other, CODE);
        // Different key, different addresses: nothing is found under it.
        assert!(matches!(
            block_on(engine.search("x", NOW, |_| {})),
            Err(SearchError::Fetch { .. })
        ));

        // The right address, but a state signed by another key.
        let mut mem = publish(&[("freenet", 0.0)], 1);
        let id = shard::instance_id(&CODE, &sk().verifying_key(), MANIFEST_SHARD);
        let forged = shard::sign(&SigningKey::from_bytes(&[4; 32]), MANIFEST_SHARD, NOW, b"x");
        mem.states.insert(id, forged);
        let engine = Engine::new(&mem, sk().verifying_key(), CODE);
        let err = block_on(engine.search("x", NOW, |_| {})).unwrap_err();
        assert!(matches!(err, SearchError::Invalid { .. }), "{err}");
    }
}

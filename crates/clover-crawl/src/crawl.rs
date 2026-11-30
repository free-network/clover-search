//! The crawl loop: take due contracts from the frontier, fetch, classify, extract, index.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tantivy::IndexWriter;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::classify::{Kind, classify};
use crate::extract::{Doc, Extracted};
use crate::node::{Fetched, Node};
use crate::seeds::parse_id;
use crate::store::{Due, FetchOutcome, Status, Store};
use crate::text_index::{TextIndex, doc_kind_str};

const DAY: i64 = 24 * 60 * 60;
const BACKOFF_BASE: i64 = 10 * 60;
const BACKOFF_MAX: i64 = 7 * DAY;

/// Source of contract state; the node in production, a fake in tests.
pub trait Fetcher {
    /// `Ok(None)`: the node answered that the contract does not exist.
    fn get(&self, id: &str, with_code: bool) -> impl Future<Output = Result<Option<Fetched>>>;
    /// Instance ids of every contract the node hosts.
    fn hosted(&self) -> impl Future<Output = Result<Vec<String>>>;
}

impl Fetcher for Node {
    fn get(&self, id: &str, with_code: bool) -> impl Future<Output = Result<Option<Fetched>>> {
        Node::get(self, id, with_code)
    }

    fn hosted(&self) -> impl Future<Output = Result<Vec<String>>> {
        Node::hosted(self)
    }
}

/// How often a long crawl re-reads the node's hosted contracts.
pub const NODE_CACHE_REFRESH: Duration = Duration::from_secs(30 * 60);

/// Enqueue every contract the node hosts. Returns `(listed, newly enqueued)`.
pub async fn seed_from_node<F: Fetcher>(store: &Store, fetcher: &F) -> Result<(usize, usize)> {
    let ids = fetcher.hosted().await?;
    let mut new = 0;
    for id in &ids {
        let id = parse_id(id).with_context(|| format!("node listed {id:?}"))?;
        new += store.add_hosted(&id)? as usize;
    }
    info!(
        listed = ids.len(),
        new, "enqueued the node's hosted contracts"
    );
    Ok((ids.len(), new))
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Stop after this many fetches.
    pub max_fetches: Option<usize>,
    /// Stop when nothing is due instead of waiting for the next scheduled fetch.
    pub once: bool,
    pub concurrency: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stats {
    pub fetched: usize,
    pub unchanged: usize,
    pub failed: usize,
    pub dropped: usize,
    pub docs_indexed: usize,
    pub docs_removed: usize,
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before 1970")
        .as_secs() as i64
}

fn recrawl_interval(kind: Kind) -> i64 {
    match kind {
        Kind::Website | Kind::Unknown => DAY,
    }
}

/// Exponential back-off after the `failures`-th consecutive failure (0-based).
fn backoff(failures: u32) -> i64 {
    BACKOFF_BASE
        .saturating_mul(1i64 << failures.min(32))
        .min(BACKOFF_MAX)
}

fn doc_hash(doc: &Doc) -> String {
    let mut h = blake3::Hasher::new();
    for part in [
        doc_kind_str(doc.kind),
        &doc.title,
        &doc.text,
        &doc.link,
        doc.author.as_deref().unwrap_or(""),
    ] {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part.as_bytes());
    }
    h.update(&[doc.author.is_some() as u8, doc.ts.is_some() as u8]);
    h.update(&doc.ts.unwrap_or(0).to_le_bytes());
    h.finalize().to_hex().to_string()
}

pub async fn crawl<F: Fetcher>(
    store: &mut Store,
    index: &TextIndex,
    fetcher: &F,
    opts: &Options,
) -> Result<Stats> {
    if opts.concurrency == 0 {
        bail!("concurrency must be at least 1");
    }
    let mut writer = index.writer()?;
    let mut stats = Stats::default();
    let mut started = 0usize;
    let mut in_flight = FuturesUnordered::new();
    let mut busy: HashSet<String> = HashSet::new();
    let budget_left = |started: usize| opts.max_fetches.is_none_or(|max| started < max);
    let mut next_refresh = Instant::now();

    loop {
        if Instant::now() >= next_refresh {
            seed_from_node(store, fetcher).await?;
            next_refresh = Instant::now() + NODE_CACHE_REFRESH;
        }
        let free = opts.concurrency - in_flight.len();
        if free > 0 && budget_left(started) {
            for due in store.due(unix_now(), free + busy.len())? {
                if in_flight.len() == opts.concurrency || !budget_left(started) {
                    break;
                }
                if !busy.insert(due.id.clone()) {
                    continue;
                }
                started += 1;
                in_flight.push(async move {
                    let result = fetcher.get(&due.id, due.code_hash.is_none()).await;
                    (due, result)
                });
            }
        }

        let Some((due, result)) = in_flight.next().await else {
            if !budget_left(started) || opts.once {
                break;
            }
            let Some(at) = store.next_due_at()? else {
                bail!("the frontier is empty; add seeds first");
            };
            let due_in = Duration::from_secs((at - unix_now()).max(0) as u64);
            let wait = due_in.min(next_refresh.saturating_duration_since(Instant::now()));
            info!(seconds = wait.as_secs(), "nothing due; waiting");
            tokio::time::sleep(wait).await;
            continue;
        };
        busy.remove(&due.id);
        handle(store, index, &mut writer, &mut stats, due, result)?;
    }
    Ok(stats)
}

/// Record one fetch. Errors returned here are store or index failures and end the crawl;
/// problems with the contract itself are recorded as failures and logged.
fn handle(
    store: &mut Store,
    index: &TextIndex,
    writer: &mut IndexWriter,
    stats: &mut Stats,
    due: Due,
    result: Result<Option<Fetched>>,
) -> Result<()> {
    let now = unix_now();
    let id = due.id.as_str();
    let fail = |stats: &mut Stats, why: &dyn std::fmt::Display| -> Result<()> {
        stats.failed += 1;
        let retry = backoff(due.failures);
        warn!(%id, failures = due.failures + 1, retry_in_s = retry, "{why}");
        store.record_failure(id, now + retry)
    };
    let fetched = match result {
        Err(e) => return fail(stats, &format!("fetch failed: {e:#}")),
        Ok(None) if due.status == Status::Candidate => {
            stats.dropped += 1;
            info!(%id, "candidate not found; dropping it");
            return store.drop_candidate(id);
        }
        Ok(None) => return fail(stats, &"node could not find the contract"),
        Ok(Some(f)) => f,
    };
    stats.fetched += 1;

    let state_hash = blake3::hash(&fetched.state).to_hex().to_string();
    if due.state_hash.as_deref() == Some(state_hash.as_str()) {
        let kind = Kind::parse(
            due.kind
                .as_deref()
                .context("fetched contract without kind")?,
        )?;
        stats.unchanged += 1;
        info!(%id, "unchanged");
        return store.record_unchanged(id, now, now + recrawl_interval(kind));
    }
    let code_hash = match (fetched.code_hash, due.code_hash) {
        (Some(h), _) | (None, Some(h)) => h,
        (None, None) => bail!("no code hash for {id}"),
    };
    let kind = classify(&code_hash, &fetched.state);
    let extracted = match kind.extract(id, &fetched.state) {
        Ok(x) => x,
        Err(e) => return fail(stats, &format!("{} extractor failed: {e:#}", kind.as_str())),
    };
    info!(
        %id,
        kind = kind.as_str(),
        bytes = fetched.state.len(),
        docs = extracted.docs.len(),
        links = extracted.discovered.len(),
        "fetched"
    );
    apply(
        store,
        index,
        writer,
        stats,
        Applied {
            id,
            code_hash: &code_hash,
            kind,
            state_hash: &state_hash,
            now,
        },
        &extracted,
    )
}

struct Applied<'a> {
    id: &'a str,
    code_hash: &'a str,
    kind: Kind,
    state_hash: &'a str,
    now: i64,
}

/// Index the extracted docs (noindex ones are skipped) and store the fetch.
fn apply(
    store: &mut Store,
    index: &TextIndex,
    writer: &mut IndexWriter,
    stats: &mut Stats,
    a: Applied,
    extracted: &Extracted,
) -> Result<()> {
    let docs: Vec<&Doc> = extracted.docs.iter().filter(|d| !d.noindex).collect();
    let items: Vec<(String, String)> = docs
        .iter()
        .map(|d| (d.item_key.clone(), doc_kind_str(d.kind).to_string()))
        .collect();
    let ids = store.assign_doc_ids(a.id, &items)?;
    let previous: HashMap<String, (u64, String)> = store
        .docs_of(a.id)?
        .into_iter()
        .map(|r| (r.item_key, (r.doc_id, r.hash)))
        .collect();

    let mut rows = Vec::with_capacity(docs.len());
    let mut current = HashSet::new();
    for (doc, doc_id) in docs.iter().zip(ids) {
        let hash = doc_hash(doc);
        if previous.get(&doc.item_key).map(|(_, h)| h) != Some(&hash) {
            index.upsert(writer, doc_id, a.id, doc)?;
            stats.docs_indexed += 1;
        }
        current.insert(doc.item_key.as_str());
        rows.push((
            doc.item_key.clone(),
            doc_kind_str(doc.kind).to_string(),
            hash,
        ));
    }
    for (item_key, (doc_id, _)) in &previous {
        if !current.contains(item_key.as_str()) {
            index.delete(writer, *doc_id);
            stats.docs_removed += 1;
        }
    }
    writer.commit()?;

    store.record_fetch(&FetchOutcome {
        id: a.id,
        code_hash: a.code_hash,
        kind: a.kind.as_str(),
        state_hash: a.state_hash,
        now: a.now,
        next_fetch: a.now + recrawl_interval(a.kind),
        docs: &rows,
        discovered: &extracted.discovered,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::{Discovered, DocKind};
    use std::cell::RefCell;

    fn id(n: u8) -> String {
        freenet_stdlib::prelude::ContractInstanceId::new([n; 32]).encode()
    }

    #[derive(Default)]
    struct FakeNode {
        /// `None`: not found. Missing entry: transport error.
        states: HashMap<String, Option<Vec<u8>>>,
        calls: RefCell<Vec<(String, bool)>>,
        hosted: Vec<String>,
    }

    impl Fetcher for FakeNode {
        async fn get(&self, id: &str, with_code: bool) -> Result<Option<Fetched>> {
            self.calls.borrow_mut().push((id.to_string(), with_code));
            match self.states.get(id) {
                None => bail!("connection reset"),
                Some(None) => Ok(None),
                Some(Some(state)) => Ok(Some(Fetched {
                    state: state.clone(),
                    code_hash: with_code.then(|| "CODE".to_string()),
                })),
            }
        }

        async fn hosted(&self) -> Result<Vec<String>> {
            Ok(self.hosted.clone())
        }
    }

    fn opts() -> Options {
        Options {
            max_fetches: None,
            once: true,
            concurrency: 2,
        }
    }

    #[tokio::test]
    async fn crawl_follows_links_and_skips_unchanged() {
        let (a, b, c) = (id(1), id(2), id(3));
        let mut store = Store::open_in_memory().unwrap();
        let index = TextIndex::open_in_ram().unwrap();
        store.add_seed(&a).unwrap();
        let mut node = FakeNode::default();
        node.states
            .insert(a.clone(), Some(format!("see freenet:{b}").into_bytes()));
        node.states
            .insert(b.clone(), Some(format!("and freenet:{c}").into_bytes()));
        // c is missing: every GET of it fails. h is only known from the node cache.
        let h = id(4);
        node.hosted = vec![h.clone()];
        node.states.insert(h.clone(), Some(Vec::new()));

        let stats = crawl(&mut store, &index, &node, &opts()).await.unwrap();
        assert_eq!((stats.fetched, stats.failed), (3, 1));
        assert_eq!(store.status(&h).unwrap(), Some(Status::Ok));
        assert_eq!(store.edges_from(&a).unwrap(), vec![b.clone()]);
        assert_eq!(store.depth(&c).unwrap(), Some(2));
        assert_eq!(store.status(&c).unwrap(), Some(Status::Failed));
        // The first fetch of each contract asks for its code.
        assert!(node.calls.borrow().iter().all(|(_, with_code)| *with_code));

        // Everything due again: unchanged states are skipped, later fetches skip the code.
        store.reschedule_all(0).unwrap();
        node.calls.borrow_mut().clear();
        let stats = crawl(&mut store, &index, &node, &opts()).await.unwrap();
        assert_eq!((stats.fetched, stats.unchanged), (3, 3));
        let calls = node.calls.borrow();
        assert!(calls.iter().any(|(i, with_code)| *i == a && !with_code));
    }

    #[tokio::test]
    async fn max_fetches_is_respected() {
        let mut store = Store::open_in_memory().unwrap();
        let index = TextIndex::open_in_ram().unwrap();
        let mut node = FakeNode::default();
        for n in 1..=5 {
            store.add_seed(&id(n)).unwrap();
            node.states.insert(id(n), Some(Vec::new()));
        }
        let opts = Options {
            max_fetches: Some(3),
            once: false,
            concurrency: 2,
        };
        let stats = crawl(&mut store, &index, &node, &opts).await.unwrap();
        assert_eq!(stats.fetched, 3);
        assert_eq!(node.calls.borrow().len(), 3);
    }

    fn doc(key: &str, text: &str, noindex: bool) -> Doc {
        Doc {
            item_key: key.into(),
            kind: DocKind::Page,
            title: format!("title of {key}"),
            text: text.into(),
            link: format!("freenet:X/{key}"),
            author: None,
            ts: None,
            noindex,
        }
    }

    #[tokio::test]
    async fn docs_are_indexed_and_candidates_dropped() {
        let (a, c) = (id(1), id(3));
        let mut store = Store::open_in_memory().unwrap();
        let index = TextIndex::open_in_ram().unwrap();
        let mut writer = index.writer().unwrap();
        let mut stats = Stats::default();
        store.add_seed(&a).unwrap();
        let mut extracted = Extracted {
            docs: vec![
                doc("index.html", "clover grows on freenet", false),
                doc("private.html", "hidden clover", true),
            ],
            discovered: vec![Discovered {
                id: c.clone(),
                candidate: true,
            }],
            ..Default::default()
        };
        let applied = |state_hash| Applied {
            id: &a,
            code_hash: "CODE",
            kind: Kind::Website,
            state_hash,
            now: 0,
        };
        apply(
            &mut store,
            &index,
            &mut writer,
            &mut stats,
            applied("S1"),
            &extracted,
        )
        .unwrap();
        let hits = index.query("clover", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].link, "freenet:X/index.html");
        let first_id = hits[0].doc_id;

        // Re-extracting the same doc keeps its id and does not re-index it.
        extracted.docs.push(doc("about.html", "more clover", false));
        apply(
            &mut store,
            &index,
            &mut writer,
            &mut stats,
            applied("S2"),
            &extracted,
        )
        .unwrap();
        assert_eq!(stats.docs_indexed, 2);
        let hits = index.query("grows", 10).unwrap();
        assert_eq!(hits[0].doc_id, first_id);
        assert_eq!(index.query("clover", 10).unwrap().len(), 2);

        // A doc that disappears leaves the index.
        extracted.docs.remove(0);
        apply(
            &mut store,
            &index,
            &mut writer,
            &mut stats,
            applied("S3"),
            &extracted,
        )
        .unwrap();
        assert!(index.query("grows", 10).unwrap().is_empty());

        // The candidate is not found and gets dropped.
        drop(writer);
        let mut node = FakeNode::default();
        node.states.insert(c.clone(), None);
        let stats = crawl(&mut store, &index, &node, &opts()).await.unwrap();
        assert_eq!(stats.dropped, 1);
        assert_eq!(store.status(&c).unwrap(), Some(Status::Dropped));
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff(0), BACKOFF_BASE);
        assert_eq!(backoff(1), 2 * BACKOFF_BASE);
        assert_eq!(backoff(40), BACKOFF_MAX);
    }
}

//! The crawl loop: take due contracts from the frontier, fetch, store the raw bytes,
//! then process them: classify, extract, index. Processing is shared with
//! `clover-search reprocess` ([`crate::reprocess`]), which runs it over the stored bytes.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tantivy::IndexWriter;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use freenet_migrate::pointer::PointerFloor;

use crate::blobs::{self, Blobs};
use crate::classify::{self, Kind, Resolved, Versions, classify};
use crate::extract::calliope::{self, CalliopeKind};
use crate::extract::freebird::{self, FreebirdKind};
use crate::extract::pixie::{self, PixieKind};
use crate::extract::radica::{self, RadicaKind};
use crate::extract::{
    Alias, Discovered, Doc, Extracted, asocial, atlas, delta, feed, freenames, generic, links,
    river, unknown, website,
};
use crate::llm::{self, LLM_VERSION, Llm};
use crate::node::{Fetched, Node, is_unavailable};
use crate::reprocess;
use crate::seeds::{Seeds, parse_id};
use crate::sources::{self, replace_and_reindex, site_link_sources};
use crate::store::{
    Confidence, DocRow, Due, Method, ProcessedOutcome, Revive, Source, Status, Store, Stored,
};
use crate::text_index::{TextIndex, doc_kind_str};
use clover_render::Render;

const HOUR: i64 = 60 * 60;
const DAY: i64 = 24 * HOUR;
const BACKOFF_BASE: i64 = 10 * 60;
const BACKOFF_MAX: i64 = 7 * DAY;
/// A candidate the node couldn't find is retried this often, indefinitely.
const DROPPED_RETRY: i64 = 30 * DAY;
/// LLM judgments queued per database query.
const LLM_BATCH: usize = 200;
/// How long the crawl waits before looking for docs to judge again after finding none.
const LLM_IDLE_CHECK: Duration = Duration::from_secs(60);
/// Failed LLM requests in a row that pause judging (a bad key, no credit, the API down)…
const LLM_FAILURES_TO_PAUSE: u32 = 10;
/// …for this long.
const LLM_PAUSE: Duration = Duration::from_secs(15 * 60);
/// The sliding window of [`Options::llm_usd_per_hour`], in seconds.
const SPEND_WINDOW: i64 = 3600;
/// How often the contract PageRank that orders the LLM queue is recomputed.
const LLM_RERANK: Duration = Duration::from_secs(3600);

static REGISTRY_ID: LazyLock<String> = LazyLock::new(freenames::registry_id);

/// Source of contract state; the node in production, a fake in tests.
pub trait Fetcher {
    /// `Ok(None)`: the node answered that the contract does not exist.
    fn get(&self, id: &str, with_code: bool) -> impl Future<Output = Result<Option<Fetched>>>;
    /// Instance ids of every contract the node hosts.
    fn hosted(&self) -> impl Future<Output = Result<Vec<String>>>;
    /// Check that the node is reachable again after a [`NodeUnavailable`](crate::node::NodeUnavailable).
    fn probe(&self) -> impl Future<Output = Result<()>>;
}

impl Fetcher for Node {
    fn get(&self, id: &str, with_code: bool) -> impl Future<Output = Result<Option<Fetched>>> {
        Node::get(self, id, with_code)
    }

    fn hosted(&self) -> impl Future<Output = Result<Vec<String>>> {
        Node::hosted(self)
    }

    fn probe(&self) -> impl Future<Output = Result<()>> {
        Node::probe(self)
    }
}

/// Retry interval while the node is unreachable: doubling from the first to the last.
const NODE_RETRY_FIRST: Duration = Duration::from_secs(5);
const NODE_RETRY_MAX: Duration = Duration::from_secs(5 * 60);

/// Probe the node until it answers, backing off from 5 s to 5 min. Errors other than
/// [`NodeUnavailable`](crate::node::NodeUnavailable) end the crawl.
async fn wait_for_node<F: Fetcher>(fetcher: &F, cause: &anyhow::Error) -> Result<()> {
    let mut wait = NODE_RETRY_FIRST;
    warn!(retry_in_s = wait.as_secs(), "{cause:#}; pausing the crawl");
    loop {
        tokio::time::sleep(wait).await;
        match fetcher.probe().await {
            Ok(()) => {
                info!("node reachable again; resuming the crawl");
                return Ok(());
            }
            Err(e) if is_unavailable(&e) => {
                wait = (wait * 2).min(NODE_RETRY_MAX);
                warn!(retry_in_s = wait.as_secs(), "{e:#}");
            }
            Err(e) => return Err(e.context("probing the node")),
        }
    }
}

/// Run `op` against the node, pausing through outages until it gets an answer.
async fn through_outages<F: Fetcher, T, Fut: Future<Output = Result<T>>>(
    fetcher: &F,
    mut op: impl FnMut() -> Fut,
) -> Result<T> {
    loop {
        match op().await {
            Err(e) if is_unavailable(&e) => wait_for_node(fetcher, &e).await?,
            other => return other,
        }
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

#[cfg(test)]
fn freenames_registry_id() -> &'static str {
    &REGISTRY_ID
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Stop after this many fetches.
    pub max_fetches: Option<usize>,
    /// Stop when nothing is due instead of waiting for the next scheduled fetch.
    pub once: bool,
    pub concurrency: usize,
    /// Read from `seeds.toml`; applied at the start of the run.
    pub seeds: Seeds,
    /// Judges and summarizes the indexed docs (DESIGN.md §3 "LLM judgments"); none: off.
    pub llm: Option<Llm>,
    /// LLM requests at a time.
    pub llm_concurrency: usize,
    /// Send at most this many docs to the LLM.
    pub max_judgments: Option<usize>,
    /// LLM spending limit in USD over any hour (by the model's list prices); 0: none.
    pub llm_usd_per_hour: f64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stats {
    pub fetched: usize,
    pub unchanged: usize,
    pub failed: usize,
    pub dropped: usize,
    /// Re-done from the stored state at the start of the run (outdated processor versions).
    pub redone: usize,
    /// Of those, the ones whose extractor failed (logged; their old processed data stays).
    pub redo_failed: usize,
    pub docs_indexed: usize,
    pub docs_removed: usize,
    /// Content hashes the LLM judged, and judgments that failed.
    pub judged: usize,
    pub judge_failed: usize,
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before 1970")
        .as_secs() as i64
}

fn recrawl_interval(kind: &str) -> Result<i64> {
    use classify::*;
    Ok(match kind {
        WEBSITE | APP_OWNED | UNKNOWN | FREEBIRD_INBOX | RIVER_ROOM | ATLAS_INDEX | DELTA_SITE
        | CALLIOPE_BLOB | PIXIE_IMAGE | PIXIE_SEALED | PIXIE_ALBUM | RADICA_MEDIA => DAY,
        // Also re-resolved at the start of every run.
        RIVER_POINTER | ATLAS_POINTER | DELTA_POINTER => DAY,
        FREENAMES_REGISTRY | FREENAMES_ZONE | FREEBIRD_FEED | FREEBIRD_DIRECTORY => HOUR,
        ASOCIAL_STORE | RADICA_FEED | RADICA_LOG | CALLIOPE_BOARD | CALLIOPE_THREAD | FEED => HOUR,
        other => bail!("unknown contract kind {other:?}"),
    })
}

/// 32 bytes from base58 (River owner keys).
fn key32(b58: &str) -> Result<[u8; 32]> {
    let mut buf = [0u8; 32];
    match bs58::decode(b58).onto(&mut buf) {
        Ok(32) => Ok(buf),
        _ => bail!("{b58:?} is not 32 bytes of base58"),
    }
}

/// 32 bytes from hex (Freebird authors as stored).
fn hex32(s: &str) -> Result<[u8; 32]> {
    hex::decode(s)
        .ok()
        .and_then(|b| b.try_into().ok())
        .with_context(|| format!("{s:?} is not 32 bytes of hex"))
}

/// Exponential back-off after the `failures`-th consecutive failure (0-based).
pub(crate) fn backoff(failures: u32) -> i64 {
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

/// Add `d` unless already there; a confirmed link upgrades a candidate.
fn push_discovered(list: &mut Vec<Discovered>, d: Discovered) {
    match list.iter_mut().find(|x| x.id == d.id) {
        Some(x) => x.candidate &= d.candidate,
        None => list.push(d),
    }
}

/// What [`extract_pure`] gives, per kind.
pub(crate) enum Raw {
    Plain(Extracted),
    /// Freebird directories, inboxes and feeds: also the authors they name.
    Freebird(Extracted, Vec<freebird::Author>),
    AtlasIndex(atlas::AtlasIndex),
}

impl Raw {
    fn plain(self) -> Result<Extracted> {
        match self {
            Raw::Plain(ex) => Ok(ex),
            _ => bail!("internal: extraction result of the wrong shape"),
        }
    }

    fn freebird(self) -> Result<(Extracted, Vec<freebird::Author>)> {
        match self {
            Raw::Freebird(ex, authors) => Ok((ex, authors)),
            _ => bail!("internal: extraction result of the wrong shape"),
        }
    }

    fn atlas_index(self) -> Result<atlas::AtlasIndex> {
        match self {
            Raw::AtlasIndex(index) => Ok(index),
            _ => bail!("internal: extraction result of the wrong shape"),
        }
    }
}

/// The part of a kind's extraction that needs nothing from the store or the run, so it can
/// run on any thread (`reprocess` runs it in parallel). `None`: the kind (pointers, zones,
/// feeds and rooms without parameters) is extracted entirely by `Crawler::extract`, which
/// also does the rest for the others, in order.
pub(crate) fn extract_pure(
    id: &str,
    kind: &Kind,
    code_hash: &str,
    state: &[u8],
    params: Option<&[u8]>,
    render: Option<&Render>,
) -> Option<Result<Raw>> {
    let plain = |r: Result<Extracted>| Some(r.map(Raw::Plain));
    let freebird = |r: Result<(Extracted, Vec<freebird::Author>)>| {
        Some(r.map(|(ex, authors)| Raw::Freebird(ex, authors)))
    };
    match kind {
        Kind::RiverPointer | Kind::AtlasPointer | Kind::DeltaPointer | Kind::FreenamesZone => None,
        Kind::Freebird(FreebirdKind::Directory(_)) => freebird(freebird::extract_directory(state)),
        Kind::Freebird(FreebirdKind::Inbox(_)) => freebird(freebird::extract_inbox(state)),
        Kind::Freebird(FreebirdKind::Feed(_)) => {
            let params = params?;
            freebird(
                freebird::author_from_params(params)
                    .and_then(|author| freebird::extract_feed(id, &author, state)),
            )
        }
        Kind::RiverRoom => {
            let params = params?;
            plain(
                river::owner_from_params(params)
                    .and_then(|owner| river::extract_room(&owner, id, state)),
            )
        }
        Kind::AtlasIndex => Some(atlas::read_index(state).map(Raw::AtlasIndex)),
        Kind::Radica(RadicaKind::Feed) => plain(radica::extract_feed(id, state)),
        Kind::Radica(RadicaKind::Log) => plain(radica::extract_log(id, state)),
        Kind::Calliope(CalliopeKind::Blob)
        | Kind::Pixie(PixieKind::Sealed)
        | Kind::Radica(RadicaKind::Media) => plain(Ok(Extracted::default())),
        Kind::Pixie(PixieKind::Image) => plain(pixie::extract_image(id, state)),
        Kind::Pixie(PixieKind::Album) => plain(pixie::extract_album(id, state)),
        Kind::Calliope(k) => plain(calliope::require_slug(*k, id, params).and_then(
            |slug| match k {
                CalliopeKind::Board => calliope::extract_board(id, &slug, state),
                _ => calliope::extract_thread(id, &slug, state),
            },
        )),
        Kind::Asocial => plain(asocial::extract(id, state, params)),
        Kind::DeltaSite => plain(delta::extract_site(id, code_hash, state)),
        Kind::Website => plain(website::extract(id, state, render)),
        Kind::Feed => plain(feed::extract(id, state)),
        Kind::Unknown => plain(Ok(unknown::extract(id, state))),
        Kind::AppOwned { site_id, label } => plain(Ok(generic::extract(id, site_id, label, state))),
        Kind::FreenamesRegistry => plain(freenames::extract_registry(state).map(|(ex, _)| ex)),
    }
}

/// `pure` for a kind [`extract_pure`] always covers.
fn required(pure: Option<Result<Raw>>, kind: &Kind) -> Result<Raw> {
    pure.with_context(|| format!("internal: {} has no store-free extraction", kind.name()))?
}

/// Parsed FreeNames states, keyed by the blob they were read from.
#[derive(Default)]
struct NameCache {
    /// `(state blob, (name, owner persona) sorted by name)`.
    registry: Option<(String, Vec<(String, String)>)>,
    /// zone state blob → records, aliased `@` (root) and `@/<record>`.
    zones: HashMap<String, Vec<Alias>>,
}

/// A stored render (zstd JSON in the blob store).
pub(crate) fn load_render(blobs: &Blobs, blob: &str) -> Result<Render> {
    serde_json::from_slice(&blobs.get(blob)?).context("decoding render")
}

/// Words of `text` for view coverage: lowercase alphanumeric runs.
fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
}

pub async fn crawl<F: Fetcher>(
    store: &mut Store,
    index: &TextIndex,
    blobs: &Blobs,
    fetcher: &F,
    opts: &Options,
) -> Result<Stats> {
    crawl_with(store, index, blobs, fetcher, opts, Versions::CURRENT).await
}

/// [`crawl`] with the given processor versions (tests bump them).
pub(crate) async fn crawl_with<F: Fetcher>(
    store: &mut Store,
    index: &TextIndex,
    blobs: &Blobs,
    fetcher: &F,
    opts: &Options,
    versions: Versions,
) -> Result<Stats> {
    if opts.concurrency == 0 {
        bail!("concurrency must be at least 1");
    }
    let mut c = Crawler::new(store, index, blobs)?;
    c.versions = versions;
    c.start(fetcher, &opts.seeds).await?;
    let mut started = 0usize;
    let mut in_flight = FuturesUnordered::new();
    let mut busy: HashSet<String> = HashSet::new();
    let budget_left = |started: usize| opts.max_fetches.is_none_or(|max| started < max);
    let mut next_refresh = Instant::now();
    let mut next_render_check = Instant::now();
    // Set when a fetch found the node unreachable: start nothing new, let the fetches in
    // flight finish, then wait for the node.
    let mut outage: Option<anyhow::Error> = None;
    if let Some(model) = &opts.llm
        && opts.llm_usd_per_hour > 0.0
        && model.prices.is_none()
    {
        bail!(
            "no prices known for LLM model {:?}, so the spend limit cannot be kept; \
             turn it off with --llm-usd-per-hour 0",
            model.model
        );
    }
    let mut judge = Judging {
        left: opts.max_judgments,
        usd_per_hour: opts.llm_usd_per_hour,
        ..Default::default()
    };
    let mut judging = FuturesUnordered::new();

    loop {
        if in_flight.is_empty()
            && let Some(cause) = outage.take()
        {
            wait_for_node(fetcher, &cause).await?;
        }
        // Fetches in flight hold the node's connection slots and progress only when this
        // loop polls them, so the refresh (which needs a slot) waits until they drained.
        if outage.is_none() && in_flight.is_empty() && Instant::now() >= next_refresh {
            let store: &Store = c.store;
            through_outages(fetcher, move || seed_from_node(store, fetcher)).await?;
            next_refresh = Instant::now() + NODE_CACHE_REFRESH;
        }
        if Instant::now() >= next_render_check {
            c.redo_rendered(unix_now())?;
            next_render_check = Instant::now() + RENDER_CHECK;
        }
        let refresh_due = Instant::now() >= next_refresh;
        let free = opts.concurrency - in_flight.len();
        if outage.is_none() && !refresh_due && free > 0 && budget_left(started) {
            for due in c.store.due(unix_now(), free + busy.len())? {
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
        if let Some(model) = &opts.llm {
            // A `--once` run waits for unjudged docs only: docs judged by an older
            // version are re-judged while it fetches anyway.
            let stale = !opts.once || !in_flight.is_empty();
            while judging.len() < opts.llm_concurrency {
                let Some((hash, text, contract)) = c.next_to_judge(&mut judge, stale)? else {
                    break;
                };
                judging.push(async move {
                    let (result, usd) = model.judge(&text, contract).await;
                    (hash, result, usd)
                });
            }
        }

        enum Event<A, B> {
            Fetched(A),
            Judged(B),
            Idle,
        }
        let event = tokio::select! {
            Some(x) = in_flight.next(), if !in_flight.is_empty() => Event::Fetched(x),
            Some(x) = judging.next(), if !judging.is_empty() => Event::Judged(x),
            else => Event::Idle,
        };
        let (due, result) = match event {
            Event::Fetched(x) => x,
            Event::Judged((hash, result, usd)) => {
                c.store.record_llm_spend(unix_now(), usd)?;
                c.judged(&mut judge, &hash, result)?;
                continue;
            }
            Event::Idle => {
                if outage.is_some() {
                    continue;
                }
                // Docs the last fetches gave may wait for a judgment.
                if opts.llm.is_some() && judge.recheck() {
                    continue;
                }
                if !budget_left(started) || opts.once {
                    break;
                }
                let Some(at) = c.store.next_due_at()? else {
                    bail!("the frontier is empty; add seeds first");
                };
                let due_in = Duration::from_secs((at - unix_now()).max(0) as u64);
                let mut wait = due_in
                    .min(next_refresh.saturating_duration_since(Instant::now()))
                    .min(next_render_check.saturating_duration_since(Instant::now()));
                if opts.llm.is_some() {
                    wait = wait.min(judge.wake().saturating_duration_since(Instant::now()));
                }
                info!(seconds = wait.as_secs(), "nothing due; waiting");
                tokio::time::sleep(wait).await;
                continue;
            }
        };
        busy.remove(&due.id);
        match result {
            // Not the contract's fault: it stays due with its failure count, and the fetch
            // doesn't count against the budget.
            Err(e) if is_unavailable(&e) => {
                debug!(id = %due.id, "not fetched: node unreachable");
                started -= 1;
                outage.get_or_insert(e);
            }
            result => c.handle(due, result)?,
        }
    }
    Ok(c.stats)
}

/// The crawl's LLM queue and retry state.
#[derive(Default)]
pub(crate) struct Judging {
    /// `(content hash, a doc with it, its contract)`, from [`Store::llm_due`].
    queue: VecDeque<(String, u64, String)>,
    /// What the judge's tools read, per contract; dropped with each new queue.
    contracts: HashMap<String, Arc<llm::Contract>>,
    /// Hashes being judged.
    busy: HashSet<String>,
    /// No query for more before this (the last one found none).
    next_query: Option<Instant>,
    /// Judging paused until this after [`LLM_FAILURES_TO_PAUSE`] failures in a row.
    paused_until: Option<Instant>,
    failed_in_row: u32,
    /// Whether the last idle recheck found nothing.
    rechecked: bool,
    /// Docs that may still be sent ([`Options::max_judgments`]).
    left: Option<usize>,
    /// [`Options::llm_usd_per_hour`].
    usd_per_hour: f64,
    /// Nothing sent before this: the last hour's spending reached the limit.
    over_budget_until: Option<Instant>,
    /// When the queue's contract PageRank was last computed.
    ranked_at: Option<Instant>,
}

impl Judging {
    fn paused(&self) -> bool {
        let now = Instant::now();
        self.left == Some(0)
            || self.paused_until.is_some_and(|t| now < t)
            || self.over_budget_until.is_some_and(|t| now < t)
    }

    /// When judging may start again.
    fn wake(&self) -> Instant {
        let now = Instant::now();
        self.paused_until
            .unwrap_or(now)
            .max(self.over_budget_until.unwrap_or(now))
            .max(self.next_query.unwrap_or(now))
    }

    /// When the crawl would stop or wait: query for docs to judge at once, once. Returns
    /// whether to go on.
    fn recheck(&mut self) -> bool {
        if self.paused() || self.rechecked {
            return false;
        }
        self.rechecked = true;
        self.next_query = None;
        true
    }
}

/// Per-run state around the store, the text index and the blob store, for crawling and
/// for reprocessing.
pub(crate) struct Crawler<'a> {
    pub(crate) store: &'a mut Store,
    index: &'a TextIndex,
    pub(crate) blobs: &'a Blobs,
    pub(crate) writer: IndexWriter,
    pub(crate) stats: Stats,
    names: NameCache,
    /// Code hashes the pointers named this run.
    pub(crate) resolved: Resolved,
    /// Processor versions recorded with the processed data and compared against it.
    pub(crate) versions: Versions,
    /// Batch mode (`reprocess`): the index is not committed after every contract; the
    /// caller commits it ([`Crawler::flush_index`]) before committing the databases.
    pub(crate) batch: bool,
    /// Index changes not committed yet (batch mode).
    pending: bool,
    /// Set while reprocessing stored content: every id found is enqueued with
    /// [`Revive::Always`], and counted here.
    pub(crate) rediscovered: Option<Rediscovered>,
    /// `(website, render blob)` pairs [`Crawler::redo_rendered`] tried this run, so one
    /// that fails is not retried every check.
    rendered_tried: HashSet<(String, String)>,
}

/// How often the crawl looks for websites with a new render (written by `render`).
const RENDER_CHECK: Duration = Duration::from_secs(60);

/// Ids found while reprocessing stored content.
#[derive(Debug, Default)]
pub(crate) struct Rediscovered {
    /// Distinct ids seen.
    pub seen: HashSet<String>,
    pub added: usize,
    /// Dropped candidates made due again.
    pub revived: usize,
}

struct Applied<'a> {
    id: &'a str,
    kind: &'a Kind,
    state_hash: &'a str,
    /// The render the docs were extracted with (websites).
    render_blob: Option<&'a str>,
    now: i64,
}

/// A contract's original data, as [`Crawler::process`] takes it.
pub(crate) struct Input<'a> {
    pub id: &'a str,
    pub code_hash: &'a str,
    pub state: &'a [u8],
    /// The stored instance parameters (`None` for contracts crawled before they were kept).
    pub params: Option<&'a [u8]>,
    /// The latest good headless render (websites, DESIGN.md §13).
    pub render_blob: Option<&'a str>,
    pub now: i64,
}

/// What processing one contract came to.
pub(crate) enum Outcome {
    Processed,
    /// The extractor failed (the contract's fault, not ours): the reason.
    Failed(String),
}

/// The pointer records resolved before anything else, River's first.
pub(crate) const POINTERS: [&str; 3] = [
    river::ROOM_POINTER_ID,
    atlas::INDEX_POINTER_ID,
    delta::SITE_POINTER_ID,
];

impl<'a> Crawler<'a> {
    pub(crate) fn new(
        store: &'a mut Store,
        index: &'a TextIndex,
        blobs: &'a Blobs,
    ) -> Result<Self> {
        store.restore_migrated()?;
        Ok(Self {
            writer: index.writer()?,
            store,
            index,
            blobs,
            stats: Stats::default(),
            names: NameCache::default(),
            resolved: Resolved::default(),
            versions: Versions::CURRENT,
            batch: false,
            pending: false,
            rediscovered: None,
            rendered_tried: HashSet::new(),
        })
    }

    /// Enqueue the contracts `src` leads to (without edges): as the crawl does, or, while
    /// reprocessing, reviving dropped candidates and counting.
    pub(crate) fn enqueue(&mut self, src: &str, found: &[Discovered]) -> Result<()> {
        match &mut self.rediscovered {
            None => {
                self.store.enqueue_unlinked(src, found, Revive::OnLinks)?;
            }
            Some(r) => {
                let done = self.store.enqueue_unlinked(src, found, Revive::Always)?;
                r.seen
                    .extend(found.iter().filter(|d| d.id != src).map(|d| d.id.clone()));
                r.added += done.added;
                r.revived += done.revived;
            }
        }
        Ok(())
    }

    /// Commit the index if anything was added to it since its last commit.
    pub(crate) fn flush_index(&mut self) -> Result<()> {
        if self.pending {
            self.writer.commit()?;
            self.pending = false;
        }
        Ok(())
    }

    /// Start of a run: enqueue the seeds and Freebird's directories, record the known
    /// sources, resolve the River, Atlas and Delta pointers (fatal if any fails: rooms, the
    /// Atlas index and Delta sites could not be classified), then enqueue the seeded River
    /// rooms.
    async fn start<F: Fetcher>(&mut self, fetcher: &F, seeds: &Seeds) -> Result<()> {
        for id in seeds.contracts.iter().chain(&freebird::directory_ids()) {
            self.store.add_seed(id)?;
        }
        self.known_sources(seeds)?;
        // Cached code searches are re-derived (directories, confidence) at every run start.
        let n = sources::refresh_code_search(self.store, self.index, &self.writer)?;
        self.writer.commit()?;
        if n > 0 {
            info!(contracts = n, "code-search sources re-derived; re-indexed");
        }

        for pointer in POINTERS {
            self.store.add_pointer(pointer)?;
            let due = self
                .store
                .due_entry(pointer)?
                .context("pointer row just added")?;
            let result = loop {
                match fetcher.get(pointer, due.code_hash.is_none()).await {
                    Err(e) if is_unavailable(&e) => wait_for_node(fetcher, &e).await?,
                    result => break result,
                }
            };
            self.handle(due, result)?;
        }
        self.check_resolved()?;
        self.seed_river_rooms(seeds)?;
        // Contracts processed by an older classifier or extractor, from their stored state.
        let (redone, failed) = reprocess::redo_outdated(self, unix_now())?;
        self.stats.redone += redone;
        self.stats.redo_failed += failed;
        Ok(())
    }

    /// Replace the `known` sources with the `[[source]]` entries of `seeds.toml`.
    pub(crate) fn known_sources(&mut self, seeds: &Seeds) -> Result<()> {
        let known: Vec<Source> = seeds
            .sources
            .iter()
            .map(|(contract, repo)| Source {
                contract_id: contract.clone(),
                repo_url: repo.clone(),
                method: Method::Known,
                confidence: Confidence::High,
            })
            .collect();
        let n = replace_and_reindex(
            self.store,
            self.index,
            &self.writer,
            Method::Known,
            None,
            &known,
        )?;
        self.writer.commit()?;
        if n > 0 {
            info!(contracts = n, "known sources changed; re-indexed");
        }
        Ok(())
    }

    /// Fails unless every pointer resolved: without the current code hashes, rooms, the
    /// Atlas index and Delta sites can't be classified or found. The one exception is a
    /// Delta pointer never seen on the network (no stored state): Delta signs its pointer
    /// records but publishes them by hand, and Delta's `FREENET.md` allows a baked-in
    /// code hash only for a never-published pointer, so the pinned one is used.
    pub(crate) fn check_resolved(&mut self) -> Result<()> {
        if self.resolved.river_room.is_none() {
            bail!(
                "the River room pointer {} did not resolve (see the warning above); \
                 River rooms can't be found without it",
                river::ROOM_POINTER_ID
            );
        }
        if self.resolved.atlas_index.is_none() {
            bail!(
                "the Atlas index pointer {} did not resolve (see the warning above)",
                atlas::INDEX_POINTER_ID
            );
        }
        if self.resolved.delta_site.is_none()
            && self.store.stored(delta::SITE_POINTER_ID)?.is_none()
        {
            let pinned = delta::KNOWN_SITE_CODE_HASHES_B58[0].clone();
            warn!(
                pointer = delta::SITE_POINTER_ID,
                code_hash = %pinned,
                "the Delta site pointer has never been found; using the pinned site code hash"
            );
            self.resolved.delta_site = Some(pinned);
        }
        if self.resolved.delta_site.is_none() {
            bail!(
                "the Delta site pointer {} did not resolve (see the warning above)",
                delta::SITE_POINTER_ID
            );
        }
        Ok(())
    }

    /// Record the `[[river_room]]` owners of `seeds.toml` and enqueue their rooms as seeds.
    pub(crate) fn seed_river_rooms(&mut self, seeds: &Seeds) -> Result<()> {
        let owners = seeds
            .river_owners
            .iter()
            .map(|o| key32(o))
            .collect::<Result<Vec<_>>>()?;
        for room in self.add_river_owners(&owners)? {
            self.store.add_seed(&room)?;
        }
        Ok(())
    }

    /// What an Atlas index leads to: its entries and app containers, its River rooms (owners
    /// recorded), its Delta sites, and, for the `current` generation only, the Atlas sources (retired
    /// generations are frozen snapshots and must not replace them).
    fn atlas_index(
        &mut self,
        id: &str,
        index: atlas::AtlasIndex,
        current: bool,
    ) -> Result<Extracted> {
        let mut ex = index.extracted;
        let containers = index
            .app_resources
            .iter()
            .filter_map(|r| r.container_id.clone());
        let owners = index
            .rooms
            .iter()
            .map(|r| key32(&r.owner_vk))
            .collect::<Result<Vec<_>>>()?;
        let rooms = self.add_river_owners(&owners)?;
        let sites = self.delta_site_ids(&index.delta_sites)?;
        for found in containers.chain(rooms).chain(sites) {
            push_discovered(
                &mut ex.discovered,
                Discovered {
                    id: found,
                    candidate: false,
                },
            );
        }
        if current {
            let rows: Vec<Source> = index
                .sources
                .iter()
                .map(|s| Source {
                    contract_id: s.contract_id.clone(),
                    repo_url: s.repo_url.clone(),
                    method: Method::Atlas,
                    confidence: Confidence::Medium,
                })
                .collect();
            // Re-indexing rewrites committed docs only.
            self.flush_index()?;
            replace_and_reindex(
                self.store,
                self.index,
                &self.writer,
                Method::Atlas,
                None,
                &rows,
            )?;
        }
        info!(
            %id,
            current,
            links = ex.discovered.len(),
            rooms = index.rooms.len(),
            delta_sites = index.delta_sites.len(),
            sources = index.sources.len(),
            "Atlas index"
        );
        Ok(ex)
    }

    /// Record River room owners and return their room ids under the current room code hash.
    fn add_river_owners(&mut self, owners: &[[u8; 32]]) -> Result<Vec<String>> {
        let hash = self
            .resolved
            .river_room
            .clone()
            .context("River room code hash not resolved")?;
        let rows = owners
            .iter()
            .map(|o| Ok((river::room_id(o, &hash)?, bs58::encode(o).into_string())))
            .collect::<Result<Vec<_>>>()?;
        self.store.add_river_rooms(&rows)?;
        Ok(rows.into_iter().map(|(room, _)| room).collect())
    }

    /// The site ids of Delta site prefixes under the current site code hash.
    fn delta_site_ids(&self, prefixes: &[String]) -> Result<Vec<String>> {
        if prefixes.is_empty() {
            return Ok(Vec::new());
        }
        let hash = self
            .resolved
            .delta_site
            .as_deref()
            .context("Delta site code hash not resolved")?;
        prefixes.iter().map(|p| delta::site_id(p, hash)).collect()
    }

    /// Record which author every feed and inbox of `authors` belongs to.
    fn learn_freebird_authors(&mut self, authors: &[freebird::Author]) -> Result<()> {
        let rows: Vec<(String, String)> = authors
            .iter()
            .flat_map(|a| {
                let author = hex::encode(a);
                freebird::feed_ids(a)
                    .into_iter()
                    .chain(freebird::inbox_ids(a))
                    .map(move |id| (id, author.clone()))
            })
            .collect();
        self.store.add_freebird_authors(&rows)
    }

    /// A feed's author: from its stored parameters, else as learnt from a directory, inbox
    /// or feed.
    fn freebird_author(&mut self, id: &str, params: Option<&[u8]>) -> Result<freebird::Author> {
        if let Some(params) = params {
            let author = freebird::author_from_params(params)?;
            self.store
                .add_freebird_authors(&[(id.to_owned(), hex::encode(author))])?;
            return Ok(author);
        }
        match self.store.freebird_author(id)? {
            Some(hex) => hex32(&hex),
            None => {
                bail!("author of Freebird feed {id} is unknown (no params, not in a directory)")
            }
        }
    }

    /// A room's owner: from its stored parameters, else as learnt from seeds, invites or
    /// Atlas.
    fn river_owner(&mut self, id: &str, params: Option<&[u8]>) -> Result<[u8; 32]> {
        if let Some(params) = params {
            let owner = river::owner_from_params(params)?;
            self.store
                .add_river_rooms(&[(id.to_owned(), bs58::encode(owner).into_string())])?;
            return Ok(owner);
        }
        match self.store.river_room_owner(id)? {
            Some(b58) => key32(&b58),
            None => bail!("owner of River room {id} is unknown (no params, never linked)"),
        }
    }

    /// Record one fetch. Errors returned here are store, blob or index failures and end the
    /// crawl; problems with the contract itself are recorded as failures and logged.
    fn handle(&mut self, due: Due, result: Result<Option<Fetched>>) -> Result<()> {
        let now = unix_now();
        let id = due.id.as_str();
        let fetched = match result {
            Err(e) => return self.fail(&due, now, &format!("fetch failed: {e:#}")),
            // A candidate promoted (linked) while it was fetched is a failure like any other.
            Ok(None)
                if matches!(due.status, Status::Candidate | Status::Dropped)
                    && self.store.drop_candidate(id, now + DROPPED_RETRY)? =>
            {
                self.stats.dropped += 1;
                info!(%id, "candidate not found; dropped, retried in a month");
                return Ok(());
            }
            Ok(None) => return self.fail(&due, now, &"node could not find the contract"),
            Ok(Some(f)) => f,
        };
        self.stats.fetched += 1;

        let state_hash = blobs::hash(&fetched.state);
        // Pointers are always re-read: their resolution lives in memory for the run. Data
        // from an older classifier or extractor is re-done from this (unchanged) state.
        let outdated = match (&due.kind, due.versions) {
            (Some(kind), Some((cv, ev))) => self.versions.outdated(kind, cv, ev)?,
            _ => true,
        };
        if due.state_hash.as_deref() == Some(state_hash.as_str())
            && classify::pointer_kind(id).is_none()
            && !outdated
        {
            let kind = due
                .kind
                .as_deref()
                .context("fetched contract without kind")?;
            let interval = recrawl_interval(kind)?;
            if due.state_blob.as_deref() != Some(state_hash.as_str()) {
                self.store_blobs(id, &fetched)?;
            }
            self.stats.unchanged += 1;
            info!(%id, "unchanged");
            return self.store.record_unchanged(id, now, now + interval);
        }
        let code_hash = match (&fetched.code, &due.code_hash) {
            (Some(c), _) => c.hash.clone(),
            (None, Some(h)) => h.clone(),
            (None, None) => bail!("no code hash for {id}"),
        };
        // The raw bytes (and the parameters) go to disk before extraction, so a failing
        // extractor keeps them.
        self.store_blobs(id, &fetched)?;
        let params = self.store.params_of(id)?;
        let render_blob = self.store.render_blob_of(id)?;
        let input = Input {
            id,
            code_hash: &code_hash,
            state: &fetched.state,
            params: params.as_deref(),
            render_blob: render_blob.as_deref(),
            now,
        };
        // The fetch is recorded in the crawl database before the processed data is written.
        let record = |store: &Store, kind: &Kind| {
            store.record_ok(id, now, now + recrawl_interval(kind.name())?)
        };
        match self.process(&input, record)? {
            Outcome::Processed => Ok(()),
            Outcome::Failed(why) => self.fail(&due, now, &why),
        }
    }

    /// Classify and extract a contract, enqueue the contracts it leads to, call `record`,
    /// then index the docs and write the processed data. The crawl and `reprocess` both
    /// come through here. Errors returned are store, blob or index failures; an extractor
    /// failure is an [`Outcome::Failed`].
    pub(crate) fn process(
        &mut self,
        input: &Input,
        record: impl FnOnce(&Store, &Kind) -> Result<()>,
    ) -> Result<Outcome> {
        let kind = classify(
            input.id,
            input.code_hash,
            input.state,
            &self.resolved,
            || self.store.app_for(input.id, input.code_hash),
        )?;
        self.process_as(input, kind, None, record)
    }

    /// [`Crawler::process`] with the classification done, and the store-free part of the
    /// extraction too when `pure` is given ([`extract_pure`], run on another thread).
    pub(crate) fn process_as(
        &mut self,
        input: &Input,
        kind: Kind,
        pure: Option<Result<Raw>>,
        record: impl FnOnce(&Store, &Kind) -> Result<()>,
    ) -> Result<Outcome> {
        let Input {
            id,
            state,
            params,
            render_blob,
            now,
            ..
        } = *input;
        let render = match (&kind, render_blob) {
            (Kind::Website, Some(blob)) => match load_render(self.blobs, blob) {
                Ok(r) => Some(r),
                Err(e) => return Ok(Outcome::Failed(format!("render {blob}: {e:#}"))),
            },
            _ => None,
        };
        if kind == Kind::FreenamesZone
            && let Some(persona) = params.and_then(|p| p.get(..32))
        {
            self.store.set_zone_persona(id, &hex::encode(persona))?;
        }
        let extracted = match self
            .extract(input, &kind, pure, render.as_ref())
            .and_then(unique_items)
        {
            Ok(x) => x,
            Err(e) => {
                return Ok(Outcome::Failed(format!(
                    "{} extractor failed: {e:#}",
                    kind.name()
                )));
            }
        };
        info!(
            %id,
            kind = kind.name(),
            bytes = state.len(),
            docs = extracted.docs.len(),
            links = extracted.discovered.len(),
            aliases = extracted.aliases.len(),
            app_code = extracted.app_code.len(),
            "processed"
        );
        self.enqueue(id, &extracted.discovered)?;
        record(self.store, &kind)?;
        self.apply(
            Applied {
                id,
                kind: &kind,
                state_hash: &blobs::hash(state),
                render_blob: render.as_ref().and(render_blob),
                now,
            },
            &extracted,
        )?;
        Ok(Outcome::Processed)
    }

    /// Drop rendered views (DESIGN.md §13) whose words, minus the landing view's (the app's
    /// chrome), all occur in the record docs of the contracts the app read: the per-record
    /// docs already cover them. Records are those of read contracts the generic extractor
    /// handles (unknown or app-owned), extracted from their stored state.
    fn drop_covered_views(&self, site: &str, ex: &mut Extracted, render: &Render) -> Result<()> {
        let is_view = |d: &Doc| d.item_key.starts_with(website::VIEW_KEY_PREFIX);
        if !ex.docs.iter().any(is_view) {
            return Ok(());
        }
        let mut records = HashSet::new();
        for read in &render.reads {
            let kind = self.store.kind(read)?;
            if !matches!(
                kind.as_deref(),
                Some(classify::UNKNOWN | classify::APP_OWNED)
            ) {
                continue;
            }
            let Some(stored) = self.store.stored(read)? else {
                continue;
            };
            let state = self.blobs.get(&stored.state_blob)?;
            for d in generic::extract(read, site, "", &state).docs {
                records.extend(words(&d.title).chain(words(&d.text)));
            }
        }
        let chrome: HashSet<String> = render
            .views
            .first()
            .map(|v| words(&v.text).collect())
            .unwrap_or_default();
        let before = ex.docs.len();
        ex.docs.retain(|d| {
            !is_view(d) || !words(&d.text).all(|w| chrome.contains(&w) || records.contains(&w))
        });
        if ex.docs.len() < before {
            debug!(%site, dropped = before - ex.docs.len(), "rendered views covered by app records");
        }
        Ok(())
    }

    /// Re-extract, from their stored state, the websites whose latest render is not the
    /// one their docs came from (the render service wrote a new one). Returns how many.
    pub(crate) fn redo_rendered(&mut self, now: i64) -> Result<usize> {
        let mut done = 0;
        for id in self.store.rendered_since_processed()? {
            let Some(s) = self.store.stored(&id)? else {
                continue;
            };
            let Some(blob) = s.render_blob.clone() else {
                continue;
            };
            if !self.rendered_tried.insert((id.clone(), blob)) {
                continue;
            }
            match self.process_stored(&s, now)? {
                Outcome::Processed => done += 1,
                Outcome::Failed(why) => warn!(%id, "re-extracting with its new render: {why}"),
            }
        }
        if done > 0 {
            info!(websites = done, "re-extracted with new renders");
        }
        Ok(done)
    }

    /// [`Crawler::process`] a contract from its stored state, recording nothing about
    /// fetching (`reprocess`).
    pub(crate) fn process_stored(&mut self, s: &Stored, now: i64) -> Result<Outcome> {
        let code_hash = s
            .code_hash
            .as_deref()
            .with_context(|| format!("{} has a stored state but no code hash", s.id))?;
        let state = self.blobs.get(&s.state_blob)?;
        let input = Input {
            id: &s.id,
            code_hash,
            state: &state,
            params: s.params.as_deref(),
            render_blob: s.render_blob.as_deref(),
            now,
        };
        // The kind may differ from the one the contract was scheduled under when it was
        // fetched (a new extractor, the app map): follow the new kind's re-crawl interval.
        self.process(&input, |store, kind| {
            store.tighten_schedule(&s.id, recrawl_interval(kind.name())?)
        })
    }

    fn fail(&mut self, due: &Due, now: i64, why: &dyn std::fmt::Display) -> Result<()> {
        self.stats.failed += 1;
        let retry = backoff(due.failures);
        warn!(id = %due.id, failures = due.failures + 1, retry_in_s = retry, "{why}");
        self.store.record_failure(&due.id, now + retry)
    }

    /// Write the state (and code, when fetched) to the blob store and point the contract at
    /// them, deleting blobs nothing references any more. Code seen for the first time is
    /// scanned for contract ids, which are enqueued.
    fn store_blobs(&mut self, id: &str, fetched: &Fetched) -> Result<()> {
        let (state_blob, _) = self.blobs.put(&fetched.state)?;
        let code = match &fetched.code {
            Some(c) => {
                let (blob, new) = self.blobs.put(&c.bytes)?;
                Some((c, blob, new))
            }
            None => None,
        };
        let orphans = self.store.record_blobs(
            id,
            &state_blob,
            code.as_ref()
                .map(|(c, blob, _)| (c.hash.as_str(), blob.as_str(), c.params.as_slice())),
        )?;
        for blob in orphans {
            debug!(%id, blob, "deleting unreferenced blob");
            self.blobs.delete(&blob)?;
        }
        if let Some((c, _, true)) = code {
            let found = links::scan(id, &c.bytes).discovered;
            if !found.is_empty() {
                info!(%id, ids = found.len(), "contract ids in new code");
                self.store.enqueue_unlinked(id, &found, Revive::OnLinks)?;
            }
        }
        Ok(())
    }

    /// `pure` is [`extract_pure`]'s result when it was run already (on another thread);
    /// `render` the website's latest render.
    fn extract(
        &mut self,
        input: &Input,
        kind: &Kind,
        pure: Option<Result<Raw>>,
        render: Option<&Render>,
    ) -> Result<Extracted> {
        let &Input {
            id,
            code_hash,
            state,
            params,
            ..
        } = input;
        let pure = pure.or_else(|| extract_pure(id, kind, code_hash, state, params, render));
        let mut ex = match kind {
            Kind::RiverPointer => {
                let hash = river::room_code_hash_from_pointer(state)?;
                if self.resolved.river_room.as_ref() != Some(&hash) {
                    info!(code_hash = %hash, "River room contract code hash");
                }
                self.resolved.river_room = Some(hash);
                // Every known owner's room under this (possibly new) code hash.
                let owners = self
                    .store
                    .river_owners()?
                    .iter()
                    .map(|o| key32(o))
                    .collect::<Result<Vec<_>>>()?;
                let rooms: Vec<Discovered> = self
                    .add_river_owners(&owners)?
                    .into_iter()
                    .map(|id| Discovered {
                        id,
                        candidate: false,
                    })
                    .collect();
                self.enqueue(id, &rooms)?;
                Extracted::default()
            }
            Kind::AtlasPointer => {
                let floor = match self.store.pointer_floor(id)? {
                    Some((version, hash)) => PointerFloor::at(version, hash)
                        .map_err(|e| anyhow::anyhow!("stored floor of {id}: {e}"))?,
                    None => PointerFloor::never_resolved(),
                };
                let r = atlas::resolve_index_pointer(state, floor)?;
                self.store.set_pointer_floor(id, r.version, &r.code_hash)?;
                let hash = bs58::encode(r.code_hash).into_string();
                info!(version = r.version, index = %r.index_id, "Atlas index");
                self.resolved.atlas_index = Some(hash);
                self.store.add_seed(&r.index_id)?;
                Extracted::default()
            }
            Kind::DeltaPointer => {
                let floor = match self.store.pointer_floor(id)? {
                    Some((version, hash)) => PointerFloor::at(version, hash)
                        .map_err(|e| anyhow::anyhow!("stored floor of {id}: {e}"))?,
                    None => PointerFloor::never_resolved(),
                };
                let r = delta::resolve_site_pointer(state, floor)?;
                self.store.set_pointer_floor(id, r.version, &r.code_hash)?;
                let hash = bs58::encode(r.code_hash).into_string();
                info!(version = r.version, code_hash = %hash, "Delta site contract code hash");
                self.resolved.delta_site = Some(hash);
                Extracted::default()
            }
            Kind::Freebird(fb) => {
                let (ex, authors) = match fb {
                    FreebirdKind::Feed(_) => {
                        // Records the author (from the parameters) or looks it up.
                        let author = self.freebird_author(id, params)?;
                        match pure {
                            Some(raw) => raw?.freebird()?,
                            None => freebird::extract_feed(id, &author, state)?,
                        }
                    }
                    _ => required(pure, kind)?.freebird()?,
                };
                self.learn_freebird_authors(&authors)?;
                ex
            }
            Kind::RiverRoom => {
                // Records the owner (from the parameters) or looks it up.
                let owner = self.river_owner(id, params)?;
                match pure {
                    Some(raw) => raw?.plain()?,
                    None => river::extract_room(&owner, id, state)?,
                }
            }
            Kind::AtlasIndex => {
                let current = self.resolved.atlas_index.as_deref() == Some(code_hash);
                let index = required(pure, kind)?.atlas_index()?;
                self.atlas_index(id, index, current)?
            }
            Kind::Calliope(CalliopeKind::Blob) => required(pure, kind)?.plain()?,
            Kind::Calliope(k) => {
                let mut ex = required(pure, kind)?.plain()?;
                let slug = calliope::require_slug(*k, id, params)?;
                if slug != calliope::REGISTRY {
                    // A board's NSFW flag lives in the registry: read its stored state.
                    let registry =
                        match self.store.stored(&calliope::board_id(calliope::REGISTRY))? {
                            Some(s) => Some(self.blobs.get(&s.state_blob)?),
                            None => None,
                        };
                    let nsfw = calliope::is_nsfw(&calliope::boards(registry.as_deref())?, &slug);
                    for d in &mut ex.docs {
                        d.nsfw = nsfw;
                    }
                }
                ex
            }
            Kind::Asocial
            | Kind::Pixie(_)
            | Kind::Radica(_)
            | Kind::DeltaSite
            | Kind::Website
            | Kind::Feed
            | Kind::Unknown
            | Kind::AppOwned { .. }
            | Kind::FreenamesRegistry => required(pure, kind)?.plain()?,
            Kind::FreenamesZone => {
                let mut ex = Extracted::default();
                for label in self.zone_labels(id)? {
                    let zone = freenames::extract_zone(state, &label)?;
                    for d in zone.discovered {
                        if links::is_contract_id(&d.id) {
                            push_discovered(&mut ex.discovered, d);
                        }
                    }
                    ex.aliases.extend(
                        zone.aliases
                            .into_iter()
                            .filter(|a| links::is_contract_id(&a.target)),
                    );
                }
                ex
            }
        };
        if let Some(render) = render {
            self.drop_covered_views(id, &mut ex, render)?;
        }
        // Every state is checked for being a media file. A contract that is nothing more
        // (no kind of its own, or an app's blob) is indexed as that file.
        if ex.media.is_none() {
            ex.media = crate::media::sniff(state);
        }
        if let Some(info) = &ex.media
            && matches!(
                kind,
                Kind::Unknown | Kind::AppOwned { .. } | Kind::Calliope(CalliopeKind::Blob)
            )
        {
            let link = match (kind, params) {
                (Kind::Calliope(_), Some(p)) => calliope::media_link(p),
                _ => format!("freenet:{id}"),
            };
            ex.docs = vec![crate::media::doc(id, info, link)];
        }
        for link in std::mem::take(&mut ex.name_links) {
            match self.resolve_name_link(&link)? {
                Some(target) if target != id => push_discovered(
                    &mut ex.discovered,
                    Discovered {
                        id: target,
                        candidate: false,
                    },
                ),
                Some(_) => {}
                None => debug!(%id, link, "name link not resolved"),
            }
        }
        // Links into Delta sites lead to the sites.
        let prefixes = std::mem::take(&mut ex.delta_sites);
        for site in self.delta_site_ids(&prefixes)? {
            if site != id {
                push_discovered(
                    &mut ex.discovered,
                    Discovered {
                        id: site,
                        candidate: false,
                    },
                );
            }
        }
        // River room links and invites in any doc's text lead to rooms.
        let owners: BTreeSet<[u8; 32]> = ex
            .docs
            .iter()
            .flat_map(|d| river::parse_invites(&format!("{}\n{}", d.title, d.text)))
            .collect();
        if !owners.is_empty() {
            let owners: Vec<[u8; 32]> = owners.into_iter().collect();
            for room in self.add_river_owners(&owners)? {
                if room != id {
                    push_discovered(
                        &mut ex.discovered,
                        Discovered {
                            id: room,
                            candidate: false,
                        },
                    );
                }
            }
        }
        Ok(ex)
    }

    /// A zone's labels: the registry names its owner holds, else the owner's persona hex.
    fn zone_labels(&mut self, zone_id: &str) -> Result<Vec<String>> {
        let owned = self.registry_names()?.unwrap_or_default();
        let persona = match self.store.zone_persona(zone_id)? {
            Some(p) => p,
            None => owned
                .iter()
                .map(|(_, o)| o)
                .find(|o| freenames::zone_id(o).is_ok_and(|z| z == zone_id))
                .cloned()
                .with_context(|| format!("owner persona of zone {zone_id} is unknown"))?,
        };
        let names: Vec<String> = owned
            .into_iter()
            .filter(|(_, o)| *o == persona)
            .map(|(n, _)| n)
            .collect();
        Ok(if names.is_empty() {
            vec![persona]
        } else {
            names
        })
    }

    /// `(name, owner)` from the registry's stored state; `None` if it hasn't been fetched
    /// or doesn't parse.
    fn registry_names(&mut self) -> Result<Option<Vec<(String, String)>>> {
        let Some((Some(blob), _)) = self.store.blobs_of(&REGISTRY_ID)? else {
            return Ok(None);
        };
        if let Some((cached, owned)) = &self.names.registry
            && *cached == blob
        {
            return Ok(Some(owned.clone()));
        }
        match freenames::extract_registry(&self.blobs.get(&blob)?) {
            Ok((_, owned)) => {
                self.names.registry = Some((blob, owned.clone()));
                Ok(Some(owned))
            }
            Err(e) => {
                warn!("stored FreeNames registry state does not parse: {e:#}");
                Ok(None)
            }
        }
    }

    /// Resolve `freenet:name[/sub]`: registry → owner → zone → record target. While the zone
    /// has not been fetched, the zone itself is returned, so following it gets there.
    fn resolve_name_link(&mut self, link: &str) -> Result<Option<String>> {
        let Some((first, sub)) = freenames::parse_name_link(link) else {
            return Ok(None);
        };
        // `parse_name_link` only lets 64-char firsts through when they are persona keys.
        let persona = if first.len() == 64 {
            first
        } else {
            let owned = self.registry_names()?.unwrap_or_default();
            match owned.into_iter().find(|(n, _)| *n == first) {
                Some((_, owner)) => owner,
                None => return Ok(None),
            }
        };
        let zone = freenames::zone_id(&persona)?;
        self.store.set_zone_persona(&zone, &persona)?;
        let Some((Some(blob), _)) = self.store.blobs_of(&zone)? else {
            return Ok(Some(zone));
        };
        if !self.names.zones.contains_key(&blob) {
            let records = match freenames::extract_zone(&self.blobs.get(&blob)?, "@") {
                Ok(ex) => ex.aliases,
                Err(e) => {
                    warn!(%zone, "stored FreeNames zone state does not parse: {e:#}");
                    return Ok(None);
                }
            };
            self.names.zones.insert(blob.clone(), records);
        }
        let want = if sub == "@" { sub } else { format!("@/{sub}") };
        Ok(self.names.zones[&blob]
            .iter()
            .find(|a| a.name == want && links::is_contract_id(&a.target))
            .map(|a| a.target.clone()))
    }

    /// Index the extracted docs (noindex ones are skipped) with the contract's aliases,
    /// re-index the targets whose aliases changed, and store the processed data.
    fn apply(&mut self, a: Applied, extracted: &Extracted) -> Result<()> {
        let versions = (
            self.versions.classify,
            (self.versions.extractor)(a.kind.name())?,
        );
        let (store, index, writer) = (&mut *self.store, self.index, &mut self.writer);
        // Accepted reports (DESIGN.md §14) blacklist docs or force their NSFW flag.
        let state = store.report_state(a.id)?;
        let reported;
        let all: &[Doc] = if state.is_empty() {
            &extracted.docs
        } else {
            reported = apply_reports(&extracted.docs, &state);
            &reported
        };
        let docs: Vec<&Doc> = all.iter().filter(|d| !d.noindex).collect();
        let keys: Vec<String> = docs.iter().map(|d| d.item_key.clone()).collect();
        let ids = store.assign_doc_ids(a.id, &keys)?;
        let previous: HashMap<String, (u64, String)> = store
            .docs_of(a.id)?
            .into_iter()
            .map(|r| (r.item_key, (r.doc_id, r.hash)))
            .collect();

        // Aliases of `target` once this fetch is recorded.
        let aliases_after = |store: &Store, target: &str| -> Result<Vec<String>> {
            let mut names = store.aliases_of(target, Some(a.id))?;
            names.extend(
                extracted
                    .aliases
                    .iter()
                    .filter(|x| x.target == target)
                    .map(|x| x.name.clone()),
            );
            names.sort();
            names.dedup();
            Ok(names)
        };
        let own_aliases = aliases_after(store, a.id)?;
        let own_aliases_changed = own_aliases != store.aliases_of(a.id, None)?;

        // A site's own code-host links are its site-links sources (other kinds have none).
        let source_before = store.best_source(a.id)?;
        let site_links = if *a.kind == Kind::Website {
            site_link_sources(a.id, &extracted.code_links)
        } else {
            Vec::new()
        };
        store.replace_sources(Method::SiteLinks, Some(a.id), &site_links)?;
        // Code-search confidence depends on which repos the site links to.
        let code_search = sources::code_search_sources_of(store, a.id, &extracted.code_links)?;
        store.replace_sources(Method::CodeSearch, Some(a.id), &code_search)?;
        let source = store.best_source(a.id)?;
        let source_changed = source != source_before;
        let source_terms = sources::source_terms(source.as_ref());

        let mut rows = Vec::with_capacity(docs.len());
        let mut current = HashSet::new();
        for (doc, doc_id) in docs.iter().zip(ids) {
            let hash = doc_hash(doc);
            if own_aliases_changed
                || source_changed
                || previous.get(&doc.item_key).map(|(_, h)| h) != Some(&hash)
            {
                let llm = store.llm_result(&hash)?;
                index.upsert(
                    writer,
                    doc_id,
                    a.id,
                    doc,
                    &own_aliases,
                    &source_terms,
                    llm.as_deref(),
                )?;
                self.stats.docs_indexed += 1;
            }
            current.insert(doc.item_key.as_str());
            rows.push(DocRow {
                doc_id,
                item_key: doc.item_key.clone(),
                kind: doc_kind_str(doc.kind).to_string(),
                hash,
                nsfw: doc.nsfw,
                preview: doc.preview.clone(),
                media: doc.media.map(|m| m.name().to_owned()),
            });
        }
        for (item_key, (doc_id, _)) in &previous {
            if !current.contains(item_key.as_str()) {
                index.delete(writer, *doc_id);
                self.stats.docs_removed += 1;
            }
        }

        let targets: BTreeSet<String> = store
            .alias_targets_of(a.id)?
            .into_iter()
            .chain(extracted.aliases.iter().map(|x| x.target.clone()))
            .filter(|t| t != a.id)
            .collect();
        let mut realias = Vec::new();
        for target in targets {
            let after = aliases_after(store, &target)?;
            if after != store.aliases_of(&target, None)? {
                realias.push((target, after));
            }
        }
        // Re-aliasing rewrites committed docs only: in batch mode, commit what is pending
        // (this contract's docs included; they are not among the targets).
        if self.batch && !realias.is_empty() {
            writer.commit()?;
        }
        for (target, after) in &realias {
            let n = index.set_aliases(writer, target, after)?;
            debug!(%target, aliases = ?after, docs = n, "re-indexed with new aliases");
        }
        if self.batch {
            self.pending = true;
        } else {
            writer.commit()?;
        }

        let title = docs
            .iter()
            .find(|d| d.item_key == "index.html")
            .or(docs.first())
            .map(|d| d.title.as_str());
        let reclassified = store.record_processed(&ProcessedOutcome {
            id: a.id,
            kind: a.kind.name(),
            state_hash: a.state_hash,
            now: a.now,
            docs: &rows,
            links: &extracted.discovered,
            title,
            aliases: &extracted.aliases,
            code_links: &extracted.code_links,
            names: &extracted.names,
            app_code: &extracted.app_code,
            app_reads: &extracted.app_reads,
            render_blob: a.render_blob,
            media: extracted.media.as_ref(),
            versions,
        })?;
        if reclassified > 0 {
            info!(
                id = a.id,
                reclassified, "unknown contracts now attributed to this app"
            );
        }
        if *a.kind == Kind::FreenamesRegistry {
            // Zone labels come from registry names: re-extract every zone.
            let n = store.redo_kind(classify::FREENAMES_ZONE, a.now)?;
            if n > 0 {
                info!(zones = n, "registry changed; zones due for re-extraction");
            }
        }
        Ok(())
    }
}

impl Crawler<'_> {
    /// The next content hash to judge and what the model is shown of it, with
    /// `stale` docs judged by an older [`LLM_VERSION`] after the unjudged ones.
    fn next_to_judge(
        &mut self,
        j: &mut Judging,
        stale: bool,
    ) -> Result<Option<(String, llm::DocText, Arc<llm::Contract>)>> {
        if j.paused() {
            return Ok(None);
        }
        // ponytail: spending is counted when a judgment ends, so the requests in flight
        // can overshoot the limit by up to `--llm-concurrency` judgments.
        if j.usd_per_hour > 0.0 {
            let now = unix_now();
            let free_at = self
                .store
                .llm_spend_below_at(now, SPEND_WINDOW, j.usd_per_hour)?;
            if free_at > now {
                info!(
                    spent_usd = self.store.llm_spent_since(now - SPEND_WINDOW)?,
                    limit_usd = j.usd_per_hour,
                    resume_in_s = free_at - now,
                    "LLM spend limit reached; judging waits"
                );
                j.over_budget_until =
                    Some(Instant::now() + Duration::from_secs((free_at - now) as u64));
                return Ok(None);
            }
        }
        loop {
            if j.queue.is_empty() {
                if j.ranked_at.is_none_or(|t| t.elapsed() >= LLM_RERANK) {
                    let n = self.store.set_llm_ranks()?;
                    debug!(contracts = n, "LLM queue ranked by PageRank");
                    j.ranked_at = Some(Instant::now());
                }
                if j.next_query.is_some_and(|t| Instant::now() < t) {
                    return Ok(None);
                }
                // The docs just processed are committed: let the reader see them.
                self.index.reload()?;
                let due =
                    self.store
                        .llm_due(unix_now(), LLM_VERSION, stale, LLM_BATCH + j.busy.len())?;
                j.queue = due
                    .into_iter()
                    .filter(|(h, _, _)| !j.busy.contains(h))
                    .collect();
                j.contracts.clear();
                if j.queue.is_empty() {
                    j.next_query = Some(Instant::now() + LLM_IDLE_CHECK);
                    return Ok(None);
                }
                j.rechecked = false;
            }
            let (hash, doc_id, contract_id) = j.queue.pop_front().expect("not empty");
            if j.busy.contains(&hash) {
                continue;
            }
            let skip = match self.index.doc_text(doc_id)? {
                None => "the doc is not in the text index",
                Some((_, Some(author))) if self.store.author_blocked(&author)? => {
                    "its author is blocked"
                }
                Some((text, _)) => {
                    if let Some(answer) = llm::trivial(&text) {
                        self.record_judgment(&hash, &answer)?;
                        debug!(%hash, "judged without the LLM: no text of its own");
                        continue;
                    }
                    j.busy.insert(hash.clone());
                    j.left = j.left.map(|n| n - 1);
                    let contract = match j.contracts.get(&contract_id) {
                        Some(c) => c.clone(),
                        None => {
                            let c = Arc::new(self.contract_snapshot(&contract_id)?);
                            j.contracts.insert(contract_id, c.clone());
                            c
                        }
                    };
                    return Ok(Some((hash, text, contract)));
                }
            };
            // Not sent; looked at again once the back-off is over.
            debug!(%hash, doc_id, "not judged: {skip}");
            self.store
                .record_llm_failure(&hash, LLM_VERSION, unix_now(), |_| DROPPED_RETRY)?;
        }
    }

    /// What the judge's tools may read of contract `id`: its indexed docs, and a website's
    /// files.
    fn contract_snapshot(&self, id: &str) -> Result<llm::Contract> {
        let mut pages = Vec::new();
        for row in self.store.docs_of(id)? {
            if let Some((t, _)) = self.index.doc_text(row.doc_id)? {
                let text = t.text.chars().take(llm::TOOL_TEXT).collect();
                pages.push((row.item_key, t.title, text));
            }
        }
        let mut files = Vec::new();
        if self.store.kind(id)?.as_deref() == Some(Kind::Website.name())
            && let Some(blob) = self.store.state_blob_of(id)?
        {
            match website::file_heads(&self.blobs.get(&blob)?, llm::TOOL_TEXT) {
                Ok(f) => files = f,
                Err(e) => warn!(%id, "website files for the LLM: {e:#}"),
            }
        }
        Ok(llm::Contract { pages, files })
    }

    /// Store `answer` for `hash` and merge it into its docs.
    fn record_judgment(&mut self, hash: &str, answer: &llm::Judgment) -> Result<()> {
        let json = serde_json::to_string(answer)?;
        self.store
            .record_llm(hash, LLM_VERSION, unix_now(), &json)?;
        for doc_id in self.store.docs_with_hash(hash)? {
            self.index.set_llm(&self.writer, doc_id, &json)?;
        }
        // ponytail: a commit per answer, so a later rewrite of the doc (aliases,
        // sources) reads it back; batch them if commits become the bottleneck.
        self.writer.commit()?;
        self.stats.judged += 1;
        Ok(())
    }

    /// Record the LLM's answer for `hash` and merge it into its docs, or back off.
    fn judged(&mut self, j: &mut Judging, hash: &str, result: Result<llm::Judgment>) -> Result<()> {
        j.busy.remove(hash);
        let now = unix_now();
        match result {
            Ok(answer) => {
                j.failed_in_row = 0;
                self.record_judgment(hash, &answer)?;
                info!(%hash, score = answer.score(), title = %answer.title, "LLM judged");
            }
            Err(e) => {
                self.stats.judge_failed += 1;
                let failures = self
                    .store
                    .record_llm_failure(hash, LLM_VERSION, now, backoff)?;
                warn!(%hash, failures, "LLM judgment failed: {e:#}");
                j.failed_in_row += 1;
                if j.failed_in_row >= LLM_FAILURES_TO_PAUSE {
                    tracing::error!(
                        failures = j.failed_in_row,
                        minutes = LLM_PAUSE.as_secs() / 60,
                        "LLM requests keep failing; judging paused"
                    );
                    j.failed_in_row = 0;
                    j.paused_until = Some(Instant::now() + LLM_PAUSE);
                }
            }
        }
        Ok(())
    }
}

/// `docs` with the report state of their contract applied: per item key (`None`: every
/// doc), `(blacklisted, forced_nsfw)`. A blacklisted doc is not indexed.
fn apply_reports(docs: &[Doc], state: &[(Option<String>, bool, bool)]) -> Vec<Doc> {
    docs.iter()
        .cloned()
        .map(|mut d| {
            for (item, blacklisted, nsfw) in state {
                if item.as_ref().is_none_or(|i| *i == d.item_key) {
                    d.noindex |= blacklisted;
                    d.nsfw |= nsfw;
                }
            }
            d
        })
        .collect()
}

/// An extractor giving two docs one item key is a bug: they would share a doc id.
fn unique_items(x: Extracted) -> Result<Extracted> {
    let mut seen = HashSet::new();
    if let Some(d) = x.docs.iter().find(|d| !seen.insert(d.item_key.as_str())) {
        bail!("two docs have item key {:?}", d.item_key);
    }
    Ok(x)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::{AppCode, DocKind};
    use crate::node::Code;
    use std::cell::RefCell;

    fn id(n: u8) -> String {
        freenet_stdlib::prelude::ContractInstanceId::new([n; 32]).encode()
    }

    const WASM: &[u8] = b"\0asm fake contract code";

    #[derive(Default)]
    struct FakeNode {
        /// `None`: not found. Missing entry: transport error.
        states: HashMap<String, Option<Vec<u8>>>,
        /// Code hash per contract; default `CODE`.
        code_hashes: HashMap<String, String>,
        params: HashMap<String, Vec<u8>>,
        /// Code bytes per contract; default `WASM`.
        codes: HashMap<String, Vec<u8>>,
        calls: RefCell<Vec<(String, bool)>>,
        hosted: Vec<String>,
        /// Node outage: this many GETs, node-cache queries and probes (counted together)
        /// fail with `NodeUnavailable`.
        down_for: std::cell::Cell<usize>,
        /// Calls that still succeed before the outage of `down_for` starts.
        up_for: std::cell::Cell<usize>,
        probes: std::cell::Cell<usize>,
        /// How long each GET takes; GETs in progress are counted in `pending`.
        get_delay: Duration,
        pending: std::cell::Cell<usize>,
        refreshes: std::cell::Cell<usize>,
    }

    impl FakeNode {
        fn down(&self) -> Result<()> {
            if self.up_for.get() > 0 {
                self.up_for.set(self.up_for.get() - 1);
                return Ok(());
            }
            let n = self.down_for.get();
            if n == 0 {
                return Ok(());
            }
            self.down_for.set(n - 1);
            Err(crate::node::NodeUnavailable {
                url: "ws://fake".into(),
                reason: "connection refused".into(),
            }
            .into())
        }
    }

    impl Fetcher for FakeNode {
        async fn get(&self, id: &str, with_code: bool) -> Result<Option<Fetched>> {
            self.down()?;
            self.calls.borrow_mut().push((id.to_string(), with_code));
            if !self.get_delay.is_zero() {
                self.pending.set(self.pending.get() + 1);
                tokio::time::sleep(self.get_delay).await;
                self.pending.set(self.pending.get() - 1);
            }
            match self.states.get(id) {
                None => bail!("connection reset"),
                Some(None) => Ok(None),
                Some(Some(state)) => Ok(Some(Fetched {
                    state: state.clone(),
                    code: with_code.then(|| Code {
                        hash: self
                            .code_hashes
                            .get(id)
                            .cloned()
                            .unwrap_or_else(|| "CODE".into()),
                        bytes: self.codes.get(id).cloned().unwrap_or_else(|| WASM.to_vec()),
                        params: self.params.get(id).cloned().unwrap_or_default(),
                    }),
                })),
            }
        }

        async fn hosted(&self) -> Result<Vec<String>> {
            self.down()?;
            // A real node's GETs in flight hold its connection slots: asking now deadlocks.
            assert_eq!(
                self.pending.get(),
                0,
                "node cache refreshed with GETs in flight"
            );
            self.refreshes.set(self.refreshes.get() + 1);
            Ok(self.hosted.clone())
        }

        async fn probe(&self) -> Result<()> {
            self.probes.set(self.probes.get() + 1);
            self.down()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn node_outage_pauses_without_failing_contracts() {
        let (a, b, missing) = (id(1), id(2), id(3));
        let mut e = env();
        let mut node = fake_node();
        for x in [&a, &b, &missing] {
            e.store.add_seed(x).unwrap();
        }
        node.states.insert(a.clone(), Some(Vec::new()));
        node.states.insert(b.clone(), Some(Vec::new()));
        // Down for the first pointer GET and two probes; the third probe gets through.
        node.down_for.set(3);
        let stats = e.crawl(&node).await;
        assert_eq!(node.probes.get(), 3);
        assert_eq!((stats.fetched, stats.failed), (2 + POINTER_GETS, 1));
        assert_eq!(e.store.status(&a).unwrap(), Some(Status::Ok));
        // A per-request error still backs off the contract.
        assert_eq!(e.store.status(&missing).unwrap(), Some(Status::Failed));

        // Down mid-crawl: the GETs that hit the outage are retried, nothing fails.
        e.store.reschedule_all(0).unwrap();
        node.states.insert(a.clone(), Some(b"v2".to_vec()));
        node.states.insert(missing.clone(), Some(Vec::new()));
        node.up_for.set(POINTER_GETS + 1);
        node.down_for.set(4);
        let stats = e.crawl(&node).await;
        assert_eq!(stats.failed, 0);
        for x in [&a, &b, &missing] {
            assert_eq!(e.store.status(x).unwrap(), Some(Status::Ok), "{x}");
        }
    }

    /// `state` of the `river.room-contract` record in River's `pointer-records.toml`.
    const RIVER_POINTER_STATE: &str = "000000111790925b248875123f8948d29a5abf472a17c143eec1f4f5db1f9dd28c1a0fda3402048679e8f97a0785bf74ee7f787593fa5f1035ceef48098057ea0b68399326bb47fa17187ad2444af3c5ced3a7eb9dcd615acafbde67f00b11f53165ad00";
    /// Atlas `pointer-records.toml` at the pinned commit.
    const ATLAS_POINTER_STATE: &str = "00000001ee6713f87a43f870f8c697f1749b4e367cb3dd2d5affb9d7a51cd27dce12647ba12555d602e821fb61fd06984ad31fe76d3bb794683937278450097fc5957f8ca7af237c8c3bc2223222810fb15bb5fe51c1cd74d3175e6ac67b9cd767b82c0e";
    /// The index id that record resolves to.
    const ATLAS_INDEX_ID: &str = "2fX8DTqY59Gi4DhUNUF5WuoKwk9vDQStM4ibaP5wqqCt";
    /// GETs every run makes before the frontier: the three pointers.
    const POINTER_GETS: usize = 3;

    /// A node serving River's, Atlas's and Delta's real pointer records. The Atlas index
    /// they name is not served (fetching it fails).
    fn fake_node() -> FakeNode {
        let mut node = FakeNode::default();
        for (id, hex_state) in [
            (river::ROOM_POINTER_ID, RIVER_POINTER_STATE),
            (atlas::INDEX_POINTER_ID, ATLAS_POINTER_STATE),
            (delta::SITE_POINTER_ID, delta::tests::POINTER_STATE_HEX),
        ] {
            node.states
                .insert(id.to_string(), Some(hex::decode(hex_state).unwrap()));
        }
        node
    }

    fn room_hash() -> String {
        river::room_code_hash_from_pointer(&hex::decode(RIVER_POINTER_STATE).unwrap()).unwrap()
    }

    fn delta_hash() -> String {
        delta::tests::current_hash()
    }

    fn opts() -> Options {
        Options {
            max_fetches: None,
            once: true,
            concurrency: 2,
            seeds: Seeds::default(),
            llm: None,
            llm_concurrency: 1,
            max_judgments: None,
            llm_usd_per_hour: 0.0,
        }
    }

    struct Env {
        store: Store,
        index: TextIndex,
        _dir: tempfile::TempDir,
        blobs: Blobs,
    }

    /// Blocks the contracts every run enqueues (Freebird's directories, the Atlas index), so
    /// tests not about them don't fetch them.
    fn env() -> Env {
        let e = bare_env();
        for id in freebird::directory_ids()
            .iter()
            .map(String::as_str)
            .chain([ATLAS_INDEX_ID])
        {
            e.store.block_contract(id, "test").unwrap();
        }
        e
    }

    fn bare_env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        Env {
            store: Store::open_in_memory().unwrap(),
            index: TextIndex::open_in_ram().unwrap(),
            blobs: Blobs::open(dir.path()).unwrap(),
            _dir: dir,
        }
    }

    fn crawl_opts(seeds: Seeds) -> Options {
        Options { seeds, ..opts() }
    }

    impl Env {
        async fn crawl(&mut self, node: &FakeNode) -> Stats {
            crawl(&mut self.store, &self.index, &self.blobs, node, &opts())
                .await
                .unwrap()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn node_cache_refresh_waits_for_fetches_in_flight() {
        let mut e = env();
        let mut node = fake_node();
        node.get_delay = Duration::from_secs(60);
        for n in 1..=100 {
            e.store.add_seed(&id(n)).unwrap();
            node.states.insert(id(n), Some(Vec::new()));
        }
        e.crawl(&node).await;
        assert!(node.refreshes.get() >= 2, "{}", node.refreshes.get());
    }

    #[tokio::test]
    async fn crawl_follows_links_and_skips_unchanged() {
        let (a, b, c) = (id(1), id(2), id(3));
        let mut e = env();
        e.store.add_seed(&a).unwrap();
        let mut node = fake_node();
        node.states
            .insert(a.clone(), Some(format!("see freenet:{b}").into_bytes()));
        node.states
            .insert(b.clone(), Some(format!("and freenet:{c}").into_bytes()));
        // c is missing: every GET of it fails. h is only known from the node cache.
        let h = id(4);
        node.hosted = vec![h.clone()];
        node.states.insert(h.clone(), Some(Vec::new()));

        let stats = e.crawl(&node).await;
        assert_eq!((stats.fetched, stats.failed), (3 + POINTER_GETS, 1));
        assert_eq!(e.store.status(&h).unwrap(), Some(Status::Ok));
        assert_eq!(e.store.edges_from(&a).unwrap(), vec![b.clone()]);
        assert_eq!(e.store.depth(&c).unwrap(), Some(2));
        assert_eq!(e.store.status(&c).unwrap(), Some(Status::Failed));
        // The first fetch of each contract asks for its code.
        assert!(node.calls.borrow().iter().all(|(_, with_code)| *with_code));

        // Everything due again: unchanged states are skipped, later fetches skip the code.
        e.store.reschedule_all(0).unwrap();
        node.calls.borrow_mut().clear();
        let stats = e.crawl(&node).await;
        assert_eq!((stats.fetched, stats.unchanged), (3 + POINTER_GETS, 3));
        let calls = node.calls.borrow();
        assert!(calls.iter().any(|(i, with_code)| *i == a && !with_code));
    }

    #[tokio::test]
    async fn accepted_reports_apply_when_processed() {
        let a = id(1);
        let mut e = env();
        e.store.add_seed(&a).unwrap();
        let extracted = Extracted {
            docs: vec![
                doc("ok.html", "tulips in the garden", false),
                doc("nsfw.html", "something adult", false),
                doc("bad.html", "something abusive", false),
            ],
            ..Default::default()
        };
        apply(&mut e, &a, Kind::Website, "S1", &extracted);
        assert_eq!(e.store.docs_of(&a).unwrap().len(), 3);
        let report = |id: &str, kind: &str, item: &str| crate::store::ReportRow {
            id: id.into(),
            kind: Some(kind.into()),
            target_contract: Some(a.clone()),
            target_item: Some(item.into()),
            status: "pending".into(),
            ..Default::default()
        };
        assert!(
            e.store
                .insert_report(&report("r1", "nsfw", "nsfw.html"))
                .unwrap()
        );
        assert!(
            !e.store
                .insert_report(&report("r1", "nsfw", "nsfw.html"))
                .unwrap()
        );
        e.store
            .insert_report(&report("r2", "csam", "bad.html"))
            .unwrap();
        e.store
            .insert_report(&report("r3", "csam", "ok.html"))
            .unwrap();
        // Pending reports change nothing; accepted ones make the contract due again.
        assert!(e.store.report_state(&a).unwrap().is_empty());
        assert!(e.store.decide_report("r1", true, "admin", 5).unwrap());
        assert!(e.store.decide_report("r2", true, "admin", 5).unwrap());
        assert!(e.store.decide_report("r3", false, "admin", 5).unwrap());
        assert!(!e.store.decide_report("nope", true, "admin", 5).unwrap());
        assert_eq!(e.store.reports(Some("accepted"), 10).unwrap().len(), 2);

        apply(&mut e, &a, Kind::Website, "S1", &extracted);
        let docs: Vec<(String, bool)> = e
            .store
            .docs_of(&a)
            .unwrap()
            .into_iter()
            .map(|d| (d.item_key, d.nsfw))
            .collect();
        assert_eq!(
            docs,
            [("ok.html".into(), false), ("nsfw.html".into(), true)]
        );
        assert!(e.index.query("abusive", 5).unwrap().is_empty());

        // A contract-level report covers every doc.
        let whole = crate::store::ReportRow {
            target_item: None,
            ..report("r4", "nsfw", "")
        };
        e.store.insert_report(&whole).unwrap();
        e.store.decide_report("r4", true, "admin", 6).unwrap();
        apply(&mut e, &a, Kind::Website, "S1", &extracted);
        assert!(e.store.docs_of(&a).unwrap().iter().all(|d| d.nsfw));
    }

    #[tokio::test]
    async fn judgments_are_merged_and_failures_back_off() {
        let a = id(1);
        let mut e = env();
        e.store.add_seed(&a).unwrap();
        let extracted = Extracted {
            docs: vec![
                doc(
                    "index.html",
                    "plant tulips in autumn, ten centimetres deep, a hand apart",
                    false,
                ),
                // No text of its own: answered without the model.
                doc("old.html", "", false),
            ],
            ..Default::default()
        };
        apply(&mut e, &a, Kind::Website, "S1", &extracted);
        let mut c = Crawler::new(&mut e.store, &e.index, &e.blobs).unwrap();
        let mut j = Judging::default();
        let (hash, text, contract) = c.next_to_judge(&mut j, false).unwrap().expect("a doc");
        assert!(text.text.contains("tulips"), "{text:?}");
        // The tools see the doc's contract: its docs.
        let keys: Vec<&str> = contract.pages.iter().map(|p| p.0.as_str()).collect();
        assert_eq!(keys, ["index.html", "old.html"]);
        assert!(j.busy.contains(&hash));
        let answer = llm::Judgment {
            title: "Tulips".into(),
            description: "Planting tulip bulbs.".into(),
            tags: vec!["gardening".into()],
            readable: true,
            substance: llm::Substance::Thin,
            copy: false,
            template: false,
            spam: false,
            complete: true,
            coherence: llm::Coherence::Good,
            hub: false,
            nsfw: false,
        };
        c.judged(&mut j, &hash, Ok(answer.clone())).unwrap();
        assert_eq!(c.stats.judged, 1);
        assert!(!j.busy.contains(&hash));
        let stored = c.store.llm_result(&hash).unwrap().unwrap();
        assert_eq!(llm::Judgment::parse(&stored), Some(answer));
        // Merged into the doc: its tags are searchable.
        let hits = c.index.query("gardening", 5).unwrap();
        assert_eq!(hits.len(), 1);
        // The empty doc is answered on the spot, without being sent.
        assert!(c.next_to_judge(&mut j, false).unwrap().is_none());
        assert_eq!(c.stats.judged, 2);
        assert!(j.busy.is_empty());
        assert!(
            c.store
                .llm_due(unix_now(), LLM_VERSION, true, 10)
                .unwrap()
                .is_empty()
        );

        // Failures back off per doc, and enough in a row pause judging.
        for n in 0..LLM_FAILURES_TO_PAUSE {
            assert!(!j.paused(), "after {n}");
            c.judged(&mut j, &hash, Err(anyhow::anyhow!("API down")))
                .unwrap();
        }
        assert!(j.paused());
        assert!(c.next_to_judge(&mut j, true).unwrap().is_none());
        assert_eq!(c.stats.judge_failed, LLM_FAILURES_TO_PAUSE as usize);
        // The answer stays while re-judgments fail.
        assert_eq!(c.store.llm_result(&hash).unwrap(), Some(stored));
    }

    #[tokio::test]
    async fn max_fetches_is_respected() {
        let mut e = env();
        let mut node = fake_node();
        for n in 1..=5 {
            e.store.add_seed(&id(n)).unwrap();
            node.states.insert(id(n), Some(Vec::new()));
        }
        let opts = Options {
            max_fetches: Some(3),
            once: false,
            concurrency: 2,
            seeds: Seeds::default(),
            llm: None,
            llm_concurrency: 1,
            max_judgments: None,
            llm_usd_per_hour: 0.0,
        };
        let stats = crawl(&mut e.store, &e.index, &e.blobs, &node, &opts)
            .await
            .unwrap();
        assert_eq!(stats.fetched, 3 + POINTER_GETS);
        assert_eq!(node.calls.borrow().len(), 3 + POINTER_GETS);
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
            nsfw: false,
            preview: None,
            media: None,
            reply_to: None,
            repost_of: None,
            attachments: Vec::new(),
        }
    }

    /// What [`Crawler::process`] does with an extraction, as after a fetch.
    fn apply(e: &mut Env, id: &str, kind: Kind, state_hash: &str, ex: &Extracted) -> Stats {
        let mut c = Crawler::new(&mut e.store, &e.index, &e.blobs).unwrap();
        let now = unix_now();
        c.store
            .enqueue_unlinked(id, &ex.discovered, Revive::OnLinks)
            .unwrap();
        c.store
            .record_ok(id, now, now + recrawl_interval(kind.name()).unwrap())
            .unwrap();
        c.apply(
            Applied {
                id,
                kind: &kind,
                state_hash,
                render_blob: None,
                now,
            },
            ex,
        )
        .unwrap();
        c.stats
    }

    #[tokio::test]
    async fn docs_are_indexed_and_candidates_dropped() {
        let (a, c) = (id(1), id(3));
        let mut e = env();
        e.store.add_seed(&a).unwrap();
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
        apply(&mut e, &a, Kind::Website, "S1", &extracted);
        let hits = e.index.query("clover", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].link, "freenet:X/index.html");
        let first_id = hits[0].doc_id;

        // Re-extracting the same doc keeps its id and does not re-index it.
        extracted.docs.push(doc("about.html", "more clover", false));
        let stats = apply(&mut e, &a, Kind::Website, "S2", &extracted);
        assert_eq!(stats.docs_indexed, 1);
        let hits = e.index.query("grows", 10).unwrap();
        assert_eq!(hits[0].doc_id, first_id);
        assert_eq!(e.index.query("clover", 10).unwrap().len(), 2);

        // A doc that disappears leaves the index.
        extracted.docs.remove(0);
        apply(&mut e, &a, Kind::Website, "S3", &extracted);
        assert!(e.index.query("grows", 10).unwrap().is_empty());

        // The candidate is not found and gets dropped.
        let mut node = fake_node();
        node.states.insert(c.clone(), None);
        let stats = e.crawl(&node).await;
        assert_eq!(stats.dropped, 1);
        assert_eq!(e.store.status(&c).unwrap(), Some(Status::Dropped));
    }

    #[tokio::test]
    async fn blobs_are_shared_and_deleted_when_unreferenced() {
        let (a, b) = (id(1), id(2));
        let mut e = env();
        let mut node = fake_node();
        for x in [&a, &b] {
            e.store.add_seed(x).unwrap();
            node.states.insert(x.clone(), Some(b"same state".to_vec()));
        }
        e.crawl(&node).await;
        let shared = blobs::hash(b"same state");
        let code = blobs::hash(WASM);
        for x in [&a, &b] {
            assert_eq!(
                e.store.blobs_of(x).unwrap(),
                Some((Some(shared.clone()), Some(code.clone())))
            );
        }
        // Two contracts, one state blob and one code blob.
        assert_eq!(e.blobs.stats().unwrap().count, 2 + POINTER_GETS as u64);
        assert_eq!(e.blobs.get(&code).unwrap(), WASM);

        // a changes: the shared old state stays, b still points at it.
        node.states.insert(a.clone(), Some(b"a v2".to_vec()));
        e.store.reschedule_all(0).unwrap();
        e.crawl(&node).await;
        assert!(e.blobs.exists(&shared).unwrap());
        assert_eq!(e.blobs.stats().unwrap().count, 3 + POINTER_GETS as u64);

        // a changes again: its v2 blob is referenced by nobody and goes.
        node.states.insert(a.clone(), Some(b"a v3".to_vec()));
        e.store.reschedule_all(0).unwrap();
        e.crawl(&node).await;
        assert!(!e.blobs.exists(&blobs::hash(b"a v2")).unwrap());
        assert_eq!(e.blobs.get(&blobs::hash(b"a v3")).unwrap(), b"a v3");
        // b changes too: nobody references the old shared state any more.
        node.states.insert(b.clone(), Some(b"b v2".to_vec()));
        e.store.reschedule_all(0).unwrap();
        e.crawl(&node).await;
        assert!(!e.blobs.exists(&shared).unwrap());
        assert!(e.blobs.exists(&code).unwrap());
        assert_eq!(e.blobs.stats().unwrap().count, 3 + POINTER_GETS as u64);
    }

    #[tokio::test]
    async fn state_blob_is_kept_when_extraction_fails() {
        let a = id(1);
        let mut e = env();
        e.store.add_seed(&a).unwrap();
        // Web container layout with a 3-byte archive that is not xz: the website extractor fails.
        let mut state = 0u64.to_be_bytes().to_vec();
        state.extend_from_slice(&3u64.to_be_bytes());
        state.extend_from_slice(b"abc");
        let mut node = fake_node();
        node.states.insert(a.clone(), Some(state.clone()));
        let stats = e.crawl(&node).await;
        assert_eq!(stats.failed, 1);
        assert_eq!(e.store.status(&a).unwrap(), Some(Status::Failed));
        let (state_blob, code_blob) = e.store.blobs_of(&a).unwrap().unwrap();
        assert_eq!(e.blobs.get(&state_blob.unwrap()).unwrap(), state);
        assert_eq!(e.blobs.get(&code_blob.unwrap()).unwrap(), WASM);
    }

    #[tokio::test]
    async fn new_code_is_scanned_for_ids() {
        let (a, b, linked) = (id(1), id(2), id(9));
        let mut e = env();
        let mut node = fake_node();
        for x in [&a, &b] {
            e.store.add_seed(x).unwrap();
            node.states.insert(x.clone(), Some(Vec::new()));
        }
        // Both share code that links to `linked`; it's enqueued (once) without edges.
        let wasm_with_link = format!("\0asm freenet:{linked}").into_bytes();
        let mut c = Crawler::new(&mut e.store, &e.index, &e.blobs).unwrap();
        let fetched = Fetched {
            state: Vec::new(),
            code: Some(Code {
                hash: "CODE".into(),
                bytes: wasm_with_link,
                params: Vec::new(),
            }),
        };
        c.store_blobs(&a, &fetched).unwrap();
        c.store_blobs(&b, &fetched).unwrap();
        assert_eq!(e.store.status(&linked).unwrap(), Some(Status::Pending));
        assert_eq!(e.store.depth(&linked).unwrap(), Some(1));
        assert!(e.store.edges_from(&a).unwrap().is_empty());
    }

    #[tokio::test]
    async fn unknown_contracts_are_reclassified_when_their_app_is_learned() {
        let (site, u) = (id(1), id(2));
        let mut e = env();
        e.store.add_seed(&u).unwrap();
        let mut node = fake_node();
        node.states
            .insert(u.clone(), Some(b"{\"post\": \"hello\"}".to_vec()));
        e.crawl(&node).await;
        assert_eq!(e.store.kind(&u).unwrap().as_deref(), Some("unknown"));
        assert!(e.store.due(unix_now(), 10).unwrap().is_empty());

        // The site's archive ships u's code.
        e.store.add_seed(&site).unwrap();
        let ex = Extracted {
            docs: vec![doc("index.html", "freefold", false)],
            app_code: vec![AppCode {
                code_hash: "CODE".into(),
                file: "shard.wasm".into(),
            }],
            ..Default::default()
        };
        apply(&mut e, &site, Kind::Website, "S", &ex);
        let due = e.store.due(unix_now(), 10).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(
            (due[0].id.as_str(), due[0].state_hash.as_deref()),
            (u.as_str(), None)
        );

        // Its state hasn't changed, but it is re-extracted as app-owned.
        let stats = e.crawl(&node).await;
        assert_eq!((stats.fetched, stats.unchanged), (1 + POINTER_GETS, 0));
        assert_eq!(e.store.kind(&u).unwrap().as_deref(), Some("app-owned"));
        assert_eq!(
            e.store.app_for_code("CODE").unwrap().unwrap().label,
            "title of index.html"
        );
    }

    /// A render written by the render service (DESIGN.md §13) is merged at the crawl's next
    /// check: its views become docs (one covered by the app's records is dropped), and the
    /// contract the app read is attributed to it.
    #[tokio::test]
    async fn renders_are_merged_and_their_reads_attributed() {
        use clover_render::{Render, View};
        let (site, u) = (id(1), id(2));
        let mut e = env();
        let mut node = fake_node();
        let page = b"<html><head><title>Shell</title></head><body></body></html>".to_vec();
        node.states.insert(
            site.clone(),
            Some(website::tests::container_bytes(&[("index.html", page)])),
        );
        node.states.insert(
            u.clone(),
            Some(b"{\"post\": \"hello wide world\"}".to_vec()),
        );
        for x in [&site, &u] {
            e.store.add_seed(x).unwrap();
        }
        e.crawl(&node).await;
        assert_eq!(e.store.kind(&site).unwrap().as_deref(), Some("website"));
        assert_eq!(e.store.kind(&u).unwrap().as_deref(), Some("unknown"));
        let due = e.store.due_renders(unix_now(), 10).unwrap();
        assert_eq!(
            due.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            [site.as_str()]
        );

        let view = |route: &str, text: &str| View {
            route: route.into(),
            text: text.into(),
            ..Default::default()
        };
        let render = Render {
            views: vec![
                view("", "Menu Home"),
                view("#/post", "Menu Home Hello world, wide"),
                view("#/about", "Menu about this app"),
            ],
            reads: vec![u.clone()],
            ..Default::default()
        };
        let (blob, _) = e.blobs.put(&serde_json::to_vec(&render).unwrap()).unwrap();
        let state_blob = due[0].state_blob.clone();
        let now = unix_now();
        assert_eq!(
            e.store
                .record_render(&site, &blob, &state_blob, now, now + 100)
                .unwrap(),
            None
        );
        assert!(e.store.due_renders(now, 10).unwrap().is_empty());
        assert_eq!(
            e.store.rendered_since_processed().unwrap(),
            std::slice::from_ref(&site)
        );

        e.crawl(&node).await;
        assert!(e.store.rendered_since_processed().unwrap().is_empty());
        let keys: Vec<String> = e
            .store
            .docs_of(&site)
            .unwrap()
            .into_iter()
            .map(|d| d.item_key)
            .collect();
        assert_eq!(keys, ["index.html", "render:#/about"]);
        assert_eq!(e.store.kind(&u).unwrap().as_deref(), Some("app-owned"));
        assert_eq!(e.store.app_for(&u, "CODE").unwrap().unwrap().site_id, site);

        // A second site reading it too makes the attribution ambiguous.
        let other = id(3);
        let ex = Extracted {
            app_reads: vec![u.clone()],
            ..Default::default()
        };
        e.store.add_seed(&other).unwrap();
        apply(&mut e, &other, Kind::Website, "O", &ex);
        assert_eq!(e.store.app_for(&u, "CODE").unwrap(), None);

        // A newer render replaces the old blob, which nothing references any more.
        let (newer, _) = e.blobs.put(b"{\"views\":[]}").unwrap();
        assert_eq!(
            e.store
                .record_render(&site, &newer, &state_blob, now, now)
                .unwrap(),
            Some(blob)
        );
        e.store.record_render_failure(&site, now + 50).unwrap();
        assert_eq!(e.store.render_blob_of(&site).unwrap(), Some(newer));
    }

    /// `(kind, classify version, extractor version)` recorded for `id`.
    /// The current classifier version.
    const C: u32 = classify::CLASSIFY_VERSION;

    fn versions_of(e: &Env, id: &str) -> (String, u32, u32) {
        let (_, kind, cv, ev) = e
            .store
            .processed_versions()
            .unwrap()
            .into_iter()
            .find(|(i, ..)| i == id)
            .unwrap();
        (kind, cv, ev)
    }

    /// The current versions with the `unknown` extractor bumped.
    const UNKNOWN_BUMPED: Versions = Versions {
        classify: classify::CLASSIFY_VERSION,
        extractor: |kind| {
            Ok(match kind {
                classify::UNKNOWN => classify::UNKNOWN_VERSION + 1,
                other => classify::extractor_version(other)?,
            })
        },
    };

    /// An unknown contract and an app-owned one, crawled at the current versions.
    /// A contract without a kind of its own whose state is an image is indexed as it.
    #[tokio::test]
    async fn unknown_image_is_a_media_doc() {
        let mut e = env();
        let mut node = fake_node();
        let img = id(7);
        e.store.add_seed(&img).unwrap();
        node.states
            .insert(img.clone(), Some(crate::media::tests::png(8, 4)));
        e.crawl(&node).await;
        let docs = e.store.docs_of(&img).unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].preview.as_deref(), Some(img.as_str()));
    }

    async fn unknown_and_app_owned(e: &mut Env, node: &mut FakeNode) -> (String, String) {
        let (site, u, a) = (id(1), id(2), id(3));
        let ex = Extracted {
            docs: vec![doc("index.html", "freefold", false)],
            app_code: vec![AppCode {
                code_hash: "APP".into(),
                file: "shard.wasm".into(),
            }],
            ..Default::default()
        };
        e.store.add_seed(&site).unwrap();
        apply(e, &site, Kind::Website, "S", &ex);
        for x in [&u, &a] {
            e.store.add_seed(x).unwrap();
        }
        node.states
            .insert(u.clone(), Some(b"{\"post\": \"hello\"}".to_vec()));
        node.states
            .insert(a.clone(), Some(b"{\"post\": \"world\"}".to_vec()));
        node.code_hashes.insert(a.clone(), "APP".into());
        e.crawl(node).await;
        assert_eq!(versions_of(e, &u), ("unknown".into(), C, 1));
        assert_eq!(versions_of(e, &a), ("app-owned".into(), C, 1));
        (u, a)
    }

    #[tokio::test]
    async fn outdated_extractor_is_redone_offline_at_crawl_start() {
        let mut e = env();
        let mut node = fake_node();
        let (u, a) = unknown_and_app_owned(&mut e, &mut node).await;

        // Nothing is due; only the unknown contract is re-done, from its stored state.
        node.calls.borrow_mut().clear();
        let stats = crawl_with(
            &mut e.store,
            &e.index,
            &e.blobs,
            &node,
            &opts(),
            UNKNOWN_BUMPED,
        )
        .await
        .unwrap();
        assert_eq!((stats.redone, stats.redo_failed), (1, 0));
        assert_eq!(versions_of(&e, &u), ("unknown".into(), C, 2));
        assert_eq!(versions_of(&e, &a), ("app-owned".into(), C, 1));
        let calls = node.calls.borrow().clone();
        assert!(
            calls.iter().all(|(i, _)| POINTERS.contains(&i.as_str())),
            "{calls:?}"
        );

        // Up to date now: nothing is re-done again.
        let stats = crawl_with(
            &mut e.store,
            &e.index,
            &e.blobs,
            &node,
            &opts(),
            UNKNOWN_BUMPED,
        )
        .await
        .unwrap();
        assert_eq!(stats.redone, 0);
    }

    #[tokio::test]
    async fn reprocess_redoes_only_outdated_contracts() {
        let mut e = env();
        let mut node = fake_node();
        let (u, a) = unknown_and_app_owned(&mut e, &mut node).await;
        let seeds = Seeds::default();
        let scope = crate::reprocess::Scope::Outdated;
        let run = |e: &mut Env, versions| {
            crate::reprocess::reprocess_with(
                &mut e.store,
                &e.index,
                &e.blobs,
                &seeds,
                scope,
                versions,
                true,
            )
            .unwrap()
        };
        // Up to date: only the pointers (always processed).
        assert_eq!(run(&mut e, Versions::CURRENT).processed, POINTER_GETS);
        assert_eq!(run(&mut e, UNKNOWN_BUMPED).processed, POINTER_GETS + 1);
        assert_eq!(versions_of(&e, &u), ("unknown".into(), C, 2));
        assert_eq!(versions_of(&e, &a), ("app-owned".into(), C, 1));
    }

    #[tokio::test]
    async fn unchanged_state_is_reextracted_when_outdated() {
        let mut e = env();
        let mut node = fake_node();
        let (u, _) = unknown_and_app_owned(&mut e, &mut node).await;
        let due = e.store.due_entry(&u).unwrap().unwrap();
        let mut c = Crawler::new(&mut e.store, &e.index, &e.blobs).unwrap();
        c.versions = UNKNOWN_BUMPED;
        let fetched = Fetched {
            state: b"{\"post\": \"hello\"}".to_vec(),
            code: None,
        };
        c.handle(due, Ok(Some(fetched))).unwrap();
        assert_eq!((c.stats.fetched, c.stats.unchanged), (1, 0));
        assert_eq!(versions_of(&e, &u), ("unknown".into(), C, 2));
    }

    #[tokio::test]
    async fn classify_version_bump_reclassifies_unknown_offline() {
        let mut e = env();
        let mut node = fake_node();
        let (u, a) = unknown_and_app_owned(&mut e, &mut node).await;
        // A classifier change that recognizes u's code (here: through the app map, written
        // without the re-fetch the app map's own trigger would schedule).
        e.store.add_app_code("CODE", &id(1)).unwrap();
        let bumped = Versions {
            classify: classify::CLASSIFY_VERSION + 1,
            ..Versions::CURRENT
        };
        node.calls.borrow_mut().clear();
        let stats = crawl_with(&mut e.store, &e.index, &e.blobs, &node, &opts(), bumped)
            .await
            .unwrap();
        // Every contract is re-classified (u and a; the site has no stored state).
        assert_eq!(stats.redone, 2);
        assert_eq!(versions_of(&e, &u), ("app-owned".into(), C + 1, 1));
        assert_eq!(versions_of(&e, &a), ("app-owned".into(), C + 1, 1));
        assert!(
            node.calls
                .borrow()
                .iter()
                .all(|(i, _)| POINTERS.contains(&i.as_str()))
        );
    }

    /// Dropped candidates found again in reprocessed content or code are due again; others
    /// stay on their weekly retry.
    #[tokio::test]
    async fn reprocess_reenqueues_ids_and_revives_dropped_candidates() {
        let (a, in_state, in_code, elsewhere) = (id(1), id(50), id(51), id(52));
        let mut e = env();
        let mut node = fake_node();
        e.store.add_seed(&a).unwrap();
        node.states.insert(
            a.clone(),
            Some(format!("literal {in_state} here").into_bytes()),
        );
        node.codes
            .insert(a.clone(), format!("\0asm {in_code}\0").into_bytes());
        node.code_hashes.insert(a.clone(), "ACODE".into());
        // Found as bare literals: candidates, which the node can't find.
        node.states.insert(in_state.clone(), None);
        node.states.insert(in_code.clone(), None);
        e.crawl(&node).await;
        // A dropped candidate nothing reprocessed names.
        e.store
            .enqueue_unlinked(
                &a,
                &[Discovered {
                    id: elsewhere.clone(),
                    candidate: true,
                }],
                Revive::OnLinks,
            )
            .unwrap();
        let week = unix_now() + DROPPED_RETRY;
        assert!(e.store.drop_candidate(&elsewhere, week).unwrap());
        for x in [&in_state, &in_code, &elsewhere] {
            assert_eq!(e.store.status(x).unwrap(), Some(Status::Dropped), "{x}");
        }

        let seeds = Seeds::default();
        let stats = crate::reprocess::reprocess(
            &mut e.store,
            &e.index,
            &e.blobs,
            &seeds,
            crate::reprocess::Scope::All,
        )
        .unwrap();
        assert_eq!(stats.dropped_revived, 2);
        assert_eq!(stats.ids_added, 0);
        assert!(stats.ids_seen >= 2);
        let due: Vec<String> = e
            .store
            .due(unix_now(), 100)
            .unwrap()
            .into_iter()
            .map(|d| d.id)
            .collect();
        for x in [&in_state, &in_code] {
            assert_eq!(e.store.status(x).unwrap(), Some(Status::Candidate), "{x}");
            assert!(due.contains(x), "{x} due");
        }
        assert_eq!(e.store.status(&elsewhere).unwrap(), Some(Status::Dropped));
        assert!(!due.contains(&elsewhere));
        assert!(
            e.store
                .due(week, 100)
                .unwrap()
                .iter()
                .any(|d| d.id == elsewhere)
        );

        // Still not found: back to the weekly retry.
        e.crawl(&node).await;
        assert_eq!(e.store.status(&in_state).unwrap(), Some(Status::Dropped));
        assert!(
            !e.store
                .due(unix_now(), 100)
                .unwrap()
                .iter()
                .any(|d| d.id == in_state)
        );
    }

    #[tokio::test]
    async fn aliases_are_searchable_with_their_target() {
        let (site, zone, late) = (id(1), id(2), id(3));
        let mut e = env();
        for x in [&site, &zone, &late] {
            e.store.add_seed(x).unwrap();
        }
        let site_ex = Extracted {
            docs: vec![doc("index.html", "a collaborative forum", false)],
            ..Default::default()
        };
        apply(&mut e, &site, Kind::Website, "S", &site_ex);
        assert!(e.index.query("picard", 10).unwrap().is_empty());

        // The zone names the already indexed site, and a not yet fetched one.
        let alias = |target: &str, name: &str| Alias {
            target: target.into(),
            name: name.into(),
        };
        let zone_ex = Extracted {
            aliases: vec![alias(&site, "picard"), alias(&late, "scobru/later")],
            ..Default::default()
        };
        apply(&mut e, &zone, Kind::FreenamesZone, "Z", &zone_ex);
        let hits = e.index.query("picard", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].link, "freenet:X/index.html");
        assert_eq!(hits[0].aliases, ["picard"]);
        // The site's own text is still indexed.
        assert_eq!(e.index.query("forum", 10).unwrap().len(), 1);

        // A target fetched after the zone gets its alias at indexing time.
        let late_ex = Extracted {
            docs: vec![doc("late.html", "something else", false)],
            ..Default::default()
        };
        apply(&mut e, &late, Kind::Website, "L", &late_ex);
        let hits = e.index.query("scobru", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].link, "freenet:X/late.html");

        // The record is removed: the alias leaves the index.
        let zone_ex = Extracted {
            aliases: vec![alias(&late, "scobru/later")],
            ..Default::default()
        };
        apply(&mut e, &zone, Kind::FreenamesZone, "Z2", &zone_ex);
        assert!(e.index.query("picard", 10).unwrap().is_empty());
        assert_eq!(e.index.query("forum", 10).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn freenames_registry_zones_and_name_links() {
        const PERSONA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let registry = freenames_registry_id().to_string();
        let zone = freenames::zone_id(PERSONA).unwrap();
        let target = id(7);
        let mut e = env();
        e.store.add_seed(&registry).unwrap();
        let mut node = fake_node();
        let reg_state = serde_json::json!({
            "claims": { "picard": { PERSONA: { "nonce": 0 } } },
            "pins": { "map": {} },
        });
        let rec = serde_json::json!({ "target": target });
        let zone_state =
            serde_json::json!({ "records": { "@": rec, "junk": { "target": "short" } } });
        node.states
            .insert(registry.clone(), Some(reg_state.to_string().into_bytes()));
        node.states
            .insert(zone.clone(), Some(zone_state.to_string().into_bytes()));
        node.states.insert(target.clone(), Some(Vec::new()));
        node.code_hashes
            .insert(registry.clone(), classify::REGISTRY_CODE_HASH.clone());
        node.code_hashes
            .insert(zone.clone(), classify::ZONE_CODE_HASH.clone());
        e.crawl(&node).await;

        assert_eq!(e.store.status(&zone).unwrap(), Some(Status::Ok));
        assert_eq!(e.store.edges_from(&zone).unwrap(), vec![target.clone()]);
        assert_eq!(e.store.aliases_of(&target, None).unwrap(), ["picard"]);

        let mut c = Crawler::new(&mut e.store, &e.index, &e.blobs).unwrap();
        assert_eq!(
            c.resolve_name_link("freenet:picard").unwrap(),
            Some(target.clone())
        );
        assert_eq!(
            c.resolve_name_link("fn:picard/@").unwrap(),
            Some(target.clone())
        );
        assert_eq!(c.resolve_name_link("freenet:picard/missing").unwrap(), None);
        assert_eq!(c.resolve_name_link("freenet:nobody").unwrap(), None);
        assert_eq!(
            c.resolve_name_link(&format!("fn:{PERSONA}")).unwrap(),
            Some(target.clone())
        );
        // An unfetched zone resolves to the zone itself.
        let other = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        assert_eq!(
            c.resolve_name_link(&format!("fn:{other}/x")).unwrap(),
            Some(freenames::zone_id(other).unwrap())
        );
    }

    fn freebird_hash(kind: FreebirdKind) -> String {
        freebird::code_hashes()
            .into_iter()
            .find(|(k, _)| *k == kind)
            .unwrap()
            .1
    }

    #[tokio::test]
    async fn freebird_directory_feeds_and_authors() {
        use freebird::Generation::{Current, Live};
        use freebird::tests::{feed_params, feed_state, vk};
        let mut e = bare_env();
        let mut node = fake_node();
        // The live directory fixture lists authors 11, 12 and 13.
        let dir = freebird::directory_ids()[1].clone();
        node.states.insert(
            dir.clone(),
            Some(
                include_bytes!("../../clover-extract/vendor/freebird/directory_legacy.cbor")
                    .to_vec(),
            ),
        );
        node.code_hashes
            .insert(dir.clone(), freebird_hash(FreebirdKind::Directory(Live)));
        let feed = freebird::feed_ids(&vk(11))[1].clone();
        node.states.insert(
            feed.clone(),
            Some(feed_state(Live, 11, &["clover meadows in spring"])),
        );
        node.code_hashes
            .insert(feed.clone(), freebird_hash(FreebirdKind::Feed(Live)));
        node.params.insert(feed.clone(), feed_params(&vk(11)));
        // A feed reached with unusable params and no known author fails loudly.
        let stray = id(40);
        e.store.add_seed(&stray).unwrap();
        node.states
            .insert(stray.clone(), Some(feed_state(Current, 14, &["x"])));
        node.code_hashes
            .insert(stray.clone(), freebird_hash(FreebirdKind::Feed(Current)));
        e.crawl(&node).await;

        assert_eq!(
            e.store.kind(&dir).unwrap().as_deref(),
            Some("freebird-directory")
        );
        assert_eq!(
            e.store.kind(&feed).unwrap().as_deref(),
            Some("freebird-feed")
        );
        assert_eq!(e.index.query("meadows", 10).unwrap().len(), 1);
        assert_eq!(e.store.status(&stray).unwrap(), Some(Status::Failed));
        // Every listed author's feeds and inboxes are enqueued with their author known.
        for author in [11, 12, 13] {
            for id in freebird::feed_ids(&vk(author))
                .into_iter()
                .chain(freebird::inbox_ids(&vk(author)))
            {
                assert!(e.store.status(&id).unwrap().is_some(), "{id}");
                assert_eq!(
                    e.store.freebird_author(&id).unwrap(),
                    Some(hex::encode(vk(author)))
                );
            }
        }

        // A later fetch comes without params: the author comes from the map.
        node.states.insert(
            feed.clone(),
            Some(feed_state(
                Live,
                11,
                &["clover meadows in spring", "second peep, clover again"],
            )),
        );
        e.store.reschedule_all(0).unwrap();
        e.crawl(&node).await;
        assert!(
            node.calls
                .borrow()
                .iter()
                .any(|(i, code)| *i == feed && !code)
        );
        assert_eq!(e.index.query("second", 10).unwrap().len(), 1);

        let mut c = Crawler::new(&mut e.store, &e.index, &e.blobs).unwrap();
        assert!(c.freebird_author(&id(41), None).is_err());
    }

    fn room_params(owner: &[u8; 32]) -> Vec<u8> {
        let mut out = Vec::new();
        ciborium::into_writer(
            &river_core::room_state::ChatRoomParametersV1 {
                owner: ed25519_dalek::VerifyingKey::from_bytes(owner).unwrap(),
            },
            &mut out,
        )
        .unwrap();
        out
    }

    #[tokio::test]
    async fn river_rooms_from_seeds_and_invites() {
        use ed25519_dalek::SigningKey;
        use river_core::room_state::privacy::{PrivacyMode, RoomDisplayMetadata};
        let (owner, other) = (
            SigningKey::from_bytes(&[5; 32]),
            SigningKey::from_bytes(&[6; 32]),
        );
        let (owner_vk, other_vk) = (
            owner.verifying_key().to_bytes(),
            other.verifying_key().to_bytes(),
        );
        let hash = room_hash();
        let room = river::room_id(&owner_vk, &hash).unwrap();
        let room2 = river::room_id(&other_vk, &hash).unwrap();
        let other_b58 = bs58::encode(other_vk).into_string();
        let public = |name: &str, desc: String| {
            river::tests::room_state(
                &owner,
                PrivacyMode::Public,
                RoomDisplayMetadata::public(name.into(), Some(desc)),
            )
        };
        let desc = format!(
            "Sister room: https://freenet.org/open#{}/?room={other_b58}",
            river::RIVER_WEB_APP
        );

        let mut e = env();
        let mut node = fake_node();
        node.states
            .insert(room.clone(), Some(public("Clover Room", desc.clone())));
        node.code_hashes.insert(room.clone(), hash.clone());
        node.params.insert(room.clone(), room_params(&owner_vk));
        let seeds = Seeds {
            river_owners: vec![bs58::encode(owner_vk).into_string()],
            ..Seeds::default()
        };
        crawl(
            &mut e.store,
            &e.index,
            &e.blobs,
            &node,
            &crawl_opts(seeds.clone()),
        )
        .await
        .unwrap();

        assert_eq!(e.store.kind(&room).unwrap().as_deref(), Some("river-room"));
        let hits = e.index.query("clover", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].link, river::room_link(&owner_vk));
        // Messages and nicknames stay in the raw blob only.
        assert!(e.index.query("zebra", 10).unwrap().is_empty());
        assert!(e.index.query("quokka", 10).unwrap().is_empty());
        // The invite in the description leads to the other room.
        assert!(e.store.edges_from(&room).unwrap().contains(&room2));
        assert_eq!(e.store.status(&room2).unwrap(), Some(Status::Failed));
        assert_eq!(e.store.river_room_owner(&room2).unwrap(), Some(other_b58));

        // A later fetch has no params: the owner comes from river_rooms.
        node.states.insert(
            room.clone(),
            Some(public("Clover Room", "renamed meadow".into())),
        );
        e.store.reschedule_all(0).unwrap();
        crawl(&mut e.store, &e.index, &e.blobs, &node, &crawl_opts(seeds))
            .await
            .unwrap();
        assert_eq!(e.index.query("meadow", 10).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn atlas_pointer_floor_and_index_wiring() {
        let mut e = env();
        let node = fake_node();
        e.crawl(&node).await;
        let floor = e
            .store
            .pointer_floor(atlas::INDEX_POINTER_ID)
            .unwrap()
            .unwrap();
        assert_eq!(floor.0, 1);
        assert_eq!(hex::encode(floor.1), &ATLAS_POINTER_STATE[8..72]);
        // The index the pointer names is enqueued as a seed.
        assert!(e.store.status(ATLAS_INDEX_ID).unwrap().is_some());

        // What the index leads to (a real index is signed by Atlas's root key, so the
        // decoded form is built by hand here).
        let (site, container) = (id(1), id(2));
        e.store.add_seed(&site).unwrap();
        let site_ex = Extracted {
            docs: vec![doc("index.html", "a site atlas lists", false)],
            ..Default::default()
        };
        apply(&mut e, &site, Kind::Website, "S", &site_ex);
        let owner = crate::extract::freebird::tests::vk(9);
        let owner_b58 = bs58::encode(owner).into_string();
        let index = atlas::AtlasIndex {
            extracted: Extracted {
                discovered: vec![Discovered {
                    id: site.clone(),
                    candidate: false,
                }],
                ..Default::default()
            },
            sources: vec![atlas::AtlasSource {
                contract_id: site.clone(),
                repo_url: "https://github.com/atlasowner/thing".into(),
            }],
            app_resources: vec![atlas::AppResource {
                app: "delta".into(),
                resource: "r".into(),
                path: String::new(),
                container_id: Some(container.clone()),
                suffix: None,
            }],
            rooms: vec![atlas::RiverRoom {
                owner_vk: owner_b58.clone(),
            }],
            delta_sites: vec!["CRAJo2T4Hr".into()],
        };
        let mut c = Crawler::new(&mut e.store, &e.index, &e.blobs).unwrap();
        c.resolved.river_room = Some(room_hash());
        c.resolved.delta_site = Some(delta_hash());
        // A retired generation leads to the same contracts but gives no sources.
        let ex = c.atlas_index("I", index.clone(), false).unwrap();
        let room = river::room_id(&owner, &room_hash()).unwrap();
        let delta_site = delta::site_id("CRAJo2T4Hr", &delta_hash()).unwrap();
        let ids: Vec<&str> = ex.discovered.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                site.as_str(),
                container.as_str(),
                room.as_str(),
                delta_site.as_str()
            ]
        );
        assert!(c.store.best_source(&site).unwrap().is_none());
        c.atlas_index("I", index, true).unwrap();
        c.writer.commit().unwrap();
        let best = c.store.best_source(&site).unwrap().unwrap();
        assert_eq!(
            (best.method, best.confidence),
            (Method::Atlas, Confidence::Medium)
        );
        assert_eq!(c.store.river_room_owner(&room).unwrap(), Some(owner_b58));
        assert_eq!(e.index.query("atlasowner", 10).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn delta_pointer_never_found_falls_back_and_forged_is_fatal() {
        // Never found: the pinned site code hash is used and the run goes on.
        let mut e = env();
        let mut node = fake_node();
        node.states.remove(delta::SITE_POINTER_ID);
        e.crawl(&node).await;
        assert_eq!(
            e.store.status(delta::SITE_POINTER_ID).unwrap(),
            Some(Status::Failed)
        );
        // Found but forged: fatal, now and once its state is stored.
        let mut bad = hex::decode(delta::tests::POINTER_STATE_HEX).unwrap();
        bad[10] ^= 1;
        let mut e = env();
        for _ in 0..2 {
            node.states
                .insert(delta::SITE_POINTER_ID.to_string(), Some(bad.clone()));
            let err = crawl(&mut e.store, &e.index, &e.blobs, &node, &opts())
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Delta site pointer"), "{err:#}");
        }
        // Resolved: the floor is persisted.
        let mut e = env();
        e.crawl(&fake_node()).await;
        let floor = e
            .store
            .pointer_floor(delta::SITE_POINTER_ID)
            .unwrap()
            .unwrap();
        assert_eq!(floor.0, 1);
        assert_eq!(hex::encode(floor.1), delta::KNOWN_SITE_CODE_HASHES[0]);
    }

    #[tokio::test]
    async fn atlas_pointer_rollback_is_fatal() {
        let mut e = env();
        let node = fake_node();
        let hash: [u8; 32] = hex::decode(&ATLAS_POINTER_STATE[8..72])
            .unwrap()
            .try_into()
            .unwrap();
        e.store
            .set_pointer_floor(atlas::INDEX_POINTER_ID, 2, &hash)
            .unwrap();
        let err = crawl(&mut e.store, &e.index, &e.blobs, &node, &opts())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Atlas index pointer"), "{err:#}");
        assert_eq!(
            e.store.status(atlas::INDEX_POINTER_ID).unwrap(),
            Some(Status::Failed)
        );
    }

    #[tokio::test]
    async fn site_links_and_known_sources_are_searchable() {
        let site = id(1);
        let mut e = env();
        e.store.add_seed(&site).unwrap();
        let ex = Extracted {
            docs: vec![doc("index.html", "a forum", false)],
            code_links: vec!["https://github.com/linkowner/forum".into()],
            ..Default::default()
        };
        apply(&mut e, &site, Kind::Website, "S", &ex);
        let best = e.store.best_source(&site).unwrap().unwrap();
        assert_eq!(
            (best.method, best.confidence),
            (Method::SiteLinks, Confidence::High)
        );
        let hits = e.index.query("linkowner", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source, ["linkowner/forum", "linkowner"]);

        // A known source outranks it; the index follows at the start of the next run.
        let seeds = Seeds {
            sources: vec![(site.clone(), "https://github.com/knownowner/forum".into())],
            ..Seeds::default()
        };
        crawl(
            &mut e.store,
            &e.index,
            &e.blobs,
            &fake_node(),
            &crawl_opts(seeds),
        )
        .await
        .unwrap();
        assert_eq!(
            e.store.best_source(&site).unwrap().unwrap().method,
            Method::Known
        );
        assert_eq!(e.index.query("knownowner", 10).unwrap().len(), 1);
        assert!(e.index.query("linkowner", 10).unwrap().is_empty());
        // Two repos linked: both low.
        let ex = Extracted {
            code_links: vec![
                "https://github.com/a/one".into(),
                "https://github.com/b/two".into(),
            ],
            ..ex
        };
        apply(&mut e, &site, Kind::Website, "S2", &ex);
        let low: Vec<_> = e
            .store
            .sources(Some(&site))
            .unwrap()
            .into_iter()
            .filter(|s| s.method == Method::SiteLinks)
            .map(|s| s.confidence)
            .collect();
        assert_eq!(low, [Confidence::Low, Confidence::Low]);
    }

    /// Searches whose results are compared across reprocessing: `(doc id, title, link,
    /// aliases, source)` sorted by doc id (scores differ: the crawl's index still counts
    /// replaced copies until a merge).
    type SearchHit = (u64, String, String, Vec<String>, Vec<String>);

    fn search_snapshot(index: &TextIndex) -> Vec<(String, Vec<SearchHit>)> {
        [
            "clover",
            "meadow",
            "picard",
            "searchowner",
            "knownowner",
            "spring",
            "room",
        ]
        .iter()
        .map(|q| {
            let mut hits: Vec<_> = index
                .query(q, 100)
                .unwrap()
                .into_iter()
                .map(|h| (h.doc_id, h.title, h.link, h.aliases, h.source))
                .collect();
            hits.sort();
            (q.to_string(), hits)
        })
        .collect()
    }

    /// A crawl over websites (one shipping an app's code), an app-owned contract, a
    /// FreeNames registry and zone, a Freebird directory and feed and a River room;
    /// then the processed directory is deleted and rebuilt from the crawl data alone.
    #[tokio::test]
    async fn reprocess_rebuilds_what_the_crawl_derived() {
        use crate::extract::freebird::Generation::Live;
        use crate::extract::freebird::tests::{feed_params, feed_state, vk};
        use crate::extract::website::tests::container_bytes;
        use ed25519_dalek::SigningKey;
        use river_core::room_state::privacy::{PrivacyMode, RoomDisplayMetadata};

        const PERSONA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let (site, other_site, app) = (id(1), id(2), id(3));
        let app_wasm = b"\0asm freefold shard".to_vec();
        let app_hash = website::wasm_code_hash(&app_wasm).unwrap();
        let mut node = fake_node();
        // Delta: the site links to a Delta site through Delta's container.
        let delta_owner = SigningKey::from_bytes(&[7; 32]);
        let delta_prefix = delta::tests::prefix_of(&delta_owner);
        let (delta_site, delta_state) = delta::tests::site_fixture(
            &delta_owner,
            &[(1, "Clover Notes", "A *clover* meadow diary.")],
        );
        node.states.insert(delta_site.clone(), Some(delta_state));
        node.code_hashes.insert(delta_site.clone(), delta_hash());
        let page = |title: &str, body: String| {
            format!("<html><head><title>{title}</title></head><body>{body}</body></html>")
                .into_bytes()
        };
        node.states.insert(
            site.clone(),
            Some(container_bytes(&[
                (
                    "index.html",
                    page(
                        "Freefold",
                        format!(
                            "clover meadow forum <a href='freenet:{other_site}'>x</a>
                             <a href='https://github.com/siteowner/freefold'>code</a>
                             <a href='/v1/contract/web/{}/#{delta_prefix}/1'>notes</a>",
                            delta::CONTAINER_ID
                        ),
                    ),
                ),
                ("shard.wasm", app_wasm),
            ])),
        );
        node.states.insert(
            other_site.clone(),
            Some(container_bytes(&[(
                "index.html",
                page("Other", "a clover patch named elsewhere".into()),
            )])),
        );
        node.states.insert(
            app.clone(),
            Some(br#"{"posts": [{"title": "clover thread", "body": "spring meadow"}]}"#.to_vec()),
        );
        node.code_hashes.insert(app.clone(), app_hash);

        // FreeNames: `picard` names other_site.
        let registry = freenames_registry_id().to_string();
        let zone = freenames::zone_id(PERSONA).unwrap();
        let reg_state = serde_json::json!({
            "claims": { "picard": { PERSONA: { "nonce": 0 } } },
            "pins": { "map": {} },
        });
        let zone_state = serde_json::json!({ "records": { "@": { "target": other_site } } });
        node.states
            .insert(registry.clone(), Some(reg_state.to_string().into_bytes()));
        node.states
            .insert(zone.clone(), Some(zone_state.to_string().into_bytes()));
        node.code_hashes
            .insert(registry.clone(), classify::REGISTRY_CODE_HASH.clone());
        node.code_hashes
            .insert(zone.clone(), classify::ZONE_CODE_HASH.clone());

        // Freebird: the live directory lists author 11, whose feed has a peep.
        let dir = freebird::directory_ids()[1].clone();
        node.states.insert(
            dir.clone(),
            Some(
                include_bytes!("../../clover-extract/vendor/freebird/directory_legacy.cbor")
                    .to_vec(),
            ),
        );
        node.code_hashes
            .insert(dir.clone(), freebird_hash(FreebirdKind::Directory(Live)));
        let feed = freebird::feed_ids(&vk(11))[1].clone();
        node.states.insert(
            feed.clone(),
            Some(feed_state(Live, 11, &["clover meadows in spring"])),
        );
        node.code_hashes
            .insert(feed.clone(), freebird_hash(FreebirdKind::Feed(Live)));
        node.params.insert(feed.clone(), feed_params(&vk(11)));

        // River: a public room of a seeded owner.
        let owner = SigningKey::from_bytes(&[5; 32]);
        let owner_vk = owner.verifying_key().to_bytes();
        let room = river::room_id(&owner_vk, &room_hash()).unwrap();
        node.states.insert(
            room.clone(),
            Some(river::tests::room_state(
                &owner,
                PrivacyMode::Public,
                RoomDisplayMetadata::public("Clover Room".into(), Some("a meadow".into())),
            )),
        );
        node.code_hashes.insert(room.clone(), room_hash());
        node.params.insert(room.clone(), room_params(&owner_vk));

        let seeds = Seeds {
            contracts: vec![app.clone(), site.clone(), registry.clone()],
            river_owners: vec![bs58::encode(owner_vk).into_string()],
            sources: vec![(
                other_site.clone(),
                "https://github.com/knownowner/other".into(),
            )],
            ..Seeds::default()
        };

        let dir_ = tempfile::tempdir().unwrap();
        let crawl_db = dir_.path().join("crawl").join("crawl.sqlite");
        let processed = dir_.path().join("processed");
        let open = || {
            (
                Store::open(&crawl_db, &processed.join("processed.sqlite")).unwrap(),
                TextIndex::open(&processed.join("index")).unwrap(),
            )
        };
        let blobs = Blobs::open(&dir_.path().join("crawl").join("blobs")).unwrap();
        let (mut store, index) = open();
        store.block_contract(ATLAS_INDEX_ID, "test").unwrap();
        // A cached code search for the site (original data, like the blobs).
        store
            .record_code_search(
                &site,
                0,
                r#"{"total_count":1,"incomplete_results":false,"repos":["https://github.com/searchowner/freefold"]}"#,
            )
            .unwrap();
        crawl(
            &mut store,
            &index,
            &blobs,
            &node,
            &crawl_opts(seeds.clone()),
        )
        .await
        .unwrap();

        // What the crawl derived.
        assert_eq!(store.kind(&app).unwrap().as_deref(), Some("app-owned"));
        assert_eq!(
            store.kind(&zone).unwrap().as_deref(),
            Some("freenames-zone")
        );
        assert_eq!(store.kind(&feed).unwrap().as_deref(), Some("freebird-feed"));
        assert_eq!(store.kind(&room).unwrap().as_deref(), Some("river-room"));
        assert_eq!(
            store.kind(&delta_site).unwrap().as_deref(),
            Some("delta-site")
        );
        assert!(store.edges_from(&site).unwrap().contains(&delta_site));
        assert_eq!(index.query("diary", 10).unwrap().len(), 1);
        assert_eq!(store.aliases_of(&other_site, None).unwrap(), ["picard"]);
        assert!(store.best_source(&site).unwrap().is_some());
        let before = store.snapshot_processed().unwrap();
        let hits_before = search_snapshot(&index);
        assert!(hits_before.iter().all(|(_, hits)| !hits.is_empty()));
        drop((store, index));

        // Delete the processed data and rebuild it offline: the node is not asked again.
        std::fs::remove_dir_all(&processed).unwrap();
        let calls = node.calls.borrow().len();
        let (mut store, index) = open();
        let stats = crate::reprocess::reprocess(
            &mut store,
            &index,
            &blobs,
            &seeds,
            crate::reprocess::Scope::All,
        )
        .unwrap();
        assert_eq!(node.calls.borrow().len(), calls);
        assert!(stats.processed > 0 && stats.docs_indexed > 0);
        assert_eq!(store.snapshot_processed().unwrap(), before);
        assert_eq!(search_snapshot(&index), hits_before);
        let parallel_doc_ids = store.doc_id_registry().unwrap();
        drop((store, index));

        // The same, one contract at a time: the parallel run gives the sequential result.
        std::fs::remove_dir_all(&processed).unwrap();
        let (mut store, index) = open();
        crate::reprocess::reprocess_with(
            &mut store,
            &index,
            &blobs,
            &seeds,
            crate::reprocess::Scope::All,
            Versions::CURRENT,
            false,
        )
        .unwrap();
        assert_eq!(store.snapshot_processed().unwrap(), before);
        assert_eq!(search_snapshot(&index), hits_before);
        assert_eq!(store.doc_id_registry().unwrap(), parallel_doc_ids);
    }

    /// Every kind has a recrawl interval and an extractor version.
    #[test]
    fn every_kind_is_known_everywhere() {
        for k in classify::KIND_NAMES {
            recrawl_interval(k).unwrap();
            classify::extractor_version(k).unwrap();
        }
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff(0), BACKOFF_BASE);
        assert_eq!(backoff(1), 2 * BACKOFF_BASE);
        assert_eq!(backoff(40), BACKOFF_MAX);
    }
}

/// asocial through the processing path (with records signed as an asocial writer does).
#[cfg(test)]
mod asocial_path {
    use asocial_identity::{Purpose, SecretKey};
    use asocial_profile::{ProfileContent, own_store};
    use asocial_records::{Record, StoreParameters, UnsignedRecord, encode_records};
    use asocial_thread::{Subject, discussion_parameters};

    use super::{Crawler, Input, Outcome};
    use crate::blobs::Blobs;
    use crate::extract::asocial::{records_code_hash, store_id};
    use crate::store::Status;
    use crate::text_index::TextIndex;

    fn sk(seed: u8) -> SecretKey {
        SecretKey::from_seed([seed; 32])
    }

    fn signed(key: &SecretKey, params: &StoreParameters, unsigned: UnsignedRecord) -> Record {
        let unsigned = unsigned.mined(params);
        let signature = key.sign(Purpose::Record, &unsigned.statement(params));
        unsigned.signed(params, signature).unwrap()
    }

    /// Through the crawler's one processing path (crawl and `reprocess` alike): classified by
    /// code hash, extracted from the stored parameters, indexed, and what it leads to queued.
    /// Without parameters the contract fails instead.
    #[test]
    fn asocial_store_through_the_processing_path() {
        let o = sk(1);
        let params = own_store(o.public()).unwrap();
        let profile = ProfileContent::new("Ada", "pixel meadows", [].into(), [].into()).unwrap();
        let state = encode_records(&[signed(&o, &params, profile.record(o.public(), 10).unwrap())]);
        let id = store_id(&params);
        let raw = params.encode();
        let hash = records_code_hash();
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::store::Store::open_in_memory().unwrap();
        store.add_seed(&id).unwrap();
        let index = TextIndex::open_in_ram().unwrap();
        let blobs = Blobs::open(dir.path()).unwrap();
        let mut c = Crawler::new(&mut store, &index, &blobs).unwrap();
        let input = |params| Input {
            id: &id,
            code_hash: &hash,
            state: &state,
            params,
            render_blob: None,
            now: 0,
        };
        let failed = c.process(&input(None), |_, _| Ok(())).unwrap();
        assert!(matches!(failed, Outcome::Failed(why) if why.contains("no stored parameters")));
        let done = c.process(&input(Some(&raw)), |_, _| Ok(())).unwrap();
        assert!(matches!(done, Outcome::Processed));
        drop(c);
        assert_eq!(store.kind(&id).unwrap().as_deref(), Some("asocial-store"));
        let hits = index.query("meadows", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Ada");
        let page = store_id(&discussion_parameters(&Subject::person(o.public())).unwrap());
        assert_eq!(store.status(&page).unwrap(), Some(Status::Pending));
    }
}

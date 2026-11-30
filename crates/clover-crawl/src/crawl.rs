//! The crawl loop: take due contracts from the frontier, fetch, store the raw bytes,
//! classify, extract, index.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tantivy::IndexWriter;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::blobs::{self, Blobs};
use crate::classify::{self, Kind, classify};
use crate::extract::{
    Alias, Discovered, Doc, Extracted, freenames, generic, links, unknown, website,
};
use crate::node::{Fetched, Node, is_unavailable};
use crate::seeds::parse_id;
use crate::store::{Due, FetchOutcome, Status, Store};
use crate::text_index::{TextIndex, doc_kind_str};

const HOUR: i64 = 60 * 60;
const DAY: i64 = 24 * HOUR;
const BACKOFF_BASE: i64 = 10 * 60;
const BACKOFF_MAX: i64 = 7 * DAY;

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

fn recrawl_interval(kind: &str) -> Result<i64> {
    Ok(match kind {
        classify::WEBSITE | classify::APP_OWNED | classify::UNKNOWN => DAY,
        classify::FREENAMES_REGISTRY | classify::FREENAMES_ZONE => HOUR,
        other => bail!("unknown contract kind {other:?}"),
    })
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

/// Add `d` unless already there; a confirmed link upgrades a candidate.
fn push_discovered(list: &mut Vec<Discovered>, d: Discovered) {
    match list.iter_mut().find(|x| x.id == d.id) {
        Some(x) => x.candidate &= d.candidate,
        None => list.push(d),
    }
}

/// Parsed FreeNames states, keyed by the blob they were read from.
#[derive(Default)]
struct NameCache {
    /// `(state blob, (name, owner persona) sorted by name)`.
    registry: Option<(String, Vec<(String, String)>)>,
    /// zone state blob → records, aliased `@` (root) and `@/<record>`.
    zones: HashMap<String, Vec<Alias>>,
}

pub async fn crawl<F: Fetcher>(
    store: &mut Store,
    index: &TextIndex,
    blobs: &Blobs,
    fetcher: &F,
    opts: &Options,
) -> Result<Stats> {
    if opts.concurrency == 0 {
        bail!("concurrency must be at least 1");
    }
    let mut c = Crawler::new(store, index, blobs)?;
    let mut started = 0usize;
    let mut in_flight = FuturesUnordered::new();
    let mut busy: HashSet<String> = HashSet::new();
    let budget_left = |started: usize| opts.max_fetches.is_none_or(|max| started < max);
    let mut next_refresh = Instant::now();
    // Set when a fetch found the node unreachable: start nothing new, let the fetches in
    // flight finish, then wait for the node.
    let mut outage: Option<anyhow::Error> = None;

    loop {
        if in_flight.is_empty()
            && let Some(cause) = outage.take()
        {
            wait_for_node(fetcher, &cause).await?;
        }
        if outage.is_none() && Instant::now() >= next_refresh {
            let store: &Store = c.store;
            through_outages(fetcher, move || seed_from_node(store, fetcher)).await?;
            next_refresh = Instant::now() + NODE_CACHE_REFRESH;
        }
        let free = opts.concurrency - in_flight.len();
        if outage.is_none() && free > 0 && budget_left(started) {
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

        let Some((due, result)) = in_flight.next().await else {
            if outage.is_some() {
                continue;
            }
            if !budget_left(started) || opts.once {
                break;
            }
            let Some(at) = c.store.next_due_at()? else {
                bail!("the frontier is empty; add seeds first");
            };
            let due_in = Duration::from_secs((at - unix_now()).max(0) as u64);
            let wait = due_in.min(next_refresh.saturating_duration_since(Instant::now()));
            info!(seconds = wait.as_secs(), "nothing due; waiting");
            tokio::time::sleep(wait).await;
            continue;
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

/// Per-run crawl state around the store, the text index and the blob store.
struct Crawler<'a> {
    store: &'a mut Store,
    index: &'a TextIndex,
    blobs: &'a Blobs,
    writer: IndexWriter,
    stats: Stats,
    names: NameCache,
}

struct Applied<'a> {
    id: &'a str,
    code_hash: &'a str,
    kind: &'a Kind,
    state_hash: &'a str,
    now: i64,
}

impl<'a> Crawler<'a> {
    fn new(store: &'a mut Store, index: &'a TextIndex, blobs: &'a Blobs) -> Result<Self> {
        Ok(Self {
            writer: index.writer()?,
            store,
            index,
            blobs,
            stats: Stats::default(),
            names: NameCache::default(),
        })
    }

    /// Record one fetch. Errors returned here are store, blob or index failures and end the
    /// crawl; problems with the contract itself are recorded as failures and logged.
    fn handle(&mut self, due: Due, result: Result<Option<Fetched>>) -> Result<()> {
        let now = unix_now();
        let id = due.id.as_str();
        let fetched = match result {
            Err(e) => return self.fail(&due, now, &format!("fetch failed: {e:#}")),
            Ok(None) if due.status == Status::Candidate => {
                self.stats.dropped += 1;
                info!(%id, "candidate not found; dropping it");
                return self.store.drop_candidate(id);
            }
            Ok(None) => return self.fail(&due, now, &"node could not find the contract"),
            Ok(Some(f)) => f,
        };
        self.stats.fetched += 1;

        let state_hash = blobs::hash(&fetched.state);
        if due.state_hash.as_deref() == Some(state_hash.as_str()) {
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
        // The raw bytes go to disk before extraction, so a failing extractor keeps them.
        self.store_blobs(id, &fetched)?;

        let kind = classify(&code_hash, &fetched.state, || {
            self.store.app_for_code(&code_hash)
        })?;
        if kind == Kind::FreenamesZone
            && let Some(code) = &fetched.code
            && let Some(persona) = code.params.get(..32)
        {
            self.store.set_zone_persona(id, &hex::encode(persona))?;
        }
        let extracted = match self.extract(id, &kind, &fetched.state) {
            Ok(x) => x,
            Err(e) => {
                let why = format!("{} extractor failed: {e:#}", kind.name());
                return self.fail(&due, now, &why);
            }
        };
        info!(
            %id,
            kind = kind.name(),
            bytes = fetched.state.len(),
            docs = extracted.docs.len(),
            links = extracted.discovered.len(),
            aliases = extracted.aliases.len(),
            app_code = extracted.app_code.len(),
            "fetched"
        );
        self.apply(
            Applied {
                id,
                code_hash: &code_hash,
                kind: &kind,
                state_hash: &state_hash,
                now,
            },
            &extracted,
        )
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
                .map(|(c, blob, _)| (c.hash.as_str(), blob.as_str())),
        )?;
        for blob in orphans {
            debug!(%id, blob, "deleting unreferenced blob");
            self.blobs.delete(&blob)?;
        }
        if let Some((c, _, true)) = code {
            let found = links::scan(id, &c.bytes).discovered;
            if !found.is_empty() {
                info!(%id, ids = found.len(), "contract ids in new code");
                self.store.enqueue_from_code(id, &found)?;
            }
        }
        Ok(())
    }

    fn extract(&mut self, id: &str, kind: &Kind, state: &[u8]) -> Result<Extracted> {
        let mut ex = match kind {
            Kind::Website => website::extract(id, state)?,
            Kind::Unknown => unknown::extract(id, state),
            Kind::AppOwned { site_id, label } => generic::extract(id, site_id, label, state),
            Kind::FreenamesRegistry => freenames::extract_registry(state)?.0,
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
    /// re-index the targets whose aliases changed, and store the fetch.
    fn apply(&mut self, a: Applied, extracted: &Extracted) -> Result<()> {
        let (store, index, writer) = (&mut *self.store, self.index, &mut self.writer);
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

        let mut rows = Vec::with_capacity(docs.len());
        let mut current = HashSet::new();
        for (doc, doc_id) in docs.iter().zip(ids) {
            let hash = doc_hash(doc);
            if own_aliases_changed || previous.get(&doc.item_key).map(|(_, h)| h) != Some(&hash) {
                index.upsert(writer, doc_id, a.id, doc, &own_aliases)?;
                self.stats.docs_indexed += 1;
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
                self.stats.docs_removed += 1;
            }
        }

        let targets: BTreeSet<String> = store
            .alias_targets_of(a.id)?
            .into_iter()
            .chain(extracted.aliases.iter().map(|x| x.target.clone()))
            .filter(|t| t != a.id)
            .collect();
        for target in &targets {
            let after = aliases_after(store, target)?;
            if after != store.aliases_of(target, None)? {
                let n = index.set_aliases(writer, target, &after)?;
                debug!(%target, aliases = ?after, docs = n, "re-indexed with new aliases");
            }
        }
        writer.commit()?;

        let title = docs
            .iter()
            .find(|d| d.item_key == "index.html")
            .or(docs.first())
            .map(|d| d.title.as_str());
        let reclassified = store.record_fetch(&FetchOutcome {
            id: a.id,
            code_hash: a.code_hash,
            kind: a.kind.name(),
            state_hash: a.state_hash,
            now: a.now,
            next_fetch: a.now + recrawl_interval(a.kind.name())?,
            docs: &rows,
            discovered: &extracted.discovered,
            title,
            aliases: &extracted.aliases,
            code_links: &extracted.code_links,
            app_code: &extracted.app_code,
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
        calls: RefCell<Vec<(String, bool)>>,
        hosted: Vec<String>,
        /// Node outage: this many GETs, node-cache queries and probes (counted together)
        /// fail with `NodeUnavailable`.
        down_for: std::cell::Cell<usize>,
        /// Calls that still succeed before the outage of `down_for` starts.
        up_for: std::cell::Cell<usize>,
        probes: std::cell::Cell<usize>,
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
                        bytes: WASM.to_vec(),
                        params: self.params.get(id).cloned().unwrap_or_default(),
                    }),
                })),
            }
        }

        async fn hosted(&self) -> Result<Vec<String>> {
            self.down()?;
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
        let mut node = FakeNode::default();
        for x in [&a, &b, &missing] {
            e.store.add_seed(x).unwrap();
        }
        node.states.insert(a.clone(), Some(Vec::new()));
        node.states.insert(b.clone(), Some(Vec::new()));
        // Down for the node-cache query and two probes; the third probe gets through.
        node.down_for.set(3);
        let stats = e.crawl(&node).await;
        assert_eq!(node.probes.get(), 3);
        assert_eq!((stats.fetched, stats.failed), (2, 1));
        assert_eq!(e.store.status(&a).unwrap(), Some(Status::Ok));
        // A per-request error still backs off the contract.
        assert_eq!(e.store.status(&missing).unwrap(), Some(Status::Failed));

        // Down mid-crawl: the GETs that hit the outage are retried, nothing fails.
        e.store.reschedule_all(0).unwrap();
        node.states.insert(a.clone(), Some(b"v2".to_vec()));
        node.states.insert(missing.clone(), Some(Vec::new()));
        node.up_for.set(2);
        node.down_for.set(4);
        let stats = e.crawl(&node).await;
        assert_eq!(stats.failed, 0);
        for x in [&a, &b, &missing] {
            assert_eq!(e.store.status(x).unwrap(), Some(Status::Ok), "{x}");
        }
    }

    fn opts() -> Options {
        Options {
            max_fetches: None,
            once: true,
            concurrency: 2,
        }
    }

    struct Env {
        store: Store,
        index: TextIndex,
        _dir: tempfile::TempDir,
        blobs: Blobs,
    }

    fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        Env {
            store: Store::open_in_memory().unwrap(),
            index: TextIndex::open_in_ram().unwrap(),
            blobs: Blobs::open(dir.path()).unwrap(),
            _dir: dir,
        }
    }

    impl Env {
        async fn crawl(&mut self, node: &FakeNode) -> Stats {
            crawl(&mut self.store, &self.index, &self.blobs, node, &opts())
                .await
                .unwrap()
        }
    }

    #[tokio::test]
    async fn crawl_follows_links_and_skips_unchanged() {
        let (a, b, c) = (id(1), id(2), id(3));
        let mut e = env();
        e.store.add_seed(&a).unwrap();
        let mut node = FakeNode::default();
        node.states
            .insert(a.clone(), Some(format!("see freenet:{b}").into_bytes()));
        node.states
            .insert(b.clone(), Some(format!("and freenet:{c}").into_bytes()));
        // c is missing: every GET of it fails. h is only known from the node cache.
        let h = id(4);
        node.hosted = vec![h.clone()];
        node.states.insert(h.clone(), Some(Vec::new()));

        let stats = e.crawl(&node).await;
        assert_eq!((stats.fetched, stats.failed), (3, 1));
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
        assert_eq!((stats.fetched, stats.unchanged), (3, 3));
        let calls = node.calls.borrow();
        assert!(calls.iter().any(|(i, with_code)| *i == a && !with_code));
    }

    #[tokio::test]
    async fn max_fetches_is_respected() {
        let mut e = env();
        let mut node = FakeNode::default();
        for n in 1..=5 {
            e.store.add_seed(&id(n)).unwrap();
            node.states.insert(id(n), Some(Vec::new()));
        }
        let opts = Options {
            max_fetches: Some(3),
            once: false,
            concurrency: 2,
        };
        let stats = crawl(&mut e.store, &e.index, &e.blobs, &node, &opts)
            .await
            .unwrap();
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

    fn apply(e: &mut Env, id: &str, kind: Kind, state_hash: &str, ex: &Extracted) -> Stats {
        let mut c = Crawler::new(&mut e.store, &e.index, &e.blobs).unwrap();
        c.apply(
            Applied {
                id,
                code_hash: "CODE",
                kind: &kind,
                state_hash,
                now: unix_now(),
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
        let mut node = FakeNode::default();
        node.states.insert(c.clone(), None);
        let stats = e.crawl(&node).await;
        assert_eq!(stats.dropped, 1);
        assert_eq!(e.store.status(&c).unwrap(), Some(Status::Dropped));
    }

    #[tokio::test]
    async fn blobs_are_shared_and_deleted_when_unreferenced() {
        let (a, b) = (id(1), id(2));
        let mut e = env();
        let mut node = FakeNode::default();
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
        assert_eq!(e.blobs.stats().unwrap().count, 2);
        assert_eq!(e.blobs.get(&code).unwrap(), WASM);

        // a changes: the shared old state stays, b still points at it.
        node.states.insert(a.clone(), Some(b"a v2".to_vec()));
        e.store.reschedule_all(0).unwrap();
        e.crawl(&node).await;
        assert!(e.blobs.exists(&shared).unwrap());
        assert_eq!(e.blobs.stats().unwrap().count, 3);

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
        assert_eq!(e.blobs.stats().unwrap().count, 3);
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
        let mut node = FakeNode::default();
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
        let mut node = FakeNode::default();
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
        let mut node = FakeNode::default();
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
        assert_eq!((stats.fetched, stats.unchanged), (1, 0));
        assert_eq!(e.store.kind(&u).unwrap().as_deref(), Some("app-owned"));
        assert_eq!(
            e.store.app_for_code("CODE").unwrap().unwrap().label,
            "title of index.html"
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
        let mut node = FakeNode::default();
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

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff(0), BACKOFF_BASE);
        assert_eq!(backoff(1), 2 * BACKOFF_BASE);
        assert_eq!(backoff(40), BACKOFF_MAX);
    }
}

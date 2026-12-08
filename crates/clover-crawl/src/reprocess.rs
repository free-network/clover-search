//! `clover-search reprocess`: rebuild the processed data (`processed.sqlite` and the
//! tantivy index) from the crawl data (`crawl.sqlite` and the blobs), with no network
//! access. Every contract goes through the same [`Crawler::process`] as in the crawl.
//! [`Scope::Outdated`] (and the crawl, at its start) re-does only the contracts processed
//! by an older classifier or extractor version (DESIGN.md §3, "Processor versions").
//!
//! Order matters where one contract's processing needs what another's gives:
//! 1. the River, Atlas and Delta pointers (the current room, index and site code hashes),
//!    then the `seeds.toml` River owners;
//! 2. websites, so the app map exists before app-owned contracts are classified;
//! 3. the FreeNames registry, then zones (zone labels come from registry names);
//! 4. Freebird directories and inboxes, then feeds (a feed's author, when its parameters
//!    were not kept, comes from a directory);
//! 5. Atlas indexes (sources, River owners);
//! 6. app-owned, unknown, Delta site and asocial contracts (an asocial store needs only
//!    its own stored parameters);
//! 7. River rooms last: an owner, when the parameters were not kept, comes from invites
//!    anywhere in the content above.
//!
//! Each step goes by contract id. The `known` sources are set from `seeds.toml` first and
//! the `code-search` sources re-derived from the cache at the end.
//!
//! **Parallelism.** The steps are barriers. Within a step, other threads (rayon) read and
//! decompress the blobs, classify and run the store-free part of extraction
//! ([`extract_pure`]); this thread applies the results in the step's order through
//! [`Crawler::process_as`], so doc ids, edges and the index come out as from a sequential
//! run. The app map a step's classification needs is read before the step starts (it only
//! changes when websites are processed, in an earlier step). Every [`BATCH`] contracts the
//! index is committed, then the databases (one transaction per batch).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use anyhow::{Context, Result, anyhow, bail};
use rayon::prelude::*;
use tracing::{info, warn};

use crate::blobs::Blobs;
use crate::classify::{self, Kind, Resolved, Versions, classify};
use crate::crawl::{
    Crawler, Input, Outcome, POINTERS, Raw, Rediscovered, extract_pure, load_render, unix_now,
};
use crate::extract::delta;
use crate::extract::freebird::FreebirdKind;
use crate::extract::links;
use crate::seeds::Seeds;
use crate::sources;
use crate::store::App;
use crate::store::{Store, Stored};
use crate::text_index::TextIndex;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stats {
    pub processed: usize,
    /// Contracts whose extractor failed (logged); they have no processed data.
    pub failed: usize,
    pub docs_indexed: usize,
    /// Distinct contract ids found in the content and code processed (all re-enqueued).
    pub ids_seen: usize,
    /// Of those, ids the frontier did not have.
    pub ids_added: usize,
    /// Of those, dropped candidates made due again.
    pub dropped_revived: usize,
}

/// The step a contract of this kind is processed in (see the module docs).
fn step(kind: &Kind) -> u8 {
    match kind {
        Kind::RiverPointer | Kind::AtlasPointer | Kind::DeltaPointer => 0,
        Kind::Website => 1,
        Kind::FreenamesRegistry => 2,
        Kind::FreenamesZone => 3,
        Kind::Freebird(FreebirdKind::Directory(_) | FreebirdKind::Inbox(_)) => 4,
        Kind::Freebird(FreebirdKind::Feed(_)) => 5,
        Kind::AtlasIndex => 6,
        Kind::AppOwned { .. } | Kind::Unknown | Kind::DeltaSite | Kind::Feed => 7,
        // Needs only its own stored parameters.
        // Calliope reads the registry's stored state, not its processed data.
        Kind::Asocial | Kind::Radica(_) | Kind::Calliope(_) | Kind::Pixie(_) => 7,
        Kind::RiverRoom => 8,
    }
}

/// Which stored contracts `reprocess` processes (the pointers are always processed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Every one, into an empty processed database and index (the caller makes sure they
    /// are empty; `reprocess --force` wipes them).
    All,
    /// Those processed by an older classifier or extractor (DESIGN.md §3, "Processor
    /// versions"); the rest of the processed data is kept.
    Outdated,
}

/// Process the stored contracts of `scope`, in the order of the module docs.
pub fn reprocess(
    store: &mut Store,
    index: &TextIndex,
    blobs: &Blobs,
    seeds: &Seeds,
    scope: Scope,
) -> Result<Stats> {
    reprocess_with(store, index, blobs, seeds, scope, Versions::CURRENT, true)
}

/// [`reprocess`] with the given processor versions (tests bump them), in parallel or (tests,
/// as the reference) one contract at a time.
pub(crate) fn reprocess_with(
    store: &mut Store,
    index: &TextIndex,
    blobs: &Blobs,
    seeds: &Seeds,
    scope: Scope,
    versions: Versions,
    parallel: bool,
) -> Result<Stats> {
    let now = unix_now();
    // Processed data is derived: a crash may lose its last commits (it is rebuilt).
    store.relax_processed_sync()?;
    let mut c = Crawler::new(store, index, blobs)?;
    c.versions = versions;
    // Every id in the content is re-enqueued, reviving dropped candidates: catches ids
    // lost to early drops.
    c.rediscovered = Some(Rediscovered::default());
    let mut stats = Stats::default();
    c.known_sources(seeds)?;
    for pointer in POINTERS {
        // A Delta pointer never found falls back to the pinned hash (`check_resolved`).
        if pointer == delta::SITE_POINTER_ID && c.store.stored(pointer)?.is_none() {
            continue;
        }
        let s = c.store.stored(pointer)?.with_context(|| {
            format!("pointer {pointer} has no stored state; crawl at least once first")
        })?;
        if let Outcome::Failed(why) = c.process_stored(&s, now)? {
            bail!("pointer {pointer}: {why}");
        }
        stats.processed += 1;
    }
    c.check_resolved()?;
    c.seed_river_rooms(seeds)?;

    let work = match scope {
        Scope::All => c
            .store
            .all_stored()?
            .into_iter()
            .filter(|s| classify::pointer_kind(&s.id).is_none())
            .collect(),
        Scope::Outdated => outdated(&c)?,
    };
    info!(contracts = work.len(), ?scope, "reprocessing");
    let (processed, failed) = process_in_order(&mut c, work, now, parallel)?;
    stats.processed += processed;
    stats.failed += failed;
    scan_code(&mut c)?;
    let n = sources::refresh_code_search(c.store, index, &c.writer)?;
    c.writer.commit()?;
    info!(contracts = n, "code-search sources derived");
    stats.docs_indexed = c.stats.docs_indexed;
    let r = c
        .rediscovered
        .take()
        .context("internal: rediscovery counts")?;
    (stats.ids_seen, stats.ids_added, stats.dropped_revived) = (r.seen.len(), r.added, r.revived);
    info!(
        seen = stats.ids_seen,
        added = stats.ids_added,
        revived = stats.dropped_revived,
        "contract ids in the reprocessed content and code enqueued"
    );
    Ok(stats)
}

/// Scan every stored code blob for contract ids (the crawl scans code only the first time
/// it sees it) and enqueue them, without edges, under the first contract (by id) that has
/// that code, as the crawl does. The scans run in parallel.
fn scan_code(c: &mut Crawler) -> Result<()> {
    let code = c.store.code_blobs()?;
    let blobs = c.blobs;
    let found = code
        .par_iter()
        .map(|(blob, id)| Ok((id, links::scan(id, &blobs.get(blob)?).discovered)))
        .collect::<Result<Vec<_>>>()?;
    c.store.begin_batch()?;
    for (id, found) in found {
        c.enqueue(id, &found)?;
    }
    c.store.commit_batch()?;
    info!(blobs = code.len(), "code scanned for contract ids");
    Ok(())
}

/// Re-do, from their stored state, the contracts processed by an older classifier or
/// extractor (the crawl calls this once the pointers are resolved). Returns how many were
/// re-done and how many of those failed.
pub(crate) fn redo_outdated(c: &mut Crawler, now: i64) -> Result<(usize, usize)> {
    let work = outdated(c)?;
    if work.is_empty() {
        return Ok((0, 0));
    }
    info!(
        contracts = work.len(),
        "re-doing contracts processed by older processor versions"
    );
    // Ids in the re-done content are re-enqueued as `reprocess` does.
    c.rediscovered = Some(Rediscovered::default());
    let done = process_in_order(c, work, now, true);
    let r = c
        .rediscovered
        .take()
        .context("internal: rediscovery counts")?;
    let (processed, failed) = done?;
    info!(
        processed,
        failed,
        ids_seen = r.seen.len(),
        ids_added = r.added,
        dropped_revived = r.revived,
        "outdated contracts re-done"
    );
    Ok((processed + failed, failed))
}

/// Stored contracts (pointers aside) whose recorded processor versions are not `c`'s.
fn outdated(c: &Crawler) -> Result<Vec<Stored>> {
    let mut ids = HashSet::new();
    for (id, kind, classify_version, extractor_version) in c.store.processed_versions()? {
        if classify::pointer_kind(&id).is_none()
            && c.versions
                .outdated(&kind, classify_version, extractor_version)?
        {
            ids.insert(id);
        }
    }
    Ok(c.store
        .all_stored()?
        .into_iter()
        .filter(|s| ids.contains(&s.id))
        .collect())
}

/// Contracts applied between commits (the index, then the databases). Small in tests, so
/// they cross batch boundaries.
const BATCH: usize = if cfg!(test) { 2 } else { 512 };

fn code_hash_of(s: &Stored) -> Result<&str> {
    s.code_hash
        .as_deref()
        .with_context(|| format!("{} has a stored state but no code hash", s.id))
}

/// Process stored contracts (no pointers) by step (see the module docs), then by contract
/// id: in parallel as the module docs describe, or (`parallel == false`, tests) one by one
/// through [`Crawler::process_stored`]. Returns `(processed, failed)`.
fn process_in_order(
    c: &mut Crawler,
    stored: Vec<Stored>,
    now: i64,
    parallel: bool,
) -> Result<(usize, usize)> {
    // Order by step; classifying without the app map is enough for that (the app map only
    // tells app-owned from unknown, which share a step).
    let (blobs, resolved) = (c.blobs, c.resolved.clone());
    let mut work = stored
        .into_par_iter()
        .map(|s| {
            let state = blobs.get(&s.state_blob)?;
            let kind = classify(&s.id, code_hash_of(&s)?, &state, &resolved, || Ok(None))?;
            Ok((step(&kind), s))
        })
        .collect::<Result<Vec<_>>>()?;
    work.sort_by(|(a, x), (b, y)| (a, &x.id).cmp(&(b, &y.id)));

    let (mut processed, mut failed) = (0, 0);
    let mut count = |id: &str, outcome: Outcome| match outcome {
        Outcome::Processed => processed += 1,
        Outcome::Failed(why) => {
            warn!(%id, "{why}");
            failed += 1;
        }
    };
    if !parallel {
        for (_, s) in &work {
            let outcome = c.process_stored(s, now)?;
            count(&s.id, outcome);
        }
        return Ok((processed, failed));
    }

    c.batch = true;
    c.store.begin_batch()?;
    let mut applied = 0usize;
    let mut rest = &work[..];
    while let Some((first, _)) = rest.first() {
        let n = rest.iter().take_while(|(s, _)| s == first).count();
        let (stage, next) = rest.split_at(n);
        rest = next;
        let stage: Vec<&Stored> = stage.iter().map(|(_, s)| s).collect();
        run_stage(c, &stage, now, |c, s, outcome| {
            count(&s.id, outcome);
            applied += 1;
            if applied.is_multiple_of(BATCH) {
                c.flush_index()?;
                c.store.commit_batch()?;
                c.store.begin_batch()?;
            }
            Ok(())
        })?;
    }
    c.flush_index()?;
    c.store.commit_batch()?;
    c.batch = false;
    Ok((processed, failed))
}

/// What the other threads compute for one contract.
struct Prepared {
    kind: Kind,
    state: Vec<u8>,
    pure: Option<Result<Raw>>,
}

fn prepare(
    s: &Stored,
    blobs: &Blobs,
    resolved: &Resolved,
    apps: &HashMap<String, Option<App>>,
) -> Result<Prepared> {
    let code_hash = code_hash_of(s)?;
    let state = blobs.get(&s.state_blob)?;
    let kind = classify(&s.id, code_hash, &state, resolved, || {
        apps.get(&s.id)
            .cloned()
            .with_context(|| format!("internal: no app map entry for {}", s.id))
    })?;
    // A website's render is loaded here too; a bad one fails in `process_as`, which loads it
    // again when `pure` is None.
    let render = match (&kind, &s.render_blob) {
        (Kind::Website, Some(blob)) => load_render(blobs, blob).ok(),
        _ => None,
    };
    let pure = match (&kind, &s.render_blob, &render) {
        (Kind::Website, Some(_), None) => None,
        _ => extract_pure(
            &s.id,
            &kind,
            code_hash,
            &state,
            s.params.as_deref(),
            render.as_ref(),
        ),
    };
    Ok(Prepared { kind, state, pure })
}

/// One step: prepare its contracts on rayon's threads, apply them here in order, calling
/// `done` after each.
fn run_stage(
    c: &mut Crawler,
    stage: &[&Stored],
    now: i64,
    mut done: impl FnMut(&mut Crawler, &Stored, Outcome) -> Result<()>,
) -> Result<()> {
    // The app map as this step's classification sees it (see the module docs), by id
    // (apps are found by code hash and by rendered reads).
    let mut apps: HashMap<String, Option<App>> = HashMap::new();
    for s in stage {
        apps.insert(s.id.clone(), c.store.app_for(&s.id, code_hash_of(s)?)?);
    }
    let (blobs, resolved) = (c.blobs, c.resolved.clone());
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<(usize, Result<Prepared>)>();
        let (apps, resolved, stop) = (&apps, &resolved, &stop);
        scope.spawn(move || {
            stage
                .par_iter()
                .enumerate()
                .for_each_with(tx, |tx, (i, s)| {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    // The receiver is gone only when applying failed; that error is returned.
                    let _ = tx.send((i, prepare(s, blobs, resolved, apps)));
                });
        });
        let result = (|| {
            let mut ready = HashMap::new();
            for (i, s) in stage.iter().enumerate() {
                let p = loop {
                    if let Some(p) = ready.remove(&i) {
                        break p;
                    }
                    let (j, p) = rx
                        .recv()
                        .map_err(|_| anyhow!("internal: a preparing thread stopped"))?;
                    ready.insert(j, p);
                };
                let p: Prepared = p?;
                let input = Input {
                    id: &s.id,
                    code_hash: code_hash_of(s)?,
                    state: &p.state,
                    params: s.params.as_deref(),
                    render_blob: s.render_blob.as_deref(),
                    now,
                };
                let outcome = c.process_as(&input, p.kind, p.pure, |_, _| Ok(()))?;
                done(c, s, outcome)?;
            }
            Ok(())
        })();
        if result.is_err() {
            stop.store(true, Ordering::Relaxed);
        }
        result
    })
}

//! `clover-search reprocess`: rebuild the processed data (`processed.sqlite` and the
//! tantivy index) from the crawl data (`crawl.sqlite` and the blobs), with no network
//! access. Every contract goes through the same [`Crawler::process`] as in the crawl.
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

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use crate::blobs::Blobs;
use crate::classify::{self, Kind, classify};
use crate::crawl::{Crawler, Outcome, POINTERS, unix_now};
use crate::extract::delta;
use crate::extract::freebird::FreebirdKind;
use crate::seeds::Seeds;
use crate::sources;
use crate::store::Store;
use crate::text_index::TextIndex;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stats {
    pub processed: usize,
    /// Contracts whose extractor failed (logged); they have no processed data.
    pub failed: usize,
    pub docs_indexed: usize,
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
        Kind::AppOwned { .. } | Kind::Unknown | Kind::DeltaSite => 7,
        // Needs only its own stored parameters.
        Kind::Asocial => 7,
        Kind::RiverRoom => 8,
    }
}

/// Process every stored contract into an empty processed database and index. The caller
/// makes sure they are empty (`reprocess --force` wipes them).
pub fn reprocess(
    store: &mut Store,
    index: &TextIndex,
    blobs: &Blobs,
    seeds: &Seeds,
) -> Result<Stats> {
    let now = unix_now();
    let mut c = Crawler::new(store, index, blobs)?;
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

    // Order by step; classifying without the app map is enough for that (the app map only
    // tells app-owned from unknown, which share a step).
    let mut work = Vec::new();
    for s in c.store.all_stored()? {
        if classify::pointer_kind(&s.id).is_some() {
            continue;
        }
        let code_hash = s
            .code_hash
            .as_deref()
            .with_context(|| format!("{} has a stored state but no code hash", s.id))?;
        let state = c.blobs.get(&s.state_blob)?;
        let kind = classify(&s.id, code_hash, &state, &c.resolved, || Ok(None))?;
        work.push((step(&kind), s));
    }
    work.sort_by(|(a, x), (b, y)| (a, &x.id).cmp(&(b, &y.id)));
    info!(contracts = work.len(), "reprocessing");
    for (_, s) in &work {
        match c.process_stored(s, now)? {
            Outcome::Processed => stats.processed += 1,
            Outcome::Failed(why) => {
                warn!(id = %s.id, "{why}");
                stats.failed += 1;
            }
        }
    }
    let n = sources::refresh_code_search(c.store, index, &c.writer)?;
    c.writer.commit()?;
    info!(contracts = n, "code-search sources derived");
    stats.docs_indexed = c.stats.docs_indexed;
    Ok(stats)
}

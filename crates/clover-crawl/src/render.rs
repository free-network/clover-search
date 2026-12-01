//! The render service (DESIGN.md §13): renders due websites in headless Chromium, one at a
//! time, and stores each render as crawl data (`renders` + a zstd JSON blob). The crawler
//! merges new renders into the websites' docs.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clover_render::driver::{Driver, Limits};
use tracing::{info, warn};

use crate::blobs::Blobs;
use crate::crawl::{backoff, unix_now};
use crate::store::Store;

/// Every website is re-rendered this often.
const RENDER_INTERVAL: i64 = 7 * 24 * 3600;
/// How long to wait when nothing is due or the node is down.
const IDLE: Duration = Duration::from_secs(600);
const NODE_DOWN: Duration = Duration::from_secs(60);

pub struct Options {
    /// The node's WebSocket API URL (as for the crawler); its HTTP origin serves the sites.
    pub node: String,
    pub chrome: Option<PathBuf>,
    pub limits: Limits,
    /// Contracts never rendered (the clover-search UI: rendering it would index its own
    /// search results).
    pub skip: HashSet<String>,
    /// Stop when nothing is due instead of waiting.
    pub once: bool,
}

#[derive(Debug, Default)]
pub struct Stats {
    pub rendered: usize,
    pub failed: usize,
}

/// `http://host:port` of a node WebSocket URL like `ws://127.0.0.1:7509/v1/...`.
pub fn node_origin(ws_url: &str) -> Result<String> {
    let rest = ws_url
        .strip_prefix("ws://")
        .map(|r| ("http", r))
        .or_else(|| ws_url.strip_prefix("wss://").map(|r| ("https", r)))
        .with_context(|| format!("node URL {ws_url:?} is not ws:// or wss://"))?;
    let authority = rest.1.split('/').next().unwrap_or_default();
    Ok(format!("{}://{authority}", rest.0))
}

pub async fn run(store: &mut Store, blobs: &Blobs, opts: &Options) -> Result<Stats> {
    let origin = node_origin(&opts.node)?;
    // The crawler shares crawl.sqlite and may hold its lock through a batch.
    store.set_busy_timeout(Duration::from_secs(600))?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let mut driver = Driver::launch(opts.chrome.as_deref()).await?;
    let mut stats = Stats::default();
    loop {
        let now = unix_now();
        let due = store
            .due_renders(now, 1 + opts.skip.len())?
            .into_iter()
            .find(|d| !opts.skip.contains(&d.id));
        let Some(due) = due else {
            if opts.once {
                break;
            }
            info!(
                seconds = IDLE.as_secs(),
                "no website due for rendering; waiting"
            );
            tokio::time::sleep(IDLE).await;
            continue;
        };
        // A node that can't serve the site would be rendered as its error page. A 4xx is
        // about this site (e.g. too many files for the node): a failure, retried with
        // backoff. Anything else is about the node: wait.
        let probe = format!("{origin}/v1/contract/web/{}/", due.id);
        match http.get(&probe).send().await {
            Ok(r) if r.status().is_success() => {}
            Ok(r) if r.status().is_client_error() => {
                stats.failed += 1;
                let retry = backoff(due.failures);
                let status = r.status();
                let body = r.text().await.unwrap_or_default();
                warn!(id = %due.id, failures = due.failures + 1, retry_in_s = retry, %status, body = %body.chars().take(200).collect::<String>(), "node refuses the site; skipped");
                store.record_render_failure(&due.id, unix_now() + retry)?;
                continue;
            }
            other => {
                let why = match other {
                    Ok(r) => format!("HTTP {}", r.status()),
                    Err(e) => format!("{e:#}"),
                };
                warn!(id = %due.id, why, "node does not serve the site; waiting");
                tokio::time::sleep(NODE_DOWN).await;
                continue;
            }
        }
        // The driver stops at `max_time`; the margin covers a hung browser.
        let budget = opts.limits.max_time + Duration::from_secs(120);
        let result = tokio::time::timeout(budget, driver.render(&origin, &due.id, &opts.limits))
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("no result after {budget:?}")));
        let now = unix_now();
        match result {
            Ok(render) => {
                let json = serde_json::to_vec(&render)?;
                let (blob, _) = blobs.put(&json)?;
                if let Some(old) = store.record_render(
                    &due.id,
                    &blob,
                    &due.state_blob,
                    now,
                    now + RENDER_INTERVAL,
                )? {
                    blobs.delete(&old)?;
                }
                stats.rendered += 1;
                info!(
                    id = %due.id,
                    views = render.views.len(),
                    reads = render.reads.len(),
                    blocked = ?render.blocked,
                    truncated = render.truncated,
                    "rendered"
                );
            }
            Err(e) => {
                stats.failed += 1;
                let retry = backoff(due.failures);
                warn!(id = %due.id, failures = due.failures + 1, retry_in_s = retry, "render failed: {e:#}");
                store.record_render_failure(&due.id, now + retry)?;
                // The browser may be what failed: start a fresh one.
                driver.close().await.ok();
                driver = Driver::launch(opts.chrome.as_deref()).await?;
            }
        }
    }
    driver.close().await?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    #[test]
    fn node_origin() {
        assert_eq!(
            super::node_origin(crate::node::DEFAULT_URL).unwrap(),
            "http://127.0.0.1:7509"
        );
        assert_eq!(
            super::node_origin("wss://n.example/x").unwrap(),
            "https://n.example"
        );
        assert!(super::node_origin("http://x").is_err());
    }
}

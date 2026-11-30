//! Source repos of sites (DESIGN.md §3, "Code links and sources"): which repo a contract's
//! code lives in, found from `seeds.toml`, GitHub code search, Atlas entries and the site's
//! own code-host links. The best source per contract is indexed with its docs.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tantivy::IndexWriter;
use tracing::{debug, info, warn};

use crate::extract::links::normalize_code_url;
use crate::store::{Confidence, Method, Source, Store};
use crate::text_index::TextIndex;

/// Terms indexed with a contract's docs for its best source: `owner/repo` and `owner`.
pub fn source_terms(source: Option<&Source>) -> Vec<String> {
    let Some(s) = source else {
        return Vec::new();
    };
    let path = s
        .repo_url
        .split_once("://")
        .map_or(s.repo_url.as_str(), |(_, rest)| rest);
    // `host/owner/repo` (normalized; GitLab subgroups are cut to `group/sub`).
    let mut parts = path.splitn(2, '/');
    let _host = parts.next();
    let owner_repo = parts.next().unwrap_or_default().to_owned();
    let owner = owner_repo.split('/').next().unwrap_or_default().to_owned();
    [owner_repo, owner]
        .into_iter()
        .filter(|t| !t.is_empty())
        .collect()
}

/// Site-links sources of a site from its code links: exactly one distinct repo is high
/// confidence, otherwise every repo is low.
pub fn site_link_sources(contract_id: &str, code_links: &[String]) -> Vec<Source> {
    let repos: BTreeSet<&String> = code_links.iter().collect();
    let confidence = if repos.len() == 1 {
        Confidence::High
    } else {
        Confidence::Low
    };
    repos
        .into_iter()
        .map(|repo| Source {
            contract_id: contract_id.to_owned(),
            repo_url: repo.clone(),
            method: Method::SiteLinks,
            confidence,
        })
        .collect()
}

/// Best source of each contract, to compare before and after a change.
pub fn best_sources(
    store: &Store,
    contracts: &BTreeSet<String>,
) -> Result<BTreeMap<String, Option<Source>>> {
    contracts
        .iter()
        .map(|c| Ok((c.clone(), store.best_source(c)?)))
        .collect()
}

/// Re-index the docs of every contract in `before` whose best source changed since.
/// Returns how many contracts were re-indexed. The caller commits the writer.
pub fn reindex_changed(
    store: &Store,
    index: &TextIndex,
    writer: &IndexWriter,
    before: &BTreeMap<String, Option<Source>>,
) -> Result<usize> {
    let mut n = 0;
    for (contract, old) in before {
        let new = store.best_source(contract)?;
        if new != *old {
            let docs = index.set_source(writer, contract, &source_terms(new.as_ref()))?;
            debug!(%contract, source = ?new.as_ref().map(|s| &s.repo_url), docs, "source changed");
            n += 1;
        }
    }
    Ok(n)
}

/// Replace every source found by `method` with `rows` and re-index the contracts whose best
/// source changed. The caller commits the writer.
pub fn replace_and_reindex(
    store: &mut Store,
    index: &TextIndex,
    writer: &IndexWriter,
    method: Method,
    contract_id: Option<&str>,
    rows: &[Source],
) -> Result<usize> {
    let mut affected: BTreeSet<String> = store
        .sources(contract_id)?
        .into_iter()
        .filter(|s| s.method == method)
        .map(|s| s.contract_id)
        .collect();
    affected.extend(rows.iter().map(|s| s.contract_id.clone()));
    let before = best_sources(store, &affected)?;
    store.replace_sources(method, contract_id, rows)?;
    reindex_changed(store, index, writer, &before)
}

// ---- GitHub code search ----

/// Re-search a contract only after this long.
pub const SEARCH_TTL_SECS: i64 = 30 * 24 * 60 * 60;
/// GitHub allows 10 code searches a minute to an authenticated user.
pub const MIN_INTERVAL: Duration = Duration::from_secs(6);
/// Retries of one search after a rate-limit answer.
const MAX_RETRIES: u32 = 3;

/// The parts of a GitHub response the search loop needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    /// `Retry-After`, seconds.
    pub retry_after: Option<u64>,
    /// `X-RateLimit-Remaining`.
    pub remaining: Option<u64>,
    /// `X-RateLimit-Reset`, unix seconds.
    pub reset: Option<i64>,
    pub body: String,
}

/// What to do with a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Done,
    /// Rate limited: wait this long and send the same search again.
    Retry(Duration),
    Fail(String),
}

fn until_reset(reset: i64, now: i64) -> Duration {
    Duration::from_secs((reset - now).max(0) as u64 + 1)
}

/// Classify a reply: 200 is done; 403/429 with `Retry-After` or an exhausted quota is
/// retried after the indicated wait; everything else fails.
pub fn decide(reply: &Reply, now: i64) -> Decision {
    match reply.status {
        200 => Decision::Done,
        403 | 429 => {
            if let Some(secs) = reply.retry_after {
                Decision::Retry(Duration::from_secs(secs.max(1)))
            } else if reply.remaining == Some(0)
                && let Some(reset) = reply.reset
            {
                Decision::Retry(until_reset(reset, now))
            } else {
                Decision::Fail(format!(
                    "GitHub refused the search ({}): {}",
                    reply.status,
                    snippet(&reply.body)
                ))
            }
        }
        401 => Decision::Fail("GitHub rejected GITHUB_TOKEN (401 Unauthorized)".into()),
        status => Decision::Fail(format!(
            "GitHub code search failed ({status}): {}",
            snippet(&reply.body)
        )),
    }
}

/// After a successful reply: wait until the reset when the quota is used up.
pub fn wait_after(reply: &Reply, now: i64) -> Option<Duration> {
    match (reply.remaining, reply.reset) {
        (Some(0), Some(reset)) => Some(until_reset(reset, now)),
        _ => None,
    }
}

fn snippet(body: &str) -> String {
    body.chars().take(300).collect()
}

/// What is cached per contract in `code_search.result_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub total_count: u64,
    pub incomplete_results: bool,
    /// Distinct normalized repo URLs of the hits on the first page, sorted.
    pub repos: Vec<String>,
}

/// Parse a `GET /search/code` response body.
pub fn parse_search(body: &str) -> Result<SearchResult> {
    #[derive(Deserialize)]
    struct Body {
        total_count: u64,
        incomplete_results: bool,
        items: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        repository: Repo,
    }
    #[derive(Deserialize)]
    struct Repo {
        html_url: String,
    }
    let b: Body = serde_json::from_str(body).context("parsing a GitHub code search response")?;
    let mut repos = BTreeSet::new();
    for item in b.items {
        let url = &item.repository.html_url;
        let repo = normalize_code_url(url)
            .with_context(|| format!("GitHub returned a repository URL we can't read: {url:?}"))?;
        repos.insert(repo);
    }
    Ok(SearchResult {
        total_count: b.total_count,
        incomplete_results: b.incomplete_results,
        repos: repos.into_iter().collect(),
    })
}

/// One code search request; GitHub in production, a fake in tests.
pub trait SearchApi {
    fn search(&self, contract_id: &str) -> impl Future<Output = Result<Reply>>;
}

/// The GitHub REST API (`GET /search/code`), authenticated with `GITHUB_TOKEN`.
pub struct GitHub {
    client: reqwest::Client,
    token: String,
    base: String,
}

impl GitHub {
    /// Reads `GITHUB_TOKEN` from the environment; fails when it is missing or empty.
    pub fn from_env() -> Result<Self> {
        let token = std::env::var("GITHUB_TOKEN")
            .ok()
            .filter(|t| !t.trim().is_empty());
        let Some(token) = token else {
            bail!(
                "GITHUB_TOKEN is not set: GitHub code search needs a token \
                 (put GITHUB_TOKEN=... in .env or the environment)"
            );
        };
        let client = reqwest::Client::builder()
            .user_agent(concat!("clover-search/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .build()
            .context("building the HTTP client")?;
        Ok(Self {
            client,
            token,
            base: "https://api.github.com".into(),
        })
    }
}

impl SearchApi for GitHub {
    async fn search(&self, contract_id: &str) -> Result<Reply> {
        let resp = self
            .client
            .get(format!("{}/search/code", self.base))
            .query(&[("q", contract_id)])
            .bearer_auth(&self.token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .context("GitHub code search request")?;
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let num = |name: &str| header(name).and_then(|v| v.trim().parse::<i64>().ok());
        let reply = Reply {
            status: resp.status().as_u16(),
            retry_after: num("retry-after").map(|v| v.max(0) as u64),
            remaining: num("x-ratelimit-remaining").map(|v| v.max(0) as u64),
            reset: num("x-ratelimit-reset"),
            body: String::new(),
        };
        let body = resp
            .text()
            .await
            .context("reading a GitHub code search response")?;
        Ok(Reply { body, ..reply })
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SearchStats {
    pub searched: usize,
    /// Contracts with at least one hit.
    pub found: usize,
    /// Rate-limit quota left after the last search.
    pub remaining: Option<u64>,
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before 1970")
        .as_secs() as i64
}

/// Search GitHub for the ids of up to `limit` website contracts not searched in the last
/// 30 days. Each hit's repo becomes a `code-search` source, confidence high; results are
/// cached in `code_search`, and the docs of contracts whose best source changed are
/// re-indexed.
pub async fn search<A: SearchApi>(
    store: &mut Store,
    index: &TextIndex,
    api: &A,
    limit: usize,
) -> Result<SearchStats> {
    let ids = store.code_search_due(unix_now() - SEARCH_TTL_SECS, limit)?;
    let mut writer = index.writer()?;
    let mut stats = SearchStats::default();
    let mut last: Option<tokio::time::Instant> = None;
    for id in ids {
        let reply = 'retry: {
            for attempt in 0..=MAX_RETRIES {
                if let Some(at) = last {
                    tokio::time::sleep_until(at + MIN_INTERVAL).await;
                }
                last = Some(tokio::time::Instant::now());
                let reply = api.search(&id).await?;
                match decide(&reply, unix_now()) {
                    Decision::Done => break 'retry reply,
                    Decision::Retry(wait) if attempt < MAX_RETRIES => {
                        warn!(%id, wait_s = wait.as_secs(), status = reply.status, "GitHub rate limit; waiting");
                        tokio::time::sleep(wait).await;
                    }
                    Decision::Retry(_) => {
                        bail!(
                            "GitHub code search for {id}: still rate limited after {MAX_RETRIES} retries"
                        )
                    }
                    Decision::Fail(why) => bail!("GitHub code search for {id}: {why}"),
                }
            }
            unreachable!("the last attempt either returns or bails");
        };
        let result = parse_search(&reply.body).with_context(|| format!("code search for {id}"))?;
        store.record_code_search(&id, unix_now(), &serde_json::to_string(&result)?)?;
        let rows: Vec<Source> = result
            .repos
            .iter()
            .map(|repo| Source {
                contract_id: id.clone(),
                repo_url: repo.clone(),
                method: Method::CodeSearch,
                confidence: Confidence::High,
            })
            .collect();
        replace_and_reindex(store, index, &writer, Method::CodeSearch, Some(&id), &rows)?;
        stats.searched += 1;
        stats.found += !rows.is_empty() as usize;
        stats.remaining = reply.remaining;
        info!(%id, hits = result.total_count, repos = ?result.repos, remaining = ?reply.remaining, "code search");
        if let Some(wait) = wait_after(&reply, unix_now()) {
            info!(
                wait_s = wait.as_secs(),
                "GitHub code search quota used up; waiting for the reset"
            );
            tokio::time::sleep(wait).await;
        }
    }
    writer.commit()?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn src(contract: &str, repo: &str, method: Method, confidence: Confidence) -> Source {
        Source {
            contract_id: contract.into(),
            repo_url: repo.into(),
            method,
            confidence,
        }
    }

    #[test]
    fn terms() {
        let s = src(
            "C",
            "https://github.com/scobru/freenames",
            Method::Known,
            Confidence::High,
        );
        assert_eq!(source_terms(Some(&s)), ["scobru/freenames", "scobru"]);
        assert!(source_terms(None).is_empty());
    }

    #[test]
    fn site_links_confidence() {
        let one = site_link_sources("C", &["https://github.com/a/b".into()]);
        assert_eq!(
            one,
            [src(
                "C",
                "https://github.com/a/b",
                Method::SiteLinks,
                Confidence::High
            )]
        );
        let two = site_link_sources(
            "C",
            &[
                "https://github.com/a/b".into(),
                "https://gitlab.com/c/d".into(),
            ],
        );
        assert!(two.iter().all(|s| s.confidence == Confidence::Low));
        assert_eq!(two.len(), 2);
        assert!(site_link_sources("C", &[]).is_empty());
    }

    #[test]
    fn best_source_order() {
        let mut s = Store::open_in_memory().unwrap();
        let rows = |m, c, repo: &str| vec![src("C", repo, m, c)];
        s.replace_sources(
            Method::SiteLinks,
            Some("C"),
            &rows(
                Method::SiteLinks,
                Confidence::High,
                "https://github.com/z/site",
            ),
        )
        .unwrap();
        s.replace_sources(
            Method::Atlas,
            None,
            &rows(
                Method::Atlas,
                Confidence::Medium,
                "https://github.com/a/atlas",
            ),
        )
        .unwrap();
        // High beats medium whatever the method.
        assert_eq!(
            s.best_source("C").unwrap().unwrap().method,
            Method::SiteLinks
        );
        s.replace_sources(
            Method::Known,
            None,
            &rows(
                Method::Known,
                Confidence::High,
                "https://github.com/k/known",
            ),
        )
        .unwrap();
        assert_eq!(s.best_source("C").unwrap().unwrap().method, Method::Known);
        // Replacing all known sources with nothing removes it again.
        let touched = s.replace_sources(Method::Known, None, &[]).unwrap();
        assert_eq!(touched.into_iter().collect::<Vec<_>>(), ["C"]);
        assert_eq!(
            s.best_source("C").unwrap().unwrap().method,
            Method::SiteLinks
        );
        assert_eq!(s.sources(Some("C")).unwrap().len(), 2);
        assert!(s.best_source("other").unwrap().is_none());
    }

    fn reply(status: u16) -> Reply {
        Reply {
            status,
            retry_after: None,
            remaining: Some(9),
            reset: Some(1_000),
            body: String::new(),
        }
    }

    #[test]
    fn rate_limit_decisions() {
        assert_eq!(decide(&reply(200), 900), Decision::Done);
        let retry_after = Reply {
            retry_after: Some(30),
            ..reply(429)
        };
        assert_eq!(
            decide(&retry_after, 900),
            Decision::Retry(Duration::from_secs(30))
        );
        let exhausted = Reply {
            remaining: Some(0),
            ..reply(403)
        };
        assert_eq!(
            decide(&exhausted, 900),
            Decision::Retry(Duration::from_secs(101))
        );
        // A reset in the past still waits a second.
        assert_eq!(
            decide(&exhausted, 5_000),
            Decision::Retry(Duration::from_secs(1))
        );
        // A 403 that is not about rate limits fails.
        assert!(matches!(decide(&reply(403), 900), Decision::Fail(_)));
        assert!(
            matches!(decide(&reply(401), 900), Decision::Fail(m) if m.contains("GITHUB_TOKEN"))
        );
        assert!(matches!(decide(&reply(422), 900), Decision::Fail(_)));

        assert_eq!(wait_after(&reply(200), 900), None);
        let last = Reply {
            remaining: Some(0),
            ..reply(200)
        };
        assert_eq!(wait_after(&last, 990), Some(Duration::from_secs(11)));
    }

    /// Trimmed from a real `GET /search/code` response.
    const FIXTURE: &str = r#"{
      "total_count": 3,
      "incomplete_results": false,
      "items": [
        {"name": "home.html", "path": "crates/core/src/server/home_page/assets/home.html",
         "repository": {"full_name": "freenet/freenet-core", "html_url": "https://github.com/freenet/freenet-core"}},
        {"name": "README.md", "path": "README.md",
         "repository": {"full_name": "freenet/web", "html_url": "https://github.com/freenet/web"}},
        {"name": "x.md", "path": "docs/x.md",
         "repository": {"full_name": "freenet/web", "html_url": "https://github.com/freenet/web"}}
      ]
    }"#;

    #[test]
    fn parses_search_results() {
        let r = parse_search(FIXTURE).unwrap();
        assert_eq!(r.total_count, 3);
        assert_eq!(
            r.repos,
            [
                "https://github.com/freenet/freenet-core",
                "https://github.com/freenet/web"
            ]
        );
        let empty =
            parse_search(r#"{"total_count":0,"incomplete_results":false,"items":[]}"#).unwrap();
        assert!(empty.repos.is_empty());
        assert!(parse_search("{}").is_err());
    }

    struct FakeApi {
        replies: RefCell<Vec<Reply>>,
        asked: RefCell<Vec<String>>,
    }

    impl SearchApi for FakeApi {
        async fn search(&self, contract_id: &str) -> Result<Reply> {
            self.asked.borrow_mut().push(contract_id.to_owned());
            Ok(self.replies.borrow_mut().remove(0))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn search_records_sources_and_caches() {
        use crate::extract::{Doc, DocKind};
        use crate::store::FetchOutcome;

        let site = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";
        let mut store = Store::open_in_memory().unwrap();
        let index = TextIndex::open_in_ram().unwrap();
        store.add_seed(site).unwrap();
        let doc = Doc {
            item_key: "index.html".into(),
            kind: DocKind::Page,
            title: "Freenet".into(),
            text: "the decentralized internet".into(),
            link: format!("freenet:{site}/"),
            author: None,
            ts: None,
            noindex: false,
        };
        let ids = store
            .assign_doc_ids(site, &[("index.html".into(), "page".into())])
            .unwrap();
        {
            let mut w = index.writer().unwrap();
            index.upsert(&w, ids[0], site, &doc, &[], &[]).unwrap();
            w.commit().unwrap();
        }
        store
            .record_fetch(&FetchOutcome {
                id: site,
                code_hash: "C",
                kind: "website",
                state_hash: "S",
                now: 0,
                next_fetch: 0,
                docs: &[("index.html".into(), "page".into(), "h".into())],
                discovered: &[],
                title: None,
                aliases: &[],
                code_links: &[],
                app_code: &[],
            })
            .unwrap();
        assert!(index.query("freenet/web", 10).unwrap().is_empty());

        let ok = Reply {
            body: FIXTURE.into(),
            remaining: Some(8),
            ..reply(200)
        };
        let limited = Reply {
            retry_after: Some(60),
            ..reply(429)
        };
        let api = FakeApi {
            replies: RefCell::new(vec![limited, ok]),
            asked: RefCell::new(Vec::new()),
        };
        let stats = search(&mut store, &index, &api, 5).await.unwrap();
        assert_eq!(
            stats,
            SearchStats {
                searched: 1,
                found: 1,
                remaining: Some(8)
            }
        );
        assert_eq!(*api.asked.borrow(), [site, site]);
        let sources = store.sources(Some(site)).unwrap();
        assert_eq!(sources.len(), 2);
        assert!(
            sources
                .iter()
                .all(|s| s.method == Method::CodeSearch && s.confidence == Confidence::High)
        );
        let (_, json) = store.code_search_result(site).unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<SearchResult>(&json)
                .unwrap()
                .total_count,
            3
        );
        // The best source (alphabetical among equals) is searchable with the site's docs.
        let hits = index.query("freenet", 10).unwrap();
        assert_eq!(hits[0].source, ["freenet/freenet-core", "freenet"]);

        // Cached for 30 days: nothing to search now.
        let stats = search(&mut store, &index, &api, 5).await.unwrap();
        assert_eq!(stats.searched, 0);
    }

    #[test]
    fn missing_token_fails_clearly() {
        // SAFETY: tests in this crate don't read GITHUB_TOKEN concurrently.
        unsafe { std::env::remove_var("GITHUB_TOKEN") };
        let err = GitHub::from_env().err().unwrap();
        assert!(err.to_string().contains("GITHUB_TOKEN is not set"));
    }
}

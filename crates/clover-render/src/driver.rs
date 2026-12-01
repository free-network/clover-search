//! Headless Chromium driver (DESIGN.md §13): loads a website through its own [`Proxy`],
//! explores its views breadth-first (routes, then clicks) and returns a [`Render`].
//!
//! The node serves a site as a *shell* page that runs the app in a sandboxed iframe
//! (`?__sandbox=1`, opaque origin). Chromium is started with sandboxed-iframe and
//! site-per-process isolation off, so that iframe stays in the page's renderer and one
//! CDP session reaches it: the driver finds the frame in `Page.getFrameTree`, creates an
//! isolated world in it and runs its scripts there (same DOM, separate JS globals, so the
//! app cannot see or tamper with them).

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chromiumoxide::cdp::browser_protocol::browser::{
    SetDownloadBehaviorBehavior, SetDownloadBehaviorParams,
};
use chromiumoxide::cdp::browser_protocol::fetch::{
    self, ContinueRequestParams, EventRequestPaused, FailRequestParams, RequestPattern,
};
use chromiumoxide::cdp::browser_protocol::network::{
    ErrorReason, EventLoadingFailed, EventLoadingFinished, EventRequestWillBeSent,
    EventWebSocketFrameReceived, EventWebSocketFrameSent, LoaderId, ResourceType,
};
use chromiumoxide::cdp::browser_protocol::page::{
    CreateIsolatedWorldParams, DialogType, EventJavascriptDialogOpening, Frame, FrameId, FrameTree,
    GetFrameTreeParams, HandleJavaScriptDialogParams, NavigateParams,
};
use chromiumoxide::cdp::browser_protocol::target::{
    CloseTargetParams, CreateBrowserContextParams, CreateTargetParams, EventTargetCreated,
};
use chromiumoxide::cdp::js_protocol::runtime::{EvaluateParams, ExecutionContextId};
use chromiumoxide::{Browser, BrowserConfig, Page};
use futures::{Stream, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::proxy::Proxy;
use crate::{Render, View};

/// Exploration bounds for one site.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Stop after this many recorded views.
    pub max_views: usize,
    /// Stop after this much time on one site.
    pub max_time: Duration,
    /// A view is settled after this long without network activity or DOM text changes.
    pub settle: Duration,
    /// Longest wait for one view to settle; it is read as it is after that.
    pub view_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_views: 50,
            max_time: Duration::from_secs(300),
            settle: Duration::from_millis(1500),
            view_timeout: Duration::from_secs(20),
        }
    }
}

/// Clickable elements tried per view.
const MAX_CLICKS: usize = 15;
/// Words a click view must add to its route's view to be recorded.
const MIN_NEW_WORDS: usize = 2;
/// Landing views up to this many words are probed for a gate click before other routes.
const GATE_MAX_WORDS: usize = 40;
/// How often a settling view is polled.
const POLL: Duration = Duration::from_millis(150);

/// Chromium flags. chromiumoxide's defaults are replaced because they turn popup blocking
/// off; popups opened without a user gesture (our clicks are synthetic) stay blocked.
const CHROME_ARGS: &[&str] = &[
    "headless=new",
    "hide-scrollbars",
    "mute-audio",
    "no-first-run",
    "no-default-browser-check",
    "disable-background-networking",
    "disable-background-timer-throttling",
    "disable-backgrounding-occluded-windows",
    "disable-renderer-backgrounding",
    "disable-breakpad",
    "disable-client-side-phishing-detection",
    "disable-component-extensions-with-background-pages",
    "disable-component-update",
    "disable-default-apps",
    "disable-dev-shm-usage",
    "disable-hang-monitor",
    "disable-sync",
    "metrics-recording-only",
    "password-store=basic",
    "use-mock-keychain",
    "lang=en-US",
    // Keep the sandboxed app iframe in its parent's renderer so the page's CDP session
    // reaches it (see the module docs). The opaque origin and the iframe sandbox still
    // apply; only the process split is off, and the browser only loads our proxied node.
    "disable-site-isolation-trials",
    "disable-features=IsolateSandboxedIframes,site-per-process,IsolateOrigins,TranslateUI",
];

/// Finds a Chromium binary: `$CHROME`, else `chromium`, `chromium-browser`,
/// `google-chrome` or `google-chrome-stable` on `PATH`.
pub fn find_chrome() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CHROME").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let path = std::env::var_os("PATH")?;
    [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
    ]
    .iter()
    .flat_map(|name| std::env::split_paths(&path).map(move |dir| dir.join(name)))
    .find(|p| p.is_file())
}

/// One headless Chromium; renders sites one at a time.
pub struct Driver {
    browser: Browser,
    handler: JoinHandle<()>,
    profile: PathBuf,
}

impl Driver {
    /// Launches headless Chromium (`chrome`, or [`find_chrome`]).
    pub async fn launch(chrome: Option<&Path>) -> Result<Driver> {
        let exe = match chrome {
            Some(p) => p.to_path_buf(),
            None => find_chrome().context(
                "no Chromium found: pass its path, set CHROME, or put chromium/google-chrome on PATH",
            )?,
        };
        // Own profile directory: chromiumoxide's default is shared by every instance.
        static N: AtomicU32 = AtomicU32::new(0);
        let profile = std::env::temp_dir().join(format!(
            "clover-render-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let config = BrowserConfig::builder()
            .chrome_executable(&exe)
            .user_data_dir(&profile)
            .disable_default_args()
            .args(CHROME_ARGS.iter().copied())
            .build()
            .map_err(|e| anyhow!("Chromium config: {e}"))?;
        let (browser, mut handler) = Browser::launch(config)
            .await
            .with_context(|| format!("launching {}", exe.display()))?;
        let handler = tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                if let Err(e) = event {
                    debug!("CDP handler: {e}");
                }
            }
        });
        Ok(Driver {
            browser,
            handler,
            profile,
        })
    }

    /// Renders one site: starts a [`Proxy`] for it, explores it in a fresh browser context
    /// and fills the [`Render`] (reads and blocked requests from the proxy log).
    pub async fn render(&self, node: &str, site: &str, limits: &Limits) -> Result<Render> {
        let proxy = Proxy::start(node, site).await?;
        let base = format!("http://{}/v1/contract/web/{site}/", proxy.addr());
        let explored = self.explore(&base, limits).await;
        let log = proxy.log();
        proxy.shutdown().await;
        let mut render = explored.with_context(|| format!("rendering {site}"))?;
        render.reads = log.reads.into_iter().filter(|id| id != site).collect();
        render.blocked = log.blocked;
        Ok(render)
    }

    /// Explores `base` in its own incognito-like browser context, disposed afterwards.
    async fn explore(&self, base: &str, limits: &Limits) -> Result<Render> {
        let context = self
            .browser
            .create_browser_context(CreateBrowserContextParams::default())
            .await?;
        let explored = async {
            let mut downloads = SetDownloadBehaviorParams::new(SetDownloadBehaviorBehavior::Deny);
            downloads.browser_context_id = Some(context.clone());
            self.browser.execute(downloads).await?;
            let mut target = CreateTargetParams::new("about:blank");
            target.browser_context_id = Some(context.clone());
            let page = self.browser.new_page(target).await?;
            let popups = self.browser.event_listener::<EventTargetCreated>().await?;
            let mut site = Site::open(page, base, limits, popups).await?;
            site.explore().await
        }
        .await;
        let disposed = self.browser.dispose_browser_context(context).await;
        let render = explored?;
        disposed.context("disposing the browser context")?;
        Ok(render)
    }

    /// Closes Chromium and removes its profile directory.
    pub async fn close(mut self) -> Result<()> {
        self.browser.close().await?;
        self.browser.wait().await?;
        self.handler.abort();
        match std::fs::remove_dir_all(&self.profile) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("removing {}", self.profile.display()))
            }
            _ => Ok(()),
        }
    }
}

/// Network activity of the page, for settling.
struct Net {
    inflight: HashSet<String>,
    last: Instant,
}

enum NetEvent {
    Start(String),
    End(String),
    Activity,
}

/// One site being explored in one page.
struct Site {
    page: Page,
    /// `http://<proxy>/v1/contract/web/<id>/`.
    base: String,
    /// `/v1/contract/web/<id>`.
    prefix: String,
    limits: Limits,
    deadline: Instant,
    net: Arc<Mutex<Net>>,
    /// Isolated world in the current app document: (frame, loader) → context.
    world: Option<((FrameId, LoaderId), ExecutionContextId)>,
    gate: Option<Gate>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Site {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// What a script reads from the app document.
#[derive(Deserialize)]
struct Seen {
    title: String,
    text: String,
    href: String,
    /// `[raw, resolved]` per `a[href]`.
    links: Vec<(String, String)>,
    /// The gate click was replayed to get here.
    #[serde(skip)]
    gated: bool,
}

/// Progress of one site's exploration.
struct Exploration {
    render: Render,
    /// Hashes of recorded view texts.
    texts: HashSet<blake3::Hash>,
    /// Routes to visit, and every route ever queued or visited.
    queue: VecDeque<String>,
    queued: HashSet<String>,
}

impl Exploration {
    /// Queues the site's routes among `seen`'s links.
    fn enqueue(&mut self, prefix: &str, seen: &Seen) {
        for (_, resolved) in &seen.links {
            if let Some(route) = route_of(prefix, resolved)
                && self.queued.insert(route.clone())
            {
                self.queue.push_back(route);
            }
        }
    }
}

/// A recorded route view whose clicks are still to be tried.
struct Clickable {
    /// As loaded, and as the app reported it.
    route: String,
    here: String,
    text: String,
    /// Clicks that led to the view (the gate click, if any).
    base: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Clicks {
    Done,
    Gate,
    Exhausted,
}

/// A click on the landing view that unlocks the app (e.g. "Continue as a guest" while
/// the proxy refuses the identity delegate), replayed whenever a load shows the gate.
/// At most one per site: gates behind gates are not followed.
struct Gate {
    text: String,
    words: HashSet<String>,
    label: String,
    nth: usize,
}

impl Gate {
    /// The heuristic: a click on the landing view is the gate when the view it leads to
    /// (same route) has at least 3× the landing's words and at least 80% of its words
    /// do not occur in the landing text.
    fn detect(landing: &str, after: &str) -> bool {
        let gate: HashSet<&str> = landing.split(' ').collect();
        let words: Vec<&str> = after.split(' ').collect();
        let new = words.iter().filter(|w| !gate.contains(*w)).count();
        words.len() >= 3 * landing.split(' ').count() && new * 5 >= words.len() * 4
    }

    /// A loaded view shows the gate: the gate's text, or its button label with at least
    /// 80% of the words being the gate's (the gate with a changing detail).
    fn shows(&self, text: &str) -> bool {
        if text == self.text {
            return true;
        }
        let words: Vec<&str> = text.split(' ').collect();
        let known = words.iter().filter(|w| self.words.contains(**w)).count();
        text.contains(&self.label) && known * 5 >= words.len() * 4
    }
}

impl Site {
    /// Installs the page guards (request filter, dialogs, popups, network tracking).
    async fn open(
        page: Page,
        base: &str,
        limits: &Limits,
        popups: impl Stream<Item = Arc<EventTargetCreated>> + Send + Unpin + 'static,
    ) -> Result<Site> {
        let origin = base[..base[7..].find('/').context("base URL")? + 7].to_string();
        let prefix = base[origin.len()..].trim_end_matches('/').to_string();
        let net = Arc::new(Mutex::new(Net {
            inflight: HashSet::new(),
            last: Instant::now(),
        }));
        let mut tasks = Vec::new();

        // Requests: the site's documents and anything else from the proxy; nothing else
        // (no navigation to other sites or contracts, no requests to the outside).
        let mut paused = page.event_listener::<EventRequestPaused>().await?;
        let p = page.clone();
        let (o, pre) = (origin.clone(), prefix.clone());
        tasks.push(tokio::spawn(async move {
            while let Some(ev) = paused.next().await {
                let path = ev
                    .request
                    .url
                    .strip_prefix(&o)
                    .filter(|r| r.starts_with('/'));
                let allowed = path.is_some_and(|path| {
                    ev.resource_type != ResourceType::Document || route_of(&pre, path).is_some()
                });
                let id = ev.request_id.clone();
                let done = if allowed {
                    p.execute(ContinueRequestParams::new(id)).await.map(drop)
                } else {
                    debug!("blocked {:?} {}", ev.resource_type, ev.request.url);
                    p.execute(FailRequestParams::new(id, ErrorReason::BlockedByClient))
                        .await
                        .map(drop)
                };
                if let Err(e) = done {
                    debug!("request filter: {e}");
                }
            }
        }));
        let pattern = RequestPattern {
            url_pattern: Some("*".into()),
            ..Default::default()
        };
        page.execute(fetch::EnableParams {
            patterns: Some(vec![pattern]),
            handle_auth_requests: None,
        })
        .await?;

        // Dialogs are dismissed; `beforeunload` is accepted so navigation proceeds.
        let mut dialogs = page
            .event_listener::<EventJavascriptDialogOpening>()
            .await?;
        let p = page.clone();
        tasks.push(tokio::spawn(async move {
            while let Some(ev) = dialogs.next().await {
                let accept = ev.r#type == DialogType::Beforeunload;
                if let Err(e) = p.execute(HandleJavaScriptDialogParams::new(accept)).await {
                    debug!("dialog: {e}");
                }
            }
        }));

        // Popups (backstop: synthetic clicks don't open them with popup blocking on).
        let p = page.clone();
        let opener = page.target_id().clone();
        let mut popups = popups;
        tasks.push(tokio::spawn(async move {
            while let Some(ev) = popups.next().await {
                if ev.target_info.opener_id.as_ref() == Some(&opener) {
                    debug!("closing popup {}", ev.target_info.url);
                    let close = CloseTargetParams::new(ev.target_info.target_id.clone());
                    if let Err(e) = p.execute(close).await {
                        debug!("closing popup: {e}");
                    }
                }
            }
        }));

        let events = futures::stream::select_all([
            page.event_listener::<EventRequestWillBeSent>()
                .await?
                .map(|e| NetEvent::Start(e.request_id.inner().clone()))
                .boxed(),
            page.event_listener::<EventLoadingFinished>()
                .await?
                .map(|e| NetEvent::End(e.request_id.inner().clone()))
                .boxed(),
            page.event_listener::<EventLoadingFailed>()
                .await?
                .map(|e| NetEvent::End(e.request_id.inner().clone()))
                .boxed(),
            page.event_listener::<EventWebSocketFrameSent>()
                .await?
                .map(|_| NetEvent::Activity)
                .boxed(),
            page.event_listener::<EventWebSocketFrameReceived>()
                .await?
                .map(|_| NetEvent::Activity)
                .boxed(),
        ]);
        let n = net.clone();
        tasks.push(tokio::spawn(events.for_each(move |event| {
            let mut net = n.lock().expect("net lock");
            net.last = Instant::now();
            match event {
                NetEvent::Start(id) => {
                    net.inflight.insert(id);
                }
                NetEvent::End(id) => {
                    net.inflight.remove(&id);
                }
                NetEvent::Activity => {}
            }
            futures::future::ready(())
        })));

        Ok(Site {
            page,
            base: base.to_string(),
            prefix,
            limits: limits.clone(),
            deadline: Instant::now() + limits.max_time,
            net,
            world: None,
            gate: None,
            tasks,
        })
    }

    /// Routes first, breadth-first over links; a route's clicks are tried only when no
    /// route is waiting, so the limits go to covering routes before clicked states.
    async fn explore(&mut self) -> Result<Render> {
        let mut x = Exploration {
            render: Render::default(),
            texts: HashSet::new(),
            queue: VecDeque::from([String::new()]),
            queued: HashSet::from([String::new()]),
        };
        let mut pending: VecDeque<Clickable> = VecDeque::new();
        while !x.queue.is_empty() || !pending.is_empty() {
            if self.exhausted(&x.render) {
                x.render.truncated = true;
                break;
            }
            let Some(route) = x.queue.pop_front() else {
                let c = pending.pop_front().expect("pending clicks");
                if self.clicks(&mut x, &c, false).await? == Clicks::Exhausted {
                    x.render.truncated = true;
                    break;
                }
                continue;
            };
            let landing = route.is_empty();
            let seen = match self.load(&route).await {
                Ok(Some(seen)) => seen,
                Ok(None) if landing => bail!("{}: the app frame never appeared", self.base),
                Ok(None) => {
                    warn!("{}{route}: no app frame", self.base);
                    continue;
                }
                Err(e) if landing => return Err(e),
                Err(e) => {
                    warn!("{}{route}: {e:#}", self.base);
                    continue;
                }
            };
            // The app may have rewritten the route (e.g. `""` → `#/home`).
            let here = route_of(&self.prefix, &seen.href).unwrap_or_else(|| route.clone());
            x.queued.insert(here.clone());
            x.enqueue(&self.prefix, &seen);
            // Behind a gate the route's view is the state after the gate click.
            let base: Vec<String> = match &self.gate {
                Some(gate) if seen.gated => vec![gate.label.clone()],
                _ => Vec::new(),
            };
            let c = Clickable {
                route: route.clone(),
                here,
                text: seen.text.clone(),
                base,
            };
            if !record(&mut x.render, &mut x.texts, &c.here, c.base.clone(), seen) {
                continue;
            }
            // Probe a short landing for a gate right away: behind one, every other route
            // would only show the gate.
            if landing && self.gate.is_none() && c.text.split(' ').count() <= GATE_MAX_WORDS {
                match self.clicks(&mut x, &c, true).await? {
                    Clicks::Gate => {
                        // Explore the landing again, now behind the gate.
                        x.queue.push_front(route);
                        continue;
                    }
                    Clicks::Exhausted => {
                        x.render.truncated = true;
                        break;
                    }
                    Clicks::Done => {}
                }
            }
            pending.push_back(c);
        }
        Ok(x.render)
    }

    /// Clicks each candidate of `c`'s view, reloading the route before each. With
    /// `probe` (the route was just loaded) it only looks for the gate and records
    /// nothing; the clicks are redone in their turn.
    async fn clicks(&mut self, x: &mut Exploration, c: &Clickable, probe: bool) -> Result<Clicks> {
        if !probe && self.load(&c.route).await?.is_none() {
            return Ok(Clicks::Done);
        }
        let mut candidates: Vec<(String, usize)> =
            serde_json::from_value(self.eval_required(&list_js()).await?)?;
        candidates.truncate(MAX_CLICKS);
        // A click only counts when it shows words its route's view lacks; this drops
        // states like "Copied!" or a ticking counter.
        let route_words: HashSet<&str> = c.text.split(' ').collect();
        let mut fresh = true;
        for (label, nth) in candidates {
            if self.exhausted(&x.render) {
                return Ok(Clicks::Exhausted);
            }
            if !fresh && self.load(&c.route).await?.is_none() {
                continue;
            }
            fresh = false;
            if self.eval(&click_js(&label, nth)?).await? != Some(Value::Bool(true)) {
                continue;
            }
            self.settle().await?;
            let Some(after) = self.read().await? else {
                continue;
            };
            x.enqueue(&self.prefix, &after);
            let now = route_of(&self.prefix, &after.href).unwrap_or_else(|| c.here.clone());
            if now != c.here {
                if x.queued.insert(now.clone()) {
                    x.queue.push_back(now);
                }
                continue;
            }
            if probe {
                if Gate::detect(&c.text, &after.text) {
                    debug!("{}: gate click {label:?}", self.base);
                    self.gate = Some(Gate {
                        words: c.text.split(' ').map(str::to_string).collect(),
                        text: c.text.clone(),
                        label,
                        nth,
                    });
                    return Ok(Clicks::Gate);
                }
                continue;
            }
            let new = after
                .text
                .split(' ')
                .filter(|w| !route_words.contains(w))
                .count();
            if new >= MIN_NEW_WORDS {
                let clicks = c.base.iter().cloned().chain([label]).collect();
                record(&mut x.render, &mut x.texts, &c.here, clicks, after);
            }
        }
        Ok(Clicks::Done)
    }

    fn exhausted(&self, render: &Render) -> bool {
        render.views.len() >= self.limits.max_views || Instant::now() >= self.deadline
    }

    /// Loads `route` fresh (via `about:blank`, so a `#` route is a real reload), settles
    /// and reads it, passing the gate when it shows; `None` when no app frame showed up.
    async fn load(&mut self, route: &str) -> Result<Option<Seen>> {
        self.page
            .execute(NavigateParams::new("about:blank"))
            .await?;
        self.world = None;
        self.net.lock().expect("net lock").inflight.clear();
        let url = format!("{}{route}", self.base);
        let nav = self.page.execute(NavigateParams::new(url.clone())).await?;
        if let Some(err) = &nav.result.error_text {
            bail!("loading {url}: {err}");
        }
        if !self.settle().await? {
            debug!("{url}: not settled after {:?}", self.limits.view_timeout);
        }
        let Some(seen) = self.read().await? else {
            return Ok(None);
        };
        let Some(gate) = self.gate.as_ref().filter(|g| g.shows(&seen.text)) else {
            return Ok(Some(seen));
        };
        let click = click_js(&gate.label, gate.nth)?;
        if self.eval(&click).await? != Some(Value::Bool(true)) {
            debug!("{url}: gate button not found");
            return Ok(Some(seen));
        }
        self.settle().await?;
        Ok(self.read().await?.map(|seen| Seen {
            gated: true,
            ..seen
        }))
    }

    /// Waits until the app document is loaded, its text and DOM are unchanged and the
    /// network is idle for `settle`; false when `view_timeout` (or the site deadline)
    /// came first.
    async fn settle(&mut self) -> Result<bool> {
        let start = Instant::now();
        let deadline = (start + self.limits.view_timeout).min(self.deadline);
        let (mut last, mut changed) = (None, start);
        loop {
            let snap = self.eval(SNAPSHOT_JS).await?;
            let now = Instant::now();
            if snap != last {
                last = snap;
                changed = now;
            }
            let loaded = last.as_ref().is_some_and(|s| s["ready"] == "complete");
            let idle = {
                let net = self.net.lock().expect("net lock");
                net.inflight.is_empty() && now - net.last >= self.limits.settle
            };
            if loaded && idle && now - changed >= self.limits.settle {
                return Ok(true);
            }
            if now >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn read(&mut self) -> Result<Option<Seen>> {
        match self.eval(READ_JS).await? {
            Some(v) => Ok(Some(
                serde_json::from_value(v).context("reading the app document")?,
            )),
            None => Ok(None),
        }
    }

    async fn eval_required(&mut self, js: &str) -> Result<Value> {
        self.eval(js).await?.context("the app frame went away")
    }

    /// Evaluates `js` in an isolated world of the app frame; `None` when there is no app
    /// frame (yet) or it navigated away during the call.
    async fn eval(&mut self, js: &str) -> Result<Option<Value>> {
        let tree = self.page.execute(GetFrameTreeParams::default()).await?;
        let Some(frame) = app_frame(&tree.result.frame_tree) else {
            return Ok(None);
        };
        let key = (frame.id.clone(), frame.loader_id.clone());
        let context = match &self.world {
            Some((k, context)) if *k == key => *context,
            _ => {
                let mut world = CreateIsolatedWorldParams::new(frame.id.clone());
                world.world_name = Some("clover-render".into());
                match self.page.execute(world).await {
                    Ok(r) => {
                        self.world = Some((key, r.result.execution_context_id));
                        r.result.execution_context_id
                    }
                    Err(e) => {
                        debug!("isolated world: {e}");
                        return Ok(None);
                    }
                }
            }
        };
        let params = EvaluateParams::builder()
            .expression(js)
            .context_id(context)
            .return_by_value(true)
            .await_promise(true)
            .build()
            .map_err(|e| anyhow!("{e}"))?;
        match self.page.execute(params).await {
            Ok(r) => {
                if let Some(ex) = &r.result.exception_details {
                    let detail = ex.exception.as_ref().and_then(|e| e.description.clone());
                    bail!(
                        "script failed in the app frame: {} {}",
                        ex.text,
                        detail.unwrap_or_default()
                    );
                }
                Ok(Some(r.result.result.value.clone().unwrap_or(Value::Null)))
            }
            Err(e) => {
                debug!("evaluate: {e}");
                self.world = None;
                Ok(None)
            }
        }
    }
}

/// Appends a view unless its text is empty or already recorded.
fn record(
    render: &mut Render,
    texts: &mut HashSet<blake3::Hash>,
    route: &str,
    clicks: Vec<String>,
    seen: Seen,
) -> bool {
    if seen.text.is_empty() || !texts.insert(blake3::hash(seen.text.as_bytes())) {
        return false;
    }
    let mut links: Vec<String> = Vec::new();
    for (raw, _) in seen.links {
        if !links.contains(&raw) {
            links.push(raw);
        }
    }
    render.views.push(View {
        route: route.to_string(),
        clicks,
        title: seen.title,
        text: seen.text,
        links,
    });
    true
}

/// The node's app iframe: the first frame below the top whose URL carries `__sandbox=1`.
fn app_frame(tree: &FrameTree) -> Option<&Frame> {
    let children = tree.child_frames.as_deref().unwrap_or_default();
    children
        .iter()
        .find(|c| c.frame.url.contains("__sandbox=1"))
        .map(|c| &c.frame)
        .or_else(|| children.iter().find_map(app_frame))
}

/// Route of `url` (absolute, or a path from `/`) inside the site at `prefix`
/// (`/v1/contract/web/<id>`): path, query without the node's `__sandbox` flag, and a
/// non-empty fragment. `None` for anything outside the site.
fn route_of(prefix: &str, url: &str) -> Option<String> {
    let path = match url.split_once("://") {
        Some((_, rest)) => &rest[rest.find('/')?..],
        None if url.starts_with('/') => url,
        None => return None,
    };
    let rest = path.strip_prefix(prefix)?;
    let rest = match rest.as_bytes().first() {
        None => "",
        Some(b'/') => &rest[1..],
        Some(b'?' | b'#') => rest,
        Some(_) => return None, // another id sharing the prefix
    };
    let (path_query, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (path, query) = path_query.split_once('?').unwrap_or((path_query, ""));
    let query: Vec<&str> = query
        .split('&')
        .filter(|kv| !kv.is_empty() && !kv.starts_with("__sandbox"))
        .collect();
    let mut route = path.to_string();
    if !query.is_empty() {
        route.push('?');
        route.push_str(&query.join("&"));
    }
    if !fragment.is_empty() {
        route.push('#');
        route.push_str(fragment);
    }
    Some(route)
}

/// State that changes while a view is still building. The observer counts text-relevant
/// DOM mutations (attribute churn from animations is ignored).
const SNAPSHOT_JS: &str = r#"(() => {
  if (!globalThis.__cloverMutations) {
    globalThis.__cloverMutations = { n: 0 };
    new MutationObserver(r => { globalThis.__cloverMutations.n += r.length; })
      .observe(document, { subtree: true, childList: true, characterData: true });
  }
  const b = document.body;
  return { m: globalThis.__cloverMutations.n, ready: document.readyState, href: location.href,
           len: b ? b.innerText.length : -1, title: document.title };
})()"#;

const READ_JS: &str = r#"(() => {
  const norm = s => (s || '').replace(/\s+/g, ' ').trim();
  return {
    title: norm(document.title),
    text: norm(document.body ? document.body.innerText : ''),
    href: location.href,
    links: [...document.querySelectorAll('a[href]')].map(a => [a.getAttribute('href'), a.href]),
  };
})()"#;

/// Visible clickables that are not plain links, innermost only, as `[label, element]`.
const CANDIDATES_JS: &str = r##"(() => {
  const sel = 'button,[role=button],[role=tab],[role=link],a:not([href]),a[href=""],a[href="#"],'
    + 'a[href^="javascript:"],[onclick],summary';
  const norm = s => (s || '').replace(/\s+/g, ' ').trim();
  const out = [];
  for (const el of document.querySelectorAll(sel)) {
    if (el.disabled || el.querySelector(sel)) continue;
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0 || getComputedStyle(el).visibility === 'hidden') continue;
    const label = (norm(el.innerText) || norm(el.getAttribute('aria-label')) || norm(el.title)).slice(0, 80);
    if (label) out.push([label, el]);
  }
  return out;
})()"##;

/// `[label, n]` per candidate: the n-th candidate with that label.
fn list_js() -> String {
    format!(
        "(() => {{ const seen = {{}}; return {CANDIDATES_JS}.map(([l]) => \
         [l, seen[l] = (seen[l] ?? -1) + 1]); }})()"
    )
}

fn click_js(label: &str, nth: usize) -> Result<String> {
    let label = serde_json::to_string(label)?;
    Ok(format!(
        "(() => {{ const c = {CANDIDATES_JS}.filter(([l]) => l === {label})[{nth}]; \
         if (!c) return false; c[1].click(); return true; }})()"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "/v1/contract/web/Abc";

    #[test]
    fn routes() {
        let base = "http://127.0.0.1:1234/v1/contract/web/Abc";
        assert_eq!(
            route_of(P, &format!("{base}/?__sandbox=1")).as_deref(),
            Some("")
        );
        assert_eq!(
            route_of(P, &format!("{base}/?__sandbox=1#about")).as_deref(),
            Some("#about")
        );
        assert_eq!(
            route_of(P, &format!("{base}/?__sandbox=1#")).as_deref(),
            Some("")
        );
        assert_eq!(
            route_of(P, &format!("{base}/p/2.html?__sandbox=1&x=1#a")).as_deref(),
            Some("p/2.html?x=1#a")
        );
        assert_eq!(route_of(P, base).as_deref(), Some(""));
        assert_eq!(route_of(P, "/v1/contract/web/Abc/x").as_deref(), Some("x"));
        assert_eq!(
            route_of(P, "http://127.0.0.1:7509/v1/contract/web/Abc/y").as_deref(),
            Some("y")
        );
        assert_eq!(route_of(P, "http://h/v1/contract/web/Abcd/"), None);
        assert_eq!(route_of(P, "http://h/v1/contract/web/Other/"), None);
        assert_eq!(route_of(P, "javascript:void(0)"), None);
        assert_eq!(route_of(P, "mailto:a@b"), None);
    }
}

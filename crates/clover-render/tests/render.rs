//! Driver tests. They need Chromium (`CHROME` or chromium/google-chrome on PATH) and
//! return early, passing, without it. The live ones also need a node on 127.0.0.1:7509.

use std::time::Duration;

use clover_render::driver::{Driver, Limits, find_chrome};
use clover_render::{Render, View};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const SITE: &str = "FakeSite1111";

/// Like the node's shell page: the app runs in a sandboxed, opaque-origin iframe at the
/// same path with `?__sandbox=1` and the shell's fragment.
const SHELL: &str = r#"<!doctype html><title>Freenet</title>
<body style="margin:0"><iframe id="app" sandbox="allow-scripts allow-forms"
 style="width:100%;height:100vh;border:0"></iframe>
<script>document.getElementById('app').src = location.pathname + '?__sandbox=1' + location.hash;</script>"#;

const INDEX: &str = r##"<!doctype html><html><head><title>Fake Site</title></head><body>
<main id="main"></main>
<a href="page2.html">Second page</a> <a href="#about">About</a>
<a href="/v1/contract/web/OtherSite222/">Other site</a>
<button id="reveal">Show more</button><p id="secret" hidden>Secret revealed text</p>
<script>
function render() {
  document.getElementById('main').textContent =
    location.hash === '#about' ? 'About this fake site' : 'Welcome to the fake site';
}
window.addEventListener('hashchange', render);
render();
setTimeout(() => document.getElementById('main').append(' (loaded late)'), 400);
document.getElementById('reveal').onclick = () => { document.getElementById('secret').hidden = false; };
</script></body></html>"##;

const PAGE2: &str = r#"<!doctype html><title>Page Two</title><p>This is page two</p>"#;

const GATED: &str = "GatedSite333";

/// Shows a gate on every load (as Freefold does while its identity delegate is refused);
/// "Continue" reveals the app, whose `#inner` route has a button revealing more text.
const GATE: &str = r##"<!doctype html><title>Gated</title><body>
<div id="gate">Restoring identity... <button id="go">Continue</button></div>
<div id="app" hidden></div>
<script>
const app = document.getElementById('app');
function render() {
  app.innerHTML = location.hash === '#inner'
    ? '<p>Inner room with many words of real content written here for testing</p>'
      + '<button id="more">Expand</button><p id="x" hidden>Hidden inner details revealed now</p>'
    : '<p>Front page of the gated app with plenty of words about communities and posts</p>'
      + '<a href="#inner">Inner room</a>';
  const more = document.getElementById('more');
  if (more) more.onclick = () => { document.getElementById('x').hidden = false; };
}
document.getElementById('go').onclick = () => {
  document.getElementById('gate').remove();
  app.hidden = false;
  render();
};
</script></body></html>"##;

/// Minimal HTTP/1.1 server (one request per connection) for the fake site.
async fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0; 8192];
                let mut len = 0;
                while !buf[..len].windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf[len..]).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => len += n,
                    }
                }
                let head = String::from_utf8_lossy(&buf[..len]);
                let target = head.split(' ').nth(1).unwrap_or("/");
                let (path, query) = target.split_once('?').unwrap_or((target, ""));
                let page = |site: &str| {
                    path.strip_prefix(&format!("/v1/contract/web/{site}/"))
                        .map(str::to_string)
                };
                let sandbox = query.contains("__sandbox=1");
                let body = match (page(SITE).as_deref(), page(GATED).as_deref(), sandbox) {
                    (Some(""), _, true) => Some(INDEX),
                    (Some("page2.html"), _, true) => Some(PAGE2),
                    (_, Some(""), true) => Some(GATE),
                    (Some(_), _, false) | (_, Some(_), false) => Some(SHELL),
                    _ => None,
                };
                let resp = match body {
                    Some(b) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                        b.len()
                    ),
                    None => {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .into()
                    }
                };
                let _ = conn.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

fn find<'a>(render: &'a Render, route: &str, clicks: &[&str]) -> &'a View {
    render
        .views
        .iter()
        .find(|v| v.route == route && v.clicks == clicks)
        .unwrap_or_else(|| panic!("no view {route:?} {clicks:?} in {:#?}", render.views))
}

fn summary(render: &Render) {
    for v in &render.views {
        let text: String = v.text.chars().take(200).collect();
        eprintln!(
            "- route {:?} clicks {:?} title {:?}\n  {text}",
            v.route, v.clicks, v.title
        );
    }
    eprintln!(
        "truncated {} reads {:?} blocked {:?}",
        render.truncated, render.reads, render.blocked
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn explores_fake_site() {
    if find_chrome().is_none() {
        eprintln!("skipped: no Chromium (set CHROME or put chromium/google-chrome on PATH)");
        return;
    }
    let node = serve().await;
    let driver = Driver::launch(None).await.unwrap();
    let limits = Limits {
        settle: Duration::from_millis(600),
        view_timeout: Duration::from_secs(10),
        ..Limits::default()
    };
    let render = driver.render(&node, SITE, &limits).await.unwrap();
    driver.close().await.unwrap();
    summary(&render);

    let landing = &render.views[0];
    assert_eq!((landing.route.as_str(), landing.clicks.len()), ("", 0));
    assert_eq!(landing.title, "Fake Site");
    assert!(
        landing
            .text
            .starts_with("Welcome to the fake site (loaded late)"),
        "{}",
        landing.text
    );
    assert!(!landing.text.contains("Secret"));
    assert_eq!(
        landing.links,
        ["page2.html", "#about", "/v1/contract/web/OtherSite222/"].map(String::from)
    );
    assert!(
        find(&render, "", &["Show more"])
            .text
            .contains("Secret revealed text")
    );
    assert_eq!(find(&render, "page2.html", &[]).text, "This is page two");
    assert!(
        find(&render, "#about", &[])
            .text
            .starts_with("About this fake site")
    );
    assert!(render.views.iter().all(|v| !v.route.contains("OtherSite")));
    // Routes come before clicked states.
    let first_click = render
        .views
        .iter()
        .position(|v| !v.clicks.is_empty())
        .unwrap();
    assert!(
        render.views[first_click..]
            .iter()
            .all(|v| !v.clicks.is_empty())
    );
    assert!(!render.truncated);

    let limited = Limits {
        max_views: 2,
        ..limits
    };
    let driver = Driver::launch(None).await.unwrap();
    let render = driver.render(&node, SITE, &limited).await.unwrap();
    driver.close().await.unwrap();
    // Out of views: the linked route was visited, no click was.
    assert_eq!(render.views.len(), 2);
    assert_eq!(
        (render.views[1].route.as_str(), render.views[1].clicks.len()),
        ("page2.html", 0)
    );
    assert!(render.truncated);
}

#[tokio::test(flavor = "multi_thread")]
async fn replays_gate() {
    if find_chrome().is_none() {
        eprintln!("skipped: no Chromium (set CHROME or put chromium/google-chrome on PATH)");
        return;
    }
    let node = serve().await;
    let driver = Driver::launch(None).await.unwrap();
    let limits = Limits {
        settle: Duration::from_millis(600),
        view_timeout: Duration::from_secs(10),
        ..Limits::default()
    };
    let render = driver.render(&node, GATED, &limits).await.unwrap();
    driver.close().await.unwrap();
    summary(&render);

    assert_eq!(
        find(&render, "", &[]).text,
        "Restoring identity... Continue"
    );
    assert!(
        find(&render, "", &["Continue"])
            .text
            .starts_with("Front page of the gated app")
    );
    let inner = find(&render, "#inner", &["Continue"]);
    assert!(
        inner.text.starts_with("Inner room with many words"),
        "{}",
        inner.text
    );
    let expanded = find(&render, "#inner", &["Continue", "Expand"]);
    assert!(expanded.text.contains("Hidden inner details revealed now"));
    assert_eq!(render.views.len(), 4);
    assert!(!render.truncated);
}

async fn live(site: &str) {
    if find_chrome().is_none() {
        eprintln!("skipped: no Chromium");
        return;
    }
    let driver = Driver::launch(None).await.unwrap();
    let render = driver
        .render("http://127.0.0.1:7509", site, &Limits::default())
        .await;
    driver.close().await.unwrap();
    let render = render.unwrap();
    summary(&render);
    assert!(render.views.iter().any(|v| !v.text.is_empty()));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Freenet node on 127.0.0.1:7509"]
async fn live_freefold() {
    live("BQSfdAxj696VenpLbU549RUmHCwETkGmtAJaGfZMHyfS").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Freenet node on 127.0.0.1:7509"]
async fn live_clover_ui() {
    live("933fpshxJ83kA3CAPRqLqqPJge1bbdbZtqLwDAfZsEvN").await;
}

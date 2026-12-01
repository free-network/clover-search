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
                let prefix = format!("/v1/contract/web/{SITE}/");
                let page = path.strip_prefix(&prefix);
                let body = match (page, query.contains("__sandbox=1")) {
                    (Some(""), true) => Some(INDEX),
                    (Some("page2.html"), true) => Some(PAGE2),
                    (Some(_), false) => Some(SHELL),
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
    assert!(!render.truncated);

    let limited = Limits {
        max_views: 2,
        ..limits
    };
    let driver = Driver::launch(None).await.unwrap();
    let render = driver.render(&node, SITE, &limited).await.unwrap();
    driver.close().await.unwrap();
    assert_eq!(render.views.len(), 2);
    assert!(render.truncated);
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

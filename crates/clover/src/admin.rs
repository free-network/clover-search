//! `clover-search admin` (DESIGN.md §14): the reports queue as a server-rendered Dioxus
//! page, decided with plain form posts, and the poll of the reports inbox. It serves on
//! localhost only; Cloudflare Access in front does the authentication.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::{Form, Path, Query, State};
use axum::response::{Html, IntoResponse, Redirect};
use axum::routing::{get, post};
use clover_crawl::reports::{self, moderation};
use clover_crawl::store::{ReportRow, Store};
use dioxus::prelude::*;

type Shared = Arc<Mutex<Store>>;

/// Serve the admin UI on `addr` until the process ends.
pub async fn serve(store: Shared, addr: SocketAddr) -> Result<()> {
    let app = Router::new()
        .route("/", get(index))
        .route("/reports/{id}/{decision}", post(decide))
        .route("/settings/llm", post(set_llm))
        .with_state(store);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    tracing::info!(%addr, "admin UI listening");
    axum::serve(listener, app).await?;
    Ok(())
}

/// Deploy the reports inbox, then poll it every `interval` until the process ends.
/// A failed round (node down, …) is logged and retried on a fresh connection.
pub async fn poll_forever(
    store: Shared,
    node: crate::NodeArgs,
    seed: [u8; 32],
    app_path: String,
    interval: Duration,
    llm: Option<clover_crawl::llm::Llm>,
) -> Result<()> {
    let key = reports::owner_key(&seed);
    let reader = node.connect();
    let mut inbox: Option<sealed_inbox::node::Node> = None;
    let mut refreshed = Instant::now();
    loop {
        let round = async {
            if inbox.is_none() {
                let mut fresh = sealed_inbox::node::Node::connect(&node.node)
                    .await
                    .map_err(anyhow::Error::msg)?;
                let (inbox_key, pointer) = fresh
                    .deploy(&key, reports::INBOX)
                    .await
                    .map_err(anyhow::Error::msg)?;
                tracing::info!(inbox = %inbox_key.id(), pointer = %pointer.id(), "reports inbox deployed");
                refreshed = Instant::now();
                inbox = Some(fresh);
            }
            let conn = inbox.as_mut().expect("connected");
            // The node's copy of a subscribed contract can go stale: re-announce it.
            if refreshed.elapsed() >= sealed_inbox::node::REFRESH {
                conn.refresh(&key, reports::INBOX)
                    .await
                    .map_err(anyhow::Error::msg)?;
                refreshed = Instant::now();
            }
            reports::poll(conn, &key, &store, &reader, &app_path, llm.as_ref()).await
        };
        match round.await {
            Ok(0) => {}
            Ok(n) => tracing::info!(reports = n, "reports stored"),
            Err(e) => {
                tracing::warn!("reports inbox: {e:#}");
                inbox = None;
            }
        }
        tokio::time::sleep(interval).await;
    }
}

#[derive(serde::Deserialize)]
struct Filter {
    status: Option<String>,
}

async fn index(
    State(store): State<Shared>,
    Query(f): Query<Filter>,
) -> Result<Html<String>, Error> {
    let status = f.status.unwrap_or_else(|| "pending".into());
    let (rows, llm) = {
        let s = store.lock().expect("not poisoned");
        let filter = (status != "all").then_some(status.as_str());
        (s.reports(filter, 500)?, moderation::enabled(&s)?)
    };
    Ok(Html(page(&status, &rows, llm)))
}

async fn decide(
    State(store): State<Shared>,
    Path((id, decision)): Path<(String, String)>,
) -> Result<Redirect, Error> {
    let accept = match decision.as_str() {
        "accept" => true,
        "reject" => false,
        other => return Err(anyhow::anyhow!("unknown decision {other:?}").into()),
    };
    let now = clover_crawl::crawl::unix_now();
    let found = store
        .lock()
        .expect("not poisoned")
        .decide_report(&id, accept, "admin", now)?;
    if !found {
        return Err(anyhow::anyhow!("no report {id}").into());
    }
    tracing::info!(%id, accept, "report decided");
    Ok(Redirect::to("/"))
}

#[derive(serde::Deserialize)]
struct Toggle {
    on: Option<String>,
}

async fn set_llm(State(store): State<Shared>, Form(t): Form<Toggle>) -> Result<Redirect, Error> {
    let on = t.on.is_some();
    moderation::set_enabled(&store.lock().expect("not poisoned"), on)?;
    tracing::info!(on, "LLM moderation toggled");
    Ok(Redirect::to("/"))
}

/// An error page with the cause, logged.
struct Error(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for Error {
    fn from(e: E) -> Self {
        Error(e.into())
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> axum::response::Response {
        tracing::error!("admin: {:#}", self.0);
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("{:#}", self.0),
        )
            .into_response()
    }
}

const STYLE: &str = "body{font:15px/1.45 system-ui,sans-serif;margin:1.5rem;color:#2a1a1b;background:#fffaf7}
h1{color:#85131d;font-size:1.3rem}nav a{margin-right:.8rem}table{border-collapse:collapse;width:100%}
td,th{border-bottom:1px solid #eadad6;padding:.45rem .5rem;text-align:left;vertical-align:top}
th{font-size:.8rem;color:#5c4547;text-transform:uppercase}.k{font-weight:700}.csam{color:#a91f2b}
.v{color:#276b32;font-weight:600}.u{color:#5c4547}.mono{font-family:ui-monospace,monospace;font-size:.8rem;word-break:break-all}
form{display:inline}button{font:inherit;padding:.2rem .6rem;border-radius:.4rem;border:1px solid #a91f2b;background:#fff;color:#a91f2b;cursor:pointer}
button.accept{background:#a91f2b;color:#fff}.box{background:#fff;border:1px solid #eadad6;border-radius:.6rem;padding:.6rem .9rem;margin:.8rem 0}
.note{white-space:pre-wrap}.muted{color:#5c4547;font-size:.85rem}";

fn page(status: &str, rows: &[ReportRow], llm: bool) -> String {
    let filters = ["pending", "accepted", "rejected", "all"];
    let body = rsx! {
        h1 { "clover-search reports" }
        nav {
            for f in filters {
                if f == status {
                    strong { style: "margin-right:.8rem", "{f}" }
                } else {
                    a { href: "/?status={f}", "{f}" }
                }
            }
        }
        div { class: "box",
            form { method: "post", action: "/settings/llm",
                label {
                    input { r#type: "checkbox", name: "on", checked: llm }
                    " LLM moderation of new reports "
                }
                button { r#type: "submit", "Save" }
            }
            p { class: "muted",
                "Off: every report waits here. The moderation call is a stub for now, so new reports wait either way. "
                "CSAM reports are only collected: reported media is never loaded here or sent to the LLM."
            }
        }
        if rows.is_empty() {
            p { "No {status} reports." }
        } else {
            table {
                tr {
                    th { "Received" }
                    th { "Kind" }
                    th { "Target" }
                    th { "Note" }
                    th { "Reporter" }
                    th { "Status" }
                    th {}
                }
                for r in rows {
                    {row(r)}
                }
            }
        }
    };
    let html = dioxus_ssr::render_element(body);
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>clover-search reports</title>\
         <style>{STYLE}</style></head><body>{html}</body></html>"
    )
}

fn row(r: &ReportRow) -> Element {
    let kind = r.kind.clone().unwrap_or_else(|| "?".into());
    let target = match (&r.target_contract, &r.target_item) {
        (Some(c), Some(i)) => format!("{c}/{i}"),
        (Some(c), None) => format!("{c} (whole contract)"),
        _ => "-".into(),
    };
    let received = time(r.received_at);
    let reporter = r.reporter.clone().unwrap_or_else(|| "-".into());
    let status = match (&r.decided_by, r.decided_at) {
        (Some(by), Some(at)) => format!("{} by {by}, {}", r.status, time(at)),
        _ => r.status.clone(),
    };
    let pending = r.status == "pending";
    let id = r.id.clone();
    rsx! {
        tr {
            td { class: "muted", "{received}" }
            td { class: if kind == "csam" { "k csam" } else { "k" }, "{kind}" }
            td {
                // Text only, never a link or an image: reported media is not loaded here.
                div { class: "mono", "{target}" }
                if let Some(u) = &r.url {
                    div { class: "mono muted", "{u}" }
                }
            }
            td { class: "note", "{r.note}" }
            td {
                div { class: "mono", "{reporter}" }
                if r.verified {
                    span { class: "v", "Viso, verified" }
                } else {
                    span { class: "u", "unverified" }
                }
            }
            td {
                "{status}"
                if let Some(reason) = &r.reason {
                    div { class: "muted", "{reason}" }
                }
                if let Some(llm) = &r.llm {
                    div { class: "muted mono", "LLM: {llm}" }
                }
            }
            td {
                if pending && r.kind.is_some() {
                    form { method: "post", action: "/reports/{id}/accept",
                        button { class: "accept", r#type: "submit", "Accept" }
                    }
                    " "
                    form { method: "post", action: "/reports/{id}/reject",
                        button { r#type: "submit", "Reject" }
                    }
                }
            }
        }
    }
}

/// `YYYY-MM-DD HH:MM` UTC.
fn time(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        secs / 3600,
        secs % 3600 / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_the_queue_without_media() {
        let r = ReportRow {
            id: "abc".into(),
            received_at: 1_796_515_200,
            kind: Some("csam".into()),
            target_contract: Some("GEt5QiY4GqeZXQeFjsH18R9vSnoU5efpqwHBf3HT2jZ5".into()),
            url: Some("freenet:x/<img src=y>".into()),
            note: "<script>alert(1)</script>".into(),
            reporter: Some("viso:abc".into()),
            verified: true,
            status: "pending".into(),
            ..Default::default()
        };
        let html = page("pending", &[r], false);
        assert!(html.contains("2026-12-06 00:00"));
        assert!(html.contains("/reports/abc/accept"));
        assert!(html.contains("Viso, verified"));
        // Escaped, and nothing loads media.
        assert!(!html.contains("<script>alert") && !html.contains("<img"));
        assert!(page("rejected", &[], true).contains("No rejected reports."));
    }
}

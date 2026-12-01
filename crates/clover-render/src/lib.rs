//! Render Freenet websites in headless Chromium behind a read-only proxy to the node
//! (DESIGN.md §13). [`proxy`] forwards HTTP and filters the WebSocket API; [`driver`]
//! loads a site through it, explores its views and returns a [`Render`].

pub mod driver;
pub mod proxy;

use serde::{Deserialize, Serialize};

/// Everything one render of one website saw.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Render {
    /// Views in exploration order; the first is the landing view.
    pub views: Vec<View>,
    /// Contract ids (base58) the app read through the proxy (`GET` / `SUBSCRIBE`), sorted,
    /// deduplicated, without the site itself.
    pub reads: Vec<String>,
    /// Requests the proxy refused, by operation (`put`, `update`, `delegate`, …) → count.
    pub blocked: std::collections::BTreeMap<String, u32>,
    /// Exploration stopped at a limit (views or time), not because it ran out of views.
    pub truncated: bool,
}

/// One distinct state of the app.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    /// Location inside the site, relative to `/v1/contract/web/<id>/`: path plus `#`
    /// fragment, e.g. `""` (landing), `about.html`, `#/rooms/abc`.
    pub route: String,
    /// Clicks from the route's loaded state that led here, as short labels (element text
    /// or aria-label); empty when the route alone shows it.
    pub clicks: Vec<String>,
    /// `document.title` of the app document.
    pub title: String,
    /// Visible text (`innerText`), whitespace-normalized.
    pub text: String,
    /// `href`s of links in the view, as written (not resolved).
    pub links: Vec<String>,
}

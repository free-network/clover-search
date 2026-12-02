//! The link graph page (`#graph=<id>`, DESIGN §6 "Link graph"): a crawled contract,
//! what it links to and what links to it, drawn and listed; any of them recentres.

use std::rc::Rc;

use clover_index::LinkGraph;
use dioxus::prelude::*;

use crate::app::Progress;
use crate::engine::SearchError;
use crate::graph::{self, HEIGHT, WIDTH};
use crate::link::{self, Target};
use crate::progress::Bar;

/// Contracts listed on the start page.
const START: usize = 25;

/// `graph`: `None` while it loads; `Ok(None)` when no index has one.
#[component]
pub fn GraphPage(
    graph: Option<Result<Option<Rc<LinkGraph>>, SearchError>>,
    centre: String,
    idx: Option<String>,
    bar: Bar,
    names: Vec<String>,
    on_centre: EventHandler<String>,
    retry: EventHandler<MouseEvent>,
) -> Element {
    let body = match graph {
        None => rsx! { Progress { bar, names, loading: Some("Loading the link graph") } },
        Some(Err(e)) => rsx! {
            div { class: "error", role: "alert",
                h2 { "Couldn't load the link graph" }
                p { "{e}" }
                button { class: "button", onclick: move |e| retry.call(e), "Try again" }
            }
        },
        Some(Ok(None)) => rsx! {
            p { class: "empty", "The indexes searched were built before the link graph existed." }
        },
        Some(Ok(Some(g))) => match g.find(&centre) {
            Some(c) => rsx! { Centred { graph: g.clone(), centre: c, idx, on_centre } },
            None => rsx! {
                if !centre.is_empty() {
                    div { class: "notice", role: "status",
                        "This contract is not in the link graph: it was not crawled, or it is blocked."
                    }
                }
                Start { graph: g.clone(), idx, on_centre }
            },
        },
    };
    rsx! {
        section { class: "graph-page", aria_labelledby: "graph-title",
            h1 { id: "graph-title", "Link graph" }
            p { class: "hint",
                "Which crawled contracts link to which. Pick one to see its neighbours; pick a neighbour to move on."
            }
            {body}
        }
    }
}

/// A button-like link to `id`'s graph: a real link (new tab, copy) that recentres here.
#[component]
fn NodeLink(
    graph: Rc<LinkGraph>,
    node: u32,
    idx: Option<String>,
    on_centre: EventHandler<String>,
) -> Element {
    let n = &graph.nodes[node as usize];
    let id = n.id.clone();
    let href = link::graph_hash(&id, idx.as_deref());
    rsx! {
        a {
            // Ours, not a page change: else the node shell's link interceptor turns it
            // into a navigation that closes our WebSocket.
            "data-freenet-no-intercept": "true",
            class: "graph-node-link",
            href: "{href}",
            title: "{n.id}",
            onclick: move |e| {
                e.prevent_default();
                on_centre.call(id.clone());
            },
            "{graph::label(n)}"
        }
        span { class: "badge kind", "{graph::kind_label(&n.kind)}" }
    }
}

/// The most linked-to contracts.
#[component]
fn Start(graph: Rc<LinkGraph>, idx: Option<String>, on_centre: EventHandler<String>) -> Element {
    let top = graph::top(&graph, START);
    let (nodes, links) = (graph.nodes.len(), graph.edges.len());
    rsx! {
        p { "{nodes} contracts, {links} links. The most linked-to:" }
        ol { class: "graph-list",
            for n in top {
                li { key: "{n}",
                    NodeLink { graph: graph.clone(), node: n, idx: idx.clone(), on_centre }
                }
            }
        }
    }
}

#[component]
fn Centred(
    graph: Rc<LinkGraph>,
    centre: u32,
    idx: Option<String>,
    on_centre: EventHandler<String>,
) -> Element {
    let me = &graph.nodes[centre as usize];
    let hood = graph::neighbourhood(&graph, centre);
    let placed = graph::layout(&hood);
    let (cx, cy) = (WIDTH / 2.0, HEIGHT / 2.0);
    let open = link::resolve(&format!("freenet:{}/", me.id)).ok();
    let title = graph::label(me);
    let (n_to, n_from) = (hood.links_to.len(), hood.linked_from.len());
    rsx! {
        div { class: "graph-centre",
            h2 { "{title}" }
            div { class: "meta",
                span { class: "badge kind", "{graph::kind_label(&me.kind)}" }
                code { class: "graph-id", "{me.id}" }
                if let Some(t) = open.filter(|_| me.kind == "website") {
                    a {
                        href: "{t.href()}",
                        target: "_blank",
                        rel: if matches!(t, Target::External(_)) { "noopener noreferrer" } else { "noopener" },
                        "Open ↗"
                    }
                }
            }
        }
        svg {
            class: "graph-drawing",
            view_box: "0 0 {WIDTH} {HEIGHT}",
            role: "img",
            "aria-label": "{title}: links to {n_to}, linked from {n_from}. The lists below hold them all.",
            defs {
                marker {
                    id: "graph-arrow",
                    view_box: "0 0 10 10",
                    ref_x: "10",
                    ref_y: "5",
                    marker_width: "7",
                    marker_height: "7",
                    orient: "auto-start-reverse",
                    path { d: "M0 0L10 5L0 10z", fill: "var(--graph-edge)" }
                }
            }
            for p in placed.iter() {
                {
                    // Arrows point along the link: out from the middle on the right,
                    // into it on the left; both ways on a mutual link.
                    let (x1, y1, x2, y2) = if p.right { (cx, cy, p.x, p.y) } else { (p.x, p.y, cx, cy) };
                    // Stop short of the circles.
                    let (dx, dy) = (x2 - x1, y2 - y1);
                    let len = (dx * dx + dy * dy).sqrt().max(1.0);
                    let (ux, uy) = (dx / len, dy / len);
                    let (a, b) = (if p.right { 24.0 } else { 10.0 }, if p.right { 10.0 } else { 24.0 });
                    rsx! {
                        line {
                            key: "e{p.node}",
                            class: if p.mutual { "graph-edge mutual" } else { "graph-edge" },
                            x1: "{x1 + ux * a}",
                            y1: "{y1 + uy * a}",
                            x2: "{x2 - ux * b}",
                            y2: "{y2 - uy * b}",
                            marker_end: "url(#graph-arrow)",
                            marker_start: if p.mutual { "url(#graph-arrow)" } else { "" },
                        }
                    }
                }
            }
            for p in placed.into_iter() {
                {
                    let n = &graph.nodes[p.node as usize];
                    let id = n.id.clone();
                    let label = graph::short(&graph::label(n), 24);
                    let full = graph::label(n);
                    let anchor = if p.right { "start" } else { "end" };
                    let tx = if p.right { p.x + 12.0 } else { p.x - 12.0 };
                    rsx! {
                        g {
                            key: "n{p.node}",
                            class: "graph-node kind-{n.kind}",
                            onclick: move |_| on_centre.call(id.clone()),
                            title { "{full} ({graph::kind_label(&n.kind)})" }
                            circle { cx: "{p.x}", cy: "{p.y}", r: "8" }
                            text { x: "{tx}", y: "{p.y + 4.0}", text_anchor: anchor, "{label}" }
                        }
                    }
                }
            }
            g { class: "graph-node centre kind-{me.kind}",
                circle { cx: "{cx}", cy: "{cy}", r: "22" }
                text { x: "{cx}", y: "{cy + 42.0}", text_anchor: "middle", "{graph::short(&title, 34)}" }
            }
        }
        div { class: "graph-lists",
            div {
                h3 { "Links to ({n_to})" }
                if hood.links_to.is_empty() {
                    p { class: "empty", "Nothing crawled." }
                }
                ul { class: "graph-list",
                    for n in hood.links_to.iter().copied() {
                        li { key: "{n}", NodeLink { graph: graph.clone(), node: n, idx: idx.clone(), on_centre } }
                    }
                }
            }
            div {
                h3 { "Linked from ({n_from})" }
                if hood.linked_from.is_empty() {
                    p { class: "empty", "Nothing crawled." }
                }
                ul { class: "graph-list",
                    for n in hood.linked_from.iter().copied() {
                        li { key: "{n}", NodeLink { graph: graph.clone(), node: n, idx: idx.clone(), on_centre } }
                    }
                }
            }
        }
    }
}

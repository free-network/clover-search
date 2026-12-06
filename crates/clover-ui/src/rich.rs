//! The reader's rich views (DESIGN §6 "Reader"): app text as Markdown drawn with the
//! UI's own elements, and website pages in a sandboxed iframe.

use clover_extract::rich::{self, Md};
use clover_index::{Preview, highlight};
use dioxus::prelude::*;

use crate::app::MediaPreview;
use crate::link::{self, Target};

/// `text` as Markdown, with query `terms` highlighted.
#[component]
pub fn Markdown(text: String, terms: Vec<String>) -> Element {
    let nodes = rich::markdown(&text);
    rsx! {
        div { class: "reader-text",
            MdNodes { nodes, terms }
        }
    }
}

#[component]
fn MdNodes(nodes: Vec<Md>, terms: Vec<String>) -> Element {
    rsx! {
        for (i, node) in nodes.into_iter().enumerate() {
            MdNode { key: "{i}", node, terms: terms.clone() }
        }
    }
}

#[component]
fn MdNode(node: Md, terms: Vec<String>) -> Element {
    match node {
        Md::Text(t) => rsx! {
            for (i, (t, hit)) in highlight(&t, &terms).into_iter().enumerate() {
                if hit { mark { key: "{i}", "{t}" } } else { span { key: "{i}", "{t}" } }
            }
        },
        Md::Code(t) => rsx! { code { "{t}" } },
        Md::Break => rsx! { br {} },
        Md::Rule => rsx! { hr {} },
        Md::Image { src, alt } => image(src, alt),
        Md::El {
            tag,
            href,
            start,
            children,
        } => {
            let inner = rsx! { MdNodes { nodes: children, terms } };
            match tag {
                "p" => rsx! { p { {inner} } },
                "h1" => rsx! { h1 { {inner} } },
                "h2" => rsx! { h2 { {inner} } },
                "h3" => rsx! { h3 { {inner} } },
                "h4" => rsx! { h4 { {inner} } },
                "h5" => rsx! { h5 { {inner} } },
                "h6" => rsx! { h6 { {inner} } },
                "blockquote" => rsx! { blockquote { {inner} } },
                "pre" => rsx! { pre { {inner} } },
                "ul" => rsx! { ul { {inner} } },
                "ol" => rsx! { ol { start: start.unwrap_or(1) as isize, {inner} } },
                "li" => rsx! { li { {inner} } },
                "em" => rsx! { em { {inner} } },
                "strong" => rsx! { strong { {inner} } },
                "del" => rsx! { del { {inner} } },
                "table" => rsx! { table { {inner} } },
                "thead" => rsx! { thead { {inner} } },
                "tr" => rsx! { tr { {inner} } },
                "td" => rsx! { td { {inner} } },
                // Links go where results go (DESIGN §5 "Links"); anything else is text.
                "a" => match href.as_deref().map(link::resolve) {
                    Some(Ok(t)) => rsx! {
                        a {
                            href: "{t.href()}",
                            target: "_blank",
                            rel: if matches!(t, Target::External(_)) { "noopener noreferrer" } else { "noopener" },
                            {inner}
                        }
                    },
                    _ => rsx! { span { {inner} } },
                },
                _ => rsx! { div { {inner} } },
            }
        }
    }
}

/// A Markdown image, loaded on click like a result's preview: from the node for
/// Freenet links, or from the web (marked as such).
pub(crate) fn image(src: String, alt: String) -> Element {
    let preview = |contract: &str, file: Option<&str>| Preview {
        contract: contract.to_owned(),
        mime: String::new(),
        width: 0,
        height: 0,
        blurhash: String::new(),
        file: file.map(str::to_owned),
    };
    if src.starts_with("data:image/") {
        return rsx! { MediaPreview { preview: preview("", None), title: alt, url: src } };
    }
    match link::resolve(&src) {
        Ok(Target::Node(path)) => {
            let rest = path.strip_prefix("/v1/contract/web/").unwrap_or_default();
            let (id, file) = rest.split_once('/').unwrap_or((rest, ""));
            // A bare contract is the image itself; a path is a file in a web container.
            let file = Some(file).filter(|f| !f.is_empty());
            rsx! { MediaPreview { preview: preview(id, file), title: alt } }
        }
        // The node's CSP blocks web images inside Freenet pages; a new tab escapes it.
        Ok(Target::External(url)) => rsx! {
            a {
                class: "md-image",
                href: "{url}",
                target: "_blank",
                rel: "noopener noreferrer",
                title: "Opens outside Freenet",
                "Open image from the web: {alt} ↗"
            }
        },
        Err(_) => rsx! { span { class: "md-image", "[image: {alt}]" } },
    }
}

/// Website page `path` of `contract` in an iframe sandboxed without scripts, cleaned and
/// highlighted by [`rich::page`].
#[component]
pub fn PageView(
    contract: String,
    path: String,
    html: String,
    terms: Vec<String>,
    title: String,
) -> Element {
    // The UI's sandbox gives it an opaque origin, so take the node's from the URL.
    let origin = web_sys::window()
        .and_then(|w| w.location().href().ok())
        .and_then(|h| web_sys::Url::new(&h).ok())
        .map(|u| u.origin())
        .unwrap_or_default();
    let dir = path
        .rsplit_once('/')
        .map_or(String::new(), |(d, _)| format!("{d}/"));
    let base = format!("{origin}/v1/contract/web/{contract}/{dir}");
    let page = rich::page(&html, &origin, &base, &terms);
    rsx! {
        if page.web > 0 {
            p { class: "reader-status",
                "{page.web} images on the normal web are not shown: Freenet pages load files only from your node."
            }
        }
        iframe {
            class: "reader-page",
            title: "{title}",
            "sandbox": "allow-popups allow-popups-to-escape-sandbox",
            referrerpolicy: "no-referrer",
            srcdoc: "{page.srcdoc}",
        }
    }
}

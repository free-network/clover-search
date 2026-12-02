//! The reader's rich views (DESIGN §6 "Reader"): app text as a Markdown tree the UI
//! draws with its own elements (no HTML is ever injected), and website pages cleaned for
//! a sandboxed iframe.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

/// A Markdown node. `El.tag` is one of a fixed set of element names the UI knows.
#[derive(Debug, Clone, PartialEq)]
pub enum Md {
    Text(String),
    Code(String),
    Break,
    Rule,
    Image {
        src: String,
        alt: String,
    },
    El {
        tag: &'static str,
        /// A link's target, unchecked (the UI resolves it).
        href: Option<String>,
        /// An ordered list's first number.
        start: Option<u64>,
        children: Vec<Md>,
    },
}

fn tag_name(tag: &Tag) -> &'static str {
    use pulldown_cmark::HeadingLevel::*;
    match tag {
        Tag::Paragraph => "p",
        Tag::Heading { level, .. } => match level {
            H1 => "h1",
            H2 => "h2",
            H3 => "h3",
            H4 => "h4",
            H5 => "h5",
            H6 => "h6",
        },
        Tag::BlockQuote(_) => "blockquote",
        Tag::CodeBlock(_) => "pre",
        Tag::List(None) => "ul",
        Tag::List(Some(_)) => "ol",
        Tag::Item => "li",
        Tag::Emphasis => "em",
        Tag::Strong => "strong",
        Tag::Strikethrough => "del",
        Tag::Link { .. } => "a",
        Tag::Image { .. } => "img",
        Tag::Table(_) => "table",
        Tag::TableHead => "thead",
        Tag::TableRow => "tr",
        Tag::TableCell => "td",
        _ => "div",
    }
}

fn text_of(nodes: &[Md]) -> String {
    nodes
        .iter()
        .map(|n| match n {
            Md::Text(t) | Md::Code(t) => t.clone(),
            Md::El { children, .. } => text_of(children),
            _ => String::new(),
        })
        .collect()
}

/// Parse `src` as Markdown (CommonMark with tables, strikethrough and task lists).
/// Raw HTML is kept as literal text; single line breaks stay line breaks, as in chat
/// apps.
pub fn markdown(src: &str) -> Vec<Md> {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut stack: Vec<Md> = vec![Md::El {
        tag: "div",
        href: None,
        start: None,
        children: vec![],
    }];
    let push = |stack: &mut Vec<Md>, n: Md| {
        if let Some(Md::El { children, .. }) = stack.last_mut() {
            children.push(n);
        }
    };
    for ev in Parser::new_ext(src, opts) {
        match ev {
            Event::Start(tag) => {
                let (href, start) = match &tag {
                    Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                        (Some(dest_url.to_string()), None)
                    }
                    Tag::List(n) => (None, *n),
                    _ => (None, None),
                };
                stack.push(Md::El {
                    tag: tag_name(&tag),
                    href,
                    start,
                    children: vec![],
                });
            }
            Event::End(end) => {
                let Some(Md::El {
                    tag,
                    href,
                    start,
                    children,
                }) = stack.pop()
                else {
                    continue;
                };
                let node = if tag == "img" {
                    Md::Image {
                        src: href.unwrap_or_default(),
                        alt: text_of(&children),
                    }
                } else if matches!(end, TagEnd::CodeBlock) {
                    Md::El {
                        tag,
                        href,
                        start,
                        children: vec![Md::Code(text_of(&children))],
                    }
                } else {
                    Md::El {
                        tag,
                        href,
                        start,
                        children,
                    }
                };
                push(&mut stack, node);
            }
            Event::Text(t) | Event::Html(t) | Event::InlineHtml(t) => {
                push(&mut stack, Md::Text(t.into_string()))
            }
            Event::Code(t) => push(&mut stack, Md::Code(t.into_string())),
            Event::SoftBreak | Event::HardBreak => push(&mut stack, Md::Break),
            Event::Rule => push(&mut stack, Md::Rule),
            Event::TaskListMarker(done) => {
                push(&mut stack, Md::Text(if done { "☑ " } else { "☐ " }.into()))
            }
            Event::FootnoteReference(r) => push(&mut stack, Md::Text(format!("[^{r}]"))),
            _ => {}
        }
    }
    match stack.into_iter().next() {
        Some(Md::El { children, .. }) => children,
        _ => vec![],
    }
}

/// A website page ready for a sandboxed `srcdoc` iframe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub srcdoc: String,
    /// Images on the normal web, blocked (with web stylesheets) unless `web` was set.
    pub web: usize,
}

/// Highlight markers: private-use characters, stripped from the page first.
const OPEN: char = '\u{E000}';
const CLOSE: char = '\u{E001}';

/// Our stylesheet, before the site's own so the site's wins (except highlights).
const BASE_CSS: &str = ":root{color-scheme:light dark}\
body{font:16px/1.5 system-ui,sans-serif;margin:1rem;overflow-wrap:anywhere}\
img,video{max-width:100%;height:auto}\
mark{background:#ffe066!important;color:#000!important}";

fn attr_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
}

fn is_web(url: &str) -> bool {
    let u = url.trim_start().to_ascii_lowercase();
    u.starts_with("http:") || u.starts_with("https:") || u.starts_with("//")
}

/// Wrap query `terms` (see `clover_index::highlight`) in the page's text with markers.
fn mark_terms(html: &str, terms: &[String]) -> String {
    let mut doc = scraper::Html::parse_document(html);
    let ids: Vec<_> = doc
        .tree
        .nodes()
        .filter(|n| n.value().is_text())
        .filter(|n| {
            n.parent()
                .and_then(|p| p.value().as_element().map(|e| e.name().to_owned()))
                .is_none_or(|p| !matches!(p.as_str(), "script" | "style" | "title" | "textarea"))
        })
        .map(|n| n.id())
        .collect();
    for id in ids {
        let Some(mut n) = doc.tree.get_mut(id) else {
            continue;
        };
        if let scraper::Node::Text(t) = n.value() {
            let parts = clover_index::highlight(&t.text, terms);
            if parts.iter().any(|(_, hit)| *hit) {
                let s: String = parts
                    .into_iter()
                    .map(|(s, hit)| if hit { format!("{OPEN}{s}{CLOSE}") } else { s })
                    .collect();
                t.text = s.as_str().into();
            }
        }
    }
    doc.html()
}

/// Clean website page `html` for the reader: ammonia drops scripts, event handlers,
/// forms, frames and anything not on its allow-list; the site's stylesheets stay. The
/// page loads files only from the node (`origin`, relative URLs resolve against `base`),
/// and from the web only when `web` is set; query `terms` are highlighted. The iframe
/// must still be sandboxed without scripts (DESIGN §6 "Reader").
pub fn page(html: &str, origin: &str, base: &str, terms: &[String], web: bool) -> Page {
    let html = html.replace([OPEN, CLOSE], "");
    let marked = if terms.is_empty() {
        html
    } else {
        mark_terms(&html, terms)
    };
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let clean = ammonia::Builder::default()
        .add_tags([
            "style",
            "link",
            "font",
            "center",
            "section",
            "article",
            "header",
            "footer",
            "nav",
            "main",
            "aside",
            "figure",
            "figcaption",
            "mark",
        ])
        .rm_clean_content_tags(["style"])
        .add_clean_content_tags(["title", "template"])
        .add_tag_attributes("link", ["rel", "href", "media"])
        .add_tag_attributes("font", ["color", "face", "size"])
        .add_generic_attributes(["style", "class", "id", "align", "width", "height"])
        .add_url_schemes(["data", "freenet"])
        .url_relative(ammonia::UrlRelative::PassThrough)
        .attribute_filter(move |el, attr, v| match (el, attr) {
            // Only stylesheets: other `rel`s (prefetch, preconnect…) would fetch anyway.
            ("link", "rel") => v
                .split_ascii_whitespace()
                .any(|r| r.eq_ignore_ascii_case("stylesheet"))
                .then_some(Cow::Borrowed("stylesheet")),
            (_, "href" | "src") => {
                if is_web(v) && el == "img" {
                    seen.fetch_add(1, Ordering::Relaxed);
                }
                match v.trim_start().strip_prefix("freenet:") {
                    Some(rest) => Some(Cow::Owned(format!(
                        "/v1/contract/web/{}",
                        rest.trim_start_matches('/')
                    ))),
                    None => Some(Cow::Borrowed(v)),
                }
            }
            _ => Some(Cow::Borrowed(v)),
        })
        .clean(&marked)
        .to_string()
        .replace(OPEN, "<mark>")
        .replace(CLOSE, "</mark>");
    let o = attr_escape(origin);
    let (img, style) = if web {
        (
            format!("{o} data: blob: http: https:"),
            format!("{o} http: https:"),
        )
    } else {
        (format!("{o} data: blob:"), o.clone())
    };
    let csp = format!(
        "default-src 'none'; img-src {img}; style-src {style} 'unsafe-inline'; \
         font-src {o} data:; media-src {o}; form-action 'none'"
    );
    Page {
        srcdoc: format!(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
             <meta http-equiv=\"Content-Security-Policy\" content=\"{csp}\">\
             <base href=\"{}\" target=\"_blank\"><style>{BASE_CSS}</style></head>\
             <body>{clean}</body></html>",
            attr_escape(base)
        ),
        web: count.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(tag: &'static str, children: Vec<Md>) -> Md {
        Md::El {
            tag,
            href: None,
            start: None,
            children,
        }
    }

    #[test]
    fn markdown_tree() {
        let md =
            markdown("# Hi\nline one\nline *two*\n\n![cat](freenet:abc)\n\n<script>x</script>");
        assert_eq!(md[0], el("h1", vec![Md::Text("Hi".into())]));
        assert_eq!(
            md[1],
            el(
                "p",
                vec![
                    Md::Text("line one".into()),
                    Md::Break,
                    Md::Text("line ".into()),
                    el("em", vec![Md::Text("two".into())]),
                ]
            )
        );
        assert_eq!(
            md[2],
            el(
                "p",
                vec![Md::Image {
                    src: "freenet:abc".into(),
                    alt: "cat".into()
                }]
            )
        );
        // Raw HTML is shown as text, never as markup.
        assert_eq!(
            md[3],
            el("div", vec![Md::Text("<script>x</script>".into())])
        );
    }

    #[test]
    fn page_is_cleaned_and_highlighted() {
        let html = r#"<html><head><title>T</title><link rel="stylesheet" href="s.css">
            <link rel="prefetch" href="https://x/a"><script>alert(1)</script>
            <style>p{color:red}</style></head>
            <body onload="x()"><p class="c" onclick="y()">Running on Freenet</p>
            <a href="javascript:alert(1)">bad</a><a href="freenet:abc/p.html">ok</a>
            <img src="https://web/i.png"><img src="pic.png"><form><input></form>
            <iframe src="x"></iframe>\u{E000}</body></html>"#;
        let p = page(
            html,
            "http://n:7509",
            "http://n:7509/v1/contract/web/abc/",
            &clover_index::tokenize_query("run"),
            false,
        );
        let s = &p.srcdoc;
        for bad in [
            "<script",
            "alert(1)",
            "onload",
            "onclick",
            "javascript:",
            "prefetch",
            "<iframe",
            "<form",
            "<title",
        ] {
            assert!(!s.contains(bad), "{bad} survived: {s}");
        }
        for good in [
            "<style>p{color:red}</style>",
            r#"rel="stylesheet""#,
            r#"href="s.css""#,
            r#"class="c""#,
            "<mark>Running</mark> on Freenet",
            r#"href="/v1/contract/web/abc/p.html""#,
            r#"src="pic.png""#,
            "img-src http://n:7509 data: blob:;",
            r#"<base href="http://n:7509/v1/contract/web/abc/""#,
        ] {
            assert!(s.contains(good), "{good} missing: {s}");
        }
        assert_eq!(p.web, 1, "the web image is counted");
        assert!(
            page(html, "http://n", "b", &[], true)
                .srcdoc
                .contains("http: https:")
        );
    }
}

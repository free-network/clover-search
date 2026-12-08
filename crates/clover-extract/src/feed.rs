//! Feed extractor (rss-reader DESIGN §4): RSS 0.9x/1.0/2.0, Atom and JSON Feed, parsed
//! by `feed-rs`, one [`Doc`] per entry.
//!
//! * `item_key` is the entry's guid / `atom:id`; entries without one get
//!   `blake3(link ‖ title)` in hex, so the key stays the same across fetches (feed-rs's
//!   own fallback is a random uuid).
//! * `ts` is the entry's published date, else its updated date ([`TsSource`] says
//!   which); `updated` is kept separately. Dates go through [`parse_date`]: RFC 3339 /
//!   2822 / 1123 with the usual breakage fixed, zone abbreviations, dates without a zone
//!   (read as UTC) and month names in de/fr/es/it/nl/pl/pt.
//! * `text` is the content (else the summary) as Markdown (HTML converted by
//!   [`html_to_markdown`]); links are made absolute against `xml:base`, the feed's own
//!   link, then the base the caller gives.
//! * `attachments`: enclosures, `media:content` and thumbnails.

use std::sync::LazyLock;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use feed_rs::model;
use regex::Regex;
use scraper::{Html, Node};
use serde::{Deserialize, Serialize};

use crate::links::LinkSet;
use crate::{Doc, DocKind, Extracted};

/// Where a doc's `ts` came from. The extractor sets [`TsSource::Published`] or
/// [`TsSource::Updated`]; a reader fills in the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TsSource {
    /// The entry's published date (`pubDate`, `atom:published`, `dc:date`, `date_published`).
    Published,
    /// The entry's updated date, for an entry without a published one.
    Updated,
    /// The date of the page the entry links to ([`crate::website::page_date`]).
    Page,
    /// When the reader first saw the entry.
    Seen,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Feed {
    pub title: String,
    /// The feed's own (HTML) link, absolute when it could be resolved.
    pub link: Option<String>,
    pub items: Vec<FeedItem>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeedItem {
    pub doc: Doc,
    /// `None` when the entry has no date (`doc.ts` is then `None` too).
    pub ts_source: Option<TsSource>,
    /// The entry's updated date (Unix ms), if it has one.
    pub updated: Option<u64>,
}

/// Paths tried for a site's feed when its `index.html` names none.
pub const COMMON_PATHS: [&str; 5] = ["feed.xml", "rss.xml", "atom.xml", "index.xml", "feed.json"];

/// Whether `bytes` look like a feed: an XML document whose root is `<rss>`, `<feed>` or
/// `<rdf:RDF>`, or a JSON Feed. A sniff of the first few KB, not a parse.
pub fn is_feed(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(4096)];
    let head = String::from_utf8_lossy(head);
    let mut s = head.trim_start_matches('\u{feff}').trim_start();
    if s.starts_with('{') {
        return s.contains("jsonfeed.org/version");
    }
    // Skip the prolog: XML declaration, processing instructions, comments, doctype.
    loop {
        s = s.trim_start();
        let end = if s.starts_with("<?") {
            s.find("?>").map(|i| i + 2)
        } else if s.starts_with("<!--") {
            s.find("-->").map(|i| i + 3)
        } else if s.starts_with("<!") {
            s.find('>').map(|i| i + 1)
        } else {
            break;
        };
        match end {
            Some(i) => s = &s[i..],
            None => return false,
        }
    }
    let Some(tag) = s.strip_prefix('<') else {
        return false;
    };
    let name: String = tag
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != '>' && *c != '/')
        .collect();
    let local = name.rsplit(':').next().unwrap_or_default();
    matches!(local, "rss" | "feed") || name.eq_ignore_ascii_case("rdf:RDF")
}

/// Feed URLs an HTML page names: `<link rel="alternate">` with a feed type, in order.
pub fn discover(index_html: &str) -> Vec<String> {
    let html = Html::parse_document(index_html);
    let mut out = Vec::new();
    for node in html.tree.root().descendants() {
        let Node::Element(el) = node.value() else {
            continue;
        };
        if el.name() != "link" {
            continue;
        }
        let rel = el.attr("rel").unwrap_or_default();
        if !rel
            .split_ascii_whitespace()
            .any(|r| r.eq_ignore_ascii_case("alternate"))
        {
            continue;
        }
        let ty = el
            .attr("type")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let feed_type = matches!(
            ty.as_str(),
            "application/rss+xml"
                | "application/atom+xml"
                | "application/feed+xml"
                | "application/feed+json"
                | "application/json"
                | "application/rdf+xml"
        );
        if let Some(href) = el.attr("href").map(str::trim).filter(|h| !h.is_empty())
            && feed_type
            && !out.iter().any(|h| h == href)
        {
            out.push(href.to_owned());
        }
    }
    out
}

/// Every entry of the feed in contract `id` (its whole state is the feed).
pub fn extract(id: &str, state: &[u8]) -> Result<Extracted> {
    let feed = parse(state, Some(&format!("freenet:{id}")))?;
    let mut links = LinkSet::new(id);
    links.scan(state);
    let mut ex = links.into_extracted();
    ex.docs = feed.items.into_iter().map(|i| i.doc).collect();
    Ok(ex)
}

/// Parses a feed. `base` resolves relative links that neither `xml:base` nor the feed's
/// own link resolve: e.g. `freenet:<id>/blog/` for a feed in a web container, or the
/// feed's URL.
pub fn parse(bytes: &[u8], base: Option<&str>) -> Result<Feed> {
    // feed-rs resolves against an http(s) base itself; others are resolved below.
    let web_base = base.filter(|b| b.starts_with("http://") || b.starts_with("https://"));
    let parser = feed_rs::parser::Builder::new()
        .base_uri(web_base)
        .id_generator(|links, title, _| {
            item_id(
                links.first().map(|l| l.href.as_str()),
                title.as_ref().map_or("", |t| t.content.as_str()),
            )
        })
        .timestamp_parser(parse_date)
        .sanitize_content(false)
        .build();
    let f = parser.parse(bytes).context("parsing feed")?;

    let base = base.unwrap_or_default();
    let feed_link = f
        .links
        .iter()
        .find(|l| l.rel.as_deref().is_none_or(|r| r == "alternate"))
        .map(|l| resolve(base, &l.href));
    // Relative entry links resolve against the feed's own link if that is absolute.
    let entry_base = feed_link
        .clone()
        .filter(|l| has_scheme(l))
        .unwrap_or_else(|| base.to_owned());
    let feed_title = f.title.as_ref().map(plain).unwrap_or_default();
    let feed_author = f.authors.first().map(|p| p.name.trim().to_owned());

    let items = f
        .entries
        .iter()
        .map(|e| item(e, &entry_base, feed_author.as_deref()))
        .collect();
    Ok(Feed {
        title: feed_title,
        link: feed_link,
        items,
    })
}

fn item(e: &model::Entry, base: &str, feed_author: Option<&str>) -> FeedItem {
    let link = e
        .links
        .iter()
        .find(|l| l.rel.as_deref().is_none_or(|r| r == "alternate"))
        .or_else(|| e.links.first())
        .map(|l| resolve(base, &l.href))
        .unwrap_or_default();
    // Content links resolve against the entry's own link, if it is absolute.
    let content_base = if has_scheme(&link) {
        link.as_str()
    } else {
        base
    };
    let text = match (&e.content, &e.summary) {
        (Some(c), _) if c.body.as_deref().is_some_and(|b| !b.trim().is_empty()) => {
            let body = c.body.as_deref().unwrap_or_default();
            if c.content_type.to_string().contains("html") || looks_html(body) {
                html_to_markdown(body, content_base)
            } else {
                body.trim().to_owned()
            }
        }
        (_, Some(s)) => text_to_markdown(s, content_base),
        _ => String::new(),
    };
    let title = e
        .title
        .as_ref()
        .map(plain)
        .filter(|t| !t.is_empty())
        .unwrap_or_default();
    let author = e
        .authors
        .first()
        .map(|p| p.name.trim().to_owned())
        .filter(|a| !a.is_empty())
        .or_else(|| feed_author.map(str::to_owned).filter(|a| !a.is_empty()));
    let published = e.published.and_then(ms);
    let updated = e.updated.and_then(ms);
    let (ts, ts_source) = match (published, updated) {
        (Some(p), _) => (Some(p), Some(TsSource::Published)),
        (None, Some(u)) => (Some(u), Some(TsSource::Updated)),
        _ => (None, None),
    };

    let mut attachments: Vec<String> = Vec::new();
    let mut attach = |url: &str| {
        let url = resolve(content_base, url.trim());
        if !url.is_empty() && !attachments.contains(&url) {
            attachments.push(url);
        }
    };
    for l in e
        .links
        .iter()
        .filter(|l| l.rel.as_deref() == Some("enclosure"))
    {
        attach(&l.href);
    }
    for m in &e.media {
        for c in &m.content {
            if let Some(u) = &c.url {
                attach(u.as_str());
            }
        }
        for t in &m.thumbnails {
            attach(&t.image.uri);
        }
    }

    FeedItem {
        doc: Doc {
            item_key: e.id.trim().to_owned(),
            kind: DocKind::Page,
            title,
            text,
            link,
            author,
            ts,
            noindex: false,
            nsfw: false,
            preview: None,
            media: None,
            reply_to: None,
            repost_of: None,
            attachments,
        },
        ts_source,
        updated,
    }
}

/// The fallback id of an entry without one: hex `blake3(link ‖ title)`.
fn item_id(link: Option<&str>, title: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(link.unwrap_or_default().as_bytes());
    h.update(b"\0");
    h.update(title.as_bytes());
    h.finalize().to_hex().to_string()
}

fn ms(t: DateTime<Utc>) -> Option<u64> {
    u64::try_from(t.timestamp_millis()).ok()
}

/// Plain text of a feed `Text` (titles may be HTML).
fn plain(t: &model::Text) -> String {
    let s = if t.content_type.to_string().contains("html") || looks_html(&t.content) {
        Html::parse_fragment(&t.content)
            .root_element()
            .text()
            .collect::<String>()
    } else {
        t.content.clone()
    };
    crate::website::normalize(&s)
}

fn text_to_markdown(t: &model::Text, base: &str) -> String {
    if t.content_type.to_string().contains("html") || looks_html(&t.content) {
        html_to_markdown(&t.content, base)
    } else {
        t.content.trim().to_owned()
    }
}

/// RSS descriptions are HTML in practice, whatever they declare.
fn looks_html(s: &str) -> bool {
    static TAG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)</?(p|br|a|img|div|span|em|strong|b|i|ul|ol|li|h[1-6]|blockquote|pre|code|figure)\b")
            .unwrap()
    });
    TAG.is_match(s)
}

fn has_scheme(s: &str) -> bool {
    static SCHEME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*:").unwrap());
    SCHEME.is_match(s)
}

/// `href` made absolute against `base` (`http(s)://…` or `freenet:<id>[/path]`); as is
/// when it already is, or when there is nothing to resolve against. A link into some
/// node's web gateway (`http://127.0.0.1:7509/v1/contract/web/<id>/…`, as static site
/// generators bake in their publisher's base URL) becomes `freenet:<id>/…`: the gateway
/// is the publisher's own node, not the reader's.
pub fn resolve(base: &str, href: &str) -> String {
    let r = resolve_raw(base, href);
    gateway_to_freenet(&r).unwrap_or(r)
}

/// `http(s)://<any host>/v1/contract/web/<contract id>/<path>` → `freenet:<id>/<path>`
/// (query and fragment dropped).
pub fn gateway_to_freenet(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    let rest = u.path().strip_prefix("/v1/contract/web/")?;
    let (id, path) = rest.split_once('/').unwrap_or((rest, ""));
    if bs58::decode(id).into_vec().ok()?.len() != 32 {
        return None;
    }
    Some(if path.is_empty() { format!("freenet:{id}") } else { format!("freenet:{id}/{path}") })
}

fn resolve_raw(base: &str, href: &str) -> String {
    let href = href.trim();
    if href.is_empty() || has_scheme(href) || href.starts_with('#') && base.is_empty() {
        return href.to_owned();
    }
    if let Some(rest) = base.strip_prefix("freenet:") {
        let rest = rest.trim_start_matches('/');
        let (id, path) = rest.split_once('/').unwrap_or((rest, ""));
        if id.is_empty() {
            return href.to_owned();
        }
        if let Some(abs) = href.strip_prefix('/') {
            return format!("freenet:{id}/{abs}");
        }
        let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
        let joined = if dir.is_empty() {
            href.to_owned()
        } else {
            format!("{dir}/{href}")
        };
        return format!("freenet:{id}/{}", normalize_path(&joined));
    }
    match url::Url::parse(base).and_then(|b| b.join(href)) {
        Ok(u) => u.to_string(),
        Err(_) => href.to_owned(),
    }
}

/// Removes `.` and `..` segments.
fn normalize_path(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    out.join("/")
}

// ---------------------------------------------------------------------------------------
// HTML → Markdown

/// Converts feed HTML to the Markdown the reader renders (`crate::rich::markdown`):
/// paragraphs, headings, lists, quotes, code, links and images (made absolute against
/// `base`), emphasis, tables as rows. Scripts, styles and frames are dropped; text is
/// escaped so it is never read as Markdown or HTML.
pub fn html_to_markdown(html: &str, base: &str) -> String {
    let doc = Html::parse_fragment(html);
    let mut out = String::new();
    let root = doc.tree.root();
    for child in root.children() {
        render(child, &mut out, base, 0);
    }
    tidy(&out)
}

type NodeRef<'a> = ego_tree::NodeRef<'a, Node>;

fn render(node: NodeRef, out: &mut String, base: &str, list_depth: usize) {
    match node.value() {
        Node::Text(t) => push_inline(out, &escape(&collapse(t))),
        Node::Element(el) => {
            let name = el.name();
            let children = |out: &mut String| {
                for c in node.children() {
                    render(c, out, base, list_depth);
                }
            };
            match name {
                "script" | "style" | "iframe" | "noscript" | "template" | "head" | "object"
                | "embed" | "form" | "button" | "svg" => {}
                "html" | "body" => children(out),
                "p" | "div" | "section" | "article" | "header" | "footer" | "figure"
                | "figcaption" | "main" | "aside" | "details" | "summary" | "dl" | "dt" | "dd"
                | "center" => {
                    block(out);
                    children(out);
                    block(out);
                }
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    let n = name[1..].parse::<usize>().unwrap_or(1);
                    block(out);
                    let mut inner = String::new();
                    for c in node.children() {
                        render(c, &mut inner, base, list_depth);
                    }
                    let inner = crate::website::normalize(&inner);
                    if !inner.is_empty() {
                        out.push_str(&"#".repeat(n));
                        out.push(' ');
                        out.push_str(&inner);
                    }
                    block(out);
                }
                "br" => {
                    trim_end_spaces(out);
                    out.push('\n');
                }
                "hr" => {
                    block(out);
                    out.push_str("---");
                    block(out);
                }
                "ul" | "ol" => {
                    if list_depth == 0 {
                        block(out);
                    } else {
                        line(out);
                    }
                    let mut n = el
                        .attr("start")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(1);
                    for li in node.children() {
                        let is_li = matches!(li.value(), Node::Element(e) if e.name() == "li");
                        if !is_li {
                            continue;
                        }
                        line(out);
                        out.push_str(&"  ".repeat(list_depth));
                        if name == "ol" {
                            out.push_str(&format!("{n}. "));
                            n += 1;
                        } else {
                            out.push_str("- ");
                        }
                        let mut inner = String::new();
                        for c in li.children() {
                            render(c, &mut inner, base, list_depth + 1);
                        }
                        out.push_str(tidy(&inner).trim());
                    }
                    if list_depth == 0 {
                        block(out);
                    } else {
                        line(out);
                    }
                }
                "li" => {
                    line(out);
                    out.push_str("- ");
                    children(out);
                }
                "blockquote" => {
                    block(out);
                    let mut inner = String::new();
                    for c in node.children() {
                        render(c, &mut inner, base, list_depth);
                    }
                    let quoted: Vec<String> = tidy(&inner)
                        .lines()
                        .map(|l| {
                            if l.is_empty() {
                                ">".into()
                            } else {
                                format!("> {l}")
                            }
                        })
                        .collect();
                    out.push_str(&quoted.join("\n"));
                    block(out);
                }
                "pre" => {
                    block(out);
                    let code: String = ego_text(node);
                    let fence = if code.contains("```") { "~~~~" } else { "```" };
                    out.push_str(fence);
                    out.push('\n');
                    out.push_str(code.trim_end_matches('\n'));
                    out.push('\n');
                    out.push_str(fence);
                    block(out);
                }
                "code" | "kbd" | "samp" | "tt" => {
                    let code = collapse(&ego_text(node));
                    if !code.trim().is_empty() {
                        let tick = if code.contains('`') { "``" } else { "`" };
                        push_inline(out, &format!("{tick}{code}{tick}"));
                    }
                }
                "strong" | "b" => wrap(node, out, base, list_depth, "**"),
                "em" | "i" | "cite" => wrap(node, out, base, list_depth, "*"),
                "del" | "s" | "strike" => wrap(node, out, base, list_depth, "~~"),
                "a" => {
                    let mut inner = String::new();
                    for c in node.children() {
                        render(c, &mut inner, base, list_depth);
                    }
                    let inner = inner.trim().to_owned();
                    let href = el.attr("href").map(str::trim).filter(|h| {
                        !h.is_empty() && !h.to_ascii_lowercase().starts_with("javascript:")
                    });
                    match href {
                        Some(h) if !inner.is_empty() => {
                            push_inline(out, &format!("[{inner}](<{}>)", resolve(base, h)))
                        }
                        Some(h) => push_inline(out, &format!("<{}>", resolve(base, h))),
                        None => push_inline(out, &inner),
                    }
                }
                "img" => {
                    if let Some(src) = el.attr("src").map(str::trim).filter(|s| !s.is_empty()) {
                        let alt = escape(&collapse(el.attr("alt").unwrap_or_default()));
                        push_inline(out, &format!("![{}](<{}>)", alt.trim(), resolve(base, src)));
                    }
                }
                "table" => {
                    block(out);
                    for row in node.descendants() {
                        if !matches!(row.value(), Node::Element(e) if e.name() == "tr") {
                            continue;
                        }
                        let cells: Vec<String> = row
                            .children()
                            .filter(|c| matches!(c.value(), Node::Element(e) if matches!(e.name(), "td" | "th")))
                            .map(|c| {
                                let mut s = String::new();
                                for cc in c.children() {
                                    render(cc, &mut s, base, list_depth);
                                }
                                crate::website::normalize(&s)
                            })
                            .collect();
                        line(out);
                        out.push_str(&cells.join(" | "));
                    }
                    block(out);
                }
                _ => children(out),
            }
        }
        _ => {}
    }
}

fn wrap(node: NodeRef, out: &mut String, base: &str, depth: usize, mark: &str) {
    let mut inner = String::new();
    for c in node.children() {
        render(c, &mut inner, base, depth);
    }
    let t = inner.trim();
    if !t.is_empty() {
        push_inline(out, &format!("{mark}{t}{mark}"));
    }
}

fn ego_text(node: NodeRef) -> String {
    node.descendants()
        .filter_map(|n| match n.value() {
            Node::Text(t) => Some(t.to_string()),
            _ => None,
        })
        .collect()
}

fn collapse(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            space = true;
        } else {
            if space {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    if space {
        out.push(' ');
    }
    out
}

/// Escapes characters that would start Markdown (or raw HTML) syntax.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(
            c,
            '\\' | '*' | '_' | '[' | ']' | '`' | '<' | '>' | '#' | '|' | '~'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn push_inline(out: &mut String, s: &str) {
    if s.is_empty() {
        return;
    }
    if out.is_empty() || out.ends_with('\n') {
        out.push_str(s.trim_start());
    } else if out.ends_with(' ') && s.starts_with(' ') {
        out.push_str(&s[1..]);
    } else {
        out.push_str(s);
    }
}

fn trim_end_spaces(out: &mut String) {
    while out.ends_with(' ') {
        out.pop();
    }
}

/// Ends the current line.
fn line(out: &mut String) {
    trim_end_spaces(out);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

/// Ends the current block (a blank line).
fn block(out: &mut String) {
    trim_end_spaces(out);
    if out.is_empty() {
        return;
    }
    while !out.ends_with("\n\n") {
        out.push('\n');
    }
}

/// Trailing spaces off every line, at most one blank line in a row, no blank ends.
fn tidy(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank = 0;
    for l in s.lines() {
        let l = l.trim_end();
        if l.trim().is_empty() {
            blank += 1;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank > 0 { "\n\n" } else { "\n" });
        }
        blank = 0;
        out.push_str(l);
    }
    out
}

// ---------------------------------------------------------------------------------------
// Dates

/// Unix ms of a date as feeds and pages write it ([`parse_date`]).
pub fn parse_date_ms(s: &str) -> Option<u64> {
    parse_date(s).and_then(ms)
}

/// Parses a date the way feeds write them: RFC 3339 / ISO 8601, RFC 2822 and RFC 1123,
/// each with common breakage fixed (missing zone colon, `UTC` / `-0000`, long or wrong
/// weekday names, long month names, hour 24, single-digit hours), then a loose pass for
/// what remains: zone abbreviations (CEST, PST, …), no zone at all (read as UTC), month
/// names in de/fr/es/it/nl/pl/pt and filler words ("5 de marzo de 2024").
pub fn parse_date(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    rfc3339(s).or_else(|| rfc2822(s)).or_else(|| loose(s))
}

static RE_TZ_NO_COLON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([+-])(\d{2})(\d{2})$").unwrap());

fn rfc3339(s: &str) -> Option<DateTime<Utc>> {
    let fixed = RE_TZ_NO_COLON.replace(s, "${1}${2}:${3}");
    let fixed = fixed.replacen(' ', "T", 1);
    if let Ok(t) = DateTime::parse_from_rfc3339(&fixed) {
        return Some(t.with_timezone(&Utc));
    }
    // No zone: UTC.
    for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(t) = NaiveDateTime::parse_from_str(&fixed, f) {
            return Some(t.and_utc());
        }
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc())
}

fn rfc2822(s: &str) -> Option<DateTime<Utc>> {
    static FIXES: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        vec![
            (Regex::new(r"(UTC|-0000)$").unwrap(), "+0000"),
            (Regex::new(r" Z$").unwrap(), " +0000"),
            (Regex::new(r"^[A-Za-z]+,? ").unwrap(), ""),
            (
                Regex::new(r"(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)[a-z]*").unwrap(),
                "$1",
            ),
            (Regex::new(r" 24:").unwrap(), " 00:"),
            (Regex::new(r" (\d):").unwrap(), " 0${1}:"),
        ]
    });
    let mut c = s.to_owned();
    for (re, rep) in FIXES.iter() {
        c = re.replace(&c, *rep).into_owned();
    }
    DateTime::parse_from_rfc2822(&c)
        .or_else(|_| DateTime::parse_from_str(&c, "%d %b %Y %H:%M:%S %z"))
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Zone abbreviations feeds use, as offsets (`+hhmm`).
const ZONES: &[(&str, &str)] = &[
    ("z", "+0000"),
    ("ut", "+0000"),
    ("utc", "+0000"),
    ("gmt", "+0000"),
    ("wet", "+0000"),
    ("west", "+0100"),
    ("bst", "+0100"),
    ("cet", "+0100"),
    ("mez", "+0100"),
    ("cest", "+0200"),
    ("mesz", "+0200"),
    ("eet", "+0200"),
    ("eest", "+0300"),
    ("msk", "+0300"),
    ("ist", "+0530"),
    ("sgt", "+0800"),
    ("hkt", "+0800"),
    ("jst", "+0900"),
    ("kst", "+0900"),
    ("aest", "+1000"),
    ("aedt", "+1100"),
    ("nzst", "+1200"),
    ("nzdt", "+1300"),
    ("ast", "-0400"),
    ("adt", "-0300"),
    ("est", "-0500"),
    ("edt", "-0400"),
    ("cst", "-0600"),
    ("cdt", "-0500"),
    ("mst", "-0700"),
    ("mdt", "-0600"),
    ("pst", "-0800"),
    ("pdt", "-0700"),
    ("akst", "-0900"),
    ("akdt", "-0800"),
    ("hst", "-1000"),
];

/// Month names (lowercase, no trailing dot) in en/de/fr/es/it/nl/pl/pt, by number.
const MONTHS: &[(&str, u32)] = &[
    // en
    ("jan", 1),
    ("january", 1),
    ("feb", 2),
    ("february", 2),
    ("mar", 3),
    ("march", 3),
    ("apr", 4),
    ("april", 4),
    ("may", 5),
    ("jun", 6),
    ("june", 6),
    ("jul", 7),
    ("july", 7),
    ("aug", 8),
    ("august", 8),
    ("sep", 9),
    ("sept", 9),
    ("september", 9),
    ("oct", 10),
    ("october", 10),
    ("nov", 11),
    ("november", 11),
    ("dec", 12),
    ("december", 12),
    // de
    ("januar", 1),
    ("jänner", 1),
    ("jän", 1),
    ("februar", 2),
    ("märz", 3),
    ("maerz", 3),
    ("mär", 3),
    ("mai", 5),
    ("juni", 6),
    ("juli", 7),
    ("oktober", 10),
    ("okt", 10),
    ("dezember", 12),
    ("dez", 12),
    // fr
    ("janvier", 1),
    ("janv", 1),
    ("février", 2),
    ("fevrier", 2),
    ("févr", 2),
    ("fevr", 2),
    ("fév", 2),
    ("mars", 3),
    ("avril", 4),
    ("avr", 4),
    ("juin", 6),
    ("juillet", 7),
    ("juil", 7),
    ("août", 8),
    ("aout", 8),
    ("septembre", 9),
    ("octobre", 10),
    ("novembre", 11),
    ("décembre", 12),
    ("decembre", 12),
    ("déc", 12),
    // es
    ("enero", 1),
    ("ene", 1),
    ("febrero", 2),
    ("marzo", 3),
    ("abril", 4),
    ("abr", 4),
    ("mayo", 5),
    ("junio", 6),
    ("julio", 7),
    ("agosto", 8),
    ("ago", 8),
    ("septiembre", 9),
    ("setiembre", 9),
    ("octubre", 10),
    ("noviembre", 11),
    ("diciembre", 12),
    ("dic", 12),
    // it
    ("gennaio", 1),
    ("gen", 1),
    ("febbraio", 2),
    ("aprile", 4),
    ("maggio", 5),
    ("mag", 5),
    ("giugno", 6),
    ("giu", 6),
    ("luglio", 7),
    ("lug", 7),
    ("settembre", 9),
    ("set", 9),
    ("ottobre", 10),
    ("ott", 10),
    ("dicembre", 12),
    // nl
    ("januari", 1),
    ("februari", 2),
    ("maart", 3),
    ("mrt", 3),
    ("mei", 5),
    ("augustus", 8),
    // pl (nominative and genitive)
    ("styczeń", 1),
    ("stycznia", 1),
    ("sty", 1),
    ("luty", 2),
    ("lutego", 2),
    ("lut", 2),
    ("marzec", 3),
    ("marca", 3),
    ("kwiecień", 4),
    ("kwietnia", 4),
    ("kwi", 4),
    ("maj", 5),
    ("maja", 5),
    ("czerwiec", 6),
    ("czerwca", 6),
    ("cze", 6),
    ("lipiec", 7),
    ("lipca", 7),
    ("lip", 7),
    ("sierpień", 8),
    ("sierpnia", 8),
    ("sie", 8),
    ("wrzesień", 9),
    ("września", 9),
    ("wrz", 9),
    ("październik", 10),
    ("października", 10),
    ("paź", 10),
    ("listopad", 11),
    ("listopada", 11),
    ("lis", 11),
    ("grudzień", 12),
    ("grudnia", 12),
    ("gru", 12),
    // pt
    ("janeiro", 1),
    ("fevereiro", 2),
    ("fev", 2),
    ("março", 3),
    ("marco", 3),
    ("maio", 5),
    ("junho", 6),
    ("julho", 7),
    ("setembro", 9),
    ("outubro", 10),
    ("out", 10),
    ("novembro", 11),
    ("dezembro", 12),
];

const EN_MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Rewrites a date into `<day> <Mon> <year> [hh:mm[:ss]] [±hhmm]` (or year first) and
/// tries a few layouts; words that are neither months nor zones are dropped.
fn loose(s: &str) -> Option<DateTime<Utc>> {
    let mut parts: Vec<String> = Vec::new();
    let mut zone: Option<String> = None;
    for tok in s.split(|c: char| c.is_whitespace() || c == ',') {
        let tok = tok.trim_matches('.');
        if tok.is_empty() {
            continue;
        }
        let lower = tok.to_lowercase();
        if let Some(&(_, m)) = MONTHS.iter().find(|(n, _)| *n == lower) {
            parts.push(EN_MONTHS[m as usize - 1].to_owned());
        } else if let Some(&(_, off)) = ZONES.iter().find(|(n, _)| *n == lower) {
            zone = Some(off.to_owned());
        } else if tok.starts_with(['+', '-'])
            && tok.len() >= 5
            && tok[1..].chars().all(|c| c.is_ascii_digit() || c == ':')
        {
            zone = Some(tok.replace(':', ""));
        } else if tok.chars().any(|c| c.is_ascii_digit()) {
            // "5." (German day), "10h30" (French time).
            parts.push(tok.trim_end_matches('.').replace('h', ":"));
        }
        // Anything else (weekdays, "de", "um", "à") is filler.
    }
    let joined = parts.join(" ");
    let zone = zone.unwrap_or_else(|| "+0000".into());
    let with_zone = format!("{joined} {zone}");
    const LAYOUTS: &[&str] = &[
        "%d %b %Y %H:%M:%S %z",
        "%d %b %Y %H:%M %z",
        "%b %d %Y %H:%M:%S %z",
        "%b %d %Y %H:%M %z",
        "%Y %b %d %H:%M:%S %z",
        "%Y-%m-%d %H:%M:%S %z",
        "%Y-%m-%d %H:%M %z",
        "%Y/%m/%d %H:%M:%S %z",
        "%Y/%m/%d %H:%M %z",
        "%d/%m/%Y %H:%M:%S %z",
        "%d/%m/%Y %H:%M %z",
        "%d.%m.%Y %H:%M:%S %z",
        "%d.%m.%Y %H:%M %z",
    ];
    for f in LAYOUTS {
        if let Ok(t) = DateTime::parse_from_str(&with_zone, f) {
            return Some(t.with_timezone(&Utc));
        }
    }
    // Date only: midnight UTC.
    for f in [
        "%d %b %Y", "%b %d %Y", "%Y %b %d", "%Y/%m/%d", "%d/%m/%Y", "%d.%m.%Y",
    ] {
        if let Ok(d) = NaiveDate::parse_from_str(&joined, f) {
            return d.and_hms_opt(0, 0, 0).map(|t| t.and_utc());
        }
    }
    None
}

#[cfg(test)]
mod tests;

//! Website extractor: the web container state
//! `[u64 BE metadata_len][CBOR metadata][u64 BE web_len][tar.xz]`.
//!
//! One doc per HTML page, plus `.md` and `.txt` files. Every file is scanned for
//! links; code-host URLs count only on the root `index.html` and in the `.js`/`.wasm`
//! files it references by `src`/`href`. Opt-out: `<meta name="robots" content="noindex">` per page, or a root
//! `robots.txt` with `Disallow: /` for the whole site. A root `package.json`
//! `repository` field adds a code link.
//!
//! Every `.wasm` file becomes an [`AppCode`] with its Freenet code hash
//! ([`wasm_code_hash`]). Code hashes the app's JS/HTML lists next to one of those
//! (see [`hash_runs`]) become `AppCode` entries too, with `file` = `js:<path>`.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::path::Path;
use std::sync::LazyLock;

use anyhow::Context;
use regex::bytes::Regex;
use scraper::{ElementRef, Html, Node};

use crate::render::Render;

use super::links::{self, LinkSet};
use super::{AppCode, Doc, DocKind, Extracted};

const MAX_METADATA_LEN: u64 = 1024;
/// Cap on the decompressed archive (decompression bomb guard).
const MAX_UNPACKED: u64 = 200 << 20;
/// Files larger than this are skipped, unless the extractor reads them (pages, text,
/// scripts, wasm, robots.txt, package.json: see [`extracts`]), which are read whatever
/// their size, bounded only by [`MAX_UNPACKED`]. A larger image, font or other binary
/// is only link-scanned, so skipping it hides no text.
const MAX_FILE: u64 = 20 << 20;

/// Whether the extractor reads a file with this path and (lowercase) extension for
/// docs, app code or metadata, beyond scanning it for links.
fn extracts(path: &str, ext: &str) -> bool {
    matches!(path, "robots.txt" | "package.json")
        || matches!(
            ext,
            "html" | "htm" | "md" | "txt" | "wasm" | "js" | "mjs" | "cjs"
        )
}

/// True if `state` has the web container layout and its lengths add up exactly.
pub fn is_webapp(state: &[u8]) -> bool {
    web_bytes(state).is_some()
}

/// The metadata part of a web container (empty for none).
pub fn web_meta(state: &[u8]) -> Option<&[u8]> {
    let (meta_len, rest) = read_len(state)?;
    web_bytes(state)?;
    rest.get(..meta_len as usize)
}

/// The file at `path` in a web container's archive, if it has one (within the size caps).
pub fn read_file(state: &[u8], path: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let web = web_bytes(state).context("state is not a web container")?;
    let unpacked = Capped {
        inner: lzma_rust2::XzReader::new(web, true),
        left: MAX_UNPACKED,
    };
    let mut archive = tar::Archive::new(unpacked);
    for entry in archive.entries().context("reading web archive")? {
        let mut entry = entry.context("reading web archive")?;
        if entry.path()?.to_string_lossy().trim_start_matches("./") == path {
            let mut bytes = Vec::new();
            entry
                .read_to_end(&mut bytes)
                .context("reading web archive")?;
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

/// Every regular file in a web container's archive: its path, size and first `head` bytes.
pub fn file_heads(state: &[u8], head: usize) -> anyhow::Result<Vec<(String, u64, Vec<u8>)>> {
    let web = web_bytes(state).context("state is not a web container")?;
    let unpacked = Capped {
        inner: lzma_rust2::XzReader::new(web, true),
        left: MAX_UNPACKED,
    };
    let mut archive = tar::Archive::new(unpacked);
    let mut out = Vec::new();
    for entry in archive.entries().context("reading web archive")? {
        let entry = entry.context("reading web archive")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()?
            .to_string_lossy()
            .trim_start_matches("./")
            .to_owned();
        let size = entry.size();
        let mut bytes = Vec::new();
        entry
            .take(head as u64)
            .read_to_end(&mut bytes)
            .context("reading web archive")?;
        out.push((path, size, bytes));
    }
    Ok(out)
}

fn web_bytes(state: &[u8]) -> Option<&[u8]> {
    let (meta_len, rest) = read_len(state)?;
    if meta_len > MAX_METADATA_LEN {
        return None;
    }
    let (web_len, web) = read_len(rest.get(meta_len as usize..)?)?;
    (web.len() as u64 == web_len).then_some(web)
}

fn read_len(b: &[u8]) -> Option<(u64, &[u8])> {
    let (len, rest) = b.split_first_chunk::<8>()?;
    Some((u64::from_be_bytes(*len), rest))
}

/// `render` is the site's latest headless render, merged as DESIGN.md §13 describes.
pub fn extract(
    contract_id: &str,
    state: &[u8],
    render: Option<&Render>,
) -> anyhow::Result<Extracted> {
    extract_with_progress(contract_id, state, render, &mut |_| {})
}

/// [`extract`], telling `progress` the share of the archive decoded so far (0..=1).
pub fn extract_with_progress(
    contract_id: &str,
    state: &[u8],
    render: Option<&Render>,
    progress: &mut dyn FnMut(f32),
) -> anyhow::Result<Extracted> {
    let web = web_bytes(state).context("state is not a web container")?;
    let web = Progress {
        data: web,
        at: 0,
        told: 0,
        progress,
    };
    let mut links = LinkSet::new(contract_id);
    let mut docs = Vec::new();
    let mut disallow_all = false;
    let mut app_code = Vec::new();
    let mut script_runs = Vec::new();
    let mut descriptions = HashMap::new();
    // `src`/`href` values on index.html, and code links of each script/wasm asset.
    let mut index_refs = Vec::new();
    let mut asset_code = Vec::new();

    let unpacked = Capped {
        inner: lzma_rust2::XzReader::new(web, true),
        left: MAX_UNPACKED,
    };
    let mut archive = tar::Archive::new(unpacked);
    for entry in archive.entries().context("reading web archive")? {
        let mut entry = entry.context("reading web archive")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()?
            .to_string_lossy()
            .trim_start_matches("./")
            .to_owned();
        let size = entry.size();
        let ext = Path::new(&path)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if size > MAX_FILE && !extracts(&path, &ext) {
            tracing::warn!(
                contract_id,
                path,
                size,
                "skipping oversize binary file in web archive"
            );
            continue;
        }
        let mut bytes = Vec::with_capacity(size.min(MAX_FILE) as usize);
        entry
            .read_to_end(&mut bytes)
            .context("reading web archive")?;

        // Only the main page (and scripts/wasm it loads, see below) names the site's
        // source; code-host URLs in other pages and docs are whatever the site mentions.
        links.scan_code = path == "index.html";
        links.scan(&bytes);
        if matches!(ext.as_str(), "js" | "mjs" | "cjs" | "wasm") {
            let urls = links::code_links_in(&bytes);
            if !urls.is_empty() {
                asset_code.push((path.clone(), urls));
            }
        }
        if path == "robots.txt" {
            disallow_all = disallows_all(&bytes);
        } else if path == "package.json" {
            if let Some(url) = package_repository(&bytes) {
                links.add_code_link(url);
            }
        } else if ext == "html" || ext == "htm" {
            let mut refs = Vec::new();
            let (doc, description) = page(contract_id, &path, &bytes, &mut links, &mut refs);
            descriptions.insert(path.clone(), description);
            docs.push(doc);
            if path == "index.html" {
                index_refs = refs;
            }
        } else if ext == "json" {
            // A Craftworks video reference (FreenetTube); other JSON is not text.
            docs.extend(crate::craftworks::video_doc(contract_id, &path, &bytes));
        } else if ext == "md" || ext == "txt" {
            let text = normalize(&String::from_utf8_lossy(&bytes));
            docs.push(doc(contract_id, &path, path.clone(), text, false));
        } else if ext == "wasm" {
            match wasm_code_hash(&bytes) {
                Some(code_hash) => app_code.push(AppCode {
                    code_hash,
                    file: path.clone(),
                }),
                None => tracing::warn!(
                    contract_id,
                    path,
                    "`.wasm` file in web archive is not a wasm module"
                ),
            }
        }
        if matches!(ext.as_str(), "js" | "mjs" | "cjs" | "html" | "htm") {
            script_runs.push((path, hash_runs(&bytes)));
        }
    }
    for (path, urls) in asset_code {
        if index_refs.iter().any(|r| references(r, &path)) {
            urls.into_iter().for_each(|u| links.add_code_link(u));
        }
    }
    if let Some(render) = render {
        merge_render(contract_id, render, &mut docs, &descriptions, &mut links);
    }
    if disallow_all {
        docs.iter_mut().for_each(|d| d.noindex = true);
    }
    // Code hashes listed in scripts alongside a shipped wasm's hash (e.g. older generations).
    let shipped: HashSet<String> = app_code.iter().map(|a| a.code_hash.clone()).collect();
    let mut seen = shipped.clone();
    for (path, runs) in script_runs {
        for run in runs
            .iter()
            .filter(|r| r.iter().any(|h| shipped.contains(h)))
        {
            for h in run {
                if seen.insert(h.clone()) {
                    app_code.push(AppCode {
                        code_hash: h.clone(),
                        file: format!("js:{path}"),
                    });
                }
            }
        }
    }
    Ok(Extracted {
        docs,
        app_code,
        app_reads: render.map(|r| r.reads.clone()).unwrap_or_default(),
        ..links.into_extracted()
    })
}

const WASM_MAGIC: &[u8] = b"\0asm";

/// Freenet code hash (base58 BLAKE3) of a contract wasm file, as the node computes it
/// (`ContractCode::from(bytes).hash()`). A file in freenet-stdlib's versioned layout
/// `[u64 BE 0][32-byte code hash][wasm]` is hashed without its header. `None` if the
/// bytes are neither.
pub fn wasm_code_hash(bytes: &[u8]) -> Option<String> {
    let code = if bytes.starts_with(WASM_MAGIC) {
        bytes
    } else if bytes.len() > 40 && bytes[..8] == [0; 8] && bytes[40..].starts_with(WASM_MAGIC) {
        &bytes[40..]
    } else {
        return None;
    };
    Some(bs58::encode(blake3::hash(code).as_bytes()).into_string())
}

/// A quoted base58 string literal that may be a 32-byte hash.
static QUOTED_B58: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""([1-9A-HJ-NP-Za-km-z]{32,44})"|'([1-9A-HJ-NP-Za-km-z]{32,44})'|`([1-9A-HJ-NP-Za-km-z]{32,44})`"#)
        .unwrap()
});

/// What may sit between two adjacent entries of one array or object literal:
/// a comma, optionally followed by a property key and a colon.
static LIST_SEP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*,\s*(?:(?:[A-Za-z_$][\w$]*|"[^"\\]*"|'[^'\\]*')\s*:\s*)?$"#).unwrap()
});

/// Runs of quoted 32-byte base58 literals that are adjacent entries of one array or
/// object literal, e.g. `{user:"…",legacyUser:"…"}` or `["…","…"]`. A run holding a
/// shipped wasm's code hash is taken to be a list of code hashes.
fn hash_runs(bytes: &[u8]) -> Vec<Vec<String>> {
    let mut runs: Vec<Vec<String>> = Vec::new();
    let mut prev_end = None;
    for cap in QUOTED_B58.captures_iter(bytes) {
        let whole = cap.get(0).unwrap();
        // The regex only matches ASCII.
        let lit =
            std::str::from_utf8((1..=3).find_map(|i| cap.get(i)).unwrap().as_bytes()).unwrap();
        if !links::is_contract_id(lit) {
            continue;
        }
        let adjacent = prev_end.is_some_and(|e| LIST_SEP.is_match(&bytes[e..whole.start()]));
        match runs.last_mut() {
            Some(run) if adjacent => run.push(lit.to_owned()),
            _ => runs.push(vec![lit.to_owned()]),
        }
        prev_end = Some(whole.end());
    }
    runs
}

/// `repository` of a package.json, as a string or `{ "url": ... }`.
fn package_repository(bytes: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let repo = json.get("repository")?;
    let url = repo.as_str().or_else(|| repo.get("url")?.as_str())?;
    links::normalize_code_url(url)
}

/// Whether an index.html `src`/`href` value (`app.js`, `./app.js`, `/assets/app.js`,
/// `/v1/contract/web/<id>/app.js?v=1`) points at archive path `path`.
fn references(r: &str, path: &str) -> bool {
    let r = r.split(['?', '#']).next().unwrap_or_default();
    let r = r.trim_start_matches("./");
    r == path || r.strip_suffix(path).is_some_and(|p| p.ends_with('/'))
}

/// The page's doc and its meta description (empty when it has none).
fn page(
    contract_id: &str,
    path: &str,
    bytes: &[u8],
    links: &mut LinkSet,
    refs: &mut Vec<String>,
) -> (Doc, String) {
    let html = Html::parse_document(&String::from_utf8_lossy(bytes));
    let (mut title, mut h1, mut description) = (None, None, None);
    let mut noindex = false;
    let mut refresh = None;
    let mut body = String::new();

    for node in html.tree.root().descendants() {
        match node.value() {
            Node::Element(el) => {
                for attr in ["href", "src", "action"] {
                    if let Some(v) = el.attr(attr) {
                        links.scan(v.as_bytes());
                        refs.push(v.to_owned());
                    }
                }
                let text_of =
                    || normalize(&ElementRef::wrap(node).unwrap().text().collect::<String>());
                match el.name() {
                    "title" if title.is_none() => title = Some(text_of()),
                    "h1" if h1.is_none() => h1 = Some(text_of()),
                    "meta" => {
                        let name = el.attr("name").unwrap_or_default();
                        let content = el.attr("content").unwrap_or_default();
                        if name.eq_ignore_ascii_case("description") {
                            description = Some(normalize(content));
                        } else if name.eq_ignore_ascii_case("robots") {
                            noindex |= content
                                .split(',')
                                .any(|d| d.trim().eq_ignore_ascii_case("noindex"));
                        } else if el
                            .attr("http-equiv")
                            .is_some_and(|h| h.eq_ignore_ascii_case("refresh"))
                        {
                            refresh = refresh_target(content);
                        }
                    }
                    _ => {}
                }
            }
            // Text under head/script/style/template/noscript is not visible page text.
            Node::Text(t)
                if !node.ancestors().any(|a| {
                    a.value().as_element().is_some_and(|e| {
                        matches!(
                            e.name(),
                            "head" | "script" | "style" | "template" | "noscript"
                        )
                    })
                }) =>
            {
                body.push_str(t);
                body.push(' ');
            }
            _ => {}
        }
    }

    let title = [title, h1]
        .into_iter()
        .flatten()
        .find(|t| !t.is_empty())
        .unwrap_or_else(|| path.to_owned());
    let description = description.unwrap_or_default();
    let text = normalize(&format!("{description} {body}"));
    let mut d = doc(contract_id, path, title, text, noindex);
    d.ts = date_of(&html);
    // A redirect page is an alias of its target: found by its own title, it links there.
    if let Some(link) = refresh.and_then(|t| redirect_link(contract_id, path, &t)) {
        d.link = link;
    }
    (d, description)
}

/// When a page says it was published (Unix ms): `article:published_time` /
/// `og:published_time`, JSON-LD `datePublished` (also inside `@graph` and arrays),
/// `itemprop="datePublished"`, `<time datetime>` inside `<article>`, then
/// `<meta name="date">`, `DC.date` (`.issued`, `.created`) and `dcterms.created` /
/// `.issued` / `.date`. Dates are parsed like feed dates ([`crate::feed::parse_date`]).
pub fn page_date(html: &str) -> Option<u64> {
    date_of(&Html::parse_document(html))
}

fn date_of(html: &Html) -> Option<u64> {
    use crate::feed::parse_date_ms;
    let (mut og, mut ld, mut itemprop, mut time, mut meta) = (None, None, None, None, None);
    for node in html.tree.root().descendants() {
        let Node::Element(el) = node.value() else {
            continue;
        };
        match el.name() {
            "meta" => {
                let key = el
                    .attr("property")
                    .or_else(|| el.attr("name"))
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let content = el.attr("content").unwrap_or_default();
                match key.as_str() {
                    "article:published_time" | "og:published_time" if og.is_none() => {
                        og = parse_date_ms(content)
                    }
                    "date" | "dc.date" | "dc.date.issued" | "dc.date.created"
                    | "dcterms.created" | "dcterms.issued" | "dcterms.date"
                        if meta.is_none() =>
                    {
                        meta = parse_date_ms(content)
                    }
                    _ => {}
                }
            }
            "script"
                if ld.is_none()
                    && el
                        .attr("type")
                        .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/ld+json")) =>
            {
                let text: String = ElementRef::wrap(node).unwrap().text().collect();
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    ld = json_date_published(&v, 0).and_then(parse_date_ms);
                }
            }
            "time"
                if time.is_none()
                    && node.ancestors().any(|a| {
                        a.value()
                            .as_element()
                            .is_some_and(|e| e.name() == "article")
                    }) =>
            {
                time = el.attr("datetime").and_then(parse_date_ms);
            }
            _ => {}
        }
        if itemprop.is_none() && el.attr("itemprop") == Some("datePublished") {
            itemprop = el
                .attr("content")
                .or_else(|| el.attr("datetime"))
                .and_then(parse_date_ms);
        }
    }
    og.or(ld).or(itemprop).or(time).or(meta)
}

/// The first `datePublished` string in a JSON-LD value (objects, arrays, `@graph`).
fn json_date_published(v: &serde_json::Value, depth: usize) -> Option<&str> {
    if depth > 8 {
        return None;
    }
    match v {
        serde_json::Value::Object(m) => m
            .get("datePublished")
            .and_then(|d| d.as_str())
            .or_else(|| m.values().find_map(|c| json_date_published(c, depth + 1))),
        serde_json::Value::Array(a) => a.iter().find_map(|c| json_date_published(c, depth + 1)),
        _ => None,
    }
}

/// The URL of a `<meta http-equiv="refresh" content="0; url=…">`.
fn refresh_target(content: &str) -> Option<String> {
    let (_, rest) = content.split_once(';')?;
    let rest = rest.trim();
    let url = rest
        .get(..4)
        .filter(|k| k.eq_ignore_ascii_case("url="))
        .map_or(rest, |_| &rest[4..]);
    let url = url.trim().trim_matches(|c| c == '\'' || c == '"');
    (!url.is_empty()).then(|| url.to_owned())
}

/// The `freenet:<id>/<path>` link a redirect from page `path` of `contract_id` to
/// `target` goes to; `None` for one leaving Freenet.
fn redirect_link(contract_id: &str, path: &str, target: &str) -> Option<String> {
    for prefix in ["/v1/contract/web/", "/v2/contract/web/"] {
        if let Some(i) = target.find(prefix) {
            let rest = &target[i + prefix.len()..];
            let (id, page) = rest.split_once('/').unwrap_or((rest, ""));
            return links::is_contract_id(id).then(|| format!("freenet:{id}/{page}"));
        }
    }
    if target.contains(':') || target.starts_with('/') {
        return None;
    }
    let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
    let page = if dir.is_empty() {
        target.to_owned()
    } else {
        format!("{dir}/{target}")
    };
    Some(format!("freenet:{contract_id}/{page}"))
}

/// Prefix of the `item_key` of a rendered view that is not a static page.
pub const VIEW_KEY_PREFIX: &str = "render:";

/// Merge a headless render into the static docs (DESIGN.md §13): a view of a static page
/// replaces that page's text (its meta description kept in front, its `noindex` kept);
/// other views become docs keyed `render:<route>` (`@<n>` for the n-th clicked state of a
/// route) unless their text duplicates a doc. Rendered text and links are scanned for
/// contract links but never for code-host links, and the contracts the app read are links.
fn merge_render(
    contract_id: &str,
    render: &Render,
    docs: &mut Vec<Doc>,
    descriptions: &HashMap<String, String>,
    links: &mut LinkSet,
) {
    links.scan_code = false;
    for id in &render.reads {
        links.add_link(id);
    }
    let fallback_title = render
        .views
        .first()
        .map(|v| v.title.clone())
        .filter(|t| !t.is_empty())
        .or_else(|| {
            docs.iter()
                .find(|d| d.item_key == "index.html")
                .map(|d| d.title.clone())
        })
        .unwrap_or_else(|| contract_id.chars().take(8).collect());
    let mut clicked: HashMap<&str, usize> = HashMap::new();
    // Texts of the views merged so far (a doc's text may also carry its description).
    let mut seen: HashSet<String> = HashSet::new();
    for view in &render.views {
        links.scan(view.text.as_bytes());
        for href in &view.links {
            links.scan(href.as_bytes());
        }
        let text = normalize(&view.text);
        if text.is_empty() || seen.contains(&text) {
            continue;
        }
        let route = view.route.trim_start_matches(['.', '/']);
        let key = if !view.clicks.is_empty() {
            let n = clicked.entry(view.route.as_str()).or_default();
            *n += 1;
            format!("{VIEW_KEY_PREFIX}{route}@{n}")
        } else if route.contains('#') {
            format!("{VIEW_KEY_PREFIX}{route}")
        } else if route.is_empty() {
            "index.html".to_owned()
        } else {
            route.to_owned()
        };
        let title = Some(view.title.clone()).filter(|t| !t.is_empty());
        seen.insert(text.clone());
        if let Some(d) = docs.iter_mut().find(|d| d.item_key == key) {
            let description = descriptions
                .get(&key)
                .map(String::as_str)
                .unwrap_or_default();
            d.text = normalize(&format!("{description} {text}"));
            if let Some(t) = title {
                d.title = t;
            }
        } else if !docs.iter().any(|d| d.text == text) {
            let title = title.unwrap_or_else(|| fallback_title.clone());
            let mut d = doc(contract_id, &key, title, text, false);
            d.link = format!("freenet:{contract_id}/{route}");
            docs.push(d);
        }
    }
}

fn doc(contract_id: &str, path: &str, title: String, text: String, noindex: bool) -> Doc {
    Doc {
        item_key: path.to_owned(),
        kind: DocKind::Page,
        title,
        text,
        link: format!("freenet:{contract_id}/{path}"),
        author: None,
        ts: None,
        noindex,
        nsfw: false,
        preview: None,
        media: None,
        reply_to: None,
        repost_of: None,
        attachments: Vec::new(),
    }
}

pub(crate) fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Any `Disallow: /` line, regardless of user-agent group.
fn disallows_all(robots: &[u8]) -> bool {
    String::from_utf8_lossy(robots).lines().any(|line| {
        let line = line.split('#').next().unwrap_or_default();
        line.split_once(':')
            .is_some_and(|(k, v)| k.trim().eq_ignore_ascii_case("disallow") && v.trim() == "/")
    })
}

/// Reads `data`, telling `progress` how much of it was read, every 64 KiB.
struct Progress<'a> {
    data: &'a [u8],
    at: usize,
    told: usize,
    progress: &'a mut dyn FnMut(f32),
}

impl Read for Progress<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = (&self.data[self.at..]).read(buf)?;
        self.at += n;
        if self.at - self.told >= 1 << 16 || self.at == self.data.len() {
            self.told = self.at;
            (self.progress)(self.at as f32 / self.data.len().max(1) as f32);
        }
        Ok(n)
    }
}

/// Fails the read once more than `left` bytes have come out of `inner`.
struct Capped<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.left = self.left.checked_sub(n as u64).ok_or_else(|| {
            io::Error::other(format!(
                "web archive unpacks to more than {MAX_UNPACKED} bytes"
            ))
        })?;
        Ok(n)
    }
}

#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use super::*;
    use crate::Discovered;
    use std::io::Write;

    const OWN: &str = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
    const FREENET_ORG: &str = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";
    const BLOG: &str = "CaK7kGohya2cLhoXQTLgBsrjDVLZKszD6ktexjRSaXCf";
    const ATLAS: &str = "771DvtPMwt2PumPyrFvsz7fpvU1gogcmb5qtS1yYEEH9";

    #[test]
    fn page_dates() {
        let d = |h: &str| page_date(h);
        // 2024-03-05T10:15:00Z
        const T: u64 = 1709633700000;
        assert_eq!(
            d(r#"<meta property="article:published_time" content="2024-03-05T10:15:00+00:00">"#),
            Some(T)
        );
        assert_eq!(
            d(r#"<meta property="og:published_time" content="2024-03-05T11:15:00+01:00">"#),
            Some(T)
        );
        assert_eq!(
            d(
                r#"<script type="application/ld+json">{"@context":"https://schema.org","@graph":[{"@type":"WebSite"},{"@type":"BlogPosting","datePublished":"2024-03-05T10:15:00Z"}]}</script>"#
            ),
            Some(T)
        );
        assert_eq!(
            d(
                r#"<script type="application/ld+json">[{"@type":"Article","datePublished":"2024-03-05T10:15:00Z"}]</script>"#
            ),
            Some(T)
        );
        assert_eq!(
            d(r#"<span itemprop="datePublished" content="2024-03-05T10:15:00Z"></span>"#),
            Some(T)
        );
        assert_eq!(
            d(
                r#"<article><h1>X</h1><time datetime="2024-03-05T10:15:00Z">5 March</time></article>"#
            ),
            Some(T)
        );
        // A <time> outside an article is not the page's date.
        assert_eq!(
            d(r#"<footer><time datetime="2024-03-05T10:15:00Z"></time></footer>"#),
            None
        );
        assert_eq!(
            d(r#"<meta name="DC.date" content="2024-03-05">"#),
            Some(1709596800000)
        );
        assert_eq!(
            d(r#"<meta name="dcterms.created" content="2024-03-05">"#),
            Some(1709596800000)
        );
        assert_eq!(
            d(r#"<meta name="date" content="2024-03-05T10:15:00Z">"#),
            Some(T)
        );
        // article:published_time wins over a later <meta name="date">.
        assert_eq!(
            d(
                r#"<meta name="date" content="2020-01-01"><meta property="article:published_time" content="2024-03-05T10:15:00Z">"#
            ),
            Some(T)
        );
        assert_eq!(d("<p>no date</p>"), None);

        let state = container(&[(
            "post.html",
            r#"<html><head><title>P</title><meta property="article:published_time" content="2024-03-05T10:15:00Z"></head><body>x</body></html>"#.into(),
        )]);
        let out = extract(OWN, &state, None).unwrap();
        assert_eq!(out.docs[0].ts, Some(T));
    }

    #[test]
    fn redirect_pages_link_to_their_target() {
        let state = container(&[
            (
                "a/old.html",
                format!(
                    r#"<html><head><meta http-equiv="Refresh" content="0; URL='/v1/contract/web/{BLOG}/x.html#Sec'"><title>Old name</title></head><body><a href="/v1/contract/web/{BLOG}/x.html#Sec">Old name</a></body></html>"#
                ),
            ),
            (
                "a/rel.html",
                r#"<html><head><meta http-equiv="refresh" content="0;url=new.html#Top"></head><body>Moved</body></html>"#.into(),
            ),
            (
                "out.html",
                r#"<meta http-equiv="refresh" content="0; url=https://example.com/">"#.into(),
            ),
        ]);
        let out = extract(OWN, &state, None).unwrap();
        let link = |k: &str| {
            out.docs
                .iter()
                .find(|d| d.item_key == k)
                .unwrap()
                .link
                .clone()
        };
        assert_eq!(link("a/old.html"), format!("freenet:{BLOG}/x.html#Sec"));
        assert_eq!(link("a/rel.html"), format!("freenet:{OWN}/a/new.html#Top"));
        assert_eq!(link("out.html"), format!("freenet:{OWN}/out.html"));
        assert_eq!(
            out.docs
                .iter()
                .find(|d| d.item_key == "a/old.html")
                .unwrap()
                .title,
            "Old name"
        );
    }

    fn container(files: &[(&str, String)]) -> Vec<u8> {
        let files: Vec<_> = files
            .iter()
            .map(|(p, b)| (*p, b.as_bytes().to_vec()))
            .collect();
        container_bytes(&files)
    }

    pub fn container_bytes(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, body) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, path, &body[..]).unwrap();
        }
        let mut xz = xz2::write::XzEncoder::new(Vec::new(), 6);
        xz.write_all(&tar.into_inner().unwrap()).unwrap();
        let web = xz.finish().unwrap();

        let meta = [0xa0u8]; // CBOR empty map
        let mut state = (meta.len() as u64).to_be_bytes().to_vec();
        state.extend_from_slice(&meta);
        state.extend_from_slice(&(web.len() as u64).to_be_bytes());
        state.extend_from_slice(&web);
        state
    }

    #[test]
    fn website_extract() {
        let bare = bs58::encode([42u8; 32]).into_string();
        let index = format!(
            r#"<html><head><title>Clover Home</title>
            <meta name="description" content="Search for Freenet"></head>
            <body><h1>Welcome</h1><p>Hello <a href="about.html">about</a>
            <a href="/v1/contract/web/{OWN}/about.html">same site</a>
            <a href="freenet:{FREENET_ORG}">freenet.org</a></p>
            <script>const blog = "freenet:{BLOG}"; const key = "{bare}";</script>
            <script type="module" src="./app.js?v=2"></script>
            <style>p {{ color: red }}</style></body></html>"#
        );
        let about = r#"<html><head><meta name="ROBOTS" content="nofollow, noindex"></head>
            <body><h1>About us</h1>
            <a href="https://github.com/random/mention">x</a></body></html>"#
            .to_owned();
        let js =
            format!(r#"fetch("/v1/contract/web/{ATLAS}/"); // https://github.com/owner/source"#);
        let files = [
            ("./index.html", index),
            ("about.html", about),
            ("app.js", js),
            ("other.js", "// https://github.com/bundled/dep".to_owned()),
            ("docs/notes.md", "# Notes\nplain text".to_owned()),
            (
                "package.json",
                r#"{"repository": {"type": "git", "url": "github:Scobru/FreeNames"}}"#.to_owned(),
            ),
        ];
        let state = container(&files);
        assert!(is_webapp(&state));
        assert!(!is_webapp(&state[..state.len() - 1]));
        assert!(!is_webapp(b"not a container"));

        let out = extract(OWN, &state, None).unwrap();
        let [index, about, notes] = &out.docs[..] else {
            panic!("{:#?}", out.docs)
        };
        assert_eq!(index.item_key, "index.html");
        assert_eq!(index.link, format!("freenet:{OWN}/index.html"));
        assert_eq!(index.title, "Clover Home");
        assert_eq!(
            index.text,
            "Search for Freenet Welcome Hello about same site freenet.org"
        );
        assert!(!index.noindex);
        assert_eq!((about.title.as_str(), about.noindex), ("About us", true));
        assert_eq!(
            (notes.item_key.as_str(), notes.text.as_str()),
            ("docs/notes.md", "# Notes plain text")
        );

        let link = |id: &str| Discovered {
            id: id.to_owned(),
            candidate: false,
        };
        assert_eq!(
            out.discovered,
            vec![
                link(FREENET_ORG),
                link(BLOG),
                Discovered {
                    id: bare,
                    candidate: true
                },
                link(ATLAS)
            ]
        );
        assert_eq!(
            out.code_links,
            [
                "https://github.com/scobru/freenames",
                "https://github.com/owner/source"
            ]
        );
        assert!(references(
            "/v1/contract/web/X/assets/app.js",
            "assets/app.js"
        ));
        assert!(!references("/v1/contract/web/X/myapp.js", "app.js"));
        assert!(out.aliases.is_empty());
        assert_eq!(
            package_repository(br#"{"repository": "git+https://github.com/a/b.git"}"#).as_deref(),
            Some("https://github.com/a/b")
        );

        // robots.txt opts the whole site out; links are still followed.
        let mut files = files.to_vec();
        files.push(("robots.txt", "User-agent: *\nDisallow: /\n".to_owned()));
        let out = extract(OWN, &container(&files), None).unwrap();
        assert!(out.docs.iter().all(|d| d.noindex));
        assert_eq!(out.discovered.len(), 4);
    }

    /// A text file over the per-file limit is still indexed, whole; an oversize binary
    /// is skipped (it would only be scanned for links).
    #[test]
    fn oversize_text_is_indexed_binary_skipped() {
        let big = MAX_FILE as usize + 10;
        let mut text = "word ".repeat(big / 5);
        text.push_str("finale");
        let mut png = vec![0u8; big];
        let id = format!("freenet:{BLOG}");
        png[..id.len()].copy_from_slice(id.as_bytes());
        let state = container_bytes(&[("big.txt", text.clone().into_bytes()), ("big.png", png)]);
        let out = extract(OWN, &state, None).unwrap();
        let [d] = &out.docs[..] else {
            panic!("{:#?}", out.docs.len())
        };
        assert_eq!(d.item_key, "big.txt");
        assert!(d.text.len() > MAX_FILE as usize && d.text.ends_with("finale"));
        assert!(out.discovered.is_empty(), "the binary was not read");
        assert!(extracts("robots.txt", "txt") && extracts("a/b.JS", "js"));
        assert!(!extracts("logo.png", "png") && !extracts("font.woff2", "woff2"));
    }

    /// Smallest valid wasm module: magic and version.
    const WASM: &[u8] = b"\0asm\x01\0\0\0";

    #[test]
    fn wasm_code_hash_matches_freenet() {
        use freenet_stdlib::prelude::{APIVersion, ContractCode};
        let module = [WASM, b"\0\x04name"].concat();
        let code = ContractCode::from(module.clone());
        assert_eq!(wasm_code_hash(&module), Some(code.hash_str()));
        let versioned = code.to_bytes_versioned(APIVersion::Version0_0_1).unwrap();
        let (loaded, _) = ContractCode::load_versioned_from_bytes(versioned.clone()).unwrap();
        assert_eq!(wasm_code_hash(&versioned), Some(loaded.hash_str()));
        assert_eq!(loaded.hash_str(), code.hash_str());
        assert_eq!(wasm_code_hash(b"not wasm"), None);
    }

    #[test]
    fn website_app_code() {
        let a = [WASM, b"a"].concat();
        let b = [WASM, b"b"].concat();
        let (ha, hb) = (wasm_code_hash(&a).unwrap(), wasm_code_hash(&b).unwrap());
        let old = bs58::encode([1u8; 32]).into_string();
        let older = bs58::encode([2u8; 32]).into_string();
        let unrelated = bs58::encode([3u8; 32]).into_string();
        let js = format!(
            r#"const K={{current:"{ha}",previous:'{old}', "legacy" : `{older}`}};
            const L=["{unrelated}","{OWN}"]; f("{unrelated}","{old}"); g("{ha}");"#
        );
        let files = [
            ("contracts/a.wasm", a),
            ("b.wasm", b),
            ("junk.wasm", b"not wasm".to_vec()),
            ("app.js", js.into_bytes()),
        ];
        let out = extract(OWN, &container_bytes(&files), None).unwrap();
        let code = |h: &str, f: &str| AppCode {
            code_hash: h.to_owned(),
            file: f.to_owned(),
        };
        assert_eq!(
            out.app_code,
            [
                code(&ha, "contracts/a.wasm"),
                code(&hb, "b.wasm"),
                code(&old, "js:app.js"),
                code(&older, "js:app.js")
            ]
        );
    }

    #[test]
    fn render_merges_with_static_docs() {
        use crate::render::View;
        let index = r#"<html><head><title>Shell</title>
            <meta name="description" content="An app"></head>
            <body><noscript>needs js</noscript></body></html>"#;
        let hidden = r#"<html><head><meta name="robots" content="noindex"></head>
            <body>static secret</body></html>"#;
        let state = container(&[
            ("index.html", index.to_owned()),
            ("secret.html", hidden.to_owned()),
            (
                "old.html",
                "<html><body>only static</body></html>".to_owned(),
            ),
        ]);
        let view = |route: &str, clicks: &[&str], title: &str, text: &str| View {
            route: route.into(),
            clicks: clicks.iter().map(|c| c.to_string()).collect(),
            title: title.into(),
            text: text.into(),
            links: vec![],
        };
        let mut landing = view("", &[], "Live App", "Welcome   to the app");
        landing.links = vec![format!("/v1/contract/web/{BLOG}/")];
        let render = Render {
            views: vec![
                landing,
                view("secret.html", &[], "", "rendered secret"),
                view(
                    "#/about",
                    &[],
                    "",
                    "About us https://github.com/some/mention",
                ),
                view("#/about", &["More"], "", "About us and more"),
                view("#/dup", &[], "", "Welcome to the app"),
                view("#/empty", &[], "", "  "),
            ],
            reads: vec![ATLAS.to_owned()],
            ..Default::default()
        };
        let out = extract(OWN, &state, Some(&render)).unwrap();
        let docs: Vec<_> = out
            .docs
            .iter()
            .map(|d| {
                (
                    d.item_key.as_str(),
                    d.title.as_str(),
                    d.text.as_str(),
                    d.noindex,
                )
            })
            .collect();
        assert_eq!(
            docs,
            [
                ("index.html", "Live App", "An app Welcome to the app", false),
                ("secret.html", "secret.html", "rendered secret", true),
                ("old.html", "old.html", "only static", false),
                (
                    "render:#/about",
                    "Live App",
                    "About us https://github.com/some/mention",
                    false
                ),
                ("render:#/about@1", "Live App", "About us and more", false),
            ]
        );
        assert_eq!(out.docs[3].link, format!("freenet:{OWN}/#/about"));
        // Rendered text never gives code links; the app's reads and rendered links are links.
        assert!(out.code_links.is_empty());
        assert_eq!(out.app_reads, [ATLAS]);
        let ids: Vec<_> = out
            .discovered
            .iter()
            .map(|d| (d.id.as_str(), d.candidate))
            .collect();
        assert_eq!(ids, [(ATLAS, false), (BLOG, false)]);
        // Without a render: static docs only.
        let plain = extract(OWN, &state, None).unwrap();
        assert_eq!(plain.docs[0].text, "An app");
        assert!(plain.app_reads.is_empty());
    }

    /// Needs a local node that can fetch Freebird's site. Its only GitHub URL is in its UI
    /// wasm, run together with the next string literals (see `links::tests::
    /// code_link_in_wasm_data_is_dropped`); it used to come out as
    /// `skandragon/freenet-freebird_blanknoopener`.
    #[cfg(test)]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_freebird_code_links() {
        const FREEBIRD: &str = "8nXH9SDHE28yPVbudRJDnf3mJi1AFZeV9EYGsqeya1Nv";
        let node = clover_crawl::node::Node::new(
            clover_crawl::node::DEFAULT_URL,
            1,
            std::time::Duration::from_secs(120),
        );
        let site = node
            .get(FREEBIRD, false)
            .await
            .unwrap()
            .expect("Freebird site not found");
        let out = extract(FREEBIRD, &site.state, None).unwrap();
        assert!(out.code_links.is_empty(), "{:?}", out.code_links);
    }

    /// Needs a local node that can fetch Freefold's site. Checks that the BLAKE3 of the
    /// shipped wasm equals the code hashes Freefold's JS uses, and that the node reports
    /// the same code hash for a live contract derived from one of them.
    #[cfg(test)]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_freefold_app_code() {
        use freenet_stdlib::prelude::{ContractKey, Parameters};
        const FREEFOLD: &str = "BQSfdAxj696VenpLbU549RUmHCwETkGmtAJaGfZMHyfS";
        let node = clover_crawl::node::Node::new(
            clover_crawl::node::DEFAULT_URL,
            1,
            std::time::Duration::from_secs(120),
        );
        let site = node
            .get(FREEFOLD, false)
            .await
            .unwrap()
            .expect("Freefold site not found");
        let out = extract(FREEFOLD, &site.state, None).unwrap();
        let hash_of = |file: &str| {
            out.app_code
                .iter()
                .find(|a| a.file == file)
                .map(|a| a.code_hash.as_str())
        };
        for (file, js_hash) in [
            (
                "community_shard.wasm",
                "E7ZQ6SvSv16MbZZ2MvJ9E8GU5rzkcDtChw6r5Gy1Uke2",
            ),
            (
                "thread_shard.wasm",
                "9s4wmHa9Emj3NQ6ZbG4uHPh7E17QGUWhKEWd5wq2e2DD",
            ),
            (
                "user_shard.wasm",
                "2UySrw1WoxxT8TXs4Hr1ShHY9EkaLKDKtnr63GtiLaXe",
            ),
            (
                "global_index_shard.wasm",
                "4iHVwavsPRixRHtdgEPQFmidW97VutPU43mnd1Q8kjCh",
            ),
            (
                "fold_directory.wasm",
                "2uGHfUreiKay388cm4LLz25kRVfY9Htb4jkLkp9nEP2S",
            ),
            (
                "media_blob.wasm",
                "J5NY3AePMJ4M2MadqjHnLwnJQLQECvL5DAhGvjkV2cy4",
            ),
        ] {
            assert_eq!(hash_of(file), Some(js_hash), "{file}");
        }
        // Older generations, listed only in the JS.
        for legacy in [
            "GEUEwvSXwBdQH6w71w55HcdSJgtWcwcErPgxyzj5avde",
            "FNG7DpUsypRwwBc6b2YDP5fpy3cBKpCuJBM7tN3JRJ1s",
        ] {
            let a = out
                .app_code
                .iter()
                .find(|a| a.code_hash == legacy)
                .expect(legacy);
            assert!(a.file.starts_with("js:"), "{a:?}");
        }
        // Parameterless singletons (e.g. the global index): the node's code hash must be ours.
        let mut confirmed = 0;
        for a in &out.app_code {
            let key =
                ContractKey::from_params(a.code_hash.clone(), Parameters::from(vec![])).unwrap();
            if let Ok(Some(f)) = node.get(&key.encoded_contract_id(), true).await {
                assert_eq!(
                    f.code.as_ref().map(|c| c.hash.as_str()),
                    Some(a.code_hash.as_str()),
                    "{a:?}"
                );
                confirmed += 1;
            }
        }
        assert!(
            confirmed > 0,
            "no parameterless Freefold contract found on the node"
        );
    }
}

//! Website extractor: the web container state
//! `[u64 BE metadata_len][CBOR metadata][u64 BE web_len][tar.xz]`.
//!
//! One doc per HTML page, plus `.md` and `.txt` files. Every file is scanned for
//! links. Opt-out: `<meta name="robots" content="noindex">` per page, or a root
//! `robots.txt` with `Disallow: /` for the whole site. A root `package.json`
//! `repository` field adds a code link.

use std::io::{self, Read};
use std::path::Path;

use anyhow::Context;
use scraper::{ElementRef, Html, Node};
use xz2::read::XzDecoder;

use super::links::{self, LinkSet};
use super::{Doc, DocKind, Extracted};

const MAX_METADATA_LEN: u64 = 1024;
/// Cap on the decompressed archive (decompression bomb guard).
const MAX_UNPACKED: u64 = 200 << 20;
/// Files larger than this are skipped.
const MAX_FILE: u64 = 20 << 20;

/// True if `state` has the web container layout and its lengths add up exactly.
pub fn is_webapp(state: &[u8]) -> bool {
    web_bytes(state).is_some()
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

pub fn extract(contract_id: &str, state: &[u8]) -> anyhow::Result<Extracted> {
    let web = web_bytes(state).context("state is not a web container")?;
    let mut links = LinkSet::new(contract_id);
    let mut docs = Vec::new();
    let mut disallow_all = false;

    let unpacked = Capped { inner: XzDecoder::new(web), left: MAX_UNPACKED };
    let mut archive = tar::Archive::new(unpacked);
    for entry in archive.entries().context("reading web archive")? {
        let mut entry = entry.context("reading web archive")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?.to_string_lossy().trim_start_matches("./").to_owned();
        let size = entry.size();
        if size > MAX_FILE {
            tracing::warn!(contract_id, path, size, "skipping oversize file in web archive");
            continue;
        }
        let mut bytes = Vec::with_capacity(size as usize);
        entry.read_to_end(&mut bytes).context("reading web archive")?;

        links.scan(&bytes);
        let ext = Path::new(&path)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if path == "robots.txt" {
            disallow_all = disallows_all(&bytes);
        } else if path == "package.json" {
            if let Some(url) = package_repository(&bytes) {
                links.add_code_link(url);
            }
        } else if ext == "html" || ext == "htm" {
            docs.push(page(contract_id, &path, &bytes, &mut links));
        } else if ext == "md" || ext == "txt" {
            let text = normalize(&String::from_utf8_lossy(&bytes));
            docs.push(doc(contract_id, &path, path.clone(), text, false));
        }
    }
    if disallow_all {
        docs.iter_mut().for_each(|d| d.noindex = true);
    }
    Ok(Extracted { docs, ..links.into_extracted() })
}

/// `repository` of a package.json, as a string or `{ "url": ... }`.
fn package_repository(bytes: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let repo = json.get("repository")?;
    let url = repo.as_str().or_else(|| repo.get("url")?.as_str())?;
    links::normalize_code_url(url)
}

fn page(contract_id: &str, path: &str, bytes: &[u8], links: &mut LinkSet) -> Doc {
    let html = Html::parse_document(&String::from_utf8_lossy(bytes));
    let (mut title, mut h1, mut description) = (None, None, None);
    let mut noindex = false;
    let mut body = String::new();

    for node in html.tree.root().descendants() {
        match node.value() {
            Node::Element(el) => {
                for attr in ["href", "src", "action"] {
                    if let Some(v) = el.attr(attr) {
                        links.scan(v.as_bytes());
                    }
                }
                let text_of = || normalize(&ElementRef::wrap(node).unwrap().text().collect::<String>());
                match el.name() {
                    "title" if title.is_none() => title = Some(text_of()),
                    "h1" if h1.is_none() => h1 = Some(text_of()),
                    "meta" => {
                        let name = el.attr("name").unwrap_or_default();
                        let content = el.attr("content").unwrap_or_default();
                        if name.eq_ignore_ascii_case("description") {
                            description = Some(normalize(content));
                        } else if name.eq_ignore_ascii_case("robots") {
                            noindex |= content.split(',').any(|d| d.trim().eq_ignore_ascii_case("noindex"));
                        }
                    }
                    _ => {}
                }
            }
            // Text under head/script/style/template/noscript is not visible page text.
            Node::Text(t)
                if !node.ancestors().any(|a| {
                    a.value().as_element().is_some_and(|e| {
                        matches!(e.name(), "head" | "script" | "style" | "template" | "noscript")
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
    let text = normalize(&format!("{} {body}", description.unwrap_or_default()));
    doc(contract_id, path, title, text, noindex)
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
    }
}

fn normalize(s: &str) -> String {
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

/// Fails the read once more than `left` bytes have come out of `inner`.
struct Capped<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.left = self
            .left
            .checked_sub(n as u64)
            .ok_or_else(|| io::Error::other(format!("web archive unpacks to more than {MAX_UNPACKED} bytes")))?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::Discovered;
    use std::io::Write;

    const OWN: &str = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
    const FREENET_ORG: &str = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";
    const BLOG: &str = "CaK7kGohya2cLhoXQTLgBsrjDVLZKszD6ktexjRSaXCf";
    const ATLAS: &str = "771DvtPMwt2PumPyrFvsz7fpvU1gogcmb5qtS1yYEEH9";

    fn container(files: &[(&str, String)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, body) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(body.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, path, body.as_bytes()).unwrap();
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
            <style>p {{ color: red }}</style></body></html>"#
        );
        let about = r#"<html><head><meta name="ROBOTS" content="nofollow, noindex"></head>
            <body><h1>About us</h1></body></html>"#
            .to_owned();
        let js = format!(r#"fetch("/v1/contract/web/{ATLAS}/");"#);
        let files = [
            ("./index.html", index),
            ("about.html", about),
            ("app.js", js),
            ("docs/notes.md", "# Notes\nplain text".to_owned()),
            ("package.json", r#"{"repository": {"type": "git", "url": "github:Scobru/FreeNames"}}"#.to_owned()),
        ];
        let state = container(&files);
        assert!(is_webapp(&state));
        assert!(!is_webapp(&state[..state.len() - 1]));
        assert!(!is_webapp(b"not a container"));

        let out = extract(OWN, &state).unwrap();
        let [index, about, notes] = &out.docs[..] else { panic!("{:#?}", out.docs) };
        assert_eq!(index.item_key, "index.html");
        assert_eq!(index.link, format!("freenet:{OWN}/index.html"));
        assert_eq!(index.title, "Clover Home");
        assert_eq!(index.text, "Search for Freenet Welcome Hello about same site freenet.org");
        assert!(!index.noindex);
        assert_eq!((about.title.as_str(), about.noindex), ("About us", true));
        assert_eq!((notes.item_key.as_str(), notes.text.as_str()), ("docs/notes.md", "# Notes plain text"));

        let link = |id: &str| Discovered { id: id.to_owned(), candidate: false };
        assert_eq!(
            out.discovered,
            vec![link(FREENET_ORG), link(BLOG), Discovered { id: bare, candidate: true }, link(ATLAS)]
        );
        assert_eq!(out.code_links, ["https://github.com/scobru/freenames"]);
        assert!(out.aliases.is_empty());
        assert_eq!(
            package_repository(br#"{"repository": "git+https://github.com/a/b.git"}"#).as_deref(),
            Some("https://github.com/a/b")
        );

        // robots.txt opts the whole site out; links are still followed.
        let mut files = files.to_vec();
        files.push(("robots.txt", "User-agent: *\nDisallow: /\n".to_owned()));
        let out = extract(OWN, &container(&files)).unwrap();
        assert!(out.docs.iter().all(|d| d.noindex));
        assert_eq!(out.discovered.len(), 4);
    }
}

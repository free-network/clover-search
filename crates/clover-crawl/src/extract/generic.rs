//! Generic extractor for app-owned contracts (code hash in the app map) that have no
//! dedicated extractor.
//!
//! The state is decoded as JSON, else as CBOR (a whole map or array). A string that is
//! a short prefix followed by a JSON object or array (`"[app:kind:v1] {...}"`) is
//! parsed and walked as a nested value. Human-readable strings are collected; keys
//! named like a title (`title`, `subject`, `name`, `display_name`, `slug`) pick the
//! title. 32-byte binary values (CBOR byte strings, arrays of 32 small integers)
//! become candidate ids. A state that is neither JSON nor CBOR yields its UTF-8 text
//! runs of 4+ words. The raw bytes always go through the link scanner.
//!
//! A *record collection* (an array or map whose entries are mostly maps), found at
//! the root or by descending into the child holding most of the data, is split into
//! one doc per record (`<contract_id>#<index or key>`); everything else in the state
//! forms one doc keyed by the contract id. All docs link to the app's site and are
//! [`DocKind::App`]. A doc with no text is dropped.

use std::collections::HashSet;

use ciborium::Value as Cbor;
use serde_json::Value as Json;

use super::links::LinkSet;
use super::{Doc, DocKind, Extracted};

/// Keys whose string value is preferred as the title, best first (compared
/// lowercase with `_` and `-` removed).
const TITLE_KEYS: &[&str] = &["title", "subject", "name", "displayname", "slug"];
/// Longer title strings are cut at a word boundary (the full string stays in the text).
const MAX_TITLE: usize = 80;
/// Tokens longer than this are ids, hashes or blobs, not words.
const MAX_WORD: usize = 30;
/// ponytail: at most 5000 docs per contract; further records are dropped (logged).
const MAX_DOCS: usize = 5000;
/// Doc text is cut to this many bytes, at a word boundary.
const MAX_TEXT: usize = 20_000;
/// An embedded JSON value must start within this many bytes of the string start.
const MAX_PREFIX: usize = 64;
/// How many levels to descend through dominant children looking for a record collection.
const MAX_DESCENT: usize = 4;

pub fn extract(contract_id: &str, app_site_id: &str, app_label: &str, state: &[u8]) -> Extracted {
    let mut links = LinkSet::new(contract_id);
    links.scan(state);
    let root = if let Ok(v) = serde_json::from_slice::<Json>(state) {
        Some(Node::json(v, &mut links))
    } else {
        whole_cbor(state).map(|v| Node::cbor(v, &mut links))
    };
    let link = format!("freenet:{app_site_id}/");
    let mut docs = Vec::new();
    match root {
        Some(root) => {
            let coll = find_collection(&root);
            let mut base = Collector::default();
            base.walk(None, &root, coll);
            docs.extend(base.into_doc(contract_id.to_owned(), &link, app_label));
            let mut keys = HashSet::new();
            for (i, (key, rec)) in coll
                .map(Node::children)
                .unwrap_or_default()
                .into_iter()
                .enumerate()
            {
                if !matches!(rec, Node::Map(_)) {
                    continue; // indexed with the base doc
                }
                if docs.len() >= MAX_DOCS {
                    tracing::warn!(
                        contract_id,
                        max = MAX_DOCS,
                        "app state has more records than the doc cap; rest dropped"
                    );
                    break;
                }
                let item_key = format!(
                    "{contract_id}#{}",
                    key.map_or_else(|| i.to_string(), str::to_owned)
                );
                if !keys.insert(item_key.clone()) {
                    tracing::warn!(
                        contract_id,
                        item_key,
                        "duplicate record key in app state; skipped"
                    );
                    continue;
                }
                let mut c = Collector::default();
                c.walk(None, rec, None);
                docs.extend(c.into_doc(item_key, &link, app_label));
            }
        }
        None => {
            let mut c = Collector::default();
            c.text_runs(state);
            docs.extend(c.into_doc(contract_id.to_owned(), &link, app_label));
        }
    }
    Extracted {
        docs,
        ..links.into_extracted()
    }
}

/// A CBOR map or array spanning all of `state`; random bytes often decode as a
/// CBOR scalar followed by garbage, which is rejected.
fn whole_cbor(state: &[u8]) -> Option<Cbor> {
    let mut rest = state;
    let v: Cbor = ciborium::from_reader(&mut rest).ok()?;
    let mut inner = &v;
    while let Cbor::Tag(_, t) = inner {
        inner = t;
    }
    (rest.is_empty() && matches!(inner, Cbor::Map(_) | Cbor::Array(_))).then_some(v)
}

/// Decoded JSON or CBOR reduced to what the extractor uses. 32-byte binary values are
/// reported as candidates while converting and become [`Node::Null`].
enum Node {
    Str(String),
    List(Vec<Node>),
    /// Entries keep text keys; other keys (CBOR only) are `None`.
    Map(Vec<(Option<String>, Node)>),
    Null,
}

impl Node {
    fn json(v: Json, links: &mut LinkSet) -> Node {
        match v {
            Json::String(s) => Node::string(s, links),
            Json::Array(a) => {
                let bytes: Option<Vec<u8>> =
                    a.iter().map(|x| u8::try_from(x.as_u64()?).ok()).collect();
                if let Some(Ok(k)) = bytes.as_deref().map(<[u8; 32]>::try_from) {
                    links.add_candidate_key(&k);
                    return Node::Null;
                }
                Node::List(a.into_iter().map(|x| Node::json(x, links)).collect())
            }
            Json::Object(m) => Node::Map(
                m.into_iter()
                    .map(|(k, x)| (Some(k), Node::json(x, links)))
                    .collect(),
            ),
            Json::Null | Json::Bool(_) | Json::Number(_) => Node::Null,
        }
    }

    fn cbor(v: Cbor, links: &mut LinkSet) -> Node {
        match v {
            Cbor::Text(s) => Node::string(s, links),
            Cbor::Bytes(b) => {
                if let Ok(k) = <[u8; 32]>::try_from(&b[..]) {
                    links.add_candidate_key(&k);
                }
                Node::Null
            }
            Cbor::Array(a) => {
                let bytes: Option<Vec<u8>> = a
                    .iter()
                    .map(|x| u8::try_from(x.as_integer()?).ok())
                    .collect();
                if let Some(Ok(k)) = bytes.as_deref().map(<[u8; 32]>::try_from) {
                    links.add_candidate_key(&k);
                    return Node::Null;
                }
                Node::List(a.into_iter().map(|x| Node::cbor(x, links)).collect())
            }
            Cbor::Map(m) => Node::Map(
                m.into_iter()
                    .map(|(k, x)| {
                        let k = match k {
                            Cbor::Text(k) => Some(k),
                            // Non-text keys are converted for their candidates only.
                            k => {
                                Node::cbor(k, links);
                                None
                            }
                        };
                        (k, Node::cbor(x, links))
                    })
                    .collect(),
            ),
            Cbor::Tag(_, inner) => Node::cbor(*inner, links),
            _ => Node::Null,
        }
    }

    /// A string, or the JSON object/array embedded in it after a prefix of at most
    /// [`MAX_PREFIX`] bytes (the prefix, typically a type tag, is dropped).
    fn string(s: String, links: &mut LinkSet) -> Node {
        if s.trim_end().ends_with(['}', ']']) {
            for (i, c) in s.char_indices().take_while(|&(i, _)| i <= MAX_PREFIX) {
                if matches!(c, '{' | '[')
                    && let Ok(v @ (Json::Object(_) | Json::Array(_))) =
                        serde_json::from_str::<Json>(&s[i..])
                {
                    return Node::json(v, links);
                }
            }
        }
        Node::Str(s)
    }

    fn children(&self) -> Vec<(Option<&str>, &Node)> {
        match self {
            Node::List(a) => a.iter().map(|x| (None, x)).collect(),
            Node::Map(m) => m.iter().map(|(k, x)| (k.as_deref(), x)).collect(),
            Node::Str(_) | Node::Null => Vec::new(),
        }
    }

    /// Rough size: string bytes plus one per node.
    fn weight(&self) -> usize {
        match self {
            Node::Str(s) => s.len(),
            Node::List(a) => 1 + a.iter().map(Node::weight).sum::<usize>(),
            Node::Map(m) => {
                1 + m
                    .iter()
                    .map(|(k, x)| k.as_ref().map_or(0, String::len) + x.weight())
                    .sum::<usize>()
            }
            Node::Null => 1,
        }
    }

    /// Two or more entries, most of them maps.
    fn is_collection(&self) -> bool {
        let c = self.children();
        c.len() >= 2 && c.iter().filter(|(_, x)| matches!(x, Node::Map(_))).count() * 2 > c.len()
    }
}

/// The record collection to split: `root` itself, or the first one reached by
/// repeatedly descending into the child holding more than half of the weight.
fn find_collection(root: &Node) -> Option<&Node> {
    let mut n = root;
    for _ in 0..=MAX_DESCENT {
        if n.is_collection() {
            return Some(n);
        }
        let (_, child) = n.children().into_iter().max_by_key(|(_, x)| x.weight())?;
        if child.weight() * 2 <= n.weight() {
            return None;
        }
        n = child;
    }
    None
}

#[derive(Default)]
struct Collector {
    /// Best title-key string so far, with its rank in [`TITLE_KEYS`].
    title: Option<(usize, String)>,
    strings: Vec<String>,
    seen: HashSet<String>,
}

impl Collector {
    /// Collect the strings under `n`, leaving out the map-valued entries of `split`
    /// (they get docs of their own).
    fn walk(&mut self, key: Option<&str>, n: &Node, split: Option<&Node>) {
        let is_split = split.is_some_and(|s| std::ptr::eq(s, n));
        let keep = |x: &Node| !(is_split && matches!(x, Node::Map(_)));
        match n {
            Node::Str(s) => self.string(key, s),
            Node::List(a) => a
                .iter()
                .filter(|x| keep(x))
                .for_each(|x| self.walk(key, x, split)),
            Node::Map(m) => m
                .iter()
                .filter(|(_, x)| keep(x))
                .for_each(|(k, x)| self.walk(k.as_deref(), x, split)),
            Node::Null => {}
        }
    }

    fn string(&mut self, key: Option<&str>, s: &str) {
        let s = normalize(s);
        let rank = key.and_then(|k| {
            let k: String = k.chars().filter(|c| !matches!(c, '_' | '-')).collect();
            TITLE_KEYS.iter().position(|t| k.eq_ignore_ascii_case(t))
        });
        if let Some(rank) = rank
            && s.split(' ').any(is_word)
            && self.title.as_ref().is_none_or(|(best, _)| rank < *best)
        {
            self.title = Some((rank, s.clone()));
        }
        if is_readable(&s) {
            self.push(s);
        }
    }

    fn text_runs(&mut self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        for run in text.split(|c: char| {
            c == char::REPLACEMENT_CHARACTER || (c.is_control() && !c.is_whitespace())
        }) {
            let run = normalize(run);
            if run
                .split(' ')
                .filter(|w| w.chars().any(char::is_alphabetic))
                .count()
                >= 4
            {
                self.push(run);
            }
        }
    }

    fn push(&mut self, s: String) {
        if self.seen.insert(s.clone()) {
            self.strings.push(s);
        }
    }

    fn into_doc(self, item_key: String, link: &str, app_label: &str) -> Option<Doc> {
        let head = self
            .title
            .map(|(_, t)| t)
            .or_else(|| self.strings.first().cloned())?;
        let (title, fits) = match cut(&head, MAX_TITLE) {
            Some(short) => (short, false),
            None => (head.clone(), true),
        };
        // A title that fits is not repeated in the text; a cut one keeps its full string there.
        let mut text = self
            .strings
            .iter()
            .filter(|s| !(fits && **s == head))
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        truncate(&mut text, MAX_TEXT);
        Some(Doc {
            item_key,
            kind: DocKind::App,
            title: format!("{app_label}: {title}"),
            text,
            link: link.to_owned(),
            author: None,
            ts: None,
            noindex: false,
        })
    }
}

/// Mostly letters and word-sized; not a URL.
fn is_word(t: &str) -> bool {
    let n = t.chars().count();
    let letters = t.chars().filter(|c| c.is_alphabetic()).count();
    letters > 0
        && letters * 2 >= n
        && n <= MAX_WORD
        && !t.contains("://")
        && !t.starts_with("freenet:")
}

/// Three or more words, or a multi-token string of 20+ chars with at least one word.
/// A single token (an id, hash, base64 blob, URL or timestamp) never qualifies.
fn is_readable(s: &str) -> bool {
    let tokens = s.split(' ').count();
    let words = s.split(' ').filter(|t| is_word(t)).count();
    words >= 3 || (tokens >= 2 && words >= 1 && s.chars().count() >= 20)
}

fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `s` cut to at most `max` chars at a word boundary with `…` appended, or `None` if it fits.
fn cut(s: &str, max: usize) -> Option<String> {
    let (end, _) = s.char_indices().nth(max)?;
    let head = &s[..end];
    let head = head.rfind(' ').map_or(head, |i| &head[..i]);
    Some(format!("{head}…"))
}

/// Shorten `s` to at most `max` bytes, at the last space if there is one.
fn truncate(s: &mut String, max: usize) {
    if s.len() <= max {
        return;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let end = s[..end].rfind(' ').unwrap_or(end);
    s.truncate(end);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::Discovered;
    use serde_json::json;

    const OWN: &str = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
    const SITE: &str = "BQSfdAxj696VenpLbU549RUmHCwETkGmtAJaGfZMHyfS";
    const OTHER: &str = "E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ";

    fn run(state: &[u8]) -> Extracted {
        extract(OWN, SITE, "Freefold", state)
    }

    fn run_json(v: &Json) -> Extracted {
        run(v.to_string().as_bytes())
    }

    fn keys_titles(out: &Extracted) -> Vec<(String, String)> {
        out.docs
            .iter()
            .map(|d| (d.item_key.clone(), d.title.clone()))
            .collect()
    }

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(k, t)| ((*k).to_owned(), (*t).to_owned()))
            .collect()
    }

    #[test]
    fn generic_small_state_one_doc() {
        let out = run_json(
            &json!({ "title": "Hello Freenet", "body": "A small state with a few words", "n": 3 }),
        );
        let [d] = &out.docs[..] else {
            panic!("{:#?}", out.docs)
        };
        assert_eq!(
            (d.item_key.as_str(), d.title.as_str()),
            (OWN, "Freefold: Hello Freenet")
        );
        assert_eq!(
            (d.text.as_str(), d.link.as_str(), d.kind),
            (
                "A small state with a few words",
                &*format!("freenet:{SITE}/"),
                DocKind::App
            )
        );
    }

    #[test]
    fn generic_map_of_records() {
        let state = json!({
            "posts": {
                "a1": {
                    "author_name": "alice",
                    "body": "Freenet is a peer to peer platform, read more at freenet:E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ",
                    "created_at": "2026-11-30T10:00:00.000Z",
                    "id": "4iHVwavsPRixRHtdgEPQFmidW97VutPU43mnd1Q8kjCh",
                    "sig": "c2lnbmF0dXJlIGJ5dGVzIGhlcmUgYW5kIG1vcmUgYnl0ZXM=",
                    "title": "Hello Freenet",
                    "url": "https://example.org/a https://example.org/b",
                },
                "a2": { "body": "Second post with enough words", "key": (vec![7u8; 32]), "title": "Second" },
            }
        });
        let out = run_json(&state);
        let k = |s: &str| format!("{OWN}#{s}");
        assert_eq!(
            keys_titles(&out),
            pairs(&[
                (&k("a1"), "Freefold: Hello Freenet"),
                (&k("a2"), "Freefold: Second")
            ])
        );
        assert_eq!(
            out.docs[0].text,
            "Freenet is a peer to peer platform, read more at freenet:E4m5WbaC4cdbpDjL82WfYUnrM9iMnfaaN8Tsn7UHPMjZ"
        );
        assert_eq!(out.docs[1].text, "Second post with enough words");
        assert!(
            out.docs
                .iter()
                .all(|d| d.kind == DocKind::App && d.link == format!("freenet:{SITE}/"))
        );
        let link = Discovered {
            id: OTHER.into(),
            candidate: false,
        };
        let id = Discovered {
            id: "4iHVwavsPRixRHtdgEPQFmidW97VutPU43mnd1Q8kjCh".into(),
            candidate: true,
        };
        let key = Discovered {
            id: bs58::encode([7u8; 32]).into_string(),
            candidate: true,
        };
        assert_eq!(out.discovered, vec![link, id, key]);
    }

    #[test]
    fn generic_array_of_posts_with_base_doc() {
        let posts: Vec<Json> = (0..3)
            .map(|i| json!({ "subject": format!("Post number {i}"), "body": format!("This is the body of post {i} here") }))
            .collect();
        let out = run_json(
            &json!({ "name": "Rust fans", "about": "short about text for us", "posts": posts }),
        );
        let k = |i: usize| format!("{OWN}#{i}");
        assert_eq!(
            keys_titles(&out),
            pairs(&[
                (OWN, "Freefold: Rust fans"),
                (&k(0), "Freefold: Post number 0"),
                (&k(1), "Freefold: Post number 1"),
                (&k(2), "Freefold: Post number 2"),
            ])
        );
        assert_eq!(out.docs[0].text, "short about text for us");
        assert_eq!(out.docs[2].text, "This is the body of post 1 here");

        // A root array of records; non-record entries go to the base doc.
        let out = run_json(&json!([
            { "title": "First", "body": "the first body text here" },
            "a loose string with some words",
            { "title": "Second", "body": "the second body text here" },
        ]));
        assert_eq!(
            keys_titles(&out),
            pairs(&[
                (OWN, "Freefold: a loose string with some words"),
                (&k(0), "Freefold: First"),
                (&k(2), "Freefold: Second")
            ])
        );
    }

    #[test]
    fn generic_embedded_json_walked() {
        let community = |name: &str, desc: &str| {
            format!(
                "[freefold:community:v1] {}",
                json!({ "name": name, "description": desc, "key": vec![9u8; 32] })
            )
        };
        let out = run_json(&json!({ "communities": [
            community("Rust fans", "A place to talk about Rust"),
            community("Gardening", "Plants, soil and compost talk"),
        ]}));
        let k = |i: usize| format!("{OWN}#{i}");
        assert_eq!(
            keys_titles(&out),
            pairs(&[
                (&k(0), "Freefold: Rust fans"),
                (&k(1), "Freefold: Gardening")
            ])
        );
        assert_eq!(out.docs[0].text, "A place to talk about Rust");
        assert!(
            out.docs.iter().all(|d| !d.text.contains(['{', '[', '"'])),
            "{:#?}",
            out.docs
        );
        assert!(out.discovered.contains(&Discovered {
            id: bs58::encode([9u8; 32]).into_string(),
            candidate: true
        }));

        // Text that only looks like it holds JSON stays text.
        let out = run_json(&json!({ "note": "see [1] for the details of this" }));
        assert_eq!(
            out.docs[0].title,
            "Freefold: see [1] for the details of this"
        );
    }

    #[test]
    fn generic_caps() {
        let recs: Vec<Json> = (0..MAX_DOCS + 10)
            .map(|i| json!({ "title": format!("Record {i}") }))
            .collect();
        let out = run_json(&Json::Array(recs));
        assert_eq!(out.docs.len(), MAX_DOCS);
        assert_eq!(
            out.docs.last().unwrap().title,
            format!("Freefold: Record {}", MAX_DOCS - 1)
        );

        let long = "lorem ipsum ".repeat(5000);
        let out = run_json(&json!({ "title": "Long", "body": long }));
        let [d] = &out.docs[..] else { panic!() };
        assert!(
            d.text.len() <= MAX_TEXT && d.text.len() > MAX_TEXT - 12,
            "{}",
            d.text.len()
        );
        assert!(!d.text.ends_with(' '));
    }

    #[test]
    fn generic_cbor_bytes_candidate() {
        let key = [5u8; 32];
        let v = Cbor::Map(vec![
            (Cbor::Text("owner".into()), Cbor::Bytes(key.to_vec())),
            (Cbor::Text("display_name".into()), Cbor::Text("Bob".into())),
            (Cbor::Text("note".into()), Cbor::Bytes(vec![1, 2, 3])),
        ]);
        let mut state = Vec::new();
        ciborium::into_writer(&v, &mut state).unwrap();
        let out = run(&state);
        assert_eq!(
            out.discovered,
            vec![Discovered {
                id: bs58::encode(key).into_string(),
                candidate: true
            }]
        );
        let [d] = &out.docs[..] else {
            panic!("{:#?}", out.docs)
        };
        assert_eq!(
            (d.title.as_str(), d.text.as_str(), d.item_key.as_str()),
            ("Freefold: Bob", "", OWN)
        );

        // Only binary data and no strings: candidates but no doc.
        let mut state = Vec::new();
        ciborium::into_writer(&Cbor::Array(vec![Cbor::Bytes(key.to_vec())]), &mut state).unwrap();
        let out = run(&state);
        assert!(out.docs.is_empty());
        assert_eq!(out.discovered.len(), 1);
    }

    #[test]
    fn generic_cbor_records() {
        let rec = |t: &str| Cbor::Map(vec![(Cbor::Text("title".into()), Cbor::Text(t.into()))]);
        let v = Cbor::Map(vec![
            (Cbor::Text("x".into()), rec("Alpha one")),
            (Cbor::Integer(7u8.into()), rec("Beta two")),
        ]);
        let mut state = Vec::new();
        ciborium::into_writer(&v, &mut state).unwrap();
        let out = run(&state);
        let k = |s: &str| format!("{OWN}#{s}");
        assert_eq!(
            keys_titles(&out),
            pairs(&[
                (&k("x"), "Freefold: Alpha one"),
                (&k("1"), "Freefold: Beta two")
            ])
        );
    }

    #[test]
    fn generic_binary_text_runs() {
        let long = "word ".repeat(30);
        let mut state = vec![0xff, 0x00, 0x13, 0x88, 0x01];
        state.extend_from_slice(long.as_bytes());
        state.extend_from_slice(&[0x00, 0xfe, 0x02, b'a', b'b', 0x00, 0x9f]);
        state.extend_from_slice(b"too few words");
        state.extend_from_slice(&[0x00, 0xc3]);
        state.extend_from_slice(b"this is a readable sentence");
        state.push(0x07);
        let out = run(&state);
        let [d] = &out.docs[..] else {
            panic!("{:#?}", out.docs)
        };
        let long = long.trim();
        // The first run is the title, cut at a word boundary; its full text stays in the text.
        assert_eq!(d.title, format!("Freefold: {}…", &long[..79]));
        assert_eq!(d.text, format!("{long} this is a readable sentence"));
        assert_eq!(d.kind, DocKind::App);
        assert!(out.discovered.is_empty());
        assert!(run(&[0xff, 0x00, 0x01, 0xfe]).docs.is_empty());
    }

    /// Needs a local node that can fetch Freefold's site. GETs the global index (a
    /// parameterless instance of the `global_index_shard.wasm` code hash) and prints
    /// what the generic extractor makes of it.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_freefold_global_index() {
        use freenet_stdlib::prelude::{ContractKey, Parameters};
        const GLOBAL_INDEX: &str = "4iHVwavsPRixRHtdgEPQFmidW97VutPU43mnd1Q8kjCh";
        let node = crate::node::Node::new(
            crate::node::DEFAULT_URL,
            1,
            std::time::Duration::from_secs(120),
        );
        let key =
            ContractKey::from_params(GLOBAL_INDEX.to_owned(), Parameters::from(vec![])).unwrap();
        let id = key.encoded_contract_id();
        let f = node
            .get(&id, false)
            .await
            .unwrap()
            .expect("Freefold global index not found");
        let out = extract(&id, SITE, "Freefold", &f.state);
        eprintln!(
            "state {} bytes, {} docs, {} discovered",
            f.state.len(),
            out.docs.len(),
            out.discovered.len()
        );
        let with_text = out.docs.iter().filter(|d| !d.text.is_empty()).count();
        let titles: HashSet<&str> = out.docs.iter().map(|d| d.title.as_str()).collect();
        eprintln!(
            "{with_text} docs with text, {} distinct titles",
            titles.len()
        );
        for d in out.docs.iter().filter(|d| !d.text.is_empty()).take(3) {
            eprintln!("{} | {} | {:.120}", d.item_key, d.title, d.text);
        }
        assert!(!out.docs.is_empty());
    }
}
